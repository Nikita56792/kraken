//! Staging ring: compress-before-write (docs/WRITE-ENGINE.md, design B).
//!
//! A large sequential write of a new file never reaches the APFS hot file: its WRITEs are
//! copied into a POSIX shared-memory ring (`shm_open`, named after the store), compressed and
//! deduplicated from there by the file's stream (stream.rs, `Source::Ring`) and published with
//! logged `Append`s; the slots are then reused. Shared memory survives the daemon (a kill -9
//! keeps every staged byte; the restarted daemon recovers them, `recover_ring`), is not file
//! backed (nothing is written back to the SSD), and bounds what is staged (back-pressure).
//!
//! Layout: a header (magic, geometry, identity of the store), one 64-byte header per slot, then
//! the slots (`UNIT` bytes each). A slot holds one piece of one WRITE: {ino, off, len, seq,
//! sum}; `sum` is xxh3 of the bytes seeded with the other fields. A slot's state goes FREE →
//! FILLING → VALID (after its bytes and fields) → FREE; only VALID slots whose sum matches are
//! data (a process that dies mid-copy leaves FILLING).
//!
//! Invariants (the doc's W1–W5):
//! * W1: an acknowledged WRITE is in VALID slots (they are VALID before its size is logged and
//!   the reply is sent), or in published records, or in the hot/overlay file (a drain or a
//!   detach writes the bytes there before it frees their slots).
//! * W2/W3: publishing goes through `Op::Append` (stream.rs): records in the segment fd before
//!   the record, segments synced before any flush that covers it.
//! * W4: slots are freed only once the bytes are elsewhere: below the published end (the
//!   `Append` is logged), or written to the file (drain, detach). Recovery ignores slots below
//!   the published end, so a slot a crash left VALID after its bytes were published is inert.
//! * W5: refcounts change only in logged transactions; the stream's floor protects its records.
//!
//! Which WRITEs are staged (`StoreInner::ring_stage`): the first WRITE of a new or truncated hot
//! file (size 0) at offset 0 attaches the file, whatever its size; later WRITEs are
//! staged if they lie at or after the published end, overlap nothing staged or in flight, and
//! start within `REORDER` of the contiguous staged end (WRITEs of one file may arrive out of
//! order, several in flight). Anything else detaches the file first (`ring_detach`): its staged
//! bytes are written into its hot/overlay file, the slots freed, and it continues on the hot
//! path. Truncates and size changes detach; unlink drops (its record is logged before the slots
//! are freed); `fsync` drains (stream.rs `ring_drain`); RELEASE finishes the stream at once.

use super::*;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Condvar;

/// Bytes per slot: a small file holds one slot per 64 KiB (a 1 GiB ring has 16 384), a large
/// WRITE several; slots are reused as soon as their file is published.
pub(crate) const UNIT: usize = 64 << 10;
/// Files at most this large whose client let go are sealed from the ring in batches — one ingest,
/// one flush, one logged transaction for many (`ring_seal_small`) — without a stream: the
/// small-file path (no APFS hot file is ever created, read or unlinked for them).
pub(crate) const SMALL_MAX: u64 = 1 << 20;
/// WRITEs smaller than a quarter slot a file may stage between two publishes before it detaches:
/// a writer of many tiny pieces would otherwise hold a slot each (at most 16 MiB of slots here).
const TINY_WRITES: u32 = 256;
/// How far past the contiguous staged end a WRITE may start (out-of-order WRITEs in flight).
pub(crate) const REORDER: u64 = 64 << 20;
/// A WRITE waits this long for free slots (the ingest frees them) before its file detaches.
pub(crate) const FULL_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

const MAGIC: u64 = u64::from_le_bytes(*b"KRKRING1");
const VERSION: u64 = 1;
const SLOT_HDR: usize = 64;
const SLOTS_AT: usize = 4096;
const FREE: u32 = 0;
const FILLING: u32 = 1;
const VALID: u32 = 2;

/// Test hook (`Store::stop_ring_at`): steps of staging at which it can be made to stop with an
/// error, leaving the store as a crash at that moment would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RingStage {
    /// A WRITE's bytes are in VALID slots, its size is not logged (it is not acknowledged).
    AfterCopy = 1,
    /// A WRITE's size is logged (the reply would go out now).
    AfterMeta = 2,
    /// A publish is committed and logged, its slots not freed yet.
    BeforeFree = 3,
    /// A detach wrote part of the staged bytes into the hot file.
    MidDetach = 4,
    /// An fsync drain published, the leftover is not written into the overlay file yet.
    MidDrain = 5,
}

/// Name of the staging ring's shm object for the store at `root` (tests, diagnostics).
pub fn ring_shm_name(root: &Path) -> Result<String> {
    Ok(ring_name(root)?.to_string_lossy().into_owned())
}

/// A staged piece as recovery finds it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotInfo {
    pub(crate) slot: u32,
    pub(crate) ino: u64,
    pub(crate) off: u64,
    pub(crate) len: u32,
    pub(crate) seq: u64,
}

pub(crate) struct Ring {
    name: CString,
    base: *mut u8,
    map_len: usize,
    n: usize,
    data_at: usize,
    free: Mutex<Vec<u32>>,
    freed: Condvar,
    seq: AtomicU64,
    /// Free slots whose pages were given back to macOS (`release_free_pages`): taken again by
    /// `alloc`, they are reclaimed (`MADV_FREE_REUSE`) before they are filled.
    reusable: Vec<std::sync::atomic::AtomicBool>,
}

// SAFETY: the mapping is shared memory; every slot is written by the one thread that allocated
// it and read only after it became VALID (under the owning stream's lock), headers are atomics.
unsafe impl Send for Ring {}
unsafe impl Sync for Ring {}

/// Identity of a store as recorded in its ring: (hash of the canonical path, device, inode of
/// `kraken.redb`). A ring of another store (a store re-created at the same path) is ignored.
fn identity(root: &Path) -> Result<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let canon = std::fs::canonicalize(root)?;
    let md = std::fs::metadata(root.join("kraken.redb"))?;
    Ok((xxhash_rust::xxh3::xxh3_64(canon.as_os_str().as_bytes()), md.dev(), md.ino()))
}

/// The ring's shm name: "/krk-" + 16 hex digits of the canonical store path (macOS allows 31).
pub(crate) fn ring_name(root: &Path) -> Result<CString> {
    let (h, _, _) = identity(root)?;
    Ok(CString::new(format!("/krk-{h:016x}"))?)
}

impl Ring {
    fn at<T>(&self, off: usize) -> *mut T {
        debug_assert!(off + std::mem::size_of::<T>() <= self.map_len);
        unsafe { self.base.add(off) as *mut T }
    }

    fn u64_at(&self, off: usize) -> &AtomicU64 {
        unsafe { AtomicU64::from_ptr(self.at(off)) }
    }

    fn slot_hdr(&self, slot: u32) -> usize {
        SLOTS_AT + slot as usize * SLOT_HDR
    }

    fn state(&self, slot: u32) -> &std::sync::atomic::AtomicU32 {
        unsafe { std::sync::atomic::AtomicU32::from_ptr(self.at(self.slot_hdr(slot))) }
    }

    fn data_ptr(&self, slot: u32) -> *mut u8 {
        self.at(self.data_at + slot as usize * UNIT)
    }

    fn geometry(bytes: u64) -> (usize, usize, usize) {
        let n = ((bytes as usize) / UNIT).max(2);
        let data_at = (SLOTS_AT + n * SLOT_HDR).div_ceil(16384) * 16384;
        (n, data_at, data_at + n * UNIT)
    }

    fn map(name: CString, fd: libc::c_int, map_len: usize, n: usize, data_at: usize) -> Result<Ring> {
        let p = unsafe { libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) };
        unsafe { libc::close(fd) };
        ensure!(p != libc::MAP_FAILED, "mmap staging ring: {}", std::io::Error::last_os_error());
        let reusable = (0..n).map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
        Ok(Ring { name, base: p as *mut u8, map_len, n, data_at, free: Mutex::new(vec![]), freed: Condvar::new(), seq: AtomicU64::new(1), reusable })
    }

    /// Creates a fresh ring of about `bytes` for the store at `root` (an old one is replaced).
    pub(crate) fn create(root: &Path, bytes: u64) -> Result<Ring> {
        let name = ring_name(root)?;
        unsafe { libc::shm_unlink(name.as_ptr()) };
        let (n, data_at, map_len) = Self::geometry(bytes);
        let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint) };
        ensure!(fd >= 0, "shm_open {:?}: {}", name, std::io::Error::last_os_error());
        if unsafe { libc::ftruncate(fd, map_len as libc::off_t) } != 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            unsafe { libc::shm_unlink(name.as_ptr()) };
            bail!("size staging ring to {map_len} bytes: {e}");
        }
        let ring = Self::map(name, fd, map_len, n, data_at)?;
        let (h, dev, ino) = identity(root)?;
        for (i, v) in [VERSION, UNIT as u64, n as u64, h, dev, ino].into_iter().enumerate() {
            ring.u64_at(8 + 8 * i).store(v, SeqCst);
        }
        // (Fresh shm is zero: every slot FREE.) The magic last: a half-built ring is not a ring.
        ring.u64_at(0).store(MAGIC, SeqCst);
        *ring.free.lock().unwrap() = (0..n as u32).rev().collect();
        Ok(ring)
    }

    /// The ring a previous process of this store left (after a kill -9), if any and if it is
    /// this store's; None after a clean shutdown or a reboot (shm does not survive either).
    pub(crate) fn open_existing(root: &Path) -> Result<Option<Ring>> {
        let name = ring_name(root)?;
        let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR, 0o600 as libc::c_uint) };
        if fd < 0 {
            return Ok(None);
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_size as usize) < SLOTS_AT {
            unsafe { libc::close(fd) };
            unsafe { libc::shm_unlink(name.as_ptr()) };
            return Ok(None);
        }
        let head = Self::map(name.clone(), unsafe { libc::dup(fd) }, SLOTS_AT, 0, 0)?;
        let (magic, n) = (head.u64_at(0).load(SeqCst), head.u64_at(24).load(SeqCst) as usize);
        let ident = [head.u64_at(8).load(SeqCst), head.u64_at(16).load(SeqCst), head.u64_at(32).load(SeqCst), head.u64_at(40).load(SeqCst), head.u64_at(48).load(SeqCst)];
        drop(head);
        let (h, dev, ino) = identity(root)?;
        let (_, data_at, map_len) = Self::geometry((n * UNIT) as u64);
        if magic != MAGIC || ident != [VERSION, UNIT as u64, h, dev, ino] || n < 2 || st.st_size as usize != map_len {
            eprintln!("kraken: ignoring a staging ring that is not this store's ({})", name.to_string_lossy());
            unsafe { libc::close(fd) };
            unsafe { libc::shm_unlink(name.as_ptr()) };
            return Ok(None);
        }
        let ring = Self::map(name, fd, map_len, n, data_at)?;
        // A previous process may have given free slots' pages back: every page is in use again.
        ring.advise(0, n, libc::MADV_FREE_REUSE);
        Ok(Some(ring))
    }

    fn advise(&self, first: usize, count: usize, advice: libc::c_int) {
        unsafe { libc::madvise(self.data_ptr(first as u32) as *mut libc::c_void, count * UNIT, advice) };
    }

    /// Gives the pages of every free slot back to macOS (the disk is idle): shared memory stays
    /// resident — and counted in the daemon's footprint — once written, however long the slots
    /// stay free. Returns the bytes given back.
    pub(crate) fn release_free_pages(&self) -> usize {
        // Under the lock throughout: a slot `alloc` took must never be advised after its fill
        // (MADV_FREE_REUSABLE lets the kernel drop the pages' contents).
        let free = self.free.lock().unwrap();
        let mut slots: Vec<usize> = free.iter().map(|&s| s as usize).filter(|&s| !self.reusable[s].swap(true, Relaxed)).collect();
        slots.sort_unstable();
        let mut i = 0;
        while i < slots.len() {
            let mut j = i + 1;
            while j < slots.len() && slots[j] == slots[j - 1] + 1 {
                j += 1;
            }
            self.advise(slots[i], j - i, libc::MADV_FREE_REUSABLE);
            i = j;
        }
        drop(free);
        slots.len() * UNIT
    }

    pub(crate) fn bytes(&self) -> u64 {
        (self.n * UNIT) as u64
    }

    pub(crate) fn free_slots(&self) -> usize {
        self.free.lock().unwrap().len()
    }

    fn seed(ino: u64, off: u64, len: u32, seq: u64) -> u64 {
        let mut b = [0u8; 28];
        b[..8].copy_from_slice(&ino.to_le_bytes());
        b[8..16].copy_from_slice(&off.to_le_bytes());
        b[16..20].copy_from_slice(&len.to_le_bytes());
        b[20..28].copy_from_slice(&seq.to_le_bytes());
        xxhash_rust::xxh3::xxh3_64(&b)
    }

    /// `k` free slots now, or None.
    pub(crate) fn alloc(&self, k: usize) -> Option<Vec<u32>> {
        let mut free = self.free.lock().unwrap();
        let slots = (free.len() >= k).then(|| {
            let at = free.len() - k;
            free.split_off(at)
        })?;
        drop(free);
        for &s in &slots {
            if self.reusable[s as usize].swap(false, Relaxed) {
                self.advise(s as usize, 1, libc::MADV_FREE_REUSE);
            }
        }
        Some(slots)
    }

    /// Waits up to `wait` until `k` slots are free (back-pressure: the ingest frees them as it
    /// publishes). Never call holding a gate the ingest needs.
    pub(crate) fn wait_free(&self, k: usize, wait: std::time::Duration) -> bool {
        if k > self.n {
            return false;
        }
        let t0 = Instant::now();
        let mut free = self.free.lock().unwrap();
        loop {
            if free.len() >= k {
                return true;
            }
            let left = wait.saturating_sub(t0.elapsed());
            if left.is_zero() {
                return false;
            }
            free = self.freed.wait_timeout(free, left.min(std::time::Duration::from_millis(50))).unwrap().0;
        }
    }

    /// Copies `data` (at most `UNIT` bytes, file offset `off` of `ino`) into `slot` and makes it
    /// VALID: bytes and fields first, the state last.
    pub(crate) fn fill(&self, slot: u32, ino: u64, off: u64, data: &[u8]) {
        assert!(data.len() <= UNIT && (slot as usize) < self.n);
        let h = self.slot_hdr(slot);
        self.state(slot).store(FILLING, SeqCst);
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.data_ptr(slot), data.len()) };
        let seq = self.seq.fetch_add(1, Relaxed);
        let len = data.len() as u32;
        let sum = xxhash_rust::xxh3::xxh3_64_with_seed(unsafe { std::slice::from_raw_parts(self.data_ptr(slot), data.len()) }, Self::seed(ino, off, len, seq));
        self.u64_at(h + 8).store(ino, Relaxed);
        self.u64_at(h + 16).store(off, Relaxed);
        self.u64_at(h + 24).store(len as u64, Relaxed);
        self.u64_at(h + 32).store(seq, Relaxed);
        self.u64_at(h + 40).store(sum, Relaxed);
        self.state(slot).store(VALID, Release);
    }

    /// The bytes of a VALID slot. The caller guarantees the slot is not freed meanwhile (it
    /// holds the owning stream's lock).
    pub(crate) fn data(&self, slot: u32, len: u32) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data_ptr(slot), len as usize) }
    }

    /// Frees slots (their bytes are published or written to the file, W4).
    pub(crate) fn release(&self, slots: impl IntoIterator<Item = u32>) {
        let mut free = self.free.lock().unwrap();
        for s in slots {
            self.state(s).store(FREE, Release);
            free.push(s);
        }
        drop(free);
        self.freed.notify_all();
    }

    /// Every VALID slot whose checksum matches (recovery), in staging order.
    pub(crate) fn valid_slots(&self) -> Vec<SlotInfo> {
        let mut out = vec![];
        for s in 0..self.n as u32 {
            if self.state(s).load(Acquire) != VALID {
                continue;
            }
            let h = self.slot_hdr(s);
            let (ino, off, len, seq, sum) = (self.u64_at(h + 8).load(Relaxed), self.u64_at(h + 16).load(Relaxed), self.u64_at(h + 24).load(Relaxed), self.u64_at(h + 32).load(Relaxed), self.u64_at(h + 40).load(Relaxed));
            if len == 0 || len > UNIT as u64 {
                continue;
            }
            let len = len as u32;
            if xxhash_rust::xxh3::xxh3_64_with_seed(self.data(s, len), Self::seed(ino, off, len, seq)) != sum {
                continue;
            }
            out.push(SlotInfo { slot: s, ino, off, len, seq });
        }
        out.sort_by_key(|i| i.seq);
        out
    }

    /// Removes the shm object (clean shutdown, or after a simulated reboot); the mapping stays
    /// valid until dropped.
    pub(crate) fn unlink(&self) {
        unsafe { libc::shm_unlink(self.name.as_ptr()) };
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base as *mut libc::c_void, self.map_len) };
    }
}

/// Staging state of one attached file.
///
/// Locking: slots are freed only by a holder of both `reading` and `st` (publish, detach,
/// drop, finish); the ingest copies a window holding `reading` (lock order: the file's stream
/// slot → its inode gate → `reading` → `st`), readers copy holding `st`. So no slot is reused
/// under a copy.
pub(crate) struct WriteStream {
    pub(crate) ino: u64,
    pub(crate) st: Mutex<WsState>,
    pub(crate) reading: Mutex<()>,
}

#[derive(Default)]
pub(crate) struct WsState {
    /// [0, published) is published (committed `Append`s); the pieces start at or after it.
    pub(crate) published: u64,
    /// Staged pieces: file offset → (slot, length). Disjoint.
    pub(crate) pieces: BTreeMap<u64, (u32, u32)>,
    /// WRITEs reserved but still copying: offset → end.
    pub(crate) inflight: BTreeMap<u64, u64>,
    /// End of the highest staged byte.
    pub(crate) end: u64,
    /// No longer staged (detached, dropped or finished): writers use the hot path.
    pub(crate) detached: bool,
    /// The client let go of the file (RELEASE): finish at once.
    pub(crate) finish: bool,
    /// The ingest failed (e.g. ENOSPC on a segment append): the next WRITE detaches.
    pub(crate) failed: Option<String>,
    /// Wake the ingest when a WRITE ends past this.
    pub(crate) wake_at: u64,
    /// WRITEs smaller than a quarter slot staged since the last publish (`TINY_WRITES`).
    pub(crate) tiny: u32,
}

impl WsState {
    /// End of the staged bytes contiguous from `from` (`from` itself if nothing is staged there).
    pub(crate) fn contiguous_end(&self, from: u64) -> u64 {
        let mut at = from;
        if let Some((&o, &(_, l))) = self.pieces.range(..=at).next_back() {
            if o + l as u64 > at {
                at = o + l as u64;
            }
        }
        for (&o, &(_, l)) in self.pieces.range(at..) {
            if o != at {
                break;
            }
            at = o + l as u64;
        }
        at
    }

    /// [off, end) overlaps nothing staged or in flight.
    pub(crate) fn is_clear(&self, off: u64, end: u64) -> bool {
        let clear = |m: &BTreeMap<u64, u64>| m.range(..end).next_back().is_none_or(|(_, &e)| e <= off);
        clear(&self.inflight) && self.pieces.range(..end).next_back().is_none_or(|(&o, &(_, l))| o + l as u64 <= off)
    }
}

impl WriteStream {
    pub(crate) fn new(ino: u64, published: u64) -> Self {
        WriteStream { ino, st: Mutex::new(WsState { published, wake_at: published, ..Default::default() }), reading: Mutex::new(()) }
    }
}

/// Copies [from, from + out.len()) of the staged pieces into `out` (zeros where nothing is
/// staged). Call with the stream's lock held.
pub(crate) fn copy_out(ring: &Ring, w: &WsState, from: u64, out: &mut [u8]) {
    let to = from + out.len() as u64;
    out.fill(0);
    let first = w.pieces.range(..=from).next_back().map(|(&o, _)| o).unwrap_or(from);
    for (&o, &(slot, l)) in w.pieces.range(first..to) {
        let (lo, hi) = (o.max(from), (o + l as u64).min(to));
        if lo < hi {
            out[(lo - from) as usize..(hi - from) as usize].copy_from_slice(&ring.data(slot, l)[(lo - o) as usize..(hi - o) as usize]);
        }
    }
}

/// Outcome of `ring_stage`.
pub(crate) enum Staged {
    /// In the ring, size recorded: the WRITE is done.
    Done(Inode),
    /// Not a ring WRITE: the hot path.
    NotRing,
    /// The file must leave the ring first (`ring_detach`, without the gates), then the hot path.
    Detach,
    /// The ring has no room for `k` slots now: wait for them without the gates
    /// (`Ring::wait_free`: the ingest needs the inode gate to publish and free slots), retry.
    Full(usize),
    /// A first WRITE that may attach the file: `ring_attach` (without the gates), retry.
    Attach,
}

impl StoreInner {
    /// Turns staging on with a ring of about `bytes` (0: off). Anything a previous process left
    /// was recovered by `open` already. The daemon calls this; the engine's own tests opt in.
    pub fn enable_ring(&self, bytes: u64) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let ring = Arc::new(Ring::create(&self.root, bytes)?);
        self.space.set_ring_bytes(ring.bytes());
        *self.ring.write().unwrap() = Some(ring);
        Ok(())
    }

    pub(crate) fn ring(&self) -> Option<Arc<Ring>> {
        self.ring.read().unwrap().clone()
    }

    pub(crate) fn ring_stream(&self, ino: u64) -> Option<Arc<WriteStream>> {
        self.ring_streams.lock().unwrap().get(&ino).cloned()
    }

    /// Files attached to the ring (for the sealer).
    pub(crate) fn ring_streams(&self) -> Vec<Arc<WriteStream>> {
        self.ring_streams.lock().unwrap().values().cloned().collect()
    }

    /// Bytes staged in the ring, over all files.
    pub fn ring_staged_bytes(&self) -> u64 {
        self.ring_streams().iter().map(|ws| ws.st.lock().unwrap().pieces.values().map(|p| p.1 as u64).sum::<u64>()).sum()
    }

    /// Staging only while the store's volume has room for everything staged plus as much again:
    /// a detach (or a drain) writes staged bytes into hot files. Looked up at most every 500 ms.
    fn ring_space_ok(&self, ring: &Ring) -> bool {
        let now = self.now_ms();
        let (at, ok) = *self.ring_space.lock().unwrap();
        if at != 0 && now.saturating_sub(at) < 500 {
            return ok;
        }
        let ok = match fs2_free(&self.root) {
            Some(free) => free >= 2 * ring.bytes() + (64 << 20),
            None => false,
        };
        *self.ring_space.lock().unwrap() = (now.max(1), ok);
        ok
    }

    /// B1: stages a WRITE of an attached file (or attaches a new/truncated one), called with
    /// `seal_gate` and the inode's gate held shared. The bytes are copied into VALID slots
    /// BEFORE the size is logged (W1); the ingest is woken per stream window of growth.
    pub(crate) fn ring_stage(&self, ino: u64, off: u64, data: &[u8]) -> Result<Staged> {
        let Some(ring) = self.ring() else { return Ok(Staged::NotRing) };
        if data.is_empty() {
            return Ok(Staged::NotRing);
        }
        let end = off + data.len() as u64;
        let k = data.len().div_ceil(UNIT);
        let ws = match self.ring_stream(ino) {
            Some(ws) => ws,
            None => {
                if off != 0 {
                    return Ok(Staged::NotRing);
                }
                let i = self.stat(ino)?;
                if i.kind != Kind::File || !i.hot || i.size != 0 || i.media || ring.free_slots() < k || !self.ring_space_ok(&ring) {
                    return Ok(Staged::NotRing);
                }
                return Ok(Staged::Attach);
            }
        };
        {
            let mut w = ws.st.lock().unwrap();
            if w.detached {
                return Ok(Staged::NotRing);
            }
            let tiny = data.len() < UNIT / 4;
            if (tiny && w.tiny >= TINY_WRITES) || w.failed.is_some() || off < w.published || !w.is_clear(off, end) || off > w.contiguous_end(w.published).saturating_add(REORDER) {
                return Ok(Staged::Detach);
            }
            w.tiny += tiny as u32;
            w.inflight.insert(off, end);
        }
        // Back-pressure: the ingest frees slots as it publishes.
        let Some(slots) = ring.alloc(k) else {
            ws.st.lock().unwrap().inflight.remove(&off);
            self.signal_work();
            return Ok(Staged::Full(k));
        };
        for (j, &s) in slots.iter().enumerate() {
            let lo = j * UNIT;
            ring.fill(s, ino, off + lo as u64, &data[lo..(lo + UNIT).min(data.len())]);
        }
        if let Err(e) = self.ring_stage_hook(RingStage::AfterCopy) {
            ws.st.lock().unwrap().inflight.remove(&off);
            return Err(e);
        }
        let wake = {
            let mut w = ws.st.lock().unwrap();
            w.inflight.remove(&off);
            if w.detached {
                drop(w);
                ring.release(slots);
                return Ok(Staged::NotRing);
            }
            for (j, &s) in slots.iter().enumerate() {
                let lo = j * UNIT;
                w.pieces.insert(off + lo as u64, (s, ((lo + UNIT).min(data.len()) - lo) as u32));
            }
            w.end = w.end.max(end);
            let wake = end >= w.wake_at;
            if wake {
                w.wake_at = end + stream::STREAM_WAKE;
            }
            wake
        };
        self.note_write(ino, off, end);
        if wake {
            self.signal_work();
        }
        // The size (and mtime) after the bytes (W1); a burst within the size skips it as the hot
        // path does.
        let i = self.stat(ino)?;
        let now = now_ns();
        if end <= i.size && now - i.mtime_ns < 10_000_000 {
            return Ok(Staged::Done(i));
        }
        let i = if i.hot || end <= i.size {
            self.write_meta_impl(ino, end, now)?
        } else {
            match self.cow_append_impl(ino, off, end, now, false) {
                Ok(i) => i,
                Err(e) if FsError::of(&e) == Some(FsError::Invalid) => {
                    // A concurrent higher-offset write already advanced `cur.size >= end`:
                    // this write is already covered by `cur.size`.
                    let cur = self.stat(ino)?;
                    if cur.size >= end {
                        if now - cur.mtime_ns < 10_000_000 {
                            cur
                        } else {
                            self.write_meta_impl(ino, end, now)?
                        }
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        };
        self.ring_stage_hook(RingStage::AfterMeta)?;
        Ok(Staged::Done(i))
    }

    /// Test hook: fails here if `Store::stop_ring_at(stage)` asked for it.
    pub(crate) fn ring_stage_hook(&self, stage: RingStage) -> Result<()> {
        if self.ring_stop.load(Relaxed) == stage as u8 {
            bail!("staging stopped at {stage:?} (test hook)");
        }
        Ok(())
    }

    /// Test hook: staging stops at `stage` from now on (None: never), leaving the store as a
    /// crash there would; the test then simulates the crash.
    pub fn stop_ring_at(&self, stage: Option<RingStage>) {
        self.ring_stop.store(stage.map_or(0, |s| s as u8), Relaxed);
    }

    /// The file is attached to the staging ring (tests, diagnostics).
    pub fn ring_attached(&self, ino: u64) -> bool {
        self.ring_stream(ino).is_some()
    }

    /// Attaches `ino` to the ring if it is still a new/truncated hot file (size 0, no bytes in its
    /// hot file, no hot-file stream). Holds its inode gate exclusively: a concurrent WRITE that
    /// decided on the hot path (no stream yet) has finished — its size shows — and a later one
    /// finds the stream, so no byte of the file is ever in both places.
    pub(crate) fn ring_attach(&self, ino: u64) -> Result<()> {
        let _g = self.seal_gate.read().unwrap();
        let _gate = self.inode_gate(ino).write().unwrap();
        if self.ring_stream(ino).is_some() {
            return Ok(());
        }
        let i = self.stat(ino)?;
        let (empty, existed) = match std::fs::metadata(self.hot_path(ino)) {
            Ok(md) => (md.len() == 0, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (true, false),
            Err(_) => (false, false),
        };
        if i.kind != Kind::File || !i.hot || i.size != 0 || i.media || !empty {
            return Ok(());
        }
        // A hot-file stream from before a truncate must be gone (the sealer drops it).
        let st = self.hot_state(ino);
        if !st.stream.try_lock().is_ok_and(|s| s.is_none()) {
            return Ok(());
        }
        // Remove any empty hot/<ino> before attaching to the ring so `ring_seal_small` (which
        // assumes a ring file has no hot file) never leaves orphan 0-byte hot files behind.
        // Lock order: seal_gate -> inode_gate -> stripe.
        if existed {
            let _s = self.stripe(ino).lock().unwrap();
            self.hot_fds.remove(&ino);
            let _ = std::fs::remove_file(self.hot_path(ino));
        } else {
            self.hot_fds.remove(&ino);
        }
        self.ring_streams.lock().unwrap().insert(ino, Arc::new(WriteStream::new(ino, 0)));
        Ok(())
    }

    /// Frees the pieces of `w` that end at or below `to` (W4: their bytes are published or
    /// written elsewhere). Call holding `ws.reading` and the stream lock `w`.
    pub(crate) fn ring_free_below(&self, w: &mut WsState, to: u64) {
        let Some(ring) = self.ring() else { return };
        let gone: Vec<u64> = w.pieces.range(..to).filter(|(o, p)| **o + p.1 as u64 <= to).map(|(&o, _)| o).collect();
        let slots: Vec<u32> = gone.iter().filter_map(|o| w.pieces.remove(o).map(|p| p.0)).collect();
        ring.release(slots);
    }

    /// B4: the file leaves the ring — its staged bytes at or past the published end are written
    /// into its hot/overlay file (the page cache: a kill -9 keeps them) BEFORE their slots are
    /// freed (W1), then it is an ordinary hot / copy-on-write-tail file. Holds the file's stream
    /// slot (no ingest runs) and its inode gate exclusively (no WRITE is in flight). On a write
    /// error (ENOSPC) the file stays attached and the error is returned.
    pub(crate) fn ring_detach(&self, ino: u64) -> Result<()> {
        let Some(ws) = self.ring_stream(ino) else { return Ok(()) };
        let st = self.hot_state(ino);
        let mut slot = st.stream.lock().unwrap();
        let _gate = self.inode_gate(ino).write().unwrap();
        let _reading = ws.reading.lock().unwrap();
        let mut w = ws.st.lock().unwrap();
        if w.detached {
            return Ok(());
        }
        let live = self.stat(ino).is_ok_and(|i| i.hot || i.cow);
        if live && w.pieces.iter().any(|(o, p)| *o + p.1 as u64 > w.published) {
            let ring = self.ring().context("staging ring gone")?;
            let f = self.hot_fd(ino)?;
            let p = w.published;
            for (k, (&o, &(s, l))) in w.pieces.iter().enumerate() {
                if k == w.pieces.len() / 2 {
                    self.ring_stage_hook(RingStage::MidDetach)?;
                }
                let (lo, hi) = (o.max(p), o + l as u64);
                if lo < hi {
                    f.write_all_at(&ring.data(s, l)[(lo - o) as usize..], lo).with_context(|| format!("detach inode {ino} from the staging ring"))?;
                }
            }
        }
        w.detached = true;
        self.ring_free_below(&mut w, u64::MAX);
        drop(w);
        self.ring_streams.lock().unwrap().remove(&ino);
        self.drop_stream(&st, &mut slot);
        Ok(())
    }

    /// Unlink (the inode's last name went, its record is logged): the staged bytes are dropped.
    /// Called from `forget_hot`, possibly under `wlock` (lock order: wlock → `reading` → `st`;
    /// the ingest holds `reading` only while copying).
    pub(crate) fn ring_drop(&self, ino: u64) {
        let Some(ws) = self.ring_streams.lock().unwrap().remove(&ino) else { return };
        let _reading = ws.reading.lock().unwrap();
        let mut w = ws.st.lock().unwrap();
        w.detached = true;
        self.ring_free_below(&mut w, u64::MAX);
    }

    /// The file's stream published [.., to): its ring pieces below are freed, the published end
    /// moves. Called by the publish holding the file's stream slot and inode gate.
    pub(crate) fn ring_published(&self, ws: &WriteStream, to: u64, sealed: bool) {
        let _reading = ws.reading.lock().unwrap();
        let mut w = ws.st.lock().unwrap();
        w.published = w.published.max(to);
        w.tiny = 0;
        self.ring_free_below(&mut w, if sealed { u64::MAX } else { to });
        if sealed {
            // Everything is in the segments: the file leaves the ring.
            w.detached = true;
            drop(w);
            self.ring_streams.lock().unwrap().remove(&ws.ino);
        }
    }

    /// Serves a read of an attached file's unpublished tail from the ring (None: not attached,
    /// or wholly published — the stored path serves it). A read that starts below the published
    /// end is cut there (a short read; callers loop).
    pub(crate) fn ring_read(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Option<Result<usize>> {
        let ws = self.ring_stream(ino)?;
        let ring = self.ring()?;
        let size = match self.stat(ino) {
            Ok(i) => i.size,
            Err(e) => return Some(Err(e)),
        };
        if offset >= size {
            return Some(Ok(0));
        }
        let want = buf.len().min((size - offset) as usize);
        let w = ws.st.lock().unwrap();
        if w.detached || offset + want as u64 <= w.published {
            return None;
        }
        if offset < w.published {
            let n = (w.published - offset) as usize;
            drop(w);
            return Some(self.read_at_stored(ino, offset, &mut buf[..n]));
        }
        copy_out(&ring, &w, offset, &mut buf[..want]);
        Some(Ok(want))
    }

    /// RELEASE of an attached file: its stream is finished at once (the sealer is woken).
    pub fn notify_release(&self, ino: u64) {
        if let Some(ws) = self.ring_stream(ino) {
            ws.st.lock().unwrap().finish = true;
            self.signal_work();
        }
        self.notify_commit(ino);
    }

    /// B5, at open after the log replay and before `recover_hot`: a ring a killed process left
    /// behind (shm outlives a process, not a reboot) gives back every staged piece at or past
    /// its file's published end — written into the hot/overlay file, so the file is an ordinary
    /// hot / copy-on-write-tail file again. Pieces below the published end are in the segments
    /// already (W4). After an OS crash there is no ring: `recover_hot` trims hot sizes to their
    /// data, a copy-on-write tail reads zeros past what was drained (as any streamed tail).
    pub(crate) fn recover_ring(&self) -> Result<()> {
        let Some(ring) = Ring::open_existing(&self.root)? else { return Ok(()) };
        let mut by_ino: HashMap<u64, Vec<SlotInfo>> = HashMap::new();
        for s in ring.valid_slots() {
            by_ino.entry(s.ino).or_default().push(s);
        }
        let (mut pieces, mut files, mut bytes) = (0u64, 0u64, 0u64);
        for (ino, list) in by_ino {
            let published = {
                let tx = self.j.db.begin_read()?;
                let Some(v) = tx.open_table(INODES)?.get(ino)? else { continue };
                let i = Inode::decode(v.value())?;
                if i.kind != Kind::File || !(i.hot || i.cow) {
                    continue;
                }
                if i.hot {
                    0
                } else {
                    match tx.open_table(OVERLAY)?.range((ino, 0)..=(ino, u64::MAX))?.next_back() {
                        Some(r) => r?.0.value().1,
                        None => continue,
                    }
                }
            };
            let f = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(self.hot_path(ino))?;
            let mut n = 0;
            for s in list {
                let (lo, hi) = (s.off.max(published), s.off + s.len as u64);
                if lo < hi {
                    f.write_all_at(&ring.data(s.slot, s.len)[(lo - s.off) as usize..], lo)?;
                    n += 1;
                    bytes += hi - lo;
                }
            }
            if n > 0 {
                f.sync_all()?;
                pieces += n;
                files += 1;
            }
        }
        ring.unlink();
        if pieces > 0 {
            eprintln!("kraken: recovered {pieces} staged piece(s), {:.1} MB of {files} file(s) from the staging ring of {}", bytes as f64 / 1e6, self.root.display());
        }
        Ok(())
    }

    /// Clean shutdown (threads stopped): every attached file is detached into its hot file; the
    /// ring is removed only if all of them made it (else the next open recovers it).
    pub(crate) fn ring_shutdown(&self) {
        let Some(ring) = self.ring() else { return };
        let mut ok = true;
        for ws in self.ring_streams() {
            if let Err(e) = self.ring_detach(ws.ino) {
                eprintln!("kraken: staging ring: inode {} not detached at shutdown (kept for the next open): {e:#}", ws.ino);
                ok = false;
            }
        }
        if ok {
            ring.unlink();
        }
        *self.ring.write().unwrap() = None;
    }
}

impl StoreInner {
    /// The file can take the small-file path at its final seal: at most `SMALL_MAX` staged,
    /// nothing published, no stream (an fsync drain starts one; that file finishes by it).
    pub(crate) fn ring_small(&self, ws: &WriteStream, st: &HotState) -> bool {
        let small = {
            let w = ws.st.lock().unwrap();
            !w.detached && w.failed.is_none() && w.published == 0 && w.end <= SMALL_MAX
        };
        small && st.stream.try_lock().is_ok_and(|s| s.is_none()) && self.stat(ws.ino).is_ok_and(|i| i.hot && !i.cow && i.size <= SMALL_MAX)
    }

    /// Final seal of small files staged in the ring (released, committed-and-quiet or quiet),
    /// many at once: their bytes are copied out of the ring, ingested together (an INLINE row up
    /// to `inline_max`, chunks above — the batch sealer's pipeline), the records flushed into the
    /// segment fd (W2), then ONE logged transaction (`Op::SealSmall`) seals every file that did
    /// not change meanwhile — checked under the files' inode gates, taken exclusively in stripe
    /// order (every other path holds at most one), which exclude their writers. Only then are
    /// their slots freed (W4). A file written since its bytes were copied stays for a later pass.
    pub(crate) fn ring_seal_small(&self, files: Vec<(Arc<WriteStream>, Arc<HotState>)>, report: &mut SealReport) -> Result<()> {
        let Some(ring) = self.ring() else { return Ok(()) };
        // Snapshot: (stream, state, write generation, bytes). The generation first: a WRITE that
        // lands after it bumps it and the file is skipped at the commit.
        let mut snaps = vec![];
        for (ws, st) in files {
            let generation = st.generation.load(SeqCst);
            let Ok(i) = self.stat(ws.ino) else { continue };
            let w = ws.st.lock().unwrap();
            if w.detached || !w.inflight.is_empty() || !i.hot || i.cow || i.size > SMALL_MAX {
                continue;
            }
            let mut data = vec![0u8; i.size as usize];
            copy_out(&ring, &w, 0, &mut data);
            drop(w);
            snaps.push((ws, st, generation, data));
        }
        if snaps.is_empty() {
            return Ok(());
        }
        let _ingest = self.ingest_lock.lock().unwrap();
        let claims = ClaimSet::new();
        let (stored, new_raw) = (AtomicU64::new(0), AtomicU64::new(0));
        let reader_tx = self.j.db.begin_read()?;
        let known = reader_tx.open_table(CHUNKS)?;
        let cx = IngestCtx { known: &known, claims: &claims, stored: &stored, new_raw: &new_raw, policy: None };
        let bodies: Vec<Result<(SmallBody, Vec<(ChunkId, Loc)>)>> = self.pool().install(|| {
            snaps.par_iter().map(|(_, _, _, data)| {
                let mut new_chunks = vec![];
                let body = if data.len() <= self.settings.inline_max {
                    // Inline rows store only [tag, level]: never an offset-dependent (flagged) codec.
                    let (codec, enc) = codec::compress_smart(self.codec(), data, None, codec::Hint::Auto);
                    let (tag, level) = codec.tag();
                    let mut v = Vec::with_capacity(enc.len() + 2);
                    v.extend_from_slice(&[tag, level as u8]);
                    v.extend_from_slice(&enc);
                    SmallBody::Inline(v)
                } else {
                    let audio = crate::media::audio::sniff(&data[..data.len().min(64 << 10)], data.len() as u64);
                    match self.ingest_stream(&data[..], Some(data.len() as u64), 0, audio, &cx, &mut new_chunks)? {
                        Body::Extents(list) => SmallBody::Extents(list.into_iter().map(|(_, id, len)| (id, len)).collect()),
                        _ => bail!("small-file ingest returned no extents"),
                    }
                };
                Ok((body, new_chunks))
            }).collect()
        });
        drop(known);
        drop(reader_tx);
        self.publish_stage(PublishStage::BeforeFlush)?;
        // W2: the records in the segment fd before the record that references them.
        self.segs.flush()?;
        self.publish_stage(PublishStage::BeforeLog)?;
        let mut stripes: Vec<usize> = snaps.iter().map(|s| (s.0.ino % self.inode_gates.len() as u64) as usize).collect();
        stripes.sort_unstable();
        stripes.dedup();
        let _gates: Vec<_> = stripes.iter().map(|&i| self.inode_gates[i].write().unwrap()).collect();
        let mut files = vec![];
        let mut new_chunks = vec![];
        let mut kept = vec![];
        for ((ws, st, generation, data), body) in snaps.iter().zip(bodies) {
            let (body, nc) = match body {
                Ok(b) => b,
                Err(e) => {
                    // (ENOSPC appending its records, …): the next pass detaches it.
                    ws.st.lock().unwrap().failed.get_or_insert_with(|| format!("{e:#}"));
                    report.failed.push((ws.ino, format!("small-file seal: {e:#}")));
                    continue;
                }
            };
            new_chunks.extend(nc);
            let unchanged = self.hot_state_is(ws.ino, st) && st.generation.load(SeqCst) == *generation && !ws.st.lock().unwrap().detached;
            if unchanged {
                files.push((ws.ino, data.len() as u64, body));
                kept.push(ws.clone());
            } else {
                report.raced += 1;
            }
        }
        if files.is_empty() {
            return Ok(());
        }
        let op = Op::SealSmall { files, new_chunks };
        let sealed: HashSet<u64> = self.seal_small_impl(&op, true)?.into_iter().collect();
        self.ring_stage_hook(RingStage::BeforeFree)?;
        for ws in kept {
            if !sealed.contains(&ws.ino) {
                report.retry += 1;
                continue;
            }
            // W4: the seal is logged; the slots can go (forget_hot → ring_drop). No write is in
            // flight (the gates): the next one finds the file sealed. A ring file has no hot file.
            self.forget_hot(ws.ino);
            self.backoff_sealed(ws.ino);
            report.sealed += 1;
            report.sealed_bytes += snaps.iter().find(|s| s.0.ino == ws.ino).map(|s| s.3.len() as u64).unwrap_or(0);
        }
        report.stored_bytes += stored.load(Relaxed);
        Ok(())
    }
}

/// Free bytes on the volume holding `path` (None if unknown).
fn fs2_free(path: &Path) -> Option<u64> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize)
}

#[cfg(test)]
mod wave1a_ring_tests {
    use super::*;
    use std::time::Duration;

    fn hot_count(root: &Path) -> usize {
        std::fs::read_dir(root.join("hot")).map(|d| d.count()).unwrap_or(0)
    }

    #[test]
    fn zero_orphan_hot_files_after_truncate_zero_ring_write_and_seal_small() {
        let dir = std::env::temp_dir().join(format!("kraken-hot-leak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = crate::profile::Profile::Balanced.settings();
        s.cache_bytes = 16 << 20;
        s.threads = 2;
        let st = Store::create(&dir, s).unwrap();
        st.enable_ring(16 << 20).unwrap();

        let seal_now = SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() };

        // 1. Sealed file truncated to 0 (`ensure_hot_locked(ino, 0)`): must not create empty hot/<ino>.
        let (f1, _) = st.create_file(ROOT_INO, b"f1", 0o644, true).unwrap();
        st.write_at(f1, 0, &[0xAB; 8192]).unwrap();
        st.notify_release(f1);
        st.seal_pass(&seal_now).unwrap();
        assert!(!st.stat(f1).unwrap().hot);
        assert_eq!(hot_count(&dir), 0);

        st.truncate(f1, 0).unwrap();
        assert!(!st.hot_path(f1).exists(), "truncate(0) of sealed file must not create empty hot/<ino>");
        assert_eq!(hot_count(&dir), 0);

        // 2. Empty hot file that somehow has a pre-existing 0-byte hot/<ino>: `ring_attach` must remove it.
        let (f2, _) = st.create_file(ROOT_INO, b"f2", 0o644, true).unwrap();
        std::fs::File::create(st.hot_path(f2)).unwrap();
        assert!(st.hot_path(f2).exists());

        // Write both through the staging ring and seal via `ring_seal_small`.
        let payload1 = vec![0x33u8; 4096];
        let payload2 = vec![0x77u8; 4096];
        st.write_at(f1, 0, &payload1).unwrap();
        st.write_at(f2, 0, &payload2).unwrap();
        assert!(st.ring_attached(f1) && st.ring_attached(f2));
        assert!(!st.hot_path(f1).exists() && !st.hot_path(f2).exists(), "ring_attach removed empty hot files");

        st.notify_release(f1);
        st.notify_release(f2);
        let r = st.seal_pass(&seal_now).unwrap();
        assert!(r.failed.is_empty(), "{r:?}");
        assert!(!st.stat(f1).unwrap().hot && !st.stat(f2).unwrap().hot);
        assert_eq!(hot_count(&dir), 0, "zero orphan hot/<ino> files after ring_seal_small");
        assert_eq!(st.read_file(f1).unwrap(), payload1);
        assert_eq!(st.read_file(f2).unwrap(), payload2);

        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "fsck: {problems:?}");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
