//! Streaming ingest: a file is compressed and deduplicated WHILE it is being written, in every
//! profile, whatever its content (incompressible chunks are stored Raw, which reads at SSD
//! speed) — not after it went quiet.
//!
//! A growing hot file (or the streaming tail range of a copy-on-write file, see below) is
//! streamed once it reaches `SealConfig::stream_min_bytes`:
//!
//! * **Chunking.** The sealer reads what was written — `[cursor, min(size − stream_lag_bytes,
//!   first hole the writer may still fill))` — with pread from the hot file (still in the page
//!   cache) in `WINDOW`s and runs
//!   it through the ingest pipeline: CDC (parallel and exact, `Cdc::ends`), BLAKE3, dedup against
//!   the chunk table and the stream's own records, content-aware compression, append. Reading and
//!   chunking window k+1 overlaps hashing/compressing/appending window k. Every chunk of a window
//!   but its last is final (a gear-hash cut depends only on the bytes before it), so `cursor`
//!   always sits on a cut point and the chunks are exactly the ones a single pass over the
//!   finished file computes: streamed, imported and batch-sealed copies of the same data
//!   deduplicate. Holes are not crossed (`SEEK_HOLE`, which reports unflushed data as data — probed
//!   on APFS): a file preallocated by a truncate is followed at its write frontier, not ingested as
//!   zeros and then copied-on-write chunk by chunk. `stream_lag_bytes` keeps the reader behind the
//!   few WRITEs an NFS client has in flight out of order.
//!
//! * **Concurrent writes: the low-water mark.** A writer pwrites, THEN `note_write` lowers
//!   `HotState::low_water` to the write's offset (clipped up to `stream_base`; a truncate notes
//!   the range it cut or grew) — both inside `seal_gate` and its inode's gate
//!   (`StoreInner::inode_gates`), held shared for the whole write. A stream step swaps the mark
//!   to u64::MAX, rewinds to the last cut <= the returned offset, THEN preads. A publish holds
//!   the inode's gate exclusively — which excludes every write to the file — and takes only the
//!   pending chunks that end at or below the mark as it is then (`min(cursor, low_water)`). Claim: a published chunk holds the
//!   file's current bytes. Take a write W to [o, o+n) overlapping a pending chunk c read in step
//!   k (so o < c.end): (a) W noted its mark before step k's swap: its pwrite finished before
//!   that, hence before c was read — c contains W. (b) W noted after the swap: from then on the
//!   mark stays <= o until the next swap, which rewinds c away (c.end > o); a publish before that
//!   swap either comes after W completed (it sees the mark <= o and stops before c) or excludes W
//!   entirely (W then starts after the publish and writes a sealed range: copy-on-write). A torn
//!   read (W's pwrite overlapping the pread) is case (b): its mark comes after the swap. Writes
//!   below `stream_base` (other overlay ranges of a copy-on-write file) do not touch the
//!   streamed range. Only writes to THIS file matter to the argument (a publish touches its rows
//!   and chunk rows, which every other writer of chunk rows validates in its own transaction),
//!   so the per-inode gate is enough: a checkpoint stalls the file's own writers for one light
//!   transaction, not every writer of the disk for a durable commit.
//!
//! * **Publishes are logged.** Every `checkpoint_bytes` of streamed data (a checkpoint), and as
//!   the final seal when the file is quiet (`SealConfig::seal_after` / `commit_grace`) or
//!   released, the valid prefix [base, P) is published: the segment writer's buffer is pushed
//!   into the fd
//!   (`Segments::flush`, W2), then under the inode gate ONE non-durable transaction
//!   (`Op::Append` through `mutate_tx`, logged, non-critical like `WriteMeta`) inserts chunk rows
//!   for its new records, extents and refcounts, and flips the state — a hot file becomes
//!   copy-on-write with OVERLAY = [P, size) (the hot file IS the overlay file, same offsets), a
//!   copy-on-write tail range [s, end) ∋ base becomes [s, base) + [P, end). No F_FULLFSYNC, no
//!   durable commit: it becomes durable with the next log flush (fsync / NFS COMMIT: the flush
//!   syncs the segments first, W3) or durable redb commit (periodic checkpoint, any batch),
//!   whichever comes first. A kill -9 keeps it (log record and records are in the page cache /
//!   fd); an OS crash may take it (both unsynced) — then the file is back to its state before,
//!   which the unpunched hot file still backs. Replay re-applies it only if every record it
//!   inserts a row for is intact on disk. P == size with no other overlay range: the file is
//!   fully sealed; its hot file is deleted once the seal survives any crash (F_BARRIERFSYNC of
//!   the log orders the record before the unlink) — no durable redb commit, no `seal_gate`
//!   (they stalled every writer 30–170 ms under write-back). Writes after a checkpoint append to
//!   the tail with `try_cow_append` (mutate.rs) — as cheap as a hot write — and later
//!   checkpoints publish [P, P') of it.
//!
//! * **Sources.** A stream reads its file's hot/overlay file, or — a file attached to the
//!   staging ring (ring.rs, compress-before-write) — the ring: up to the first gap (WRITEs may be
//!   staged out of order), publishing every quarter ring at most (slots are reused only once
//!   published, W4), never pausing (a paused stream would fill the ring), with nothing to punch.
//!
//! * **Hole punching.** After the publish, the published prefix is F_PUNCHHOLE'd out of the
//!   overlay file, holding the inode's stripe and sparing every current overlay range (the
//!   mutate.rs rules: no state recovery can return to references a punched byte, and a
//!   copy-on-write copy-in racing the punch is either visible in OVERLAY or waits on the
//!   stripe). A logged publish is first made OS-crash-proof: the intent log gets F_BARRIERFSYNC
//!   (and the segments before it, W3), which orders the `Append` record and its records before
//!   the punch — if the punch reached the disk, so did they, and recovery re-applies the publish
//!   instead of reading the punched range. (Punching only at durable commits would let a copy
//!   hold up to `LAZY_CHECKPOINT` of plain data; a barrier costs ~0.3 ms.) Dirty pages of a
//!   punched range are discarded before APFS writes them back: while a 20 GB file is copied the
//!   SSD holds its compressed records plus ~`checkpoint_bytes` + lag of plain data, and
//!   incompressible data is not written twice. Readers that loaded the hot layout before the
//!   publish retry (`hot_unlinks` is bumped before the punch).
//!
//! * **Chunk table races.** Streams do not hold `ingest_lock` (a 20 GB copy must not block
//!   compaction or batch seals). A deduplicated-against chunk can therefore be compacted away
//!   (garbage, refcount 0) before the publish: the transaction publishes the prefix before it
//!   and the stream rewinds there to re-ingest it. The stream's own records are unpublished and
//!   invisible to compaction's liveness scan; `pending_segment_floor` (the lowest segment id any
//!   stream still needs, registered BEFORE its first append — `Segments::current_id` — and read
//!   by compaction AFTER its rotation) keeps compaction and recompression off those segments.
//!   A compaction group whose garbage chunk a publish resurrects fails its own commit check.
//!
//! * **Crash.** Unpublished records are unindexed segment bytes (compaction reclaims them); the
//!   hot/overlay file still holds every byte of every state recovery can return to, so a crash
//!   at any point loses nothing that was fsynced: before a checkpoint is recoverable the file is
//!   as it was, after it it is an ordinary copy-on-write file whose tail recovery replays and the
//!   sealer re-streams. A crash between publish and punch leaves unreferenced overlay bytes,
//!   deleted with the file at its seal.

use super::*;
use fastcdc::v2020::{cut, select_masks, Normalization};

/// Bytes read and chunked per step (≈ 5–10 ms of work at the measured stage speeds).
const WINDOW: u64 = 32 << 20;
/// A non-final step waits for at least this much new data.
const MIN_STEP: u64 = 1 << 20;
/// Growth between two sealer wake-ups from `note_write`.
pub(crate) const STREAM_WAKE: u64 = WINDOW;
/// Pieces a window is chunked in parallel in (see `Cdc::ends`).
const CDC_PIECE: usize = 4 << 20;
/// Pieces a window is read in parallel in.
const READ_PIECE: usize = 8 << 20;
/// Location of a record whose append has not returned yet (never published: an error drops
/// the stream).
const PENDING_LOC: Loc = Loc { segment: u32::MAX, offset: 0, stored_len: 0, raw_len: 0 };

// ------------------------------------------------------------------ pending segment floors

/// Lowest segment ids holding records of running streams that no published metadata references
/// yet. Compaction and recompression must leave every segment >= the minimum alone.
#[derive(Default)]
pub(crate) struct FloorRegistry {
    next: AtomicU64,
    map: Mutex<HashMap<u64, u32>>,
}

/// One stream's registration; dropping it (stream published, reset or gone) unregisters.
pub(crate) struct FloorGuard {
    reg: Arc<FloorRegistry>,
    token: u64,
}

impl FloorRegistry {
    fn register(self: &Arc<Self>, floor: u32) -> FloorGuard {
        let token = self.next.fetch_add(1, SeqCst);
        self.map.lock().unwrap().insert(token, floor);
        FloorGuard { reg: self.clone(), token }
    }

    pub(crate) fn min(&self) -> Option<u32> {
        self.map.lock().unwrap().values().min().copied()
    }
}

impl FloorGuard {
    fn set(&self, floor: u32) {
        if let Some(v) = self.reg.map.lock().unwrap().get_mut(&self.token) {
            *v = floor;
        }
    }
}

impl Drop for FloorGuard {
    fn drop(&mut self) {
        self.reg.map.lock().unwrap().remove(&self.token);
    }
}

// ------------------------------------------------------------------ exact parallel CDC

/// FastCDC v2020 with the parameters every ingest path uses (normalization level 1, as
/// `FastCDC::new` / `StreamCDC::new`), so cut points are identical across paths.
struct Cdc {
    min: usize,
    avg: usize,
    max: usize,
    mask_s: u64,
    mask_l: u64,
}

impl Cdc {
    fn new(s: &Settings) -> Self {
        let (mask_s, mask_l) = select_masks(s.cdc_avg as usize, Normalization::Level1);
        Cdc { min: s.cdc_min as usize, avg: s.cdc_avg as usize, max: s.cdc_max as usize, mask_s, mask_l }
    }

    /// Length of the chunk starting at `buf[0]` (the rest of `buf` if no cut is found).
    fn next(&self, buf: &[u8]) -> usize {
        cut(buf, self.min, self.avg, self.max, self.mask_s, self.mask_l, self.mask_s << 1, self.mask_l << 1).1
    }

    /// Chunk ends found by chunking `buf` from `from`, up to the first one at or past `stop`.
    fn run(&self, buf: &[u8], from: usize, stop: usize) -> Vec<usize> {
        let mut out = Vec::with_capacity((stop - from) / self.avg + 4);
        let mut x = from;
        while x < buf.len() {
            x += self.next(&buf[x..]);
            out.push(x);
            if x >= stop {
                break;
            }
        }
        out
    }

    /// Chunk ends of `buf` exactly as one sequential pass from `buf[0]` finds them (the last one
    /// is `buf.len()`, forced unless the data happens to cut there), computed in parallel:
    /// every `CDC_PIECE` is chunked independently from its own start, then the pieces are
    /// stitched — from the true chunking's last cut in a piece, true chunks are computed one by
    /// one until one ends at a cut the piece's own run also found; from that cut on the run IS
    /// the true chunking (a cut depends only on the bytes after the previous one). Content
    /// resynchronizes within a few chunks; data without content-defined cuts (all zeros: every
    /// chunk max-size) never does and simply degrades to the sequential scan.
    fn ends(&self, buf: &[u8]) -> Vec<usize> {
        let n = buf.len();
        if n <= 2 * CDC_PIECE {
            return self.run(buf, 0, n);
        }
        let starts: Vec<usize> = (0..n).step_by(CDC_PIECE).collect();
        let lists: Vec<Vec<usize>> = starts.par_iter().enumerate().map(|(i, &p)| self.run(buf, p, starts.get(i + 1).copied().unwrap_or(n))).collect();
        let mut out = Vec::with_capacity(n / self.avg + 16);
        out.extend_from_slice(&lists[0]);
        for li in &lists[1..] {
            loop {
                let x = *out.last().unwrap();
                if li.last().is_none_or(|&l| x >= l) {
                    break;
                }
                match li.binary_search(&x) {
                    Ok(k) => {
                        out.extend_from_slice(&li[k + 1..]);
                        break;
                    }
                    Err(_) => out.push(x + self.next(&buf[x..])),
                }
            }
        }
        out
    }
}

// ------------------------------------------------------------------ stream state

/// Streaming ingest state of one file (lives in `HotState::stream`).
pub(crate) struct Stream {
    /// Streaming a hot file (base 0) rather than the tail range of a copy-on-write file.
    hot: bool,
    /// Start of the unpublished part: 0, or the end of the last checkpoint / the tail range
    /// start the stream began at.
    base: u64,
    /// Pending extents tile [base, cursor); `cursor` is a CDC cut point.
    cursor: u64,
    /// Cuts up to here are content-defined: [stable_to, cursor) was chunked to EOF by a final step.
    stable_to: u64,
    extents: Vec<(u64, ChunkId, u32)>,
    /// Records appended by this stream that no published extent references yet:
    /// id → (location, offset of first use).
    own: HashMap<ChunkId, (Loc, u64)>,
    /// Records of chunks a rewind dropped: reused when the same content comes back (a header
    /// rewritten after the body) instead of being compressed and appended again. Covered by the
    /// floor until the next checkpoint.
    dropped: HashMap<ChunkId, Loc>,
    floor: Option<FloorGuard>,
    /// Streamed bytes since the last checkpoint.
    since_checkpoint: u64,
    /// The overlay file is punched (or never held published bytes) below this offset.
    punched_to: u64,
    /// Where the bytes are read from: the hot/overlay file, or the staging ring.
    src: Source,
    /// Streamed bytes since the last verdict, and how many of them were new chunks stored Raw.
    probe_bytes: u64,
    probe_raw_new: u64,
    /// While the file is smaller than this, non-final steps do not advance (see `RAW_IDLE`).
    idle_until: u64,
    /// PCM region of a WAV/AIFF file (from its header when the stream started).
    audio: Option<crate::media::audio::AudioRegion>,
}

/// Streaming new incompressible data saves nothing while the copy runs (the chunks go to the
/// segments at their full size) and competes with the copy for the SSD: measured through NFS
/// with a fragmented 2 GiB HEVC file, dd 464–617 MB/s streamed vs 1263–1460 MB/s not streamed,
/// the SSD doing the same total work (source read + hot file + segments) either way. So after
/// `RAW_PROBE` streamed bytes that were >= 95 % new Raw chunks, a stream pauses until the file
/// grew by `RAW_IDLE`, then probes one window: still new and Raw → pause again; anything that
/// compresses or deduplicates → streaming resumes. The paused range is ingested with the final
/// seal (~commit_grace after the copy ends). Duplicated incompressible data (a second copy of a
/// video) deduplicates, so it keeps streaming and costs no space during the copy.
const RAW_PROBE: u64 = 64 << 20;
const RAW_IDLE: u64 = 256 << 20;

impl Stream {
    /// Drops the pending chunks that end past `to` (a change landed there): the cursor goes back
    /// to the last cut <= `to` (never below `base`).
    fn rewind(&mut self, to: u64) {
        let keep = self.extents.partition_point(|e| e.0 + e.2 as u64 <= to);
        if keep == self.extents.len() && self.cursor <= to.max(self.base) {
            return;
        }
        self.extents.truncate(keep);
        self.cursor = self.extents.last().map(|e| e.0 + e.2 as u64).unwrap_or(self.base);
        self.stable_to = self.stable_to.min(self.cursor);
        let cursor = self.cursor;
        let dropped = &mut self.dropped;
        self.own.retain(|id, (loc, first)| {
            if *first >= cursor {
                dropped.insert(*id, *loc);
                false
            } else {
                true
            }
        });
        self.since_checkpoint = self.cursor - self.base;
    }

    /// Re-derives the floor from the records still needed (after a checkpoint published some).
    fn refresh_floor(&mut self) {
        match self.own.values().map(|v| v.0.segment).chain(self.dropped.values().map(|l| l.segment)).min() {
            None => self.floor = None,
            Some(f) => {
                if let Some(g) = &self.floor {
                    g.set(f);
                }
            }
        }
    }
}

/// Bytes a file publishes after a stream of it (in the staging ring) went this far since its
/// last publish: slots are reused only once published (the ring holds ~1 GiB).
const RING_PUBLISH: u64 = 64 << 20;

/// Where a stream reads the bytes it ingests.
#[derive(Clone)]
enum Source {
    /// The hot/overlay file (read/write handle: F_PUNCHHOLE needs write access).
    File(Arc<File>),
    /// The staging ring (ring.rs): the file's bytes never reached its hot file.
    Ring(Arc<ring::WriteStream>, Arc<ring::Ring>),
}

impl Source {
    fn ring(&self) -> Option<&Arc<ring::WriteStream>> {
        match self {
            Source::Ring(ws, _) => Some(ws),
            Source::File(_) => None,
        }
    }

    /// [from, from + len) as a reader sees it (zeros past the data / in holes).
    fn read(&self, from: u64, len: usize) -> Result<Vec<u8>> {
        let (ws, ring) = match self {
            Source::File(f) => return read_window(f, from, len),
            Source::Ring(ws, ring) => (ws, ring),
        };
        // `reading` pins the slots for the copy (only its holders free slots, ring.rs).
        let _pin = ws.reading.lock().unwrap();
        let to = from + len as u64;
        let pieces: Vec<(u64, u32, u32)> = {
            let w = ws.st.lock().unwrap();
            if w.detached {
                return Err(RingDetached.into());
            }
            let first = w.pieces.range(..=from).next_back().map(|(&o, _)| o).unwrap_or(from);
            w.pieces.range(first..to).map(|(&o, &(slot, l))| (o, slot, l)).collect()
        };
        let mut buf = uninit_vec(len);
        let mut at = from;
        for &(o, _, l) in &pieces {
            if o > at {
                buf[(at - from) as usize..(o.min(to) - from) as usize].fill(0);
            }
            at = at.max(o + l as u64);
        }
        if at < to {
            buf[(at - from) as usize..].fill(0);
        }
        let base = buf.as_mut_ptr() as usize;
        pieces.par_iter().for_each(|&(o, slot, l)| {
            let (lo, hi) = (o.max(from), (o + l as u64).min(to));
            if lo < hi {
                let src = &ring.data(slot, l)[(lo - o) as usize..(hi - o) as usize];
                // SAFETY: pieces are disjoint ranges inside `buf`, which outlives the copies.
                unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), (base + (lo - from) as usize) as *mut u8, src.len()) };
            }
        });
        Ok(buf)
    }
}

/// A window read and chunked, not yet ingested.
struct Window {
    off: u64,
    buf: Vec<u8>,
    /// Accepted chunk ends (relative to `buf`).
    ends: Vec<usize>,
}

/// What a stream sees of its file in the committed metadata.
struct View {
    hot: bool,
    size: u64,
    /// Copy-on-write: the overlay range containing the stream's base (or, for a new stream, the
    /// tail range that reaches EOF).
    range: Option<(u64, u64)>,
}

/// Outcome of a publish (`stream_publish`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Published {
    /// Nothing publishable (no pending chunk below the low-water mark).
    Nothing,
    /// [old base, P) published; the stream continues from P.
    Partial(u64),
    /// Everything published: the file is sealed (hot/overlay file deleted).
    Sealed,
    /// The file cannot be streamed (no hot/overlay file, no tail range reaching EOF): the batch
    /// sealer handles it.
    NoStream,
    /// The file is not in the state the stream was built for (unlinked, sealed or materialized by
    /// another path, its tail range gone): the stream must be dropped.
    Gone,
}

/// Test hook (`Store::stop_logged_publish_at`): the steps of a logged checkpoint at which it can
/// be made to stop with an error, leaving the store exactly as a crash at that moment would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PublishStage {
    /// Records appended, still in the segment writer's buffer.
    BeforeFlush = 1,
    /// Records in the segment fd, no log record yet.
    BeforeLog = 2,
    /// `Append` committed and logged (not flushed), prefix not punched.
    BeforePunch = 3,
    /// Log flushed (barrier), prefix punched.
    AfterPunch = 4,
}

/// What the table half of a publish did (`publish_tables`).
pub(crate) struct PublishOut {
    /// End of the published prefix (== base: nothing published).
    pub(crate) end: u64,
    /// No overlay range left: the file is sealed (its hot/overlay file goes once that is durable).
    pub(crate) sealed: bool,
    pub(crate) chunks_new: u64,
    /// The inode as the transaction left it.
    pub(crate) inode: Inode,
}

/// `publish_tables` changed nothing: the file is not in the state the stream was built for
/// (unlinked, sealed or materialized by another path, its range gone), or — `missing` — a
/// deduplicated-against chunk vanished.
#[derive(Debug)]
pub(crate) struct PublishRefused {
    pub(crate) missing: bool,
}

impl std::fmt::Display for PublishRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(if self.missing { "a chunk the publish deduplicates against has no row" } else { "the file is not in the state the publish was built for" })
    }
}
impl std::error::Error for PublishRefused {}

/// Benign concurrent race: the file left the staging ring (unlinked or detached) while the stream
/// was reading from it.
#[derive(Debug)]
pub(crate) struct RingDetached;

impl std::fmt::Display for RingDetached {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("file left the staging ring")
    }
}
impl std::error::Error for RingDetached {}

fn read_window(file: &File, from: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = uninit_vec(len);
    buf.par_chunks_mut(READ_PIECE).enumerate().try_for_each(|(i, piece)| -> Result<()> {
        let off = from + (i * READ_PIECE) as u64;
        let mut done = 0;
        while done < piece.len() {
            match file.read_at(&mut piece[done..], off + done as u64) {
                Ok(0) => {
                    // Past the file's end (a size recorded ahead of the data): zeros, as reads see.
                    piece[done..].fill(0);
                    break;
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    })?;
    Ok(buf)
}

/// Start of the first hole at or after `off` (EOF if none, `off` itself past EOF).
fn next_hole(file: &File, off: u64) -> u64 {
    let r = unsafe { libc::lseek(std::os::unix::io::AsRawFd::as_raw_fd(file), off as libc::off_t, libc::SEEK_HOLE) };
    if r < 0 { off } else { r as u64 }
}

/// Start of the first data at or after `off` (None: only holes up to EOF).
fn next_data(file: &File, off: u64) -> Option<u64> {
    let r = unsafe { libc::lseek(std::os::unix::io::AsRawFd::as_raw_fd(file), off as libc::off_t, libc::SEEK_DATA) };
    (r >= 0).then_some(r as u64)
}

/// How far a (non-final) step may read from `cursor` towards `limit`: up to the first hole the
/// writer may still fill — an out-of-order WRITE in flight (a few MiB behind the frontier), or a
/// file preallocated by a truncate and written front to back (no data after the hole). A hole the
/// writer has left behind (data continues >= 2 × `lag` + 4 MiB past it — farther than the few
/// 1 MiB WRITEs a client has in flight: a sparse write, a skipped range) is crossed and ingested as the zeros it reads as; a later write into it lowers
/// the low-water mark and rewinds the stream like any other change below the cursor.
fn stream_frontier(file: &File, cursor: u64, limit: u64, end: u64, lag: u64) -> u64 {
    let mut at = cursor;
    loop {
        let hole = next_hole(file, at);
        if hole >= limit {
            return limit;
        }
        match next_data(file, hole) {
            Some(d) if d < end && end - d >= 2 * lag + (4 << 20) => at = d,
            _ => return hole,
        }
    }
}

impl StoreInner {
    /// Lowest segment id holding records of a streaming ingest that are not published yet
    /// (None: no stream has any). Compaction and recompression must never retire, rewrite or
    /// count as unindexed any segment with an id >= this.
    pub(crate) fn pending_segment_floor(&self) -> Option<u32> {
        self.floors.min()
    }

    /// The file as a stream sees it; None if it is no longer hot or copy-on-write.
    fn stream_view(&self, ino: u64, base: Option<u64>) -> Result<Option<View>> {
        let tx = self.j.db.begin_read()?;
        let Some(v) = tx.open_table(INODES)?.get(ino)? else { return Ok(None) };
        let i = Inode::decode(v.value())?;
        if i.kind != Kind::File || !(i.hot || i.cow) {
            return Ok(None);
        }
        if i.hot {
            return Ok(Some(View { hot: true, size: i.size, range: None }));
        }
        let ov = tx.open_table(OVERLAY)?;
        let hi = base.unwrap_or(u64::MAX);
        let mut range = None;
        if let Some(r) = ov.range((ino, 0)..=(ino, hi))?.next_back() {
            let (k, v) = r?;
            range = Some((k.value().1, v.value()));
        }
        let range = range.filter(|&(s, l)| match base {
            Some(b) => s <= b && b < s + l,
            None => s + l == i.size,
        });
        Ok(Some(View { hot: false, size: i.size, range }))
    }

    /// Drops a stream: its unpublished records become unindexed garbage (compaction reclaims them).
    pub(crate) fn drop_stream(&self, st: &HotState, slot: &mut Option<Stream>) {
        if slot.take().is_some() {
            st.stream_base.store(0, SeqCst);
            st.streamed_to.store(0, SeqCst);
        }
    }

    /// Advances the stream of `ino` over what has been written so far (starting it if needed),
    /// at most `budget` bytes, with checkpoints as they come due. Returns true if more data was
    /// ready than the budget allowed.
    pub(crate) fn stream_advance(&self, ino: u64, st: &Arc<HotState>, cfg: &SealConfig, budget: u64, report: &mut SealReport) -> Result<bool> {
        let r = {
            let mut slot = st.stream.lock().unwrap();
            let r = self.stream_run(ino, st, &mut slot, cfg, false, budget, report);
            if r.is_err() {
                self.drop_stream(st, &mut slot);
            }
            r
        };
        match r {
            Ok((_, Published::Gone)) => {
                report.raced += 1;
                if self.ring_stream(ino).is_some() {
                    let _ = self.ring_detach(ino);
                }
                Ok(false)
            }
            Ok((more, _)) => Ok(more),
            Err(e) => Err(e),
        }
    }

    /// Final seal of a quiet file through its stream (started now if the file had none): chunks
    /// the rest up to EOF and publishes everything. Returns the publish outcome (`Partial`: the
    /// file changed meanwhile, or other overlay ranges remain for `seal_batch`).
    pub(crate) fn stream_finish(&self, ino: u64, st: &Arc<HotState>, cfg: &SealConfig, report: &mut SealReport) -> Result<Published> {
        let mut slot = st.stream.lock().unwrap();
        let r = self.stream_run(ino, st, &mut slot, cfg, true, u64::MAX, report);
        match r {
            Ok((_, p)) => {
                if matches!(p, Published::Sealed | Published::Gone) {
                    self.drop_stream(st, &mut slot);
                }
                Ok(p)
            }
            Err(e) => {
                self.drop_stream(st, &mut slot);
                Err(e)
            }
        }
    }

    /// Discards the stream of `ino` if it has one (the sealer routes the file elsewhere).
    pub(crate) fn stream_discard(&self, st: &HotState) {
        let mut slot = st.stream.lock().unwrap();
        self.drop_stream(st, &mut slot);
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_run(&self, ino: u64, st: &Arc<HotState>, slot: &mut Option<Stream>, cfg: &SealConfig, final_: bool, budget: u64, report: &mut SealReport) -> Result<(bool, Published)> {
        let view = match self.stream_view(ino, slot.as_ref().filter(|s| !s.hot).map(|s| s.base))? {
            Some(v) => v,
            None => {
                self.drop_stream(st, slot);
                return Ok((false, Published::Gone));
            }
        };
        let valid = |s: &Stream| if s.hot { view.hot } else { !view.hot && view.range.is_some() };
        if slot.as_ref().is_some_and(|s| !valid(s)) {
            self.drop_stream(st, slot);
        }
        if slot.is_none() {
            // New stream: the whole hot file, or the tail range of a copy-on-write file.
            let base = match (view.hot, view.range) {
                (true, _) => 0,
                (false, Some((s, len))) if s + len == view.size => s,
                _ => return Ok((false, Published::NoStream)),
            };
            let src = match (self.ring_stream(ino), self.ring()) {
                // In the staging ring: read from there (its published end is this base).
                (Some(ws), Some(ring)) => {
                    let (detached, published) = {
                        let w = ws.st.lock().unwrap();
                        (w.detached, w.published)
                    };
                    if detached || published != base {
                        return Ok((false, Published::Gone));
                    }
                    Source::Ring(ws, ring)
                }
                _ => match std::fs::OpenOptions::new().read(true).write(true).open(self.hot_path(ino)) {
                    Ok(f) => {
                        unsafe { libc::fcntl(std::os::unix::io::AsRawFd::as_raw_fd(&f), libc::F_RDAHEAD, 1) };
                        Source::File(Arc::new(f))
                    }
                    // No hot/overlay file (never written, or a tail grown by truncate): nothing
                    // to stream; the batch sealer handles it.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((false, Published::NoStream)),
                    Err(e) => return Err(e.into()),
                },
            };
            st.stream_base.store(base, SeqCst);
            st.low_water.store(u64::MAX, SeqCst);
            st.streamed_to.store(base, SeqCst);
            *slot = Some(Stream {
                hot: view.hot,
                base,
                cursor: base,
                stable_to: base,
                extents: vec![],
                own: HashMap::new(),
                dropped: HashMap::new(),
                floor: None,
                since_checkpoint: 0,
                punched_to: base / 4096 * 4096,
                src,
                probe_bytes: 0,
                probe_raw_new: 0,
                idle_until: 0,
                audio: self.audio_region(ino),
            });
        }
        let s = slot.as_mut().unwrap();
        let ring = s.src.ring().is_some();
        // A stream in the ring publishes often: its slots are reused only once published — at
        // most a quarter of the ring apart, so that a file alone always frees room.
        let checkpoint = match &s.src {
            Source::Ring(_, r) => RING_PUBLISH.min(r.bytes() / 4),
            Source::File(_) => cfg.checkpoint_bytes,
        };
        let range_end = view.range.map(|r| r.0 + r.1).filter(|&e| e < view.size);
        let mut done = 0u64;
        let mut more = false;
        loop {
            if self.j.shutdown.load(SeqCst) {
                return Ok((false, Published::Nothing));
            }
            // Changes at or past `base` since the last look (see the module doc).
            let lw = st.low_water.swap(u64::MAX, SeqCst);
            if lw < s.cursor {
                s.rewind(lw);
                st.streamed_to.store(s.cursor, SeqCst);
            }
            let size = match self.stat(ino) {
                Ok(i) if i.hot || i.cow => i.size,
                Ok(_) => {
                    self.drop_stream(st, slot);
                    return Ok((false, Published::Gone));
                }
                Err(e) if FsError::of(&e) == Some(FsError::NotFound) => {
                    self.drop_stream(st, slot);
                    return Ok((false, Published::Gone));
                }
                Err(e) => return Err(e),
            };
            let end = range_end.unwrap_or(size).min(size);
            let limit = match &s.src {
                _ if final_ => end,
                Source::File(f) => stream_frontier(f, s.cursor, end.saturating_sub(cfg.stream_lag_bytes), end, cfg.stream_lag_bytes),
                // WRITEs of one file may be staged out of order: up to the first gap.
                Source::Ring(ws, _) => ws.st.lock().unwrap().contiguous_end(s.cursor).min(end),
            };
            if s.cursor >= limit || (!final_ && limit - s.cursor < MIN_STEP) {
                break;
            }
            if !final_ && size < s.idle_until {
                break;
            }
            if done >= budget {
                more = true;
                break;
            }
            // Up to the next checkpoint (also in a final run: a large file that was never streamed
            // gets its plain prefix punched as it goes, and no single publish covers all of it).
            let quota = (budget - done).min(checkpoint.saturating_sub(s.since_checkpoint).max(WINDOW));
            // A probe of a paused stream reads one window.
            let quota = if !final_ && s.idle_until > 0 { quota.min(WINDOW) } else { quota };
            let n = match self.stream_windows(st, s, limit, final_ && limit == size, quota, report) {
                Ok(n) => n,
                Err(e) if e.downcast_ref::<RingDetached>().is_some() || FsError::of(&e) == Some(FsError::NotFound) => {
                    self.drop_stream(st, slot);
                    return Ok((false, Published::Gone));
                }
                Err(e) => return Err(e),
            };
            if n == 0 {
                break;
            }
            done += n;
            // (Never for the ring: a paused stream would fill it.)
            if !final_ && !ring {
                let probing = s.idle_until > 0;
                if s.probe_bytes >= if probing { MIN_STEP.max(n) } else { RAW_PROBE } {
                    let raw = s.probe_raw_new * 100 >= s.probe_bytes * 95;
                    s.idle_until = if raw { size + RAW_IDLE } else { 0 };
                    (s.probe_bytes, s.probe_raw_new) = (0, 0);
                    if raw {
                        break;
                    }
                }
            }
            // A window ends at its last final cut, a few KiB short of the quota: checkpoint within
            // 1/16 of the target instead of one whole window later.
            if s.since_checkpoint + checkpoint / 16 >= checkpoint && s.cursor < size {
                match self.stream_publish(ino, st, s, false, report)? {
                    // (Sealed: a range that does not reach EOF was the last overlay range.)
                    p @ (Published::Gone | Published::Sealed) => {
                        self.drop_stream(st, slot);
                        return Ok((false, p));
                    }
                    _ => {}
                }
            }
        }
        if !final_ {
            return Ok((more, Published::Nothing));
        }
        let p = self.stream_publish(ino, st, s, true, report)?;
        if let Published::Partial(_) | Published::Nothing = p {
            // The file changed after the final read (or other overlay ranges remain): forced cuts
            // at the old EOF are not content-defined — re-chunk from the last stable cut.
            let stable = s.stable_to.max(s.base);
            s.rewind(stable);
            st.streamed_to.store(s.cursor, SeqCst);
        }
        Ok((false, p))
    }

    /// Reads, chunks and ingests [s.cursor, limit) window by window (at most ~`budget` bytes);
    /// `eof`: `limit` is the file's end and its last chunk is accepted (final seal). Returns the
    /// bytes accepted; stops early when a change landed below the new cursor.
    fn stream_windows(&self, st: &HotState, s: &mut Stream, limit: u64, eof: bool, budget: u64, report: &mut SealReport) -> Result<u64> {
        let cdc = Cdc::new(&self.settings);
        // (A writer blocked on the ring gets the burst pool, `ingest_pool`.)
        let (pool, codec) = (self.ingest_pool(s.src.ring().is_some()), self.codec());
        let src = s.src.clone();
        let read = |from: u64| -> Result<Option<Window>> {
            if from >= limit {
                return Ok(None);
            }
            let to = (from + WINDOW).min(limit);
            let buf = src.read(from, (to - from) as usize)?;
            let mut ends = cdc.ends(&buf);
            if !(eof && to == limit) {
                // The last cut may be forced by the window's end: re-read with the next window.
                ends.pop();
            }
            Ok((!ends.is_empty()).then_some(Window { off: from, buf, ends }))
        };
        pool.install(|| -> Result<u64> {
            let mut done = 0u64;
            let mut cur = read(s.cursor)?;
            while let Some(w) = cur.take() {
                let accepted = *w.ends.last().unwrap() as u64;
                let next_from = w.off + accepted;
                // Windows end a few KiB short of WINDOW (the last cut is carried over): stop within
                // 1/16 of the budget, else a checkpoint quota of one window would take two.
                let prefetch = done + accepted + budget / 16 < budget && !self.j.shutdown.load(SeqCst);
                let (next, r) = rayon::join(|| if prefetch { read(next_from) } else { Ok(None) }, || self.stream_ingest(s, &w, codec, report));
                r?;
                if eof && next_from == limit {
                    // Final step reached EOF: the window's last cut was forced.
                    s.stable_to = s.stable_to.max(w.off + w.ends.get(w.ends.len().wrapping_sub(2)).map(|&e| e as u64).unwrap_or(0));
                } else {
                    s.stable_to = s.cursor;
                }
                st.streamed_to.store(s.cursor, SeqCst);
                done += accepted;
                if st.low_water.load(SeqCst) < s.cursor {
                    // A change below the new cursor landed meanwhile: the caller's next swap
                    // rewinds; the prefetched window is stale.
                    return Ok(done);
                }
                cur = next?;
            }
            Ok(done)
        })
    }

    /// Hash, dedup (in stream order), compress and append one window; its chunks become pending
    /// extents of the stream.
    fn stream_ingest(&self, s: &mut Stream, w: &Window, codec: Codec, report: &mut SealReport) -> Result<()> {
        let spans: Vec<(usize, usize)> = w.ends.iter().enumerate().map(|(i, &e)| (if i == 0 { 0 } else { w.ends[i - 1] }, e)).collect();
        let ids: Vec<ChunkId> = spans.par_iter().map(|&(a, b)| *blake3::hash(&w.buf[a..b]).as_bytes()).collect();
        let mut todo = vec![];
        {
            let tx = self.j.db.begin_read()?;
            let known = tx.open_table(CHUNKS)?;
            for (i, id) in ids.iter().enumerate() {
                let off = w.off + spans[i].0 as u64;
                s.extents.push((off, *id, (spans[i].1 - spans[i].0) as u32));
                if s.own.contains_key(id) {
                    continue;
                }
                if let Some(loc) = s.dropped.remove(id) {
                    s.own.insert(*id, (loc, off));
                    continue;
                }
                if known.get(id)?.is_some() {
                    continue;
                }
                s.own.insert(*id, (PENDING_LOC, off));
                todo.push(i);
            }
        }
        if !todo.is_empty() {
            // Content-aware and position-independent, as `ingest_stream` (record headers carry no
            // codec flags); incompressible chunks come back Raw.
            let audio = s.audio;
            let encoded: Vec<(Codec, Vec<u8>)> = todo
                .par_iter()
                .map(|&i| codec::compress_smart(codec, &w.buf[spans[i].0..spans[i].1], None, super::media::chunk_hint(audio.as_ref(), w.off + spans[i].0 as u64, spans[i].1 - spans[i].0)))
                .collect();
            let records: Vec<(ChunkId, Codec, usize, Vec<u8>)> = todo.iter().zip(encoded).map(|(&i, (c, e))| (ids[i], c, spans[i].1 - spans[i].0, e)).collect();
            // Unpublished records must be covered by the floor BEFORE they exist.
            if s.floor.is_none() {
                s.floor = Some(self.floors.register(self.segs.current_id()));
            }
            let locs = self.segs.append_batch(&records)?;
            s.probe_raw_new += records.iter().filter(|r| r.1 == Codec::Raw).map(|r| r.2 as u64).sum::<u64>();
            for (r, loc) in records.iter().zip(locs) {
                report.stored_bytes += (r.3.len() + crate::segment::HEADER_LEN) as u64;
                s.own.get_mut(&r.0).expect("pending record").0 = loc;
            }
        }
        let accepted = *w.ends.last().unwrap() as u64;
        s.cursor = w.off + accepted;
        s.since_checkpoint += accepted;
        s.probe_bytes += accepted;
        report.streamed_bytes += accepted;
        Ok(())
    }

    /// Publishes the valid prefix of the pending extents (see the module doc) as a logged,
    /// non-durable publish (`Op::Append`): a checkpoint, or with `final_` the final seal
    /// (everything, if nothing changed since the last read). No segment F_FULLFSYNC, no durable
    /// transaction, no `seal_gate`: only this file's writers wait (its inode gate), for one light
    /// transaction.
    fn stream_publish(&self, ino: u64, st: &Arc<HotState>, s: &mut Stream, final_: bool, report: &mut SealReport) -> Result<Published> {
        if s.extents.is_empty() {
            return Ok(Published::Nothing);
        }
        self.publish_stage(PublishStage::BeforeFlush)?;
        // W2: the records reach the segment fd before the log record that references them, so
        // a kill -9 that keeps the record keeps them too.
        self.segs.flush()?;
        self.publish_stage(PublishStage::BeforeLog)?;
        let base = s.base;
        let hot_stream = s.hot;
        let ring = s.src.ring().cloned();
        let out = {
            let _gate = self.inode_gate(ino).write().unwrap();
            if !self.hot_state_is(ino, st) {
                return Ok(Published::Gone);
            }
            let limit = s.cursor.min(st.low_water.load(SeqCst));
            let n = s.extents.partition_point(|e| e.0 + e.2 as u64 <= limit);
            if n == 0 {
                return Ok(Published::Nothing);
            }
            // The record must say exactly what the transaction does: the prefix is cut at a
            // vanished deduplicated-against chunk up front (the transaction refuses if one
            // vanishes in between — compaction does not wait for this gate).
            let k = self.rows_present(s, n)?;
            if k == 0 {
                self.after_publish(st, s, base, true, 0, report);
                return Ok(Published::Nothing);
            }
            let prefix = &s.extents[..k];
            let mut new_chunks = vec![];
            let mut seen = HashSet::new();
            for (_, id, _) in prefix {
                if let Some((loc, _)) = s.own.get(id) {
                    if seen.insert(*id) {
                        new_chunks.push((*id, *loc));
                    }
                }
            }
            let op = Op::Append { ino, hot: hot_stream, base, extents: prefix.iter().map(|e| (e.1, e.2)).collect(), new_chunks };
            let out = match self.append_impl(&op, true) {
                Ok(out) => out,
                Err(e) => match e.downcast_ref::<PublishRefused>() {
                    // A deduplicated-against chunk vanished just now: rewind to `base` so the
                    // next step re-ingests cleanly instead of retrying the stale extent list.
                    Some(r) if r.missing => {
                        let base = s.base;
                        s.rewind(base);
                        st.streamed_to.store(s.cursor, SeqCst);
                        s.refresh_floor();
                        return Ok(Published::Nothing);
                    }
                    Some(_) => return Ok(Published::Gone),
                    None => return Err(e),
                },
            };
            // (Under the gate: moves `stream_base`, which writers read.)
            self.after_publish(st, s, out.end, k < n, out.chunks_new, report);
            if let Some(ws) = &ring {
                self.ring_stage_hook(ring::RingStage::BeforeFree)?;
                // W4: the `Append` is logged — its bytes are in the segment fd — so their slots
                // can go: a kill -9 replays it, an OS crash takes the ring anyway.
                self.ring_published(ws, out.end, out.sealed);
            }
            if out.sealed {
                // No write is in flight (the gate): the next one finds the file sealed.
                self.forget_hot(ino);
                self.backoff_sealed(ino);
            }
            out
        };
        if out.sealed {
            report.sealed += 1;
            report.cow_sealed += !hot_stream as u64;
            report.sealed_bytes += out.end - base;
            // The hot/overlay file backs the state before this publish: it goes only once the
            // publish survives any crash. F_BARRIERFSYNC of the log (and first of the segments,
            // W3) orders the record and its records before the unlink — an unlink that reached
            // the disk implies they did; a kill -9 keeps the record anyway. (Not F_FULLFSYNC:
            // durability of the sealed state itself is not needed — the content is the same
            // either way — and a drive-cache flush per file stalls every other write; the
            // periodic checkpoint makes it durable.) A file staged in the ring never had one,
            // unless a drain wrote its leftover there.
            if self.hot_path(ino).exists() {
                self.j.sync_log(SyncMode::Barrier, false)?;
                self.apply_deferred_deletes(vec![(ino, self.hot_path(ino))]);
            }
            return Ok(Published::Sealed);
        }
        if !final_ {
            report.checkpoints += 1;
        }
        self.publish_stage(PublishStage::BeforePunch)?;
        if ring.is_none() {
            // The punch destroys the only other copy of the published bytes: only once no state
            // a crash can return to needs them. A kill -9 keeps the log record (and W2 its
            // records), an OS crash keeps it only once flushed: F_BARRIERFSYNC of the log (W3:
            // of the segments first) orders the record and its records before the punch — a
            // punch that reached the disk implies they did (see the module doc). (A file in the
            // ring has no plain bytes to punch.)
            self.j.sync_log(SyncMode::Barrier, false)?;
            self.punch_published(ino, s, out.end)?;
        }
        self.publish_stage(PublishStage::AfterPunch)?;
        Ok(Published::Partial(out.end))
    }

    /// B3, fsync of a file in the staging ring: what is staged is compressed and published up
    /// to its last cut (the stream's last chunk depends on bytes still to come), the rest is
    /// written into the hot/overlay file — the caller then fsyncs that file and the log (whose
    /// flush syncs the segments first, W3). No raw GiB reaches the disk; the stream continues
    /// (the leftover stays staged too, published by a later step).
    pub(crate) fn ring_drain(&self, ino: u64) -> Result<()> {
        let Some(ws) = self.ring_stream(ino) else { return Ok(()) };
        // The fsync waits for this ingest (and for a sealer pass holding the stream): burst pool.
        let _wait = self.ring_wait();
        let st = self.hot_state(ino);
        let mut slot = st.stream.lock().unwrap();
        if ws.st.lock().unwrap().detached {
            return Ok(());
        }
        let cfg = SealConfig::default();
        let mut report = SealReport::default();
        let r = (|| -> Result<bool> {
            let (_, p) = self.stream_run(ino, &st, &mut slot, &cfg, false, u64::MAX, &mut report)?;
            if matches!(p, Published::Gone | Published::Sealed) {
                return Ok(false);
            }
            if let Some(s) = slot.as_mut() {
                if let Published::Gone | Published::Sealed = self.stream_publish(ino, &st, s, false, &mut report)? {
                    return Ok(false);
                }
            }
            Ok(true)
        })();
        match r {
            Ok(true) => {}
            Ok(false) => {
                self.drop_stream(&st, &mut slot);
                return Ok(());
            }
            Err(e) => {
                self.drop_stream(&st, &mut slot);
                return Err(e);
            }
        }
        self.ring_stage_hook(ring::RingStage::MidDrain)?;
        let ring = self.ring().context("staging ring gone")?;
        let _pin = ws.reading.lock().unwrap();
        let w = ws.st.lock().unwrap();
        if w.detached || w.pieces.is_empty() {
            return Ok(());
        }
        let f = self.hot_fd(ino)?;
        for (&o, &(sl, l)) in &w.pieces {
            let (lo, hi) = (o.max(w.published), o + l as u64);
            if lo < hi {
                f.write_all_at(&ring.data(sl, l)[(lo - o) as usize..], lo)?;
            }
        }
        Ok(())
    }

    /// Test hook: fails here if `Store::stop_logged_publish_at(stage)` asked for it.
    pub(crate) fn publish_stage(&self, stage: PublishStage) -> Result<()> {
        if self.publish_stop.load(Relaxed) == stage as u8 {
            bail!("logged publish stopped at {stage:?} (test hook)");
        }
        Ok(())
    }

    /// Test hook: every logged streaming publish from now on stops at `stage` (None: never)
    /// with an error, leaving the store as a crash at that step would; the test then simulates
    /// the crash (`Store::simulate_kill9` / `simulate_crash` / `simulate_os_crash`).
    pub fn stop_logged_publish_at(&self, stage: Option<PublishStage>) {
        self.publish_stop.store(stage.map_or(0, |s| s as u8), Relaxed);
    }

    /// Length of the prefix of the first `n` pending extents whose deduplicated-against chunks
    /// still have rows (a garbage chunk compacted away since the stream looked it up ends it).
    fn rows_present(&self, s: &Stream, n: usize) -> Result<usize> {
        let tx = self.j.db.begin_read()?;
        let chunks = tx.open_table(CHUNKS)?;
        for (i, (_, id, _)) in s.extents[..n].iter().enumerate() {
            if !s.own.contains_key(id) && chunks.get(id)?.is_none() {
                return Ok(i);
            }
        }
        Ok(n)
    }

    /// Stream state after a publish of [s.base, end) (end == base: nothing), with the gate that
    /// excluded the file's writers still held (`stream_base` moves).
    fn after_publish(&self, st: &HotState, s: &mut Stream, end: u64, missing: bool, chunks_new: u64, report: &mut SealReport) {
        report.chunks_new += chunks_new;
        if end > s.base {
            let k = s.extents.partition_point(|e| e.0 < end);
            s.extents.drain(..k);
            // Records first used in the published prefix have rows now.
            s.own.retain(|_, (_, first)| *first >= end);
            // Records of dropped chunks are garbage from here on.
            s.dropped.clear();
            s.base = end;
            s.hot = false;
            st.stream_base.store(end, SeqCst);
            s.since_checkpoint = s.cursor - s.base;
        }
        if missing {
            // Re-ingest from the extent whose chunk vanished.
            let base = s.base;
            s.rewind(base);
            st.streamed_to.store(s.cursor, SeqCst);
        }
        s.refresh_floor();
    }

    /// The table half of a streaming publish (`Op::Append`, the module doc), inside the caller's
    /// write transaction: `extents` tile [base, end) of `ino`; `own(id)` is the location of a
    /// record the stream appended itself (it gets a chunk row unless the chunk has one already).
    /// Validated against the transaction's own view: the file must be in the state the stream
    /// was built for (hot, or copy-on-write with an overlay range containing `base`), and every
    /// deduplicated-against chunk must still have its row (garbage compaction may remove it
    /// meanwhile) — else `PublishRefused` and nothing changes: the logged record must describe
    /// exactly what the transaction did. `verify`: every record that gets a row is checked on
    /// disk first (replay after a crash that may have taken unsynced segment bytes but kept the
    /// log record).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_tables(&self, tx: &redb::WriteTransaction, ino: u64, hot_stream: bool, base: u64, extents: &[(u64, ChunkId, u32)], own: &dyn Fn(&ChunkId) -> Option<Loc>, verify: bool) -> Result<PublishOut> {
        let refused = |missing| Err(PublishRefused { missing }.into());
        let mut inodes = tx.open_table(INODES)?;
        let mut chunks = tx.open_table(CHUNKS)?;
        let mut ext = tx.open_table(EXTENTS)?;
        let mut hot = tx.open_table(HOT)?;
        let mut overlay = tx.open_table(OVERLAY)?;
        let Some(mut cur) = inodes.get(ino)?.map(|v| Inode::decode(v.value())).transpose()? else { return refused(false) };
        if cur.kind != Kind::File {
            return refused(false);
        }
        // The state the stream was built for.
        let range = if hot_stream {
            if !cur.hot || cur.cow || base != 0 {
                return refused(false);
            }
            None
        } else {
            if cur.hot || !cur.cow {
                return refused(false);
            }
            let r = match overlay.range((ino, 0)..=(ino, base))?.next_back() {
                Some(r) => {
                    let (k, v) = r?;
                    (k.value().1, v.value())
                }
                None => return refused(false),
            };
            if !(r.0 <= base && base < r.0 + r.1) {
                return refused(false);
            }
            Some(r)
        };
        // Chunk rows: own records get theirs; a deduplicated-against chunk must still have one.
        let mut chunks_new = 0;
        for (_, id, _) in extents {
            if let Some(loc) = own(id) {
                if chunks.get(id)?.is_none() {
                    if verify {
                        self.segs.verify_record(id, loc).with_context(|| format!("record of chunk {} for inode {ino} did not survive", hex(&id[..8])))?;
                    }
                    chunks.insert(id, &encode_chunk(loc, 0))?;
                    chunks_new += 1;
                }
            } else if chunks.get(id)?.is_none() {
                return refused(true);
            }
        }
        let k = extents.len();
        if k == 0 {
            return Ok(PublishOut { end: base, sealed: false, chunks_new, inode: cur });
        }
        let end = extents[k - 1].0 + extents[k - 1].2 as u64;
        let size = cur.size;
        if end > size {
            // Concurrent truncate shrank the file below the stream's window: benign race.
            return refused(false);
        }
        if let Some((rs, rl)) = range {
            if end > rs + rl {
                return refused(false);
            }
        }
        for (off, id, len) in &extents[..k] {
            let c = chunks.get(id)?.map(|v| *v.value()).context("extent references unknown chunk")?;
            let (loc, refs) = decode_chunk(&c);
            chunks.insert(id, &encode_chunk(loc, refs + 1))?;
            ext.insert((ino, *off), &encode_extent(id, *len))?;
        }
        let sealed;
        match range {
            None => {
                // Hot file: [0, end) sealed, [end, size) its overlay (the hot file, same offsets).
                cur.hot = false;
                sealed = end == size;
                if sealed {
                    hot.remove(ino)?;
                } else {
                    cur.cow = true;
                    hot.insert(ino, HOT_OVERLAY)?;
                    overlay.insert((ino, end), size - end)?;
                }
            }
            Some((rs, rl)) => {
                overlay.remove((ino, rs))?;
                if rs < base {
                    overlay.insert((ino, rs), base - rs)?;
                }
                if end < rs + rl {
                    overlay.insert((ino, end), rs + rl - end)?;
                }
                sealed = overlay.range((ino, 0)..=(ino, u64::MAX))?.next().is_none();
                if sealed {
                    cur.cow = false;
                    hot.remove(ino)?;
                }
            }
        }
        inodes.insert(ino, &cur.encode()[..])?;
        tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
        Ok(PublishOut { end, sealed, chunks_new, inode: cur })
    }

    /// F_PUNCHHOLEs the published prefix below `end` out of the overlay file (whole 4 KiB blocks),
    /// sparing every current overlay range. Called after the publishing commit returned.
    fn punch_published(&self, ino: u64, s: &mut Stream, end: u64) -> Result<()> {
        let to = end / 4096 * 4096;
        if to <= s.punched_to {
            return Ok(());
        }
        // Readers that loaded the pre-commit layout (hot, or a longer tail) retry.
        self.hot_unlinks.fetch_add(1, SeqCst);
        // Lock order: st.stream -> inode_gate -> stripe -> j.wlock.
        let _gate = self.inode_gate(ino).read().unwrap();
        let _stripe = self.stripe(ino).lock().unwrap();
        let from = s.punched_to;
        let mut keep = vec![];
        {
            let tx = self.j.db.begin_read()?;
            // Verify under the stripe lock that the inode still exists and is STILL copy-on-write
            // (not materialized back to hot by `ensure_hot_locked` or fully sealed since publish):
            // punching a hot file's data would silently zero live bytes!
            let Some(v) = tx.open_table(INODES)?.get(ino)? else {
                return Ok(());
            };
            let i = Inode::decode(v.value())?;
            if !i.cow || i.hot {
                return Ok(());
            }
            let ov = tx.open_table(OVERLAY)?;
            if let Some(r) = ov.range((ino, 0)..(ino, from))?.next_back() {
                let (k, v) = r?;
                keep.push((k.value().1, v.value()));
            }
            for r in ov.range((ino, from)..(ino, to))? {
                let (k, v) = r?;
                keep.push((k.value().1, v.value()));
            }
        }
        let mut pos = from;
        let mut gaps = vec![];
        for (o, l) in keep {
            if o + l <= pos {
                continue;
            }
            if o > pos {
                gaps.push((pos, o.min(to)));
            }
            pos = pos.max(o + l);
            if pos >= to {
                break;
            }
        }
        if pos < to {
            gaps.push((pos, to));
        }
        let Source::File(file) = &s.src else { return Ok(()) };
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&**file);
        for (lo, hi) in gaps {
            let (lo, hi) = (lo.div_ceil(4096) * 4096, hi / 4096 * 4096);
            if lo < hi {
                let arg = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: lo as libc::off_t, fp_length: (hi - lo) as libc::off_t };
                unsafe { libc::fcntl(fd, libc::F_PUNCHHOLE, &arg) };
            }
        }
        s.punched_to = to;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seq_ends(buf: &[u8], s: &Settings) -> Vec<usize> {
        fastcdc::v2020::FastCDC::new(buf, s.cdc_min as usize, s.cdc_avg as usize, s.cdc_max as usize).map(|c| c.offset + c.length).collect()
    }

    #[test]
    fn parallel_cdc_matches_one_sequential_pass() {
        let s = crate::profile::Profile::Balanced.settings();
        let cdc = Cdc::new(&s);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let random: Vec<u8> = (0..(21 << 20) + 12_345).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
        let text: Vec<u8> = (0..(19 << 20) + 777).map(|i| b"lorem ipsum dolor sit amet, 0123456789\n"[(i * 7 + i / 3) % 39]).collect();
        let zeros = vec![0u8; (17 << 20) + 5];
        let mut mixed = random[..9 << 20].to_vec();
        mixed.extend_from_slice(&zeros[..6 << 20]);
        mixed.extend_from_slice(&text[..9 << 20]);
        for (name, buf) in [("random", &random), ("text", &text), ("zeros", &zeros), ("mixed", &mixed)] {
            assert_eq!(cdc.ends(buf), seq_ends(buf, &s), "{name}");
            // and from an arbitrary cut point inward (how streaming windows start)
            let first = seq_ends(buf, &s)[3];
            let tail: Vec<usize> = seq_ends(&buf[first..], &s);
            assert_eq!(cdc.ends(&buf[first..]), tail, "{name} from a cut");
        }
    }

    /// Compressible text that does not repeat (a few distinct words in pseudo-random order).
    fn text(len: usize, seed: u64) -> Vec<u8> {
        let words: [&[u8]; 8] = [b"alpha ", b"beta ", b"gamma\n", b"delta ", b"{\"k\": 1} ", b"return x;\n", b"0x7f3a ", b"kraken "];
        let mut x = seed | 1;
        let mut out = Vec::with_capacity(len + 16);
        while out.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.extend_from_slice(words[(x & 7) as usize]);
        }
        out.truncate(len);
        out
    }

    /// An `Append` is applied exactly once: re-applying it to the state it produced is refused
    /// without a change (so a record seen twice can never count refcounts twice), and after a
    /// kill -9 the replay re-creates exactly that state (refcounts checked by fsck).
    #[test]
    fn a_logged_publish_applies_exactly_once() {
        use crate::meta::ROOT_INO;
        let dir = std::env::temp_dir().join(format!("kraken-append-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut settings = crate::profile::Profile::Balanced.settings();
        settings.codec = Codec::Zstd(1);
        settings.cache_bytes = 16 << 20;
        settings.threads = 4;
        let st = Store::create(&dir, settings.clone()).unwrap();
        st.set_commit_config(CommitConfig { interval: std::time::Duration::from_secs(3600), checkpoint: std::time::Duration::from_secs(3600), ..Default::default() });
        std::thread::sleep(std::time::Duration::from_millis(100));
        let data = text(48 << 20, 7);
        let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
        for (k, piece) in data.chunks(1 << 20).enumerate() {
            st.write_at(f, (k as u64) << 20, piece).unwrap();
        }
        let cfg = SealConfig { stream_min_bytes: 8 << 20, stream_lag_bytes: 1 << 20, checkpoint_bytes: 16 << 20, ..SealConfig::realtime() };
        let r = st.seal_pass(&cfg).unwrap();
        assert!(r.checkpoints >= 2 && r.failed.is_empty(), "{r:?}");
        assert!(st.stat(f).unwrap().cow, "a checkpoint made the file copy-on-write");
        let appends: Vec<Op> = st.j.read_log(0).unwrap().into_iter().map(|r| r.1).filter(|op| matches!(op, Op::Append { .. })).collect();
        assert_eq!(appends.len() as u64, r.checkpoints, "one logged Append per checkpoint");
        for op in &appends {
            let e = st.replay(op).unwrap_err();
            assert!(e.downcast_ref::<PublishRefused>().is_some_and(|r| !r.missing), "{e:#}");
        }
        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(st.read_file(f).unwrap() == data);
        st.simulate_kill9();
        let st = Store::open(&dir, settings).unwrap();
        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "after replay: {problems:?}");
        assert!(st.stat(f).unwrap().cow, "the replayed checkpoints are back");
        assert!(st.read_file(f).unwrap() == data);
        drop(st);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// C1 regression test: if a file transitions from `cow` back to `hot` (`ensure_hot_locked`)
    /// after a streaming checkpoint published `[0, end)` but BEFORE `punch_published` runs,
    /// `punch_published` must see `!i.cow || i.hot` under the stripe lock and skip `F_PUNCHHOLE`
    /// so live hot bytes are never silently zeroed.
    #[test]
    fn punch_published_does_not_zero_after_cow_to_hot_transition() {
        use crate::meta::ROOT_INO;
        let dir = std::env::temp_dir().join(format!("kraken-punch-c1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut settings = crate::profile::Profile::Balanced.settings();
        settings.codec = Codec::Zstd(1);
        settings.cache_bytes = 16 << 20;
        settings.threads = 2;
        let st = Store::create(&dir, settings).unwrap();
        st.set_commit_config(CommitConfig { interval: std::time::Duration::from_secs(3600), checkpoint: std::time::Duration::from_secs(3600), ..Default::default() });
        std::thread::sleep(std::time::Duration::from_millis(50));

        let data = text(8 << 20, 42);
        let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
        for (k, piece) in data.chunks(1 << 20).enumerate() {
            st.write_at(f, (k as u64) << 20, piece).unwrap();
        }
        let cfg = SealConfig { stream_min_bytes: 2 << 20, stream_lag_bytes: 1 << 20, checkpoint_bytes: 4 << 20, ..SealConfig::realtime() };
        let r = st.seal_pass(&cfg).unwrap();
        assert!(r.checkpoints >= 1 && r.failed.is_empty(), "{r:?}");
        assert!(st.stat(f).unwrap().cow, "checkpoint made the file copy-on-write");

        // Transition cow -> hot (materializing all extents back into hot/<f>).
        {
            let _s = st.stripe(f).lock().unwrap();
            st.ensure_hot_locked(f, u64::MAX).unwrap();
        }
        let after = st.stat(f).unwrap();
        assert!(after.hot && !after.cow);

        // Now invoke `punch_published` as if a pre-transition checkpoint arrived late with a
        // fresh `Stream` pointing at the same hot file and `punched_to = 0`.
        let hot_file = std::fs::OpenOptions::new().read(true).write(true).open(st.hot_path(f)).unwrap();
        let mut stale_stream = Stream {
            hot: false,
            base: 4 << 20,
            cursor: 4 << 20,
            stable_to: 4 << 20,
            extents: vec![],
            own: HashMap::new(),
            dropped: HashMap::new(),
            floor: None,
            since_checkpoint: 0,
            punched_to: 0,
            src: Source::File(Arc::new(hot_file)),
            probe_bytes: 0,
            probe_raw_new: 0,
            idle_until: 0,
            audio: None,
        };
        st.punch_published(f, &mut stale_stream, 4 << 20).unwrap();
        assert_eq!(stale_stream.punched_to, 0, "must abort punch when file is hot");
        assert!(st.read_file(f).unwrap() == data, "live hot bytes must not be zeroed");

        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "fsck: {problems:?}");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test: truncating a streaming hot file to size 0 (`setattr(size=Some(0))`) must
    /// truncate `hot/<ino>` in place instead of unlinking it. Otherwise the active `Stream` keeps
    /// reading EOF/zeros from the unlinked fd while subsequent writes land in a new `hot/<ino>`,
    /// causing `seal_pass` to seal all zeros and delete the new data.
    #[test]
    fn truncate_zero_with_active_stream_preserves_subsequent_writes() {
        use crate::meta::ROOT_INO;
        let dir = std::env::temp_dir().join(format!("kraken-trunc0-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut settings = crate::profile::Profile::Balanced.settings();
        settings.codec = Codec::Zstd(1);
        settings.cache_bytes = 16 << 20;
        settings.threads = 2;
        let st = Store::create(&dir, settings).unwrap();

        // Create a hot file > 16 KiB (2 MiB so `stream_advance` both opens `Source::File(fd_A)`
        // and chunks past `MIN_STEP`).
        let (f, _) = st.create_file(ROOT_INO, b"streamed.bin", 0o644, true).unwrap();
        let initial = text(2 << 20, 11);
        st.write_at(f, 0, &initial).unwrap();

        let cfg = SealConfig {
            seal_after: std::time::Duration::ZERO,
            stream_min_bytes: 16 << 10,
            stream_lag_bytes: 0,
            checkpoint_bytes: 16 << 20,
            ..SealConfig::realtime()
        };
        let hs = st.hot_state(f);
        let mut report = SealReport::default();
        st.stream_advance(f, &hs, &cfg, 1 << 20, &mut report).unwrap();
        assert!(hs.stream.lock().unwrap().is_some(), "stream must hold Source::File(fd_A)");
        assert!(hs.streamed_to.load(SeqCst) > 0, "stream must have advanced past 0");

        // Truncate to 0 while the stream holds fd_A open, then write fresh non-zero bytes (> 64 KiB).
        st.setattr(f, SetAttr { size: Some(0), ..Default::default() }).unwrap();
        let fresh: Vec<u8> = (0usize..(256 << 10)).map(|i| ((i.wrapping_mul(37).wrapping_add(13)) % 251) as u8 + 1).collect();
        assert!(fresh.iter().all(|&b| b != 0));
        st.write_at(f, 0, &fresh).unwrap();

        // Seal until the file is fully sealed.
        for _ in 0..10 {
            let r = st.seal_pass(&cfg).unwrap();
            assert!(r.failed.is_empty(), "{r:?}");
            let cur = st.stat(f).unwrap();
            if !cur.hot && !cur.cow {
                break;
            }
        }
        let sealed = st.stat(f).unwrap();
        assert!(!sealed.hot && !sealed.cow, "expected file to be sealed: {sealed:?}");
        assert_eq!(sealed.size, fresh.len() as u64);

        // Verify `read_at` returns the exact fresh non-zero bytes, NOT zeros.
        let mut got = vec![0u8; fresh.len()];
        let mut off = 0usize;
        while off < got.len() {
            let n = st.read_at(f, off as u64, &mut got[off..]).unwrap();
            assert!(n > 0, "unexpected EOF at {off}");
            off += n;
        }
        assert_eq!(got, fresh, "sealed data must match fresh non-zero writes, not zeros");

        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "fsck: {problems:?}");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
