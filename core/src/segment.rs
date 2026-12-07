//! Append-only segment files holding self-describing chunk records.
//!
//! Record = 64-byte header + payload. The header carries the full chunk id and checksums,
//! so the chunk index can be rebuilt by scanning segments even if the metadata DB is lost.
//!
//! Durability (invariant I4: a record is durable no later than the metadata that references
//! it). Appends go through an 8 MiB `BufWriter`; `flush` pushes it into the fd (a kill -9 then
//! keeps the bytes: the logged publishes of stream.rs rely on that, W2), `sync(mode)` also
//! flushes the fd with the given strength. A segment closed at its rotation gets
//! F_BARRIERFSYNC, not F_FULLFSYNC: nothing references its records until a later publish, and
//! every publish is either a durable redb commit (F_FULLFSYNC, which empties the drive's cache,
//! including the rotated segment's bytes the barrier already handed to the drive and ordered
//! before the commit's own writes), or an intent-log record whose flush syncs the open segment
//! first (`Journal::sync_log`, W3; the rotated ones are ordered before it by their barrier).
//! A full cache flush per 256 MiB of records stalled every other write to the SSD for
//! milliseconds; the barrier only orders.
//!
//! ```text
//!  0 magic   u32 "KRK1"      16 payload_xxh3 u64
//!  4 codec   u8              24 chunk_id     [u8; 32]  (BLAKE3 of uncompressed data)
//!  5 level   i8              56 header_xxh3  u64       (over bytes 0..56)
//!  6 flags   u16
//!  8 raw_len u32
//! 12 stored_len u32
//! ```

use crate::codec::Codec;
use crate::store::ioprof::{self, Site};
use crate::store::parity::{self, ParityConfig};
use crate::store::{sync_fd, SyncMode};
use anyhow::{bail, ensure, Context, Result};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::{Acquire, Release, SeqCst}};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use xxhash_rust::xxh3::xxh3_64;

pub const MAGIC: u32 = u32::from_le_bytes(*b"KRK1");
pub const HEADER_LEN: usize = 64;
pub const SEGMENT_TARGET: u64 = 256 << 20;

pub type ChunkId = [u8; 32];

/// A record failed a checksum (header or payload): the bytes on the media are not what was
/// written. Distinguished from "wrong record here" (a stale location) so that only real
/// damage triggers a parity repair.
#[derive(Debug)]
pub struct Corrupt(pub String);

impl std::fmt::Display for Corrupt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Corrupt {}

/// True if `e` (anywhere in its chain) is an on-media checksum failure.
pub fn is_corrupt(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<Corrupt>().is_some())
}

#[derive(Clone, Copy, Debug)]
pub struct RecordHeader {
    pub codec: Codec,
    pub raw_len: u32,
    pub stored_len: u32,
    pub payload_xxh3: u64,
    pub id: ChunkId,
}

impl RecordHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        let (tag, level) = self.codec.tag();
        h[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        h[4] = tag;
        h[5] = level as u8;
        h[8..12].copy_from_slice(&self.raw_len.to_le_bytes());
        h[12..16].copy_from_slice(&self.stored_len.to_le_bytes());
        h[16..24].copy_from_slice(&self.payload_xxh3.to_le_bytes());
        h[24..56].copy_from_slice(&self.id);
        let hx = xxh3_64(&h[..56]);
        h[56..64].copy_from_slice(&hx.to_le_bytes());
        h
    }

    pub fn decode(h: &[u8]) -> Result<Self> {
        ensure!(h.len() >= HEADER_LEN, "short header");
        if u32::from_le_bytes(h[0..4].try_into()?) != MAGIC {
            return Err(Corrupt("bad record magic".into()).into());
        }
        if u64::from_le_bytes(h[56..64].try_into()?) != xxh3_64(&h[..56]) {
            return Err(Corrupt("record header checksum mismatch".into()).into());
        }
        Ok(Self {
            codec: Codec::from_tag(h[4], h[5] as i8)?,
            raw_len: u32::from_le_bytes(h[8..12].try_into()?),
            stored_len: u32::from_le_bytes(h[12..16].try_into()?),
            payload_xxh3: u64::from_le_bytes(h[16..24].try_into()?),
            id: h[24..56].try_into()?,
        })
    }
}

/// Physical location of a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loc {
    pub segment: u32,
    pub offset: u64,
    pub stored_len: u32,
    pub raw_len: u32,
}

struct Writer {
    id: u32,
    file: BufWriter<File>,
    len: u64,
    /// Length at the last `sync` (a simulated OS crash cuts the file back to it).
    synced: u64,
}

impl Writer {
    /// Pushes the buffer into the fd and flushes the fd with `mode`.
    fn sync(&mut self, mode: SyncMode, site: Site) -> Result<()> {
        self.file.flush()?;
        let t0 = ioprof::start();
        sync_fd(self.file.get_ref().as_raw_fd(), mode).with_context(|| format!("sync segment {}", self.id))?;
        ioprof::flush(site, mode, t0);
        self.synced = self.len;
        Ok(())
    }
}

/// Verifies and decodes one record whose bytes (header + payload) start at `rec[0]`.
pub fn decode_record(id: &ChunkId, loc: Loc, rec: &[u8], out: &mut [u8]) -> Result<()> {
    ensure!(out.len() == loc.raw_len as usize, "output buffer size mismatch");
    ensure!(rec.len() >= HEADER_LEN + loc.stored_len as usize, "short record read");
    let h = RecordHeader::decode(rec)?;
    if &h.id != id || h.stored_len != loc.stored_len || h.raw_len != loc.raw_len {
        bail!("record at seg {} off {} does not match chunk index", loc.segment, loc.offset);
    }
    let payload = &rec[HEADER_LEN..HEADER_LEN + loc.stored_len as usize];
    if xxh3_64(payload) != h.payload_xxh3 {
        return Err(Corrupt(format!("payload checksum mismatch at seg {} off {} (on-disk corruption)", loc.segment, loc.offset)).into());
    }
    crate::codec::decompress(h.codec, payload, out)
}

/// Verifies a record's header, id, lengths and payload checksum and returns the payload; for
/// raw (uncompressed) records the payload is the data itself, so no decode buffer is needed.
pub fn verify_raw_record<'a>(id: &ChunkId, loc: Loc, rec: &'a [u8]) -> Result<&'a [u8]> {
    ensure!(rec.len() >= HEADER_LEN + loc.stored_len as usize, "short record read");
    let h = RecordHeader::decode(rec)?;
    if &h.id != id || h.stored_len != loc.stored_len || h.raw_len != loc.raw_len || h.codec != Codec::Raw {
        bail!("record at seg {} off {} does not match chunk index", loc.segment, loc.offset);
    }
    let payload = &rec[HEADER_LEN..HEADER_LEN + loc.stored_len as usize];
    if xxh3_64(payload) != h.payload_xxh3 {
        return Err(Corrupt(format!("payload checksum mismatch at seg {} off {} (on-disk corruption)", loc.segment, loc.offset)).into());
    }
    Ok(payload)
}

/// Groups records into runs that can be served by one read: same segment, gaps ≤ 256 KB,
/// run ≤ 8 MB. Returns index lists into `locs`, each sorted by offset.
pub fn plan_runs(locs: &[Loc]) -> Vec<Vec<usize>> {
    plan_runs_max(locs, 8 << 20)
}

/// `plan_runs` with a custom run length cap (smaller runs = more parallel preads).
pub fn plan_runs_max(locs: &[Loc], max_run: u64) -> Vec<Vec<usize>> {
    const MAX_GAP: u64 = 256 << 10;
    let max_run_len = max_run;
    let mut order: Vec<usize> = (0..locs.len()).collect();
    order.sort_by_key(|&i| (locs[i].segment, locs[i].offset));
    order.dedup_by_key(|i| (locs[*i].segment, locs[*i].offset));
    let mut runs: Vec<Vec<usize>> = vec![];
    let (mut start, mut end) = (0u64, 0u64);
    for i in order {
        let l = locs[i];
        let rec_end = l.offset + HEADER_LEN as u64 + l.stored_len as u64;
        if let Some(run) = runs.last_mut() {
            let first = locs[run[0]];
            if first.segment == l.segment && l.offset >= end && l.offset - end <= MAX_GAP && rec_end - start <= max_run_len {
                run.push(i);
                end = rec_end;
                continue;
            }
        }
        runs.push(vec![i]);
        start = l.offset;
        end = rec_end;
    }
    runs
}

/// Page-aligned heap buffer for direct I/O. Buffers up to 16 MB are recycled through one pool
/// shared by all threads (`BUF_POOL`): a fresh multi-MB allocation is backed by new pages, and
/// faulting them in during a direct read costs more than the read itself.
pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
    /// Allocation size (≥ len); buffers from the pool may be larger than requested.
    cap: usize,
}

const POOL_MAX_BUF: usize = 16 << 20;
/// Bytes the pool may keep in all (a buffer that does not fit is freed).
const POOL_BYTES: usize = 128 << 20;

/// Recycled buffers (address, size) and their total. One pool for the process, not one per
/// thread: a thread-local pool lost its buffers when its thread ended — compaction, parity and
/// recompression run each pass on a fresh thread pool — and kept up to 64 MB per live thread
/// that no idle release could reach (29 GB after a 21 GB model was written to the disk).
static BUF_POOL: Mutex<(Vec<(usize, usize)>, usize)> = Mutex::new((Vec::new(), 0));

/// Frees every pooled buffer (the disk is idle, memory pressure); returns the bytes freed.
pub fn release_buffers() -> usize {
    let bufs = std::mem::take(&mut *BUF_POOL.lock().unwrap());
    for &(ptr, cap) in &bufs.0 {
        unsafe { std::alloc::dealloc(ptr as *mut u8, AlignedBuf::layout(cap)) }
    }
    bufs.1
}
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}
impl AlignedBuf {
    fn layout(len: usize) -> std::alloc::Layout {
        std::alloc::Layout::from_size_align(len.max(1), 16384).unwrap()
    }
    /// Uninitialized: readers fill it with pread before any byte is looked at.
    pub fn new(len: usize) -> Self {
        if len <= POOL_MAX_BUF {
            let mut pool = BUF_POOL.lock().unwrap();
            // The smallest that fits: a 16 MB buffer stays for a 16 MB request.
            if let Some(i) = (0..pool.0.len()).filter(|&i| pool.0[i].1 >= len).min_by_key(|&i| pool.0[i].1) {
                let (ptr, cap) = pool.0.swap_remove(i);
                pool.1 -= cap;
                return Self { ptr: ptr as *mut u8, len, cap };
            }
        }
        // Round pooled sizes up to 1 MB steps so buffers are reusable across similar requests.
        let cap = if len <= POOL_MAX_BUF { len.div_ceil(1 << 20) * (1 << 20) } else { len };
        let ptr = unsafe { std::alloc::alloc(Self::layout(cap)) };
        assert!(!ptr.is_null(), "allocation failed");
        Self { ptr, len, cap }
    }
    pub fn as_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
    pub fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}
impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if self.cap <= POOL_MAX_BUF {
            let mut pool = BUF_POOL.lock().unwrap();
            if pool.1 + self.cap <= POOL_BYTES {
                pool.0.push((self.ptr as usize, self.cap));
                pool.1 += self.cap;
                return;
            }
        }
        unsafe { std::alloc::dealloc(self.ptr, Self::layout(self.cap)) }
    }
}

/// Bytes of a span read; `bytes()[0]` is the requested offset.
pub struct Span {
    buf: AlignedBuf,
    skip: usize,
    len: usize,
}
impl Span {
    pub fn bytes(&self) -> &[u8] {
        &self.buf.as_ref()[self.skip..self.skip + self.len]
    }
}

/// Evicts a file's pages from the kernel page cache (msync MS_INVALIDATE, as vmtouch -e does
/// on Darwin). Used by benchmarks to measure true cold reads without `sudo purge`.
pub fn evict_from_page_cache(path: &Path) -> Result<()> {
    let f = File::open(path)?;
    let len = f.metadata()?.len() as usize;
    if len == 0 {
        return Ok(());
    }
    unsafe {
        let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, f.as_raw_fd(), 0);
        ensure!(p != libc::MAP_FAILED, "mmap failed");
        let rc = libc::msync(p, len, libc::MS_INVALIDATE);
        libc::munmap(p, len);
        ensure!(rc == 0, "msync failed: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

/// Sidecars are built by one background thread, off the writer lock: a closed segment is
/// queued here; `drain` waits for the queue to empty (clean shutdown, `parity build`).
#[derive(Default)]
struct ParityQueue {
    todo: VecDeque<u32>,
    /// Segment id currently being built by `parity_worker`, if any.
    active: Option<u32>,
    /// Segments retired by compaction: skipped if queued and cleaned up if retired mid-build.
    retired: std::collections::HashSet<u32>,
    errors: Vec<String>,
}

struct ParityWork {
    q: Mutex<ParityQueue>,
    cv: Condvar,
    stop: AtomicBool,
}

pub struct Segments {
    dir: PathBuf,
    /// Cached read handles (plus immutable length once sealed) by segment id, and the ids retired
    /// by compaction (never cached again: a handle opened just before the unlink serves its one
    /// read and is dropped).
    readers: RwLock<(Vec<Option<(Arc<File>, Option<u64>)>>, std::collections::HashSet<u32>)>,
    /// Lowest segment id that may still be open/mutable; every segment id `< open_id` is sealed
    /// and its file length is immutable (cached in `readers` to skip per-`read_span` fstat).
    open_id: AtomicU32,
    writer: Mutex<Option<Writer>>,
    next_id: Mutex<u32>,
    direct_io: bool,
    /// Reed–Solomon sidecar geometry (`p == 0`: no parity) and where the sidecars live.
    parity: Mutex<ParityConfig>,
    parity_dir: PathBuf,
    work: Arc<ParityWork>,
    worker: Mutex<Option<(std::thread::JoinHandle<()>, Arc<Mutex<ParityConfig>>)>>,
    /// Set by a simulated crash (`crash`): appends fail from then on.
    crashed: AtomicBool,
    /// Refuses an append of so many bytes while the volume is low on space (store/space.rs).
    space_check: std::sync::OnceLock<SpaceCheck>,
}

pub type SpaceCheck = Box<dyn Fn(u64) -> Result<()> + Send + Sync>;

pub fn seg_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id:08}.krs"))
}

fn parity_worker(dir: PathBuf, par_dir: PathBuf, cfg: Arc<Mutex<ParityConfig>>, w: Arc<ParityWork>) {
    loop {
        let sid = {
            let mut q = w.q.lock().unwrap();
            loop {
                if w.stop.load(SeqCst) {
                    return;
                }
                if let Some(sid) = q.todo.pop_front() {
                    if q.retired.contains(&sid) {
                        continue;
                    }
                    q.active = Some(sid);
                    break sid;
                }
                q = w.cv.wait(q).unwrap();
            }
        };
        let cfg = *cfg.lock().unwrap();
        let r = if cfg.enabled() { parity::build_for(&seg_path(&dir, sid), &par_dir, sid, cfg).map(|_| ()) } else { Ok(()) };
        let mut q = w.q.lock().unwrap();
        let retired = q.retired.contains(&sid);
        if retired {
            // Segment was retired while its sidecar was being built: remove any newly renamed
            // `.par` or temp file so an orphan sidecar never remains.
            let _ = std::fs::remove_file(parity::parity_path(&par_dir, sid));
            let _ = std::fs::remove_file(par_dir.join(format!("{sid:08}.par.tmp")));
        } else if let Err(e) = r {
            q.errors.push(format!("segment {sid}: {e:#}"));
        }
        q.active = None;
        w.cv.notify_all();
    }
}

impl Segments {
    /// `next_id` comes from committed metadata: segment ids are never reused, so a crash
    /// mid-write can only leave an orphan tail that no committed metadata references.
    pub fn open(dir: &Path, next_id: u32, direct_io: bool, parity_dir: &Path, parity: ParityConfig) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        parity.validate()?;
        if parity.enabled() {
            std::fs::create_dir_all(parity_dir)?;
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            readers: RwLock::new((Vec::new(), std::collections::HashSet::new())),
            open_id: AtomicU32::new(next_id),
            writer: Mutex::new(None),
            next_id: Mutex::new(next_id),
            direct_io,
            parity: Mutex::new(parity),
            parity_dir: parity_dir.to_path_buf(),
            work: Arc::new(ParityWork { q: Mutex::new(ParityQueue::default()), cv: Condvar::new(), stop: AtomicBool::new(false) }),
            worker: Mutex::new(None),
            crashed: AtomicBool::new(false),
            space_check: std::sync::OnceLock::new(),
        })
    }

    pub fn next_id(&self) -> u32 {
        *self.next_id.lock().unwrap()
    }

    /// Lowest segment id the next append can land in: the open segment, or the next id if none
    /// is open. Ids only grow, so every record appended after this call lives in a segment >= it
    /// (the streaming ingest registers it as its pending floor before appending, see stream.rs).
    pub fn current_id(&self) -> u32 {
        let w = self.writer.lock().unwrap();
        match &*w {
            Some(w) => w.id,
            None => *self.next_id.lock().unwrap(),
        }
    }

    pub fn parity(&self) -> ParityConfig {
        *self.parity.lock().unwrap()
    }

    pub fn parity_dir(&self) -> &Path {
        &self.parity_dir
    }

    /// Changes the geometry for sidecars written from now on.
    /// Installs the store's free-space check for appends (once).
    pub fn set_space_check(&self, check: SpaceCheck) {
        let _ = self.space_check.set(check);
    }

    pub fn set_parity(&self, cfg: ParityConfig) {
        *self.parity.lock().unwrap() = cfg;
    }

    /// A segment was closed: queue its sidecar. Never called for the open segment.
    fn on_sealed(&self, sid: u32) {
        if !self.parity().enabled() {
            return;
        }
        let mut w = self.worker.lock().unwrap();
        if w.is_none() {
            let (dir, par_dir, work) = (self.dir.clone(), self.parity_dir.clone(), self.work.clone());
            // The worker snapshots the geometry per segment through a shared handle, so a
            // `set_parity` while it runs applies to the next sidecar.
            let cfg = Arc::new(Mutex::new(self.parity()));
            let cfg2 = cfg.clone();
            let h = std::thread::Builder::new().name("kraken-parity".into()).spawn(move || parity_worker(dir, par_dir, cfg2, work)).expect("spawn parity worker");
            *w = Some((h, cfg));
        }
        let (_, cfg) = w.as_ref().unwrap();
        *cfg.lock().unwrap() = self.parity();
        {
            let mut q = self.work.q.lock().unwrap();
            if !q.retired.contains(&sid) {
                q.todo.push_back(sid);
            }
        }
        self.work.cv.notify_all();
    }

    /// Waits until every queued sidecar is written; returns the build errors so far.
    pub fn drain_parity(&self) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        loop {
            // Lock order everywhere: worker → queue.
            let finished = self.worker.lock().unwrap().as_ref().is_some_and(|(h, _)| h.is_finished());
            let mut q = self.work.q.lock().unwrap();
            if q.todo.is_empty() && q.active.is_none() {
                return std::mem::take(&mut q.errors);
            }
            if finished || std::time::Instant::now() > deadline {
                let pending = q.todo.len() + usize::from(q.active.is_some());
                q.errors.push(format!("parity worker did not finish ({pending} segment(s) still queued)"));
                return std::mem::take(&mut q.errors);
            }
            let _ = self.work.cv.wait_timeout(q, std::time::Duration::from_millis(100)).unwrap();
        }
    }

    /// Appends records contiguously (one writer lock for the whole batch, so a file's chunks
    /// stay adjacent on disk and can later be read back with a few large reads) and returns
    /// their locations. Not durable until `sync`; not even in the fd (a kill -9 loses them)
    /// until `flush`.
    pub fn append_batch(&self, records: &[(ChunkId, Codec, usize, Vec<u8>)]) -> Result<Vec<Loc>> {
        if let Some(check) = self.space_check.get() {
            // Before anything is buffered: a refused batch leaves no record behind.
            check(records.iter().map(|r| r.3.len() as u64 + HEADER_LEN as u64).sum())?;
        }
        let mut guard = self.writer.lock().unwrap();
        ensure!(!self.crashed.load(SeqCst), "segments: simulated crash");
        let mut locs = Vec::with_capacity(records.len());
        for (id, codec, raw_len, payload) in records {
            if guard.as_ref().is_none_or(|w| w.len >= SEGMENT_TARGET) {
                if let Some(mut old) = guard.take() {
                    // A barrier, not F_FULLFSYNC: see the module doc (I4). On failure (ENOSPC)
                    // the writer stays: its buffer holds records whose locations were handed out.
                    if let Err(e) = old.sync(SyncMode::Barrier, Site::SegRotate) {
                        *guard = Some(old);
                        return Err(e);
                    }
                    self.open_id.store(*self.next_id.lock().unwrap(), Release);
                    self.on_sealed(old.id);
                }
                let mut next = self.next_id.lock().unwrap();
                let sid = *next;
                *next += 1;
                let file = OpenOptions::new().create_new(true).write(true).open(seg_path(&self.dir, sid))
                    .with_context(|| format!("create segment {sid}"))?;
                if self.direct_io && std::env::var_os("KRAKEN_EXP_SEG_BUFFERED").is_none() {
                    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) };
                }
                *guard = Some(Writer { id: sid, file: BufWriter::with_capacity(8 << 20, file), len: 0, synced: 0 });
            }
            let header = RecordHeader {
                codec: *codec,
                raw_len: *raw_len as u32,
                stored_len: payload.len() as u32,
                payload_xxh3: xxh3_64(payload),
                id: *id,
            }
            .encode();
            let w = guard.as_mut().unwrap();
            let offset = w.len;
            let rec_len = HEADER_LEN + payload.len();
            // A record goes into the buffer whole or not at all, so `len` always matches the
            // bytes behind it: a flush that fails (ENOSPC) half-way through a header + payload
            // pair would leave a stray header that shifts every later record's location. Make
            // room first (a failed flush keeps its unwritten bytes and changes nothing); then
            // both writes land in the buffer and cannot fail.
            if w.file.capacity() - w.file.buffer().len() < rec_len {
                w.file.flush()?;
            }
            if rec_len <= w.file.capacity() {
                w.file.write_all(&header)?;
                w.file.write_all(payload)?;
            } else {
                // (Larger than the buffer, which is empty now: written straight through, whole.)
                let mut rec = Vec::with_capacity(rec_len);
                rec.extend_from_slice(&header);
                rec.extend_from_slice(payload);
                if let Err(e) = w.file.get_mut().write_all(&rec) {
                    // On partial write failure, roll back to `offset` (or sync `w.len` to the
                    // real file offset) so subsequent appends never record shifted locations.
                    use std::io::Seek;
                    let f = w.file.get_mut();
                    if f.set_len(offset).is_ok() && f.seek(std::io::SeekFrom::Start(offset)).is_ok() {
                        w.len = offset;
                    } else if let Ok(pos) = f.stream_position() {
                        w.len = pos;
                    }
                    return Err(e.into());
                }
            }
            w.len += rec_len as u64;
            locs.push(Loc { segment: w.id, offset, stored_len: payload.len() as u32, raw_len: *raw_len as u32 });
        }
        Ok(locs)
    }

    /// Pushes the open segment's buffer into its fd: every record appended so far survives the
    /// death of the process (not an OS crash). An `Append` log record may only be written after
    /// this returned for its records (W2).
    pub fn flush(&self) -> Result<()> {
        if let Some(w) = self.writer.lock().unwrap().as_mut() {
            w.file.flush()?;
        }
        Ok(())
    }

    /// Flushes the open segment with `mode` (rotated segments had their barrier at rotation).
    /// Metadata that references records may only become durable after this returned with a
    /// strength that matches: `Barrier` before a durable redb commit or a log F_FULLFSYNC (whose
    /// cache flush then covers the records), the log flush's own strength otherwise.
    pub fn sync(&self, mode: SyncMode) -> Result<()> {
        if let Some(w) = self.writer.lock().unwrap().as_mut() {
            w.sync(mode, Site::SegSync)?;
        }
        Ok(())
    }

    fn reader(&self, sid: u32) -> Result<(Arc<File>, Option<u64>)> {
        {
            let r = self.readers.read().unwrap();
            if let Some(Some((f, len))) = r.0.get(sid as usize) {
                if len.is_some() || sid >= self.open_id.load(Acquire) {
                    return Ok((f.clone(), *len));
                }
                let f = f.clone();
                drop(r);
                let sealed_len = f.metadata()?.len();
                let mut r = self.readers.write().unwrap();
                if !r.1.contains(&sid) {
                    if let Some(Some((_, slot_len))) = r.0.get_mut(sid as usize) {
                        *slot_len = Some(sealed_len);
                    }
                }
                return Ok((f, Some(sealed_len)));
            }
        }
        let f = File::open(seg_path(&self.dir, sid)).with_context(|| format!("open segment {sid}"))?;
        if self.direct_io {
            // Decompressed chunks are cached by the engine; caching compressed pages in the
            // kernel too would double-spend RAM (and hides the real I/O cost in benchmarks).
            unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) };
        }
        let sealed_len = if sid < self.open_id.load(Acquire) { Some(f.metadata()?.len()) } else { None };
        let f = Arc::new(f);
        let mut r = self.readers.write().unwrap();
        if !r.1.contains(&sid) {
            if r.0.len() <= sid as usize {
                r.0.resize(sid as usize + 1, None);
            }
            r.0[sid as usize] = Some((f.clone(), sealed_len));
        }
        Ok((f, sealed_len))
    }

    /// Closes the open segment (flush + F_BARRIERFSYNC, see the module doc): every later append
    /// goes to a new segment with an id >= the returned one, so segments below it are immutable
    /// from now on.
    pub fn rotate(&self) -> Result<u32> {
        let mut guard = self.writer.lock().unwrap();
        if let Some(mut old) = guard.take() {
            if let Err(e) = old.sync(SyncMode::Barrier, Site::SegRotate) {
                *guard = Some(old);
                return Err(e);
            }
            self.open_id.store(*self.next_id.lock().unwrap(), Release);
            self.on_sealed(old.id);
        }
        Ok(*self.next_id.lock().unwrap())
    }

    /// Test hook, simulated crash: the open segment's buffer is dropped unwritten (what a
    /// kill -9 does to it) and, with `os`, the file is cut back to its last synced length (what
    /// an OS crash or power loss may do to unsynced bytes). Appends fail from then on.
    pub fn crash(&self, os: bool) {
        let mut guard = self.writer.lock().unwrap();
        self.crashed.store(true, SeqCst);
        if let Some(w) = guard.take() {
            let synced = w.synced;
            let (file, _unwritten) = w.file.into_parts();
            if os {
                let _ = file.set_len(synced);
            }
        }
    }

    /// (id, length, synced length) of the open segment, if any.
    pub fn open_segment(&self) -> Option<(u32, u64, u64)> {
        self.writer.lock().unwrap().as_ref().map(|w| (w.id, w.len, w.synced))
    }

    /// Drops the cached read handle of a segment (after an in-place repair, so that no reader
    /// keeps serving through a descriptor opened before the rewrite).
    pub fn forget_reader(&self, sid: u32) {
        if let Some(slot) = self.readers.write().unwrap().0.get_mut(sid as usize) {
            *slot = None;
        }
    }

    /// Removes a segment that compaction retired (no committed metadata references it any more).
    /// Readers that already hold its handle finish their read from the unlinked file (the space
    /// is freed when the last handle closes); later lookups get ENOENT and re-resolve.
    pub fn retire(&self, sid: u32) -> Result<()> {
        {
            let mut r = self.readers.write().unwrap();
            r.1.insert(sid);
            if let Some(slot) = r.0.get_mut(sid as usize) {
                *slot = None;
            }
        }
        // Coordinate with `parity_worker`: cancel if queued, mark retired, and wait if the worker
        // is currently building this segment's sidecar so it can never leave an orphan `.par`.
        {
            let mut q = self.work.q.lock().unwrap();
            q.retired.insert(sid);
            q.todo.retain(|&id| id != sid);
            while q.active == Some(sid) && !self.work.stop.load(SeqCst) {
                q = self.work.cv.wait(q).unwrap();
            }
        }
        let _ = std::fs::remove_file(parity::parity_path(&self.parity_dir, sid));
        let _ = std::fs::remove_file(self.parity_dir.join(format!("{sid:08}.par.tmp")));
        match std::fs::remove_file(seg_path(&self.dir, sid)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Current length of a segment file (0 if it does not exist).
    pub fn file_len(&self, sid: u32) -> Result<u64> {
        match std::fs::metadata(seg_path(&self.dir, sid)) {
            Ok(m) => Ok(m.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    /// Reads and fully verifies a record (header checksum, id, payload checksum), then decodes.
    /// A checksum failure is retried through the segment's parity sidecar, in memory: the user
    /// read then succeeds (and is logged); the media is healed by `kraken scrub --repair`.
    pub fn read_chunk(&self, id: &ChunkId, loc: Loc, out: &mut [u8]) -> Result<()> {
        match self.read_chunk_strict(id, loc, out) {
            Err(e) if is_corrupt(&e) && self.parity().enabled() => match self.read_chunk_repaired(id, loc, out) {
                Ok(()) => {
                    eprintln!("kraken: record at seg {} off {} failed its checksum and was repaired from parity in memory; run `kraken scrub --repair` to heal the media", loc.segment, loc.offset);
                    Ok(())
                }
                Err(e2) => Err(e.context(format!("parity repair failed: {e2:#}"))),
            },
            r => r,
        }
    }

    /// Checks that a complete record of `id` sits at `loc` (header checksum, id, lengths,
    /// payload checksum) without decoding it: log replay refuses an `Append` whose records did
    /// not survive (an OS crash that kept the log but not the unsynced segment bytes).
    pub fn verify_record(&self, id: &ChunkId, loc: Loc) -> Result<()> {
        let span = self.read_span(loc.segment, loc.offset, HEADER_LEN as u64 + loc.stored_len as u64)?;
        let rec = span.bytes();
        let h = RecordHeader::decode(rec)?;
        ensure!(&h.id == id && h.stored_len == loc.stored_len && h.raw_len == loc.raw_len, "record at seg {} off {} is not the expected one", loc.segment, loc.offset);
        if xxh3_64(&rec[HEADER_LEN..]) != h.payload_xxh3 {
            return Err(Corrupt(format!("payload checksum mismatch at seg {} off {}", loc.segment, loc.offset)).into());
        }
        Ok(())
    }

    /// `read_chunk` without the parity fallback (scrub, compaction: damage must be reported,
    /// not papered over).
    pub fn read_chunk_strict(&self, id: &ChunkId, loc: Loc, out: &mut [u8]) -> Result<()> {
        let span = self.read_span(loc.segment, loc.offset, HEADER_LEN as u64 + loc.stored_len as u64)?;
        decode_record(id, loc, span.bytes(), out)
    }

    /// Reconstructs the record's damaged stripes from parity in memory (nothing is written),
    /// decodes it and checks that the content re-hashes to its chunk id.
    fn read_chunk_repaired(&self, id: &ChunkId, loc: Loc, out: &mut [u8]) -> Result<()> {
        let total = HEADER_LEN as u64 + loc.stored_len as u64;
        let f = File::open(seg_path(&self.dir, loc.segment))?;
        let seg_len = f.metadata()?.len();
        let ps = match parity::load(&self.parity_dir, loc.segment, seg_len) {
            parity::Parity::Ready(p) => p,
            parity::Parity::Missing => bail!("segment {} has no parity sidecar", loc.segment),
            parity::Parity::Stale(why) => bail!("parity sidecar of segment {} is stale and was ignored: {why}", loc.segment),
        };
        let s = ps.stripe();
        let (first, last) = (loc.offset / s, (loc.offset + total - 1) / s);
        let bad = ps.check_stripes(&f, seg_len, first, last + 1)?;
        ensure!(!bad.is_empty(), "the record's stripes match their checksums, so the damage is not on the media (stale location?)");
        let mut groups: Vec<u64> = bad.iter().map(|&i| ps.group_of(i)).collect();
        groups.dedup();
        let mut patched = std::collections::BTreeMap::new();
        for g in groups {
            patched.extend(ps.repair_group(&f, seg_len, g)?.restored);
        }
        let rec = ps.assemble(&f, seg_len, &patched, loc.offset, total)?;
        decode_record(id, loc, &rec, out)?;
        ensure!(blake3::hash(out).as_bytes() == id, "the repaired record does not reproduce its BLAKE3 chunk id");
        Ok(())
    }

    /// One large positional read covering several adjacent records (the I/O batching that
    /// lets throughput follow sequential SSD speed instead of small random reads).
    /// The request is widened to 16 KiB boundaries into a page-aligned buffer so that, with
    /// F_NOCACHE, it is true direct I/O and does not refill the kernel page cache.
    pub fn read_span(&self, segment: u32, offset: u64, len: u64) -> Result<Span> {
        const ALIGN: u64 = 16384;
        let (f, cached_len) = self.reader(segment)?;
        let start = offset / ALIGN * ALIGN;
        let end = (offset + len).div_ceil(ALIGN) * ALIGN;
        let file_len = match cached_len {
            Some(l) => l,
            None => f.metadata()?.len(),
        };
        let buf = AlignedBuf::new((end - start) as usize);
        let want = (end.min(file_len.max(offset + len)) - start) as usize;
        let mut got = 0usize;
        while got < want {
            // pread into the raw (uninitialized) buffer; only [0, got) is ever read back.
            let n = unsafe { libc::pread(f.as_raw_fd(), buf.ptr.add(got) as *mut libc::c_void, want - got, (start + got as u64) as libc::off_t) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if n == 0 {
                break;
            }
            got += n as usize;
        }
        ensure!(start + got as u64 >= offset + len, "short read in segment {segment}");
        Ok(Span { buf, skip: (offset - start) as usize, len: len as usize })
    }

    /// Sequentially scans one segment, yielding every intact record. Used by scrub/recovery.
    pub fn scan(&self, sid: u32, mut f: impl FnMut(u64, &RecordHeader, &[u8]) -> Result<()>) -> Result<()> {
        let file = File::open(seg_path(&self.dir, sid))?;
        let len = file.metadata()?.len();
        let mut off = 0u64;
        let mut hdr = [0u8; HEADER_LEN];
        while off + HEADER_LEN as u64 <= len {
            file.read_exact_at(&mut hdr, off)?;
            let Ok(h) = RecordHeader::decode(&hdr) else { break }; // torn tail after a crash
            let mut payload = vec![0u8; h.stored_len as usize];
            if file.read_exact_at(&mut payload, off + HEADER_LEN as u64).is_err() {
                break;
            }
            f(off, &h, &payload)?;
            off += (HEADER_LEN + payload.len()) as u64;
        }
        Ok(())
    }

    /// Ids of all segment files present on disk (committed or orphaned).
    pub fn list_ids(&self) -> Result<Vec<u32>> {
        let mut ids = vec![];
        for e in std::fs::read_dir(&self.dir)? {
            let name = e?.file_name();
            if let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".krs")).and_then(|s| s.parse::<u32>().ok()) {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    pub fn disk_usage(&self) -> Result<u64> {
        let mut total = 0;
        for e in std::fs::read_dir(&self.dir)? {
            total += e?.metadata()?.len();
        }
        Ok(total)
    }
}

impl Drop for Segments {
    fn drop(&mut self) {
        // Whatever is still queued is simply rebuilt by the next `parity build` (or the next
        // rotation of that segment's successor): a missing sidecar is never an error.
        self.work.stop.store(true, SeqCst);
        self.work.cv.notify_all();
        if let Some((h, _)) = self.worker.get_mut().unwrap().take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Buffers outlive the threads that used them, in one bounded pool that every thread draws
    /// from (a thread-local pool lost them when its thread ended); `release_buffers` frees all.
    #[test]
    fn buffer_pool_survives_threads_is_bounded_and_releasable() {
        for _ in 0..8 {
            std::thread::scope(|s| {
                for _ in 0..16 {
                    s.spawn(|| drop((AlignedBuf::new(9 << 20), AlignedBuf::new(1 << 20))));
                }
            });
        }
        let kept = BUF_POOL.lock().unwrap().1;
        assert!(kept >= 9 << 20 && kept <= POOL_BYTES, "pool holds {kept} bytes");
        // Another thread takes a pooled buffer instead of allocating one.
        let before = BUF_POOL.lock().unwrap().0.len();
        std::thread::spawn(move || {
            let b = AlignedBuf::new(8 << 20);
            assert_eq!(BUF_POOL.lock().unwrap().0.len() + 1, before);
            drop(b);
        })
        .join()
        .unwrap();
        assert!(release_buffers() >= 9 << 20);
        assert_eq!(BUF_POOL.lock().unwrap().1, 0);
    }
}
