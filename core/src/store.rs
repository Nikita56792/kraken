//! The storage engine: content-defined chunking, global dedup, per-chunk compression,
//! verified reads with a decompressed-chunk cache, parallel whole-file reads — and a writable
//! hybrid namespace on top ("write natively, compress later", docs/VOLUME-DESIGN.md §3):
//!
//! * an inode is either SEALED (extents into the chunk store, or inline data) or HOT (its data
//!   is an ordinary sparse file `<store>/hot/<ino>` on APFS). New files are hot from creation;
//!   the first write to a small sealed file materializes it into a hot file, a write to a large
//!   one (≥ `COW_MIN`) only flips the touched chunk-aligned range into a sparse hot OVERLAY of
//!   the still-sealed inode (`Inode::cow`, range copy-on-write; `mutate.rs`);
//! * the sealer (`seal.rs`) imports hot files that stopped changing through the same
//!   CDC → BLAKE3 → dedup → zstd pipeline as `import_tree` and flips them back to sealed;
//! * namespace mutations are group-committed (`journal.rs`).

mod appledouble;
mod compact;
pub mod ioprof;
mod journal;
mod media;
mod mutate;
pub mod parity;
mod ring;
mod seal;
pub mod space;
mod usage;
mod stream;

pub use appledouble::{parse_appledouble, AbsorbStats, APPLEDOUBLE_CLEAN, FOREIGN_APPLEDOUBLE, MAX_ABSORB_BYTES, XATTR_FINDERINFO, XATTR_RESOURCEFORK};
pub use compact::{CompactPolicy, CompactReport, SegmentUsage};
pub use compact::{RecompressPolicy, RecompressReport};
pub use usage::{Usage, UsageEntry, UsageMap};
pub use journal::{CloneAttr, CommitConfig, CommitStats, Op, SetAttr, SmallBody, SyncMode};
pub(crate) use journal::sync_fd;
pub use mutate::{CloneOutcome, FsError};
pub use parity::{LostChunk, MediaReport, ParityBuildReport, ParityConfig, ParityStatus, ScrubReport};
pub use seal::{SealConfig, SealReport};
#[doc(hidden)]
pub use stream::PublishStage;
#[doc(hidden)]
pub use ring::{ring_shm_name, RingStage};
pub use media::{ConvertOutcome, JxlEstimate, MediaScan, JXL_EFFORT, JXL_MAX_BYTES, JXL_MIN_BYTES, RESTORE_CACHE_BYTES};

use crate::codec::{self, Codec};
use crate::meta::*;
use crate::profile::Settings;
use crate::segment::{ChunkId, Loc, Segments};
use anyhow::{bail, ensure, Context, Result};
use journal::Journal;
use rayon::prelude::*;
use redb::{Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

#[derive(Clone)]
struct ChunkWeighter;
impl quick_cache::Weighter<ChunkId, Arc<[u8]>> for ChunkWeighter {
    fn weight(&self, _: &ChunkId, v: &Arc<[u8]>) -> u64 {
        v.len() as u64 + 64
    }
}
type ChunkCache = quick_cache::sync::Cache<ChunkId, Arc<[u8]>, ChunkWeighter>;

/// Layouts are weighed by what they hold (a 26 GB file's extent list is ~25 MB), not counted:
/// a cache of 65 536 layouts filled with large files held gigabytes.
#[derive(Clone)]
struct LayoutWeighter;
impl quick_cache::Weighter<u64, Arc<Layout>> for LayoutWeighter {
    fn weight(&self, _: &u64, l: &Arc<Layout>) -> u64 {
        // (offset, chunk id, location) ≈ 64 bytes an extent.
        128 + l.extents.len() as u64 * 64 + l.inline.as_ref().map_or(0, |v| v.len() as u64) + l.overlay.len() as u64 * 16
    }
}
/// Bytes of layouts kept (see `LayoutWeighter`), in `LAYOUT_SHARDS` equal shards.
const LAYOUT_CACHE_BYTES: u64 = 64 << 20;
const LAYOUT_SHARDS: usize = 8;
/// Layouts heavier than this (files of several GB) — which a shard would refuse — are kept
/// apart, the `LAYOUT_BIG` most recently used: every READ of a file needs its layout.
const LAYOUT_BIG_WEIGHT: u64 = LAYOUT_CACHE_BYTES / LAYOUT_SHARDS as u64 / 2;
const LAYOUT_BIG: usize = 4;

/// Sealed layouts by inode: a byte-bounded cache plus a few very large ones.
struct LayoutCache {
    small: quick_cache::sync::Cache<u64, Arc<Layout>, LayoutWeighter>,
    big: Mutex<std::collections::VecDeque<(u64, Arc<Layout>)>>,
}

impl LayoutCache {
    fn new() -> Self {
        let opts = quick_cache::OptionsBuilder::new().estimated_items_capacity(16384).weight_capacity(LAYOUT_CACHE_BYTES).shards(LAYOUT_SHARDS).build().expect("layout cache options");
        LayoutCache { small: quick_cache::sync::Cache::with_options(opts, LayoutWeighter, Default::default(), Default::default()), big: Mutex::new(Default::default()) }
    }

    fn get(&self, ino: &u64) -> Option<Arc<Layout>> {
        if let Some(l) = self.small.get(ino) {
            return Some(l);
        }
        let mut big = self.big.lock().unwrap();
        let i = big.iter().position(|e| e.0 == *ino)?;
        let e = big.remove(i)?;
        big.push_front(e.clone());
        Some(e.1)
    }

    fn insert(&self, ino: u64, l: Arc<Layout>) {
        let mut big = self.big.lock().unwrap();
        big.retain(|e| e.0 != ino);
        if quick_cache::Weighter::weight(&LayoutWeighter, &ino, &l) > LAYOUT_BIG_WEIGHT {
            self.small.remove(&ino);
            big.push_front((ino, l));
            big.truncate(LAYOUT_BIG);
        } else {
            self.small.insert(ino, l);
        }
    }

    fn remove(&self, ino: &u64) {
        self.small.remove(ino);
        self.big.lock().unwrap().retain(|e| e.0 != *ino);
    }

    fn clear(&self) {
        self.small.clear();
        self.big.lock().unwrap().clear();
    }
}
/// Entries of the name and inode caches (~100 bytes each), scaled with host RAM for
/// multi-million small-file stores (cleared on idle / memory pressure via `release_memory`).
fn meta_cache_entries() -> usize {
    let ram = crate::profile::hardware().ram_bytes;
    if ram >= 24 << 30 {
        1 << 20
    } else if ram >= 16 << 30 {
        1 << 19
    } else {
        1 << 18
    }
}

/// Owned key for `dentry_cache` and `neg_dentry_cache`, paired with `DentryRef` via
/// `quick_cache::Equivalent` so cache lookups never allocate a `Vec<u8>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DentryKey(pub(crate) u64, pub(crate) Vec<u8>);

impl std::hash::Hash for DentryKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.as_slice().hash(state);
    }
}

pub(crate) struct DentryRef<'a>(pub(crate) u64, pub(crate) &'a [u8]);

impl std::hash::Hash for DentryRef<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.hash(state);
    }
}

impl quick_cache::Equivalent<DentryKey> for DentryRef<'_> {
    fn equivalent(&self, key: &DentryKey) -> bool {
        self.0 == key.0 && self.1 == key.1.as_slice()
    }
}

/// Owned key for `xattr_cache`, paired with `XattrRef` for zero-allocation lookups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct XattrKey(pub(crate) u64, pub(crate) String);

impl std::hash::Hash for XattrKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.as_str().hash(state);
    }
}

pub(crate) struct XattrRef<'a>(pub(crate) u64, pub(crate) &'a str);

impl std::hash::Hash for XattrRef<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.hash(state);
    }
}

impl quick_cache::Equivalent<XattrKey> for XattrRef<'_> {
    fn equivalent(&self, key: &XattrKey) -> bool {
        self.0 == key.0 && self.1 == key.1.as_str()
    }
}

const XATTR_CACHE_ENTRIES: usize = 256 << 10;
const XATTR_LIST_CACHE_ENTRIES: usize = 64 << 10;
pub(crate) const XATTR_CACHE_MAX_VALUE: usize = 4096;
const READAHEAD_MAX_ENTRIES: usize = 16_384;

/// Result of `Store::compact_db`: bytes of `kraken.redb` before/after in-place B-tree compaction.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CompactDbReport {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub compacted: bool,
}

/// redb's page cache, scaled with host RAM so multi-million small-file B-trees stay resident.
fn db_cache_bytes() -> usize {
    let ram = crate::profile::hardware().ram_bytes;
    if ram >= 24 << 30 {
        512 << 20
    } else if ram >= 16 << 30 {
        256 << 20
    } else {
        128 << 20
    }
}

/// Returns memory malloc keeps after frees (freed pages it holds for reuse) to macOS; the bytes
/// released. Used after caches were emptied.
pub fn relieve_malloc() -> usize {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: usize) -> usize;
    }
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) }
}

/// In-memory state of one hot (or copy-on-write) inode (not persisted; rebuilt lazily after open).
pub(crate) struct HotState {
    /// Bumped after every data/size change; the sealer aborts if it moved during a seal.
    generation: AtomicU64,
    /// Written since the last fsync of the hot file.
    dirty: std::sync::atomic::AtomicBool,
    /// Milliseconds since the store was opened at the last data change.
    last_write_ms: AtomicU64,
    /// `generation` at which the sealer declined this file (u64::MAX = never).
    declined_generation: AtomicU64,
    /// Lowest offset changed (written, or cut/grown by a truncate) since the streaming ingest last
    /// looked, clipped up to `stream_base` (u64::MAX = nothing). Set AFTER the data change
    /// (`note_write`), swapped to u64::MAX by the ingest BEFORE it reads (stream.rs).
    low_water: AtomicU64,
    /// Start of the streamed range: 0 for a hot file, the start of the streaming tail (the last
    /// checkpoint) of a copy-on-write file. Changes wholly below it are other overlay ranges and
    /// do not concern the stream. Only moved with `seal_gate` or the inode's gate
    /// (`inode_gates`) held exclusively: writers read it holding both shared.
    stream_base: AtomicU64,
    /// End of the chunked (streamed) prefix, for `ingest_backlog` (0 = no stream).
    streamed_to: AtomicU64,
    /// Milliseconds since open of the last `notify_commit` (0 = none since open).
    commit_ms: AtomicU64,
    /// `generation` at the last `notify_commit` (u64::MAX = none): the commit shortcut holds only
    /// while no write followed it (a millisecond clock cannot order a write and a commit that land
    /// in the same millisecond).
    commit_gen: AtomicU64,
    /// Growth mark at which the next write wakes the sealer (one wake-up per stream window of
    /// growth instead of one per WRITE).
    wake_at: AtomicU64,
    /// Streaming ingest state (stream.rs). Only the sealer (`seal_pass_lock`) touches it.
    stream: Mutex<Option<stream::Stream>>,
}

impl HotState {
    fn new(now_ms: u64) -> Self {
        HotState {
            generation: AtomicU64::new(0),
            dirty: std::sync::atomic::AtomicBool::new(true),
            last_write_ms: AtomicU64::new(now_ms),
            declined_generation: AtomicU64::new(u64::MAX),
            low_water: AtomicU64::new(u64::MAX),
            stream_base: AtomicU64::new(0),
            streamed_to: AtomicU64::new(0),
            commit_ms: AtomicU64::new(0),
            commit_gen: AtomicU64::new(u64::MAX),
            wake_at: AtomicU64::new(0),
            stream: Mutex::new(None),
        }
    }
}

/// Settings that follow `set_live_profile` (the codec new chunks are written with, the worker
/// pool ingest and reads run on, the chunk-cache budget), swapped as one value.
struct Live {
    settings: Settings,
    pool: Arc<rayon::ThreadPool>,
}

/// Wake-up channel of the sealer loops (`wait_for_work`).
#[derive(Default)]
struct WorkSignal {
    pending: Mutex<bool>,
    cv: std::sync::Condvar,
}

/// Adaptive seal back-off of one file (see `SealConfig::seal_after`): files rewritten right
/// after being sealed (databases, logs) wait longer before the next seal.
#[derive(Clone, Copy, Default)]
struct Backoff {
    /// Quiescence multiplier exponent (seal_after << level, at most 60 s).
    level: u32,
    /// When the file was last fully sealed (ms since open).
    sealed_at_ms: u64,
    /// When a rewrite last came within `BACKOFF_WINDOW_MS` of a seal.
    last_hit_ms: u64,
}

const BACKOFF_WINDOW_MS: u64 = 10_000;
const BACKOFF_RESET_MS: u64 = 600_000;
const BACKOFF_MAX_MS: u64 = 60_000;

/// Owning handle: the engine proper is `StoreInner` (reachable through `Deref`), shared with
/// the background committer and sealer threads. Dropping the handle stops those threads,
/// persists all metadata and finishes pending hot-file deletions (a clean shutdown).
pub struct Store {
    inner: Arc<StoreInner>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl std::ops::Deref for Store {
    type Target = StoreInner;
    fn deref(&self) -> &StoreInner {
        &self.inner
    }
}

impl Store {
    pub fn create(root: &Path, settings: Settings) -> Result<Self> {
        StoreInner::create(root, settings).map(Self::wrap)
    }

    pub fn open(root: &Path, settings: Settings) -> Result<Self> {
        StoreInner::open(root, settings).map(Self::wrap)
    }

    fn wrap(inner: StoreInner) -> Self {
        let inner = Arc::new(inner);
        let store = Self { inner: inner.clone(), threads: Mutex::new(vec![]) };
        let h = std::thread::Builder::new().name("kraken-commit".into()).spawn(move || inner.committer_loop()).expect("spawn committer");
        *store.j.committer.lock().unwrap() = Some(h.thread().clone());
        store.threads.lock().unwrap().push(h);
        store
    }

    /// Starts the background sealer (see `SealConfig`).
    pub fn start_sealer(&self, cfg: SealConfig) {
        let inner = self.inner.clone();
        let h = std::thread::Builder::new().name("kraken-seal".into()).spawn(move || inner.sealer_loop(cfg)).expect("spawn sealer");
        self.threads.lock().unwrap().push(h);
    }

    /// Starts background compaction: every `interval`, if garbage + unindexed segment bytes
    /// (per the cached space accounting) reach `min_reclaimable`, runs `compact(policy)`.
    pub fn start_compactor(&self, policy: CompactPolicy, interval: std::time::Duration, min_reclaimable: u64) {
        let inner = self.inner.clone();
        let h = std::thread::Builder::new().name("kraken-compact".into()).spawn(move || {
            let mut last = Instant::now();
            while !inner.j.shutdown.load(SeqCst) {
                std::thread::park_timeout(std::time::Duration::from_secs(1).min(interval));
                if inner.j.shutdown.load(SeqCst) || last.elapsed() < interval {
                    continue;
                }
                last = Instant::now();
                let Ok(st) = inner.stats_fast() else { continue };
                if st.garbage_bytes + st.unindexed_bytes < min_reclaimable {
                    continue;
                }
                let t0 = Instant::now();
                match inner.compact(&policy) {
                    Ok(r) if r.segments_compacted > 0 || !r.skipped.is_empty() => eprintln!(
                        "kraken: compaction: {} segment(s), {} records copied ({:.3} GB), {} garbage records dropped, {:.3} GB reclaimed, {} group(s) skipped, {:.1}s",
                        r.segments_compacted, r.records_copied, r.bytes_copied as f64 / 1e9, r.garbage_records_dropped, r.bytes_reclaimed() as f64 / 1e9, r.skipped.len(), t0.elapsed().as_secs_f64()
                    ),
                    Ok(_) => {}
                    Err(e) => eprintln!("kraken: compaction failed in {}: {e:#}", inner.root.display()),
                }
            }
        }).expect("spawn compactor");
        self.threads.lock().unwrap().push(h);
    }

    /// Test hook: tears the store down as if the process had died — nothing written after the
    /// last durable commit reaches the metadata file, the intent log loses its unsynced tail,
    /// the segment writer's buffer is lost, no hot file is deleted, no final sync.
    pub fn simulate_crash(self) {
        self.j.crash(false);
        self.crash_rest(false, false);
    }

    /// Registers for the kernel's memory-pressure notifications: on WARN or CRITICAL every cache
    /// of the store is released (`release_memory`) so the engine never competes with a game or
    /// ML job for RAM. Cheap to lose: everything in them can be re-read and re-decoded. Returns
    /// false if the chunk cache is disabled.
    pub fn watch_memory_pressure(&self) -> bool {
        let Some(_) = &self.cache else { return false };
        // `release_memory` clears the chunk cache along with layouts, names, inodes, media cache,
        // staging-ring pages and pooled buffers (once, without keeping a strong cache ref alive).
        let inner = Arc::downgrade(&self.inner);
        memory_pressure::watch(Box::new(move || {
            if let Some(s) = inner.upgrade() {
                s.release_memory();
            }
        }));
        true
    }

    /// Test hook: a kill -9 — as `simulate_crash`, but the intent log keeps every record written
    /// to it (the page cache outlives the process); only in-process state is lost (redb's
    /// non-durable commits, the segment writer's buffer).
    pub fn simulate_kill9(self) {
        self.j.crash(true);
        self.crash_rest(false, true);
    }

    /// Test hook: an OS crash / power loss as far as the engine's own files go — as
    /// `simulate_crash`, and the open segment is cut back to its last synced length (bytes
    /// pushed into its fd but never synced are gone). Rotated segments count as synced (their
    /// barrier); hot files keep what was written (their unsynced loss is the client's
    /// unstable-write contract, reconciled by `recover_hot`).
    pub fn simulate_os_crash(self) {
        self.j.crash(false);
        self.crash_rest(true, false);
    }

    /// `keep_ring`: the staging ring outlives the process (kill -9), not the kernel.
    fn crash_rest(self, os: bool, keep_ring: bool) {
        // Threads first: a sealer mid-append must not recreate a writer after the cut.
        self.stop_threads();
        self.segs.crash(os);
        if let Some(r) = self.inner.ring.write().unwrap().take() {
            if !keep_ring {
                r.unlink();
            }
        }
        drop(self);
    }

    /// Clean shutdown without dropping the handle (e.g. from a signal handler while other
    /// threads still hold references): stops the background threads, checkpoints everything,
    /// finishes pending hot-file deletions and clears the open marker. Idempotent; the store
    /// must not be mutated afterwards.
    pub fn shutdown(&self) -> Result<()> {
        self.stop_threads();
        self.inner.ring_shutdown();
        self.inner.seal_open_segment()?;
        self.inner.checkpoint()?;
        // Close redb now: the process may end with exit() while the store is still referenced,
        // and only a closed database opens again without a full repair (see `journal::Db`).
        self.inner.j.db.close();
        let _ = std::fs::remove_file(self.root.join("kraken.open"));
        Ok(())
    }

    fn stop_threads(&self) {
        self.j.shutdown.store(true, SeqCst);
        self.inner.signal_work();
        let threads: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for h in &threads {
            h.thread().unpark();
        }
        for h in threads {
            let _ = h.join();
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.stop_threads();
        if !self.j.crashed() {
            // Clean shutdown: files still in the staging ring go into their hot files, seal the
            // open segment (its parity sidecar is written now), persist everything and finish
            // pending hot-file deletions.
            self.inner.ring_shutdown();
            let _ = self.inner.seal_open_segment();
            if self.inner.checkpoint().is_ok() {
                let _ = std::fs::remove_file(self.root.join("kraken.open"));
            }
        }
    }
}

pub struct StoreInner {
    pub root: PathBuf,
    j: Arc<Journal>,
    segs: Arc<Segments>,
    /// Decoded-chunk cache; its budget follows the live profile (`set_capacity`, in place, so the
    /// memory-pressure watcher keeps pointing at it).
    cache: Option<Arc<ChunkCache>>,
    /// The settings the store was opened with. The codec, worker pool and cache budget in effect
    /// NOW follow `set_live_profile`: see `live_settings()`.
    pub settings: Settings,
    live: RwLock<Live>,
    /// Worker pools built so far, by (threads, QoS): switching profiles back and forth reuses them.
    pools: Mutex<Vec<((usize, u32), Arc<rayon::ThreadPool>)>>,
    /// Sealer wake-ups (writes past a stream window, commits, unlinks of streamed files).
    work: WorkSignal,
    /// Earliest moment (ms since open) a hot file becomes eligible for its final seal, as far as
    /// the last seal pass and later commits know (u64::MAX = none): `wait_for_work` sleeps until then.
    next_deadline_ms: AtomicU64,
    /// When (ms since open) the last final-seal batch was published (`SealConfig::batch_interval`).
    last_batch_ms: AtomicU64,
    /// From the last `seal_pass` config: stream threshold (write wake-ups) and commit grace.
    stream_min_bytes: AtomicU64,
    commit_grace_ms: AtomicU64,
    /// Lowest segment ids holding records of streaming ingests that are not published yet.
    floors: Arc<stream::FloorRegistry>,
    backoff: Mutex<HashMap<u64, Backoff>>,
    /// One seal pass at a time (the sealer thread, `kraken seal`, tests): a file's stream is
    /// advanced by one pass only.
    seal_pass_lock: Mutex<()>,
    /// inode → (expected next offset, readahead window, prefetched up to)
    readahead: Mutex<HashMap<u64, (u64, u64, u64)>>,
    /// Background prefetch tasks in flight (bounded so a fast reader cannot pile them up).
    prefetch_inflight: Arc<std::sync::atomic::AtomicUsize>,
    /// (parent, name) → child: the dentry cache a filesystem front-end needs (metadata ops
    /// are the dominant cost across a user-space bridge). Kept exact under mutation, see
    /// `cache_put`.
    dentry_cache: quick_cache::sync::Cache<DentryKey, u64>,
    /// (parent, fold_name(name)) → (): bounded negative dentry cache for ENOENT misses;
    /// keyed by the folded name so case/normalization-insensitive creates always invalidate it.
    neg_dentry_cache: quick_cache::sync::Cache<DentryKey, ()>,
    inode_cache: quick_cache::sync::Cache<u64, Inode>,
    /// (inode, xattr name) → Some(small value <= 4 KiB) or None (ENOATTR); slashes repeated
    /// macOS `getxattr` lookups (99%+ ENOATTR) without touching redb.
    xattr_cache: quick_cache::sync::Cache<XattrKey, Option<Arc<[u8]>>>,
    /// inode → full xattr list (when small / empty); answers both `listxattr` and `getxattr`.
    xattr_list_cache: quick_cache::sync::Cache<u64, Arc<Vec<(String, Vec<u8>)>>>,
    /// inode → file layout (inline data or extent list) of SEALED files. Lets a filesystem
    /// front-end serve every read without touching the metadata DB.
    layout_cache: LayoutCache,
    /// `stats()` walks every inode and chunk (~2 ms for 10 000 files, 0.7 s for 2 million); libc
    /// `opendir()` calls `fstatfs()` for every directory, so front-ends answer statfs from
    /// `statfs_fast()` (O(1)) or a cached copy (`stats_cached`).
    /// ((last computed, value, exact_disk_stats), dirty). Under a mutation storm a dirty value
    /// younger than `STATS_TTL` is still served to `stats_fast()`. `exact_disk_stats` keeps
    /// `stats_fast()` from poisoning `stats()`.
    stats_cache: Mutex<(Option<(Instant, Stats, bool)>, bool)>,
    /// Single-flight lock so concurrent `stats*()` callers never stampede into parallel 5-table scans.
    stats_flight: Mutex<()>,
    /// Test hook: runs once in a scrub right after its snapshot (`test_after_scrub_snapshot`).
    scrub_hook: Mutex<Option<Box<dyn FnOnce(&StoreInner) + Send>>>,
    /// Cache consistency under mutation: a mutation bumps `epoch` and rewrites its cache entries
    /// while holding `cache_lock` for writing; a reader that missed the cache records `epoch`
    /// before its read transaction and inserts the result (holding the read lock) only if the
    /// epoch did not move — so a value read before a mutation can never overwrite its update.
    epoch: AtomicU64,
    /// Bumped only when directory entries change (used to cache `audio_chunk_hints` across
    /// idle recompression passes without scanning millions of dirents per segment).
    ns_epoch: AtomicU64,
    cache_lock: RwLock<()>,
    next_ino: AtomicU64,
    next_ino_persisted: AtomicU64,
    /// Held shared by every data mutation of a hot file; held exclusively by the sealer while it
    /// publishes durably (checks write generations and flips inodes to sealed).
    seal_gate: RwLock<()>,
    /// The per-inode (striped) analog of `seal_gate`: held shared by every data mutation
    /// (`write_at`, a size change) for its whole duration, inside `seal_gate`; held exclusively
    /// by a logged streaming publish of that inode (stream.rs), which thereby excludes every
    /// write to the file it publishes — and only those.
    inode_gates: Vec<RwLock<()>>,
    /// Unique suffix for hot files renamed aside to be deleted outside `seal_gate` (`trash_hot`).
    trash_seq: AtomicU64,
    /// Test hook: a logged streaming publish stops at this `PublishStage` (0 = never).
    publish_stop: std::sync::atomic::AtomicU8,
    /// Test hook: staging stops at this `RingStage` (0 = never).
    ring_stop: std::sync::atomic::AtomicU8,
    /// Staging ring (ring.rs; None: staging off) and the files attached to it.
    ring: RwLock<Option<Arc<ring::Ring>>>,
    ring_streams: Mutex<HashMap<u64, Arc<ring::WriteStream>>>,
    /// (ms since open of the last look, verdict) of the free-space check before attaching.
    ring_space: Mutex<(u64, bool)>,
    /// Free-space floors, the space reserve (space.rs).
    pub(crate) space: Arc<space::Space>,
    /// Writers blocked on the ring right now (an fsync drain, back-pressure in `write_at`): while
    /// any, ring ingest runs on the burst pool (`ingest_pool`).
    ring_waiters: AtomicU64,
    /// Diagnostics / tests: ingest steps run on the burst pool, and the thread count of the pool
    /// the last streaming ingest step ran on.
    burst_steps: AtomicU64,
    last_ingest_threads: AtomicU64,
    /// Per-inode (striped) lock for sealed→hot materialization and hot-file deletion.
    stripes: Vec<Mutex<()>>,
    hot: Vec<Mutex<HashMap<u64, Arc<HotState>>>>,
    /// Open hot files (bounded). Only paths proven live insert here (see mutate.rs).
    hot_fds: quick_cache::sync::Cache<u64, Arc<File>>,
    /// Serializes chunk-writing pipelines (import, seal) so that two never write the same new
    /// chunk concurrently.
    ingest_lock: Mutex<()>,
    opened_at: Instant,
    /// Held while hot-file deletions are taken from the journal and applied, so that `sync()`
    /// returns only after every deletion made eligible so far has happened.
    delete_lock: Mutex<()>,
    /// EXCLUSIVE-create verifiers of recent creates: (parent, name) → (verifier, inode).
    excl_verfs: Mutex<HashMap<(u64, Vec<u8>), (u64, u64)>>,
    /// Bumped (after the metadata change is visible, before the unlink) whenever a hot file or
    /// overlay of a still-existing inode may be deleted. A reader that served hot/overlay bytes
    /// with a layout loaded before a bump retries: the path may meanwhile name a NEW sparse
    /// overlay whose holes would read as zeros where the old layout expects data.
    hot_unlinks: AtomicU64,
    /// Bumped by `rebuild_chunk_index` (chunk rows may point anywhere afterwards): a compaction
    /// planned before it aborts.
    index_gen: AtomicU64,
    /// JPEG XL restore cache, per-inode conversion locks, media rows (store/media.rs).
    media: media::MediaState,
}

/// See `StoreInner::ring_wait`.
pub(crate) struct RingWait<'a>(&'a AtomicU64);

impl Drop for RingWait<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

/// Everything needed to serve reads of one file.
pub struct Layout {
    pub size: u64,
    pub inline: Option<Vec<u8>>,
    /// (logical offset, chunk id, location), sorted by offset; contiguous except for the
    /// `overlay` ranges of a copy-on-write file, which have no extents. A cached layout updated
    /// in place by a copy-on-write mutation may still list extents INSIDE overlay ranges (they
    /// are never read: overlay ranges take precedence); a layout loaded from the database never
    /// does. Shared so that such an update does not copy the list.
    pub extents: Arc<Vec<(u64, ChunkId, Loc)>>,
    /// Data lives in the hot tier; read it with `read_at` (never cached).
    pub hot: bool,
    /// Copy-on-write file: (offset, length) ranges served from the hot overlay `<store>/hot/<ino>`
    /// (sorted, disjoint); every other byte comes from `extents`.
    pub overlay: Vec<(u64, u64)>,
    /// Extents stored uncompressed (`Codec::Raw`: stored_len == raw_len). Such records are
    /// served with one pread + verify + copy, bypassing readahead and the chunk cache.
    pub raw_extents: usize,
}

fn is_raw(loc: &Loc) -> bool {
    loc.stored_len == loc.raw_len
}

impl Layout {
    fn hot(size: u64) -> Self {
        Layout { size, inline: None, extents: Arc::new(vec![]), hot: true, overlay: vec![], raw_extents: 0 }
    }

    /// Extents overlapping [from, to).
    fn slice(&self, from: u64, to: u64) -> &[(u64, ChunkId, Loc)] {
        let start = self.extents.partition_point(|e| e.0 + e.2.raw_len as u64 <= from);
        let end = self.extents.partition_point(|e| e.0 < to);
        &self.extents[start..end.max(start)]
    }

    /// Overlay ranges overlapping [from, to).
    pub fn overlay_slice(&self, from: u64, to: u64) -> &[(u64, u64)] {
        let start = self.overlay.partition_point(|r| r.0 + r.1 <= from);
        let end = self.overlay.partition_point(|r| r.0 < to);
        &self.overlay[start..end.max(start)]
    }

    /// [from, to) lies entirely inside overlay ranges (a write there needs no copy-on-write).
    pub fn overlay_covers(&self, from: u64, to: u64) -> bool {
        if from >= to {
            return true;
        }
        let i = self.overlay.partition_point(|r| r.0 + r.1 <= from);
        self.overlay.get(i).is_some_and(|r| r.0 <= from && r.0 + r.1 >= to)
    }

    /// Splits [from, to) into maximal pieces (start, end, in_overlay), in order.
    fn pieces(&self, from: u64, to: u64) -> Vec<(u64, u64, bool)> {
        let mut out = vec![];
        let mut pos = from;
        for &(o, l) in self.overlay_slice(from, to) {
            let (lo, hi) = (o.max(from), (o + l).min(to));
            if pos < lo {
                out.push((pos, lo, false));
            }
            out.push((lo, hi, true));
            pos = hi;
        }
        if pos < to {
            out.push((pos, to, false));
        }
        out
    }
}

/// Sealed files at least this large are written with range copy-on-write; smaller ones are
/// materialized whole into a hot file on the first write (cheaper than tracking ranges).
pub const COW_MIN: u64 = 4 << 20;

#[derive(Default, Debug)]
pub struct ImportStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub inline_files: u64,
    pub logical_bytes: u64,
    pub chunks_total: u64,
    pub chunks_new: u64,
    pub unique_raw_bytes: u64,
    pub stored_bytes: u64,
    pub skipped: Vec<(PathBuf, String)>,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub inodes: u64,
    pub files: u64,
    /// Of `files`: AppleDouble `._name` entries, which the macOS NFS client writes to hold
    /// extended attributes (NFSv3 has none). Status shows the user's files without them.
    pub appledouble_files: u64,
    /// Logical size of all regular files (sealed + hot).
    pub logical_bytes: u64,
    pub unique_chunks: u64,
    pub referenced_chunk_bytes: u64,
    pub unique_raw_bytes: u64,
    pub stored_chunk_bytes: u64,
    pub segment_bytes: u64,
    /// Bytes of the Reed–Solomon parity sidecars (`<store>/parity`).
    pub parity_bytes: u64,
    pub metadata_bytes: u64,
    /// Hot files: count, logical bytes, bytes allocated on APFS.
    pub hot_files: u64,
    pub hot_bytes: u64,
    pub hot_disk_bytes: u64,
    /// Hot files the sealer declined (gain below threshold) and not rewritten since, and their
    /// logical bytes: they stay uncompressed. The rest of the hot tier is still pending.
    pub hot_declined: u64,
    pub hot_declined_bytes: u64,
    /// Sealed files with a copy-on-write overlay, and the logical bytes of their overlay ranges
    /// (allocated overlay bytes are counted in `hot_disk_bytes`).
    pub cow_files: u64,
    pub cow_bytes: u64,
    /// Chunks no extent references any more (refcount 0): space a future compactor reclaims.
    pub garbage_chunks: u64,
    /// Segment bytes (record headers + payload) held by garbage chunks.
    pub garbage_bytes: u64,
    /// Segment bytes not described by the chunk table at all: records appended by an ingest
    /// whose publish never committed (crash, aborted seal batch). Reclaimable by compaction;
    /// `rebuild_chunk_index` would re-index them as garbage.
    pub unindexed_bytes: u64,
    /// Chunks referenced by at least 64 extents ("hot" for dedup: a single damaged record would
    /// hit that many files) and their stored bytes — the cost of writing them twice.
    pub hot_chunks: u64,
    pub hot_chunk_bytes: u64,
}

/// Sharded set of chunk ids claimed by the running import, so that two threads hitting the
/// same new chunk write it once.
struct ClaimSet(Vec<Mutex<HashSet<ChunkId>>>);
impl ClaimSet {
    fn new() -> Self {
        Self((0..64).map(|_| Mutex::new(HashSet::new())).collect())
    }
    fn claim(&self, id: &ChunkId) -> bool {
        self.0[id[0] as usize % 64].lock().unwrap().insert(*id)
    }
    fn release<'a>(&self, ids: impl Iterator<Item = &'a ChunkId>) {
        for id in ids {
            self.0[id[0] as usize % 64].lock().unwrap().remove(id);
        }
    }
}

enum Body {
    Inline(Vec<u8>),
    Extents(Vec<(u64, ChunkId, u32)>),
    /// Seal policy: measured gain below the threshold; nothing was written.
    Declined,
}

struct FileOut {
    body: std::result::Result<Body, String>,
    new_chunks: Vec<(ChunkId, Loc)>,
    xattrs: Vec<(String, Vec<u8>)>,
}

struct Entry {
    path: PathBuf,
    parent: u64,
    name: Vec<u8>,
    ino: u64,
    inode: Inode,
    /// Hard link to an inode created earlier in this import.
    link_only: bool,
}

/// Shared state of one ingest pass (import batch or seal batch).
struct IngestCtx<'a> {
    known: &'a redb::ReadOnlyTable<&'static [u8; 32], &'static [u8; 32]>,
    claims: &'a ClaimSet,
    stored: &'a AtomicU64,
    new_raw: &'a AtomicU64,
    /// Seal policy: (minimum gain, decision window in bytes).
    policy: Option<(f64, u64)>,
}

const STATS_TTL: std::time::Duration = std::time::Duration::from_secs(15);

/// Reads exactly `left` bytes: what the file yields, then zeros (a hot file may be shorter than
/// the inode's size — a sparse tail, or a size recorded ahead of data — and reads see zeros there).
struct PadReader<R> {
    inner: R,
    left: u64,
}
impl<R: Read> Read for PadReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(self.left as usize);
        let n = self.inner.read(&mut buf[..want])?;
        let n = if n == 0 { buf[..want].fill(0); want } else { n };
        self.left -= n as u64;
        Ok(n)
    }
}

fn ts(sec: i64, nsec: i64) -> i64 {
    sec * 1_000_000_000 + nsec
}

pub(crate) fn now_ns() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

fn read_xattrs(path: &Path) -> Vec<(String, Vec<u8>)> {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else { return vec![] };
    let opts = libc::XATTR_NOFOLLOW;
    let mut out = vec![];
    unsafe {
        let n = libc::listxattr(cpath.as_ptr(), std::ptr::null_mut(), 0, opts);
        if n <= 0 {
            return out;
        }
        let mut names = vec![0u8; n as usize];
        let n = libc::listxattr(cpath.as_ptr(), names.as_mut_ptr() as *mut _, names.len(), opts);
        if n <= 0 {
            return out;
        }
        for name in names[..n as usize].split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let Ok(cname) = CString::new(name) else { continue };
            let sz = libc::getxattr(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0, 0, opts);
            if sz < 0 {
                continue;
            }
            let mut val = vec![0u8; sz as usize];
            let sz = libc::getxattr(cpath.as_ptr(), cname.as_ptr(), val.as_mut_ptr() as *mut _, val.len(), 0, opts);
            if sz >= 0 {
                val.truncate(sz as usize);
                out.push((String::from_utf8_lossy(name).into_owned(), val));
            }
        }
    }
    out
}

impl StoreInner {
    fn create(root: &Path, settings: Settings) -> Result<Self> {
        ensure!(!root.join("kraken.redb").exists(), "store already exists at {}", root.display());
        settings.parity_config().validate()?;
        std::fs::create_dir_all(root.join("segments"))?;
        std::fs::create_dir_all(root.join("hot"))?;
        File::create(root.join("kraken.log"))?;
        {
            let (db, _, _) = journal::open_db(&root.join("kraken.redb"), true, 64 << 20)?;
            let now = now_ns();
            let tx = db.begin_write()?;
            {
                let mut sup = tx.open_table(SUPER)?;
                sup.insert("format", FORMAT_VERSION)?;
                sup.insert("next_inode", ROOT_INO + 1)?;
                sup.insert("next_segment", 1)?;
                sup.insert("statfs_logical", 0)?;
                sup.insert("statfs_inodes", 1)?;
                sup.insert("statfs_seq", 0)?;
                let pc = settings.parity_config();
                sup.insert("parity_p", pc.p as u64)?;
                sup.insert("parity_k", pc.k as u64)?;
                sup.insert("parity_stripe", pc.stripe as u64)?;
                let root_inode = Inode {
                    kind: Kind::Dir, mode: 0o40755, uid: unsafe { libc::getuid() }, gid: unsafe { libc::getgid() },
                    nlink: 2, flags: 0, size: 0, mtime_ns: now, ctime_ns: now, btime_ns: now, parent: ROOT_INO, hot: false, cow: false, media: false, atime_ns: now,
                };
                tx.open_table(INODES)?.insert(ROOT_INO, &root_inode.encode()[..])?;
                tx.open_table(CHUNKS)?;
                tx.open_table(DIRENTS)?;
                tx.open_table(FOLDED)?;
                tx.open_table(FOLD_VARIANTS)?;
                tx.open_table(EXTENTS)?;
                tx.open_table(INLINE)?;
                tx.open_table(XATTRS)?;
                tx.open_table(HOT)?;
                tx.open_table(OVERLAY)?;
                tx.open_table(RETIRED)?;
                tx.open_table(MEDIA)?;
            }
            tx.commit()?;
        }
        Self::open(root, settings)
    }

    fn open(root: &Path, settings: Settings) -> Result<Self> {
        let (db, mode, backend) = journal::open_db(&root.join("kraken.redb"), false, db_cache_bytes())
            .with_context(|| format!("open store at {}", root.display()))?;
        // Compression dictionaries (write-once, `<store>/dicts/<id>.zdict`) must be registered
        // before any read: a record or inline row using a missing one fails to decode loudly.
        load_dictionaries(root)?;
        let (next_seg, next_ino, commit_seq, parity_cfg, fmt, statfs) = {
            let tx = db.begin_read()?;
            let sup = tx.open_table(SUPER)?;
            let fmt = sup.get("format")?.map(|v| v.value()).unwrap_or(0);
            ensure!((1..=FORMAT_VERSION).contains(&fmt), "unsupported store format {fmt}");
            // The store's persisted geometry wins over the caller's settings, so every process
            // that opens it writes the same kind of sidecar; a store created before parity
            // existed takes the settings' (default) geometry.
            let defaults = settings.parity_config();
            let parity_cfg = ParityConfig {
                p: sup.get("parity_p")?.map(|v| v.value() as u32).unwrap_or(defaults.p),
                k: sup.get("parity_k")?.map(|v| v.value() as u32).unwrap_or(defaults.k),
                stripe: sup.get("parity_stripe")?.map(|v| v.value() as u32).unwrap_or(defaults.stripe),
            };
            let commit_seq = sup.get("commit_seq")?.map(|v| v.value()).unwrap_or(0);
            let sf_seq = sup.get("statfs_seq")?.map(|v| v.value());
            let sf_logical = sup.get("statfs_logical")?.map(|v| v.value());
            let sf_inodes = sup.get("statfs_inodes")?.map(|v| v.value());
            let exact_inodes = tx.open_table(INODES)?.len()?;
            let statfs = if sf_seq == Some(commit_seq) && sf_logical.is_some() && sf_inodes.is_some() {
                journal::StatfsCounters::new(sf_logical.unwrap(), sf_inodes.unwrap(), false, false)
            } else if exact_inodes <= 1 {
                journal::StatfsCounters::new(0, exact_inodes, false, true)
            } else {
                // First open of an existing v6 store without persisted statfs counters (or stale
                // after an older binary): seed O(1) from status.json best-effort + exact INODES.len()
                // so statfs_fast() returns immediately on boot without a 22-25s cold table scan.
                let fallback_logical = std::fs::read(root.join("status.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|v| v.get("logical_bytes").and_then(|x| x.as_u64()))
                    .unwrap_or(0);
                journal::StatfsCounters::new(fallback_logical, exact_inodes, true, false)
            };
            (sup.get("next_segment")?.map(|v| v.value()).unwrap_or(1) as u32, sup.get("next_inode")?.map(|v| v.value()).context("corrupt super")?, commit_seq, parity_cfg, fmt, statfs)
        };
        if fmt < FORMAT_VERSION {
            // Before an in-place format upgrade, keep the metadata as the older version wrote it
            // (an APFS clone: instant, no extra space until they diverge): going back to that
            // version = stop, put these two files back.
            for f in ["kraken.redb", "kraken.log"] {
                let (from, to) = (root.join(f), root.join(format!("{f}.format-{fmt}")));
                if from.exists() && !to.exists() {
                    std::fs::copy(&from, &to).with_context(|| format!("keep {} before the format {fmt} → {FORMAT_VERSION} upgrade", from.display()))?;
                }
            }
            eprintln!("kraken: upgrading store format {fmt} → {FORMAT_VERSION} in {} (previous metadata kept as kraken.redb.format-{fmt})", root.display());
        }
        parity_cfg.validate().with_context(|| format!("parity geometry recorded in {}", root.display()))?;
        migrate(&db)?;
        // Segment ids >= next_segment may exist after a crash (written, never committed).
        // Skip past them; GC reclaims their space.
        let mut next = next_seg;
        for e in std::fs::read_dir(root.join("segments"))? {
            let name = e?.file_name();
            if let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".krs")).and_then(|s| s.parse::<u32>().ok()) {
                next = next.max(id + 1);
            }
        }
        std::fs::create_dir_all(root.join("hot"))?;
        let cache = (settings.cache_bytes > 0).then(|| {
            Arc::new(ChunkCache::with_weighter((settings.cache_bytes / (64 << 10)) as usize + 16, settings.cache_bytes, ChunkWeighter))
        });
        let pool = Arc::new(settings.thread_pool()?);
        let segs = Arc::new(Segments::open(&root.join("segments"), next, settings.direct_io, &root.join("parity"), parity_cfg)?);
        let space = Arc::new(space::Space::new(root));
        {
            let s = space.clone();
            segs.set_space_check(Box::new(move |bytes| s.check_append(bytes)));
        }
        space.refresh();
        let store = Self {
            root: root.to_path_buf(),
            j: Arc::new(Journal::new(db, mode, backend, &root.join("kraken.log"), commit_seq, segs.clone(), space.clone(), statfs)?),
            segs,
            cache,
            pools: Mutex::new(vec![((settings.threads, settings.qos as u32), pool.clone())]),
            live: RwLock::new(Live { settings: settings.clone(), pool }),
            settings,
            work: WorkSignal::default(),
            next_deadline_ms: AtomicU64::new(u64::MAX),
            last_batch_ms: AtomicU64::new(0),
            stream_min_bytes: AtomicU64::new(SealConfig::default().stream_min_bytes),
            commit_grace_ms: AtomicU64::new(SealConfig::default().commit_grace.as_millis() as u64),
            floors: Arc::new(stream::FloorRegistry::default()),
            backoff: Mutex::new(HashMap::new()),
            seal_pass_lock: Mutex::new(()),
            readahead: Mutex::new(HashMap::new()),
            prefetch_inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            dentry_cache: quick_cache::sync::Cache::new(meta_cache_entries()),
            neg_dentry_cache: quick_cache::sync::Cache::new(meta_cache_entries()),
            inode_cache: quick_cache::sync::Cache::new(meta_cache_entries()),
            xattr_cache: quick_cache::sync::Cache::new(XATTR_CACHE_ENTRIES),
            xattr_list_cache: quick_cache::sync::Cache::new(XATTR_LIST_CACHE_ENTRIES),
            layout_cache: LayoutCache::new(),
            stats_cache: Mutex::new((None, false)),
            stats_flight: Mutex::new(()),
            scrub_hook: Mutex::new(None),
            epoch: AtomicU64::new(0),
            ns_epoch: AtomicU64::new(0),
            cache_lock: RwLock::new(()),
            next_ino: AtomicU64::new(next_ino),
            next_ino_persisted: AtomicU64::new(next_ino),
            seal_gate: RwLock::new(()),
            inode_gates: (0..256).map(|_| RwLock::new(())).collect(),
            trash_seq: AtomicU64::new(0),
            stripes: (0..256).map(|_| Mutex::new(())).collect(),
            hot: (0..64).map(|_| Mutex::new(HashMap::new())).collect(),
            hot_fds: quick_cache::sync::Cache::new(2048),
            ingest_lock: Mutex::new(()),
            opened_at: Instant::now(),
            excl_verfs: Mutex::new(HashMap::new()),
            delete_lock: Mutex::new(()),
            hot_unlinks: AtomicU64::new(0),
            publish_stop: std::sync::atomic::AtomicU8::new(0),
            ring_stop: std::sync::atomic::AtomicU8::new(0),
            ring: RwLock::new(None),
            ring_streams: Mutex::new(HashMap::new()),
            ring_space: Mutex::new((0, false)),
            space,
            ring_waiters: AtomicU64::new(0),
            burst_steps: AtomicU64::new(0),
            last_ingest_threads: AtomicU64::new(0),
            index_gen: AtomicU64::new(0),
            media: media::MediaState::new(),
        };
        // Dirty marker: present while the store is open, removed by a clean shutdown.
        let marker = root.join("kraken.open");
        let unclean = marker.exists();
        {
            let f = File::create(&marker)?;
            f.sync_all()?;
        }
        store.replay_log()?;
        // Staged bytes a killed process left in its ring go back into their files before hot
        // sizes are reconciled with those files.
        store.recover_ring()?;
        store.recover_hot(unclean)?;
        // After replay: its durable commit truncates the intent log.
        store.finish_retired()?;
        if unclean {
            store.checkpoint()?;
        }
        Ok(store)
    }

    /// Crash recovery: re-applies intent-log records newer than the last durable redb commit,
    /// then commits durably and truncates the log.
    fn replay_log(&self) -> Result<()> {
        let commit_seq = self.j.durable_snapshot();
        let records = self.j.take_pending_replay(commit_seq)?;
        if records.is_empty() {
            self.j.reset_empty_log();
            return Ok(());
        }
        let mut applied = 0;
        for (seq, op) in &records {
            if self.j.next_seq() != *seq {
                self.j.statfs.needs_sync.store(true, SeqCst);
                break;
            }
            match self.replay(op) {
                Ok(()) => applied += 1,
                Err(e) => {
                    self.j.statfs.needs_sync.store(true, SeqCst);
                    eprintln!("kraken: log replay stopped at seq {seq} ({}): {e:#}", op.summary());
                    break;
                }
            }
        }
        self.j.sync(SyncMode::Full, true)?;
        eprintln!("kraken: replayed {applied} of {} logged mutation(s) after an unclean shutdown in {}", records.len(), self.root.display());
        Ok(())
    }

    /// Group-commit tuning (interval, flush strength). The committer re-reads it at once.
    pub fn set_commit_config(&self, cfg: CommitConfig) {
        *self.j.cfg.lock().unwrap() = cfg;
        if let Some(t) = self.j.committer.lock().unwrap().as_ref() {
            t.unpark();
        }
    }

    pub fn commit_stats(&self) -> CommitStats {
        self.j.stats()
    }

    fn committer_loop(&self) {
        let mut last_checkpoint = Instant::now();
        while !self.j.shutdown.load(SeqCst) {
            let cfg = self.j.cfg.lock().unwrap().clone();
            std::thread::park_timeout(cfg.interval);
            if self.j.shutdown.load(SeqCst) {
                break;
            }
            let cfg = self.j.cfg.lock().unwrap().clone();
            // `WriteMeta` records alone do not force a flush (see journal.rs): a bulk write would
            // otherwise F_FULLFSYNC every `interval` and stall by ~30 %.
            if self.j.log_dirty_critical(cfg.periodic) {
                if let Err(e) = self.j.sync_log(cfg.periodic, true) {
                    eprintln!("kraken: intent log flush failed in {}: {e:#}", self.root.display());
                }
            }
            let due = if self.j.is_dirty_critical() { cfg.checkpoint } else { cfg.checkpoint.max(journal::LAZY_CHECKPOINT) };
            if (self.j.is_dirty() || self.j.statfs.dirty_persist.load(Relaxed)) && (last_checkpoint.elapsed() >= due || self.j.log_len() > 64 << 20) {
                if let Err(e) = self.j.sync(SyncMode::Full, true) {
                    eprintln!("kraken: metadata checkpoint failed in {}: {e:#}", self.root.display());
                }
                last_checkpoint = Instant::now();
            }
            self.run_deferred_deletes();
        }
    }

    /// Makes all metadata changes so far recoverable (fsync of the intent log, group-committed,
    /// `CommitConfig::forced` flush) and deletes hot files whose removal became durable.
    pub fn sync(&self) -> Result<()> {
        let mut mode = self.j.cfg.lock().unwrap().forced;
        if self.j.has_deferred_deletes() && mode == SyncMode::Plain {
            mode = SyncMode::Barrier;
        }
        self.j.sync_log(mode, false)?;
        self.run_deferred_deletes();
        Ok(())
    }

    /// Full durable redb commit of everything (clean shutdown, tests).
    pub fn checkpoint(&self) -> Result<()> {
        self.j.sync(SyncMode::Full, true)?;
        self.run_deferred_deletes();
        Ok(())
    }

    // ------------------------------------------------------------------ transactions & caches

    fn begin_write(&self) -> Result<redb::WriteTransaction> {
        let mut tx = self.j.db.begin_write()?;
        tx.set_durability(Durability::Immediate)?;
        tx.set_quick_repair(true); // see journal.rs `checkpoint`
        Ok(tx)
    }

    /// Runs `f` under the journal lock inside a durable write transaction (import, seal, index
    /// rebuild): the commit also persists every earlier non-durable mutation.
    /// `caches` runs after the commit under the epoch lock and must bring the dentry/inode/
    /// layout caches in line with what the transaction changed.
    fn durable_txn<R>(&self, f: impl FnOnce(&redb::WriteTransaction) -> Result<R>, caches: impl FnOnce()) -> Result<R> {
        self.durable_txn_with_delta(|tx| Ok((f(tx)?, 0, 0)), caches)
    }

    /// Like `durable_txn`, applying `(delta_logical, delta_inodes)` to the live O(1) STATFS
    /// counters atomically with `commit_seq`.
    pub(crate) fn durable_txn_with_delta<R>(
        &self,
        f: impl FnOnce(&redb::WriteTransaction) -> Result<(R, i64, i64)>,
        caches: impl FnOnce(),
    ) -> Result<R> {
        self.durable_txn_inner(f, caches).inspect_err(|e| self.space.note_error(e))
    }

    fn durable_txn_inner<R>(
        &self,
        f: impl FnOnce(&redb::WriteTransaction) -> Result<(R, i64, i64)>,
        caches: impl FnOnce(),
    ) -> Result<R> {
        let _committing = journal::Committing::new(&self.j.committing);
        // The commit persists every earlier non-durable mutation, logged `Append`s included:
        // their records first (W3; outside `wlock` when possible, see `Journal::sync`).
        self.j.sync_appends(self.j.durable_snapshot(), SyncMode::Barrier)?;
        let _w = self.j.wlock.lock().unwrap();
        let covered = self.j.durable_snapshot();
        self.j.sync_appends(covered, SyncMode::Barrier)?;
        let tx = self.begin_write()?;
        let (r, dl, dn) = f(&tx)?;
        let persist_statfs = !self.j.statfs.needs_sync.load(SeqCst);
        {
            let mut sup = tx.open_table(SUPER)?;
            sup.insert("commit_seq", covered)?;
            if persist_statfs {
                let next_l = self.j.statfs.logical.load(SeqCst).saturating_add_signed(dl);
                let next_n = self.j.statfs.inodes.load(SeqCst).saturating_add_signed(dn);
                sup.insert("statfs_logical", next_l)?;
                sup.insert("statfs_inodes", next_n)?;
                sup.insert("statfs_seq", covered)?;
            }
        }
        tx.commit()?;
        self.j.statfs.apply(dl, dn);
        if persist_statfs {
            self.j.statfs.dirty_persist.store(false, SeqCst);
        }
        self.j.after_durable_commit(covered);
        self.bump_epoch_and(caches);
        self.invalidate_stats();
        drop(_w);
        self.run_deferred_deletes();
        Ok(r)
    }

    pub(crate) fn invalidate_stats(&self) {
        self.stats_cache.lock().unwrap().1 = true;
    }

    /// O(1) space totals `(logical_bytes, inodes)` for STATFS without scanning any redb tables.
    /// Maintained live on every mutation, persisted into SUPER on checkpoints, and seeded from
    /// `<root>/status.json` + O(1) `INODES.len()` on first open of an older store.
    pub fn statfs_fast(&self) -> (u64, u64) {
        (self.j.statfs.logical.load(SeqCst), self.j.statfs.inodes.load(SeqCst))
    }

    /// Signals all background and long-running store operations (sealing, compaction,
    /// recompression, scrub, parity verification, stats) to abort cooperatively and wakes
    /// any parked sealer threads. Call before joining external maintenance threads ahead of
    /// `Store::shutdown`.
    pub fn request_shutdown(&self) {
        self.j.shutdown.store(true, SeqCst);
        self.signal_work();
    }

    /// Compacts `kraken.redb` in place to reclaim free B-tree pages. Checkpoints pending metadata
    /// first, then holds both the exclusive `Db` write lock (blocking all read and write
    /// transactions) and `wlock` for the full duration of compaction, retrying briefly only if a
    /// read transaction was already open when compaction started. Because compaction blocks all
    /// store I/O while rewriting B-tree pages, this method is intended for offline/quiesced stores
    /// (as enforced by `kraken compact-db` / `kraken disk compact-db`).
    pub fn compact_db(&self) -> Result<CompactDbReport> {
        self.compact_db_inner().inspect_err(|e| self.space.note_error(e))
    }

    fn compact_db_inner(&self) -> Result<CompactDbReport> {
        self.checkpoint()?;
        let path = self.root.join("kraken.redb");
        let bytes_before = std::fs::metadata(&path)?.len();
        let _committing = journal::Committing::new(&self.j.committing);
        for _ in 0..40 {
            if self.j.shutdown.load(SeqCst) {
                break;
            }
            let _w = self.j.wlock.lock().unwrap();
            if self.j.is_dirty() {
                drop(_w);
                self.checkpoint()?;
                continue;
            }
            match self.j.db.compact() {
                Ok(compacted) => {
                    drop(_w);
                    let bytes_after = std::fs::metadata(&path)?.len();
                    self.invalidate_stats();
                    return Ok(CompactDbReport { bytes_before, bytes_after, compacted });
                }
                Err(redb::CompactionError::TransactionInProgress) => {
                    drop(_w);
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(CompactDbReport { bytes_before, bytes_after: bytes_before, compacted: false })
    }

    /// A durable metadata commit is in progress: it holds the mutation lock across a drive flush
    /// (milliseconds), so a mutation started now waits for it. Front-ends that run short
    /// mutations on threads that must stay responsive hand them off meanwhile.
    pub fn metadata_commit_in_progress(&self) -> bool {
        self.j.committing.load(SeqCst) > 0
    }

    /// The metadata database failed on I/O (e.g. the volume filled up) and refuses every
    /// transaction until it is reopened: the process must restart (space.rs).
    pub fn poisoned(&self) -> bool {
        self.space.is_poisoned()
    }

    /// Alias for `poisoned()` (per-store poisoning state).
    pub fn is_poisoned(&self) -> bool {
        self.space.is_poisoned()
    }

    /// Records a database I/O error on this store's poisoning tracker (tests / hooks).
    pub fn note_error(&self, e: &anyhow::Error) {
        self.space.note_error(e);
    }

    /// Keeps a space reserve file in the store (the daemon; space.rs).
    pub fn enable_space_reserve(&self) {
        self.space.enable_reserve();
    }

    /// Deletes the space reserve now (before a restart that has to replay the intent log).
    pub fn release_space_reserve(&self) -> bool {
        self.space.release_reserve()
    }

    /// Free bytes on the store's volume (refreshed now).
    pub fn volume_free(&self) -> u64 {
        self.space.refresh()
    }

    /// Tests on small volumes: keep `bytes` free for metadata (the other floors scale with it).
    pub fn test_set_space_floor(&self, bytes: u64) {
        self.space.set_meta_floor(bytes);
    }

    /// Tests: pretend the store's volume has `free` bytes free (None: the real value again).
    pub fn test_set_free_space(&self, free: Option<u64>) {
        self.space.set_fake_free(free);
    }

    /// Mutation counter for front-end caches (bumped by every namespace/data mutation).
    pub fn epoch(&self) -> u64 {
        self.epoch.load(SeqCst)
    }

    fn bump_epoch_and(&self, f: impl FnOnce()) {
        let _g = self.cache_lock.write().unwrap();
        self.epoch.fetch_add(1, SeqCst);
        f();
    }

    /// Inserts a value read at `epoch == e` unless a mutation happened since.
    fn cache_put(&self, e: u64, f: impl FnOnce()) {
        let _g = self.cache_lock.read().unwrap();
        if self.epoch.load(SeqCst) == e {
            f();
        }
    }

    fn alloc_inos(&self, n: u64) -> u64 {
        self.next_ino.fetch_add(n, SeqCst)
    }

    // ------------------------------------------------------------------ import (write path)

    /// Imports a file or directory tree as `/<name>`.
    pub fn import_tree(&self, src: &Path, name: &str, progress: impl Fn(&ImportStats) + Sync) -> Result<ImportStats> {
        ensure!(!name.is_empty() && !name.contains('/'), "import name must be a single path component");
        std::fs::symlink_metadata(src).with_context(|| format!("cannot import {}", src.display()))?;
        let _ingest = self.ingest_lock.lock().unwrap();
        let mut stats = ImportStats::default();

        // 1. Walk the tree and assign inode numbers (hard links share one). Numbers are
        //    provisional indexes, rebased onto a range reserved from the allocator below.
        let mut entries: Vec<Entry> = Vec::new();
        let mut hardlinks: HashMap<(u64, u64), u64> = HashMap::new();
        let mut next_idx = 0u64;
        let mut stack: Vec<(PathBuf, Option<u64>, Vec<u8>)> = vec![(src.to_path_buf(), None, name.as_bytes().to_vec())];
        while let Some((path, parent, fname)) = stack.pop() {
            let md = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => { stats.skipped.push((path, e.to_string())); continue; }
            };
            let ft = md.file_type();
            let kind = if ft.is_dir() { Kind::Dir } else if ft.is_symlink() { Kind::Symlink } else if ft.is_file() { Kind::File } else {
                stats.skipped.push((path, "special file".into()));
                continue;
            };
            let link_key = (md.st_dev(), md.st_ino());
            let (ino, link_only) = match (kind, md.st_nlink() > 1, hardlinks.get(&link_key)) {
                (Kind::File, true, Some(&existing)) => (existing, true),
                _ => { let i = next_idx; next_idx += 1; if kind == Kind::File && md.st_nlink() > 1 { hardlinks.insert(link_key, i); } (i, false) }
            };
            let inode = Inode {
                kind,
                mode: md.st_mode() as u32,
                uid: md.st_uid(),
                gid: md.st_gid(),
                nlink: if kind == Kind::Dir { 2 } else { 1 },
                flags: md.st_flags() & !0x20, // drop UF_COMPRESSED: decmpfs state is not carried over
                size: if kind == Kind::Dir { 0 } else { md.st_size() },
                mtime_ns: ts(md.st_mtime(), md.st_mtime_nsec()),
                ctime_ns: ts(md.st_ctime(), md.st_ctime_nsec()),
                btime_ns: ts(md.st_birthtime(), md.st_birthtime_nsec()),
                parent: 0,
                hot: false,
                cow: false,
                media: false,
                atime_ns: ts(md.st_atime(), md.st_atime_nsec()),
            };
            if kind == Kind::Dir {
                let mut children: Vec<_> = std::fs::read_dir(&path)?.filter_map(|e| e.ok()).collect();
                children.sort_by_key(|e| std::cmp::Reverse(e.file_name())); // pop order = name order
                for c in children {
                    stack.push((c.path(), Some(ino), c.file_name().as_bytes().to_vec()));
                }
            }
            entries.push(Entry { path, parent: parent.unwrap_or(u64::MAX), name: fname, ino, inode, link_only });
        }
        ensure!(!entries.is_empty(), "nothing to import");
        let base = self.alloc_inos(next_idx);
        for e in entries.iter_mut() {
            e.ino += base;
            e.parent = if e.parent == u64::MAX { ROOT_INO } else { e.parent + base };
            e.inode.parent = e.parent;
        }

        // Crash-consistency rule: an entry becomes visible (dirent) in the same transaction
        // that makes it complete. Directories and symlinks go first; each regular file is
        // published together with its extents after its segment records are durable. A crash
        // therefore leaves a partial tree, never a file with missing data.
        if self.lookup_child(ROOT_INO, &entries[0].name)?.is_some() {
            bail!("/{name} already exists in the store");
        }

        // 2. Directories and symlinks.
        let next_ino = self.next_ino.load(SeqCst);
        self.durable_txn_with_delta(|tx| {
            ensure!(tx.open_table(DIRENTS)?.get((ROOT_INO, &entries[0].name[..]))?.is_none(), "/{name} already exists in the store");
            let mut inodes = tx.open_table(INODES)?;
            let mut dirents = tx.open_table(DIRENTS)?;
            let mut folded = tx.open_table(FOLDED)?;
            let mut inline = tx.open_table(INLINE)?;
            let mut xattrs = tx.open_table(XATTRS)?;
            let mut added_inodes = 0i64;
            for e in entries.iter().filter(|e| e.inode.kind != Kind::File) {
                if e.inode.kind == Kind::Dir {
                    stats.dirs += 1;
                } else {
                    stats.symlinks += 1;
                    let target = std::fs::read_link(&e.path)?;
                    let mut v = vec![0u8, 0u8];
                    v.extend_from_slice(target.as_os_str().as_bytes());
                    inline.insert(e.ino, &v[..])?;
                }
                inodes.insert(e.ino, &e.inode.encode()[..])?;
                dirents.insert((e.parent, &e.name[..]), e.ino)?;
                added_inodes += 1;

                folded_insert(tx, &mut folded, e.parent, &e.name[..])?;
                for (k, v) in read_xattrs(&e.path) {
                    xattrs.insert((e.ino, k.as_str()), &v[..])?;
                }
            }
            let mut sup = tx.open_table(SUPER)?;
            let cur = sup.get("next_inode")?.map(|v| v.value()).unwrap_or(0);
            sup.insert("next_inode", cur.max(next_ino))?;
            self.next_ino_persisted.fetch_max(next_ino, SeqCst);
            Ok(((), 0, added_inodes))
        }, || {
            self.ns_epoch.fetch_add(1, SeqCst);
            self.dentry_cache.remove(&DentryRef(ROOT_INO, &entries[0].name));
            self.neg_dentry_cache.clear();
        })?;

        // 3. File data in parallel batches; each batch commits after its segments are durable.
        let files: Vec<&Entry> = entries.iter().filter(|e| e.inode.kind == Kind::File && !e.link_only).collect();
        let claims = ClaimSet::new();
        let stored = AtomicU64::new(0);
        let new_raw = AtomicU64::new(0);
        let mut batch_start = 0;
        while batch_start < files.len() {
            let mut end = batch_start;
            let mut bytes = 0u64;
            while end < files.len() && (end - batch_start) < 20_000 && bytes < (4u64 << 30) {
                bytes += files[end].inode.size;
                end += 1;
            }
            let batch = &files[batch_start..end];
            let reader_tx = self.j.db.begin_read()?;
            let known = reader_tx.open_table(CHUNKS)?;
            let ctx = IngestCtx { known: &known, claims: &claims, stored: &stored, new_raw: &new_raw, policy: None };
            let results: Vec<FileOut> = self.pool().install(|| {
                batch.par_iter().map(|e| {
                    let mut new_chunks = Vec::new();
                    let body = File::open(&e.path)
                        .map_err(anyhow::Error::from)
                        .and_then(|f| self.ingest_reader(f, e.inode.size, &ctx, &mut new_chunks))
                        .map_err(|err| format!("{err:#}"));
                    FileOut { body, new_chunks, xattrs: read_xattrs(&e.path) }
                }).collect()
            });
            drop(known);
            drop(reader_tx);
            // Records before the durable commit that references them (I4, segment.rs).
            self.j.sync_segments(SyncMode::Barrier)?;

            self.durable_txn_with_delta(|tx| {
                let mut chunks = tx.open_table(CHUNKS)?;
                let mut extents = tx.open_table(EXTENTS)?;
                let mut inline = tx.open_table(INLINE)?;
                let mut inodes = tx.open_table(INODES)?;
                let mut dirents = tx.open_table(DIRENTS)?;
                let mut folded = tx.open_table(FOLDED)?;
                let mut xattrs = tx.open_table(XATTRS)?;
                let mut batch_files = 0i64;
                let mut batch_logical = 0i64;
                // All records written by this batch first: a file may reference a chunk that a
                // later file in the batch claimed and wrote (and a failed file's chunks may be
                // referenced by others).
                for out in &results {
                    for (id, loc) in &out.new_chunks {
                        if chunks.get(id)?.is_none() {
                            chunks.insert(id, &encode_chunk(*loc, 0))?;
                            stats.chunks_new += 1;
                        }
                    }
                }
                for (e, out) in batch.iter().zip(results) {
                    let body = match out.body {
                        Ok(b) => b,
                        Err(err) => {
                            stats.skipped.push((e.path.clone(), err));
                            continue;
                        }
                    };
                    match body {
                        Body::Inline(v) => {
                            stats.inline_files += 1;
                            inline.insert(e.ino, &v[..])?;
                        }
                        Body::Extents(list) => {
                            let mut missing = false;
                            for (_, id, _) in &list {
                                if chunks.get(id)?.is_none() {
                                    missing = true;
                                    break;
                                }
                            }
                            if missing {
                                stats.skipped.push((e.path.clone(), "shares a chunk with a file that failed to import; retry".into()));
                                continue;
                            }
                            for (off, id, len) in list {
                                stats.chunks_total += 1;
                                let cur = chunks.get(&id)?.map(|v| *v.value()).context("extent references unknown chunk")?;
                                let (loc, refs) = decode_chunk(&cur);
                                chunks.insert(&id, &encode_chunk(loc, refs + 1))?;
                                extents.insert((e.ino, off), &encode_extent(&id, len))?;
                            }
                        }
                        Body::Declined => unreachable!("import has no seal policy"),
                    }
                    inodes.insert(e.ino, &e.inode.encode()[..])?;
                    dirents.insert((e.parent, &e.name[..]), e.ino)?;

                    folded_insert(tx, &mut folded, e.parent, &e.name[..])?;
                    for (k, v) in &out.xattrs {
                        xattrs.insert((e.ino, k.as_str()), &v[..])?;
                    }
                    stats.files += 1;
                    stats.logical_bytes += e.inode.size;
                    batch_files += 1;
                    batch_logical += e.inode.size as i64;
                }
                tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
                Ok(((), batch_logical, batch_files))
            }, || {
                self.ns_epoch.fetch_add(1, SeqCst);
                self.neg_dentry_cache.clear();
            })?;
            stats.stored_bytes = stored.load(Relaxed);
            stats.unique_raw_bytes = new_raw.load(Relaxed);
            progress(&stats);
            batch_start = end;
        }

        // 4. Additional hard links to files that were imported successfully.
        let links: Vec<&Entry> = entries.iter().filter(|e| e.link_only).collect();
        if !links.is_empty() {
            self.durable_txn(|tx| {
                let mut inodes = tx.open_table(INODES)?;
                let mut dirents = tx.open_table(DIRENTS)?;
                let mut folded = tx.open_table(FOLDED)?;
                for e in links {
                    let Some(v) = inodes.get(e.ino)?.map(|v| v.value().to_vec()) else { continue };
                    let mut i = Inode::decode(&v)?;
                    i.nlink += 1;
                    inodes.insert(e.ino, &i.encode()[..])?;
                    dirents.insert((e.parent, &e.name[..]), e.ino)?;

                    folded_insert(tx, &mut folded, e.parent, &e.name[..])?;
                }
                Ok(())
            }, || {
                self.ns_epoch.fetch_add(1, SeqCst);
                self.inode_cache.clear();
                self.neg_dentry_cache.clear();
            })?;
        }
        Ok(stats)
    }

    /// The ingest pipeline shared by import and the sealer: reads exactly `size` bytes from
    /// `src`, stores small files inline, otherwise CDC → BLAKE3 → dedup → compress → append.
    ///
    /// Never fails as a whole once records were appended: `new_chunks` is filled even on error,
    /// because other files may have deduplicated against them.
    ///
    /// With a seal policy, appends are deferred until the gain (1 − new stored bytes / logical
    /// bytes, dedup counting as free) has been measured over the first `window` bytes (or the
    /// whole file if smaller); below the threshold nothing is written and `Body::Declined` is
    /// returned.
    fn ingest_reader(&self, src: File, size: u64, cx: &IngestCtx, new_chunks: &mut Vec<(ChunkId, Loc)>) -> Result<Body> {
        let s = &self.settings;
        if size as usize <= s.inline_max {
            // Match the chunked path: pad sparse tails with zeros and cap at `size` so concurrent
            // hot-file writes are resolved cleanly by the sealer's generation check instead of
            // failing with a hard error.
            let mut data = vec![0u8; size as usize];
            PadReader { inner: (&src).take(size), left: size }.read_exact(&mut data)?;
            // Inline rows store only [tag, level]: never an offset-dependent (flagged) codec.
            let (codec, enc) = codec::compress_smart(self.codec(), &data, None, codec::Hint::Auto);
            let (tag, level) = codec.tag();
            let mut v = Vec::with_capacity(enc.len() + 2);
            v.extend_from_slice(&[tag, level as u8]);
            v.extend_from_slice(&enc);
            cx.stored.fetch_add(v.len() as u64, Relaxed);
            return Ok(Body::Inline(v));
        }
        unsafe { libc::fcntl(std::os::unix::io::AsRawFd::as_raw_fd(&src), libc::F_RDAHEAD, 1) };
        // WAV/AIFF: the PCM region and layout come from the header (`Hint::Audio` per chunk).
        let audio = media::audio_region_of_file(&src, size);
        self.ingest_stream(PadReader { inner: (&src).take(size), left: size }, Some(size), 0, audio, cx, new_chunks)
    }

    /// Chunks `reader` (CDC → BLAKE3 → dedup → compress → append) and returns extents whose
    /// offsets start at `base`; with `size` the stream must be exactly that long. The sealer uses
    /// it per overlay range of a copy-on-write file: chunk boundaries then realign at the range
    /// edges, and everything outside the ranges keeps its existing chunks.
    ///
    /// CDC runs on the calling thread (~3.3 GB/s); each window of chunks is hashed and compressed
    /// on the pool and applied in order, so one large file uses every core (measured single
    /// thread: 380 MB/s on AArch64 code, 125 MB/s on DNA — now bounded by CDC and the pool).
    fn ingest_stream(&self, reader: impl Read, size: Option<u64>, base: u64, audio: Option<crate::media::audio::AudioRegion>, cx: &IngestCtx, new_chunks: &mut Vec<(ChunkId, Loc)>) -> Result<Body> {
        const WINDOW_CHUNKS: usize = 512;
        const WINDOW_BYTES: usize = 32 << 20;
        let s = &self.settings;
        let (codec, pool) = (self.codec(), self.pool());
        let mut extents = Vec::new();
        let mut total = 0u64;
        let mut pending: Vec<(ChunkId, Codec, usize, Vec<u8>)> = Vec::new();
        let mut pending_bytes = 0usize;
        let mut new_stored = 0u64;
        let mut undecided = cx.policy;
        let flush = |pending: &mut Vec<(ChunkId, Codec, usize, Vec<u8>)>, new_chunks: &mut Vec<(ChunkId, Loc)>| -> Result<()> {
            if !pending.is_empty() {
                let locs = self.segs.append_batch(pending)?;
                new_chunks.extend(pending.drain(..).zip(locs).map(|(r, l)| (r.0, l)));
            }
            Ok(())
        };
        let declined = |total: u64, new_stored: u64, min_gain: f64| total > 0 && (1.0 - (new_stored as f64) / (total as f64)) < min_gain;
        let mut cdc = fastcdc::v2020::StreamCDC::new(reader, s.cdc_min as usize, s.cdc_avg as usize, s.cdc_max as usize);
        let mut window = Vec::with_capacity(WINDOW_CHUNKS);
        let mut end = false;
        while !end {
            window.clear();
            let mut window_bytes = 0usize;
            while window.len() < WINDOW_CHUNKS && window_bytes < WINDOW_BYTES {
                match cdc.next() {
                    Some(chunk) => {
                        let chunk = chunk?;
                        window_bytes += chunk.length;
                        window.push(chunk);
                    }
                    None => {
                        end = true;
                        break;
                    }
                }
            }
            if window.is_empty() {
                break;
            }
            let ids: Vec<ChunkId> = pool.install(|| window.par_iter().map(|c| *blake3::hash(&c.data).as_bytes()).collect());
            // Dedup decisions stay sequential and in stream order (a chunk repeated inside the
            // window is written once, by its first occurrence).
            let mut fresh = Vec::with_capacity(window.len());
            for (chunk, id) in window.iter().zip(&ids) {
                extents.push((base + chunk.offset, *id, chunk.length as u32));
                total += chunk.length as u64;
                fresh.push(cx.known.get(id)?.is_none() && cx.claims.claim(id));
            }
            // Content-aware (BCJ for AArch64 code, byte planes for tensors, class dictionaries
            // for small chunks, 2-bit nucleotides). No file offset: record headers carry no codec
            // flags, so only position-independent variants may be chosen. Chunks of a PCM region
            // get the audio codec with the layout of the file's header.
            let encoded: Vec<Option<(Codec, Vec<u8>)>> = pool.install(|| {
                window.par_iter().zip(&fresh).map(|(c, &f)| f.then(|| codec::compress_smart(codec, &c.data, None, media::chunk_hint(audio.as_ref(), base + c.offset, c.length)))).collect()
            });
            for ((chunk, id), enc) in window.iter().zip(&ids).zip(encoded) {
                if let Some((codec, enc)) = enc {
                    new_stored += (enc.len() + crate::segment::HEADER_LEN) as u64;
                    pending_bytes += enc.len();
                    pending.push((*id, codec, chunk.length, enc));
                }
            }
            if let Some((min_gain, window_limit)) = undecided {
                if total >= window_limit {
                    if declined(total, new_stored, min_gain) {
                        cx.claims.release(pending.iter().map(|p| &p.0));
                        return Ok(Body::Declined);
                    }
                    undecided = None;
                }
            }
            if undecided.is_none() && pending_bytes >= 8 << 20 {
                cx.stored.fetch_add(pending.iter().map(|p| (p.3.len() + crate::segment::HEADER_LEN) as u64).sum(), Relaxed);
                cx.new_raw.fetch_add(pending.iter().map(|p| p.2 as u64).sum(), Relaxed);
                flush(&mut pending, new_chunks)?;
                pending_bytes = 0;
            }
        }
        if let Some((min_gain, _)) = undecided {
            if declined(total, new_stored, min_gain) {
                cx.claims.release(pending.iter().map(|p| &p.0));
                return Ok(Body::Declined);
            }
        }
        cx.stored.fetch_add(pending.iter().map(|p| (p.3.len() + crate::segment::HEADER_LEN) as u64).sum(), Relaxed);
        cx.new_raw.fetch_add(pending.iter().map(|p| p.2 as u64).sum(), Relaxed);
        flush(&mut pending, new_chunks)?;
        if let Some(size) = size {
            ensure!(total == size, "file changed during import ({} != {})", total, size);
        }
        Ok(Body::Extents(extents))
    }

    // ------------------------------------------------------------------ namespace (read path)

    pub fn lookup(&self, path: &str) -> Result<Option<u64>> {
        let mut ino = ROOT_INO;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            match self.lookup_child(ino, part.as_bytes())? {
                Some(child) => ino = child,
                None => return Ok(None),
            }
        }
        Ok(Some(ino))
    }

    /// One directory-entry lookup (positive and negative dentry-cached); the primitive
    /// inode-based front-ends need.
    pub fn lookup_child(&self, parent: u64, name: &[u8]) -> Result<Option<u64>> {
        if let Some(child) = self.dentry_cache.get(&DentryRef(parent, name)) {
            return Ok(Some(child));
        }
        // Fast negative-cache probe keyed by folded name (zero heap allocation for ASCII names <= 256 B).
        if name.is_ascii() && name.len() <= 256 {
            let mut buf = [0u8; 256];
            for (dst, &b) in buf.iter_mut().zip(name) {
                *dst = b.to_ascii_lowercase();
            }
            if self.neg_dentry_cache.get(&DentryRef(parent, &buf[..name.len()])).is_some() {
                return Ok(None);
            }
        } else {
            let folded = fold_name(name);
            if self.neg_dentry_cache.get(&DentryRef(parent, &folded)).is_some() {
                return Ok(None);
            }
        }
        let e = self.epoch.load(SeqCst);
        let tx = self.j.db.begin_read()?;
        let dirents = tx.open_table(DIRENTS)?;
        match dirents.get((parent, name))? {
            Some(v) => {
                let child = v.value();
                self.cache_put(e, || self.dentry_cache.insert(DentryKey(parent, name.to_vec()), child));
                Ok(Some(child))
            }
            None => {
                // Another spelling of a stored name (case / Unicode normalization). Positive
                // folded hits are not cached under the alternate spelling (dentry_cache is exact),
                // while true misses are cached under the folded key in `neg_dentry_cache`.
                let folded_key = fold_name(name);
                let folded = tx.open_table(FOLDED)?;
                let Some(real) = folded.get((parent, &folded_key[..]))? else {
                    self.cache_put(e, || self.neg_dentry_cache.insert(DentryKey(parent, folded_key), ()));
                    return Ok(None);
                };
                Ok(dirents.get((parent, real.value()))?.map(|v| v.value()))
            }
        }
    }

    pub fn stat(&self, ino: u64) -> Result<Inode> {
        if let Some(i) = self.inode_cache.get(&ino) {
            return Ok(i);
        }
        let e = self.epoch.load(SeqCst);
        let tx = self.j.db.begin_read()?;
        let t = tx.open_table(INODES)?;
        let Some(v) = t.get(ino)? else { return Err(anyhow::Error::new(FsError::NotFound).context(format!("no inode {ino}"))) };
        let i = Inode::decode(v.value())?;
        self.cache_put(e, || self.inode_cache.insert(ino, i.clone()));
        Ok(i)
    }

    /// Parent directory of a directory (".."); the root is its own parent.
    pub fn parent_of(&self, dir: u64) -> Result<u64> {
        if dir == ROOT_INO {
            return Ok(ROOT_INO);
        }
        let i = self.stat(dir)?;
        if i.kind != Kind::Dir {
            return Err(FsError::NotDir.into());
        }
        Ok(if i.parent == 0 { ROOT_INO } else { i.parent })
    }

    pub fn read_dir(&self, ino: u64) -> Result<Vec<(Vec<u8>, u64)>> {
        let e = self.epoch.load(SeqCst);
        let tx = self.j.db.begin_read()?;
        let t = tx.open_table(DIRENTS)?;
        let mut out = vec![];
        for r in t.range((ino, &[][..])..(ino + 1, &[][..]))? {
            let (k, v) = r?;
            out.push((k.value().1.to_vec(), v.value()));
        }
        self.cache_put(e, || {
            for (name, child) in &out {
                self.dentry_cache.insert(DentryKey(ino, name.clone()), *child);
            }
        });
        Ok(out)
    }

    pub fn readlink(&self, ino: u64) -> Result<Vec<u8>> {
        let tx = self.j.db.begin_read()?;
        let t = tx.open_table(INLINE)?;
        Ok(t.get(ino)?.ok_or(FsError::Invalid).context("symlink target missing")?.value()[2..].to_vec())
    }

    pub fn xattrs(&self, ino: u64) -> Result<Vec<(String, Vec<u8>)>> {
        if let Some(list) = self.xattr_list_cache.get(&ino) {
            return Ok((*list).clone());
        }
        let e = self.epoch.load(SeqCst);
        let tx = self.j.db.begin_read()?;
        let t = tx.open_table(XATTRS)?;
        let mut out = vec![];
        let mut total_bytes = 0usize;
        for r in t.range((ino, "")..(ino + 1, ""))? {
            let (k, v) = r?;
            let val = v.value().to_vec();
            total_bytes = total_bytes.saturating_add(val.len());
            out.push((k.value().1.to_string(), val));
        }
        if out.len() <= 32 && total_bytes <= XATTR_CACHE_MAX_VALUE {
            let cached = Arc::new(out.clone());
            self.cache_put(e, || self.xattr_list_cache.insert(ino, cached));
        }
        Ok(out)
    }

    pub fn get_xattr(&self, ino: u64, name: &str) -> Result<Option<Vec<u8>>> {
        if let Some(list) = self.xattr_list_cache.get(&ino) {
            return Ok(list.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()));
        }
        if let Some(cached) = self.xattr_cache.get(&XattrRef(ino, name)) {
            return Ok(cached.map(|v| v.to_vec()));
        }
        let e = self.epoch.load(SeqCst);
        let tx = self.j.db.begin_read()?;
        let t = tx.open_table(XATTRS)?;
        let val = t.get((ino, name))?.map(|v| v.value().to_vec());
        match &val {
            Some(v) if v.len() <= XATTR_CACHE_MAX_VALUE => {
                let arc: Arc<[u8]> = Arc::from(v.as_slice());
                self.cache_put(e, || self.xattr_cache.insert(XattrKey(ino, name.to_string()), Some(arc)));
            }
            Some(_) => {}
            None => {
                self.cache_put(e, || self.xattr_cache.insert(XattrKey(ino, name.to_string()), None));
            }
        }
        Ok(val)
    }

    // ------------------------------------------------------------------ data (read path)

    fn fetch_chunk(&self, id: &ChunkId, loc: Loc) -> Result<Arc<[u8]>> {
        let load = || -> Result<Arc<[u8]>> {
            let mut buf = uninit_vec(loc.raw_len as usize);
            self.segs.read_chunk(id, loc, &mut buf)?;
            Ok(Arc::from(buf))
        };
        match &self.cache {
            Some(c) => c.get_or_insert_with(id, load),
            None => load(),
        }
    }

    /// Drops all decoded chunks from the engine cache (benchmarks).
    pub fn clear_cache(&self) {
        if let Some(c) = &self.cache {
            c.clear();
        }
        self.media.clear_cache();
    }

    /// Gives memory back to macOS: every cache of the store — decoded chunks, file layouts, names,
    /// inodes, restored JPEGs — is emptied and malloc returns the freed pages. Nothing is lost:
    /// all of it is read again on demand. The daemon calls it when the disk has been idle for a
    /// while, after a profile change and on memory pressure. The staging ring's free slots give
    /// their pages back too. Returns the bytes given back (ring pages + what malloc released).
    pub fn release_memory(&self) -> usize {
        if let Some(c) = &self.cache {
            c.clear();
        }
        self.layout_cache.clear();
        self.dentry_cache.clear();
        self.neg_dentry_cache.clear();
        self.inode_cache.clear();
        self.xattr_cache.clear();
        self.xattr_list_cache.clear();
        self.readahead.lock().unwrap().clear();
        self.media.clear_cache();
        let ring = self.ring.read().unwrap().as_ref().map_or(0, |r| r.release_free_pages());
        let bufs = crate::segment::release_buffers();
        ring + bufs + relieve_malloc()
    }


    /// Layout of a regular file (sealed layouts are cached; hot files report `hot: true`).
    pub fn layout(&self, ino: u64) -> Result<Arc<Layout>> {
        if let Some(l) = self.layout_cache.get(&ino) {
            return Ok(l);
        }
        let inode = self.stat(ino)?;
        if inode.kind != Kind::File {
            return Err(anyhow::Error::new(FsError::IsDir).context(format!("inode {ino} is not a regular file")));
        }
        if inode.hot {
            return Ok(Arc::new(Layout::hot(inode.size)));
        }
        let e = self.epoch.load(SeqCst);
        let layout = self.load_layout(ino)?;
        if layout.hot {
            return Ok(Arc::new(layout));
        }
        let l = Arc::new(layout);
        self.cache_put(e, || self.layout_cache.insert(ino, l.clone()));
        Ok(l)
    }

    /// The layout as committed right now (never from the cache; see `Layout::extents`).
    pub(crate) fn load_layout(&self, ino: u64) -> Result<Layout> {
        let tx = self.j.db.begin_read()?;
        let inode = Inode::decode(tx.open_table(INODES)?.get(ino)?.ok_or(FsError::NotFound)?.value())?;
        if inode.kind != Kind::File {
            return Err(anyhow::Error::new(FsError::IsDir).context(format!("inode {ino} is not a regular file")));
        }
        if inode.hot {
            return Ok(Layout::hot(inode.size));
        }
        let layout = if let Some(v) = tx.open_table(INLINE)?.get(ino)? {
            let v = v.value();
            let mut out = vec![0u8; inode.size as usize];
            codec::decompress(Codec::from_tag(v[0], v[1] as i8)?, &v[2..], &mut out)?;
            Layout { size: inode.size, inline: Some(out), extents: Arc::new(vec![]), hot: false, overlay: vec![], raw_extents: 0 }
        } else {
            let ext = tx.open_table(EXTENTS)?;
            let chunks = tx.open_table(CHUNKS)?;
            let mut extents = vec![];
            for r in ext.range((ino, 0)..=(ino, u64::MAX))? {
                let (k, v) = r?;
                let (id, len) = decode_extent(v.value());
                let (loc, _) = decode_chunk(chunks.get(&id)?.context("dangling extent")?.value());
                ensure!(loc.raw_len == len, "extent/chunk length mismatch");
                extents.push((k.value().1, id, loc));
            }
            let raw_extents = extents.iter().filter(|e| is_raw(&e.2)).count();
            let mut overlay = vec![];
            if inode.cow {
                for r in tx.open_table(OVERLAY)?.range((ino, 0)..=(ino, u64::MAX))? {
                    let (k, v) = r?;
                    overlay.push((k.value().1, v.value()));
                }
            }
            Layout { size: inode.size, inline: None, extents: Arc::new(extents), hot: false, overlay, raw_extents }
        };
        Ok(layout)
    }

    /// (logical size, bytes stored in segments for this file's chunks incl. duplicates; overlay
    /// ranges of a copy-on-write file count at their logical size)
    pub fn file_footprint(&self, ino: u64) -> Result<(u64, u64)> {
        let l = self.layout(ino)?;
        if l.inline.is_some() || l.hot {
            return Ok((l.size, l.size));
        }
        let sealed: u64 = l.extents.iter().map(|(_, _, l)| l.stored_len as u64 + crate::segment::HEADER_LEN as u64).sum();
        Ok((l.size, sealed + l.overlay.iter().map(|r| r.1).sum::<u64>()))
    }

    /// Positional read, the primitive a filesystem front-end calls.
    ///
    /// Hot files are a pread of the hot file. For sealed files, sequential access is detected
    /// per inode and triggers parallel readahead: the chunks of a growing window (16 MB → 256 MB)
    /// ahead of the reader are decoded across the worker pool into the chunk cache. Without
    /// this a single-threaded zstd reader (~1.2 GB/s) would be slower than the SSD; with it,
    /// decode throughput scales with cores (the PS5 lesson: the decoder must outrun the drive).
    pub fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        // The unpublished tail of a file in the staging ring is served from there.
        if let Some(r) = self.ring_read(ino, offset, buf) {
            return r;
        }
        self.read_at_stored(ino, offset, buf)
    }

    /// `read_at` from the stored layout (extents, hot file, overlay).
    pub(crate) fn read_at_stored(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if let Some(r) = self.media_read_at(ino, offset, buf) {
            return r;
        }
        let mut last = None;
        for attempt in 0..4 {
            // Last attempt after hot/overlay bytes kept vanishing under the reader (seal batches,
            // streaming checkpoints punching the published prefix): read holding what every
            // such deletion holds — the seal gate (seal publishes, checkpoints) and the inode's
            // stripe (punches, deferred deletions) — so this one cannot be raced.
            let _stable = (attempt == 3).then(|| (self.seal_gate.read().unwrap(), self.stripe(ino).lock().unwrap()));
            let unlinks = self.hot_unlinks.load(SeqCst);
            let layout = self.layout(ino)?;
            let r = if layout.hot {
                self.read_hot(ino, layout.size, offset, buf)
            } else if layout.overlay.is_empty() {
                self.read_sealed(ino, &layout, offset, buf)
            } else {
                self.read_cow(ino, &layout, offset, buf)
            };
            if r.is_ok() && attempt < 3 && (layout.hot || !layout.overlay.is_empty()) && self.hot_unlinks.load(SeqCst) != unlinks {
                // A hot file / overlay was deleted while this read ran (see `hot_unlinks`).
                continue;
            }
            match r {
                Err(e) if attempt < 3 && (layout.hot || !layout.overlay.is_empty()) && e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {
                    // Sealed (and its hot file / overlay deleted) since `layout` looked: look again.
                    self.inode_cache.remove(&ino);
                    self.layout_cache.remove(&ino);
                    last = Some(e);
                }
                Err(e) if attempt < 2 && !layout.hot && !layout.extents.is_empty() => {
                    // A location in this layout may be stale (the segment was compacted after the
                    // layout was cached): reload it from the chunk table and try once more.
                    self.layout_cache.remove(&ino);
                    last = Some(e);
                }
                r => return r,
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("inode {ino}: hot/sealed state kept changing during read")))
    }

    /// Read of a copy-on-write file: overlay ranges come from the sparse hot overlay (zeros
    /// beyond its end), everything else from the sealed extents.
    fn read_cow(&self, ino: u64, layout: &Layout, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= layout.size {
            return Ok(0);
        }
        let want = buf.len().min((layout.size - offset) as usize);
        for (lo, hi, hot) in layout.pieces(offset, offset + want as u64) {
            let dst = &mut buf[(lo - offset) as usize..(hi - offset) as usize];
            if hot {
                let n = self.read_overlay(ino, lo, dst)?;
                ensure!(n == dst.len(), "short overlay read");
            } else {
                let n = self.read_sealed(ino, layout, lo, dst)?;
                ensure!(n == dst.len(), "short sealed read of a copy-on-write file");
            }
        }
        Ok(want)
    }

    /// Fills `buf` from the overlay of `ino` at `offset`; bytes beyond the overlay's end are
    /// zeros (a hole). Fails with NotFound if the overlay is gone (sealed meanwhile).
    fn read_overlay(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let f = match self.hot_fds.get(&ino) {
            Some(f) => f,
            None => match File::open(self.hot_path(ino)) {
                Ok(f) => Arc::new(f),
                // Still copy-on-write but no overlay file: its ranges are holes (a grow by
                // truncate). If it was sealed meanwhile, `hot_unlinks` makes the caller retry.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.stat(ino)?.cow => {
                    buf.fill(0);
                    return Ok(buf.len());
                }
                Err(e) => return Err(e.into()),
            },
        };
        let mut done = 0;
        while done < buf.len() {
            let n = f.read_at(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                buf[done..].fill(0);
                done = buf.len();
                break;
            }
            done += n;
        }
        Ok(done)
    }

    fn read_sealed(&self, ino: u64, layout: &Layout, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= layout.size {
            return Ok(0);
        }
        let want = buf.len().min((layout.size - offset) as usize);
        if let Some(data) = &layout.inline {
            buf[..want].copy_from_slice(&data[offset as usize..offset as usize + want]);
            return Ok(want);
        }
        let req_end = offset + want as u64;
        let list = layout.slice(offset, req_end);
        // Raw (incompressible) extents: readahead and the chunk cache would only add copies —
        // the kernel client already issues several 1 MB reads in parallel, and decode is a
        // memcpy. They are read straight from the segment (parallel preads of ≤ 2 MB runs),
        // verified, and copied once into the caller's buffer.
        let n_raw = list.iter().filter(|c| is_raw(&c.2)).count();
        if n_raw == list.len() {
            self.read_raw_direct(list, offset, &mut buf[..want])?;
            return Ok(want);
        }
        let compressible = layout.extents.len() - layout.raw_extents;
        let Some(cache) = &self.cache else {
            // No engine cache: decode straight into the caller's buffer, clipped to the request.
            let base = buf.as_mut_ptr() as usize;
            let batch: Vec<(ChunkId, Loc)> = list.iter().map(|c| (c.1, c.2)).collect();
            fetch_batch(&self.segs, Some(&*self.pool()), &batch, &|i, data| {
                let coff = list[i].0;
                let lo = coff.max(offset);
                let hi = (coff + data.len() as u64).min(req_end);
                if lo < hi {
                    // SAFETY: extents are disjoint, so each destination range is written by one task.
                    unsafe {
                        std::ptr::copy_nonoverlapping(data.as_ptr().add((lo - coff) as usize), (base + (lo - offset) as usize) as *mut u8, (hi - lo) as usize)
                    };
                }
                Ok(())
            })?;
            return Ok(want);
        };
        if compressible > 4 {
            // Sequential reader: extend the prefetched region in large steps (hysteresis keeps
            // this to one batched fetch per ~window/2 of progress). The window is bounded by a
            // quarter of the cache so that prefetched data is never evicted before it is read.
            let max_window = (cache.capacity() / 4).clamp(1 << 20, 256 << 20);
            let prefetch = {
                let mut ra = self.readahead.lock().unwrap();
                if ra.len() >= READAHEAD_MAX_ENTRIES && !ra.contains_key(&ino) {
                    ra.clear();
                }
                let st = ra.entry(ino).or_insert((0, 0, 0)); // a read from offset 0 counts as sequential
                let seq = st.0 == offset;
                st.1 = if seq { (st.1 * 2).clamp((16 << 20).min(max_window), max_window) } else { 0 };
                st.0 = req_end;
                let target = (req_end + st.1).min(layout.size);
                if seq && target > st.2.max(req_end) + st.1 / 2 {
                    let from = st.2.max(req_end);
                    st.2 = target;
                    Some((from, target))
                } else {
                    None
                }
            };
            if let Some((from, to)) = prefetch {
                let todo: Vec<(ChunkId, Loc)> = layout.slice(from, to).iter().filter(|c| !is_raw(&c.2) && cache.get(&c.1).is_none()).map(|c| (c.1, c.2)).collect();
                if !todo.is_empty() {
                    self.spawn_prefetch(todo);
                }
            }
        }
        // Mixed request: raw extents in one batched direct read, compressed ones via the cache.
        if n_raw > 0 {
            let raw: Vec<(u64, ChunkId, Loc)> = list.iter().filter(|c| is_raw(&c.2)).copied().collect();
            let lo = raw[0].0.max(offset);
            let last = raw.last().unwrap();
            let hi = (last.0 + last.2.raw_len as u64).min(req_end);
            self.read_raw_direct(&raw, lo, &mut buf[(lo - offset) as usize..(hi - offset) as usize])?;
        }
        let missing: Vec<(ChunkId, Loc)> = list.iter().filter(|c| !is_raw(&c.2) && cache.get(&c.1).is_none()).map(|c| (c.1, c.2)).collect();
        if missing.len() > 1 {
            fetch_batch(&self.segs, Some(&*self.pool()), &missing, &|i, data| {
                cache.insert(missing[i].0, Arc::from(data));
                Ok(())
            })?;
        }
        for (coff, id, loc) in list.iter().filter(|c| !is_raw(&c.2)) {
            let lo = (*coff).max(offset);
            let hi = (coff + loc.raw_len as u64).min(req_end);
            let data = self.fetch_chunk(id, *loc)?;
            buf[(lo - offset) as usize..(hi - offset) as usize].copy_from_slice(&data[(lo - coff) as usize..(hi - coff) as usize]);
        }
        Ok(want)
    }

    /// Serves the parts of `[offset, offset + buf.len())` covered by the raw extents in `list`
    /// (extents need not be contiguous; bytes of other extents in `buf` are left untouched):
    /// parallel preads of ≤ 2 MB runs, header + payload checksum verified, payload copied once.
    fn read_raw_direct(&self, list: &[(u64, ChunkId, Loc)], offset: u64, buf: &mut [u8]) -> Result<()> {
        let req_end = offset + buf.len() as u64;
        let locs: Vec<Loc> = list.iter().map(|c| c.2).collect();
        // Measured on a 3.5 GB incompressible archive, 8 MB requests: 0.5 MB runs 4.49 GB/s, 1 MB 4.70,
        // 2 MB 4.72, 4 MB 4.62, 8 MB 4.35 (pread-bound: the SSD, not the copy, is the limit).
        let run_cap = 2 << 20;
        let runs = crate::segment::plan_runs_max(&locs, run_cap);
        // plan_runs reads each location once: a chunk that occurs several times in the range
        // (repeated content) must be copied to every extent that references it.
        let mut by_pos: HashMap<(u32, u64), Vec<usize>> = HashMap::new();
        for (i, l) in locs.iter().enumerate() {
            by_pos.entry((l.segment, l.offset)).or_default().push(i);
        }
        let base = buf.as_mut_ptr() as usize;
        let serve_run = |run: &Vec<usize>| -> Result<()> {
            let first = locs[run[0]];
            let last = locs[*run.last().unwrap()];
            let span_end = last.offset + crate::segment::HEADER_LEN as u64 + last.stored_len as u64;
            let span = self.segs.read_span(first.segment, first.offset, span_end - first.offset)?;
            for &i in run {
                let (_, id, loc) = list[i];
                let rec = &span.bytes()[(loc.offset - first.offset) as usize..];
                let repaired;
                let payload: &[u8] = match crate::segment::verify_raw_record(&id, loc, rec) {
                    Ok(p) => p,
                    Err(e) if crate::segment::is_corrupt(&e) && self.segs.parity().enabled() => {
                        let mut buf = uninit_vec(loc.raw_len as usize);
                        self.segs.read_chunk(&id, loc, &mut buf)?;
                        repaired = buf;
                        &repaired
                    }
                    Err(e) => return Err(e),
                };
                for &j in &by_pos[&(loc.segment, loc.offset)] {
                    let coff = list[j].0;
                    let lo = coff.max(offset);
                    let hi = (coff + loc.raw_len as u64).min(req_end);
                    if lo < hi {
                        // SAFETY: extents are disjoint, so each destination range is written by one task.
                        unsafe {
                            std::ptr::copy_nonoverlapping(payload.as_ptr().add((lo - coff) as usize), (base + (lo - offset) as usize) as *mut u8, (hi - lo) as usize)
                        };
                    }
                }
            }
            Ok(())
        };
        if runs.len() == 1 {
            serve_run(&runs[0])
        } else {
            self.pool().install(|| runs.par_iter().try_for_each(serve_run))
        }
    }

    /// Asynchronous readahead: decodes `todo` on the worker pool into the chunk cache while the
    /// caller serves its own range. At most 4 tasks are in flight per store; a burst beyond
    /// that is simply dropped (the reader then fetches synchronously, as before).
    fn spawn_prefetch(&self, todo: Vec<(ChunkId, Loc)>) {
        let (Some(cache), inflight) = (&self.cache, &self.prefetch_inflight) else { return };
        if inflight.fetch_add(1, SeqCst) >= 4 {
            inflight.fetch_sub(1, SeqCst);
            return;
        }
        let (segs, cache, inflight) = (self.segs.clone(), cache.clone(), inflight.clone());
        self.pool().spawn(move || {
            let _ = fetch_batch(&segs, None, &todo, &|i, data| {
                cache.insert(todo[i].0, Arc::from(data));
                Ok(())
            });
            inflight.fetch_sub(1, SeqCst);
        });
    }

    fn read_hot(&self, ino: u64, size: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= size {
            return Ok(0);
        }
        let want = buf.len().min((size - offset) as usize);
        // Readers never populate the fd cache (see mutate.rs): a private fd is opened when the
        // file is not cached.
        let f = match self.hot_fds.get(&ino) {
            Some(f) => f,
            None => match File::open(self.hot_path(ino)) {
                Ok(f) => Arc::new(f),
                // A hot inode without a hot file is empty (created, never written).
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !self.stat(ino)?.hot => return Err(e.into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    buf[..want].fill(0);
                    return Ok(want);
                }
                Err(e) => return Err(e.into()),
            },
        };
        let mut done = 0;
        while done < want {
            let n = f.read_at(&mut buf[done..want], offset + done as u64)?;
            if n == 0 {
                // Size is recorded before the data lands (or the tail is a hole): zeros.
                buf[done..want].fill(0);
                done = want;
                break;
            }
            done += n;
        }
        Ok(done)
    }

    /// Reads a whole file, decoding its chunks in parallel (models aggressive readahead).
    pub fn read_file(&self, ino: u64) -> Result<Vec<u8>> {
        match self.read_file_once(ino) {
            Err(e) if is_stale_loc(&e) => {
                // A segment was compacted away under a cached layout: reload and retry.
                self.layout_cache.remove(&ino);
                self.read_file_once(ino)
            }
            r => r,
        }
    }

    fn read_file_once(&self, ino: u64) -> Result<Vec<u8>> {
        if let Some(r) = self.media_read_file(ino) {
            return r;
        }
        let layout = self.layout(ino)?;
        if layout.hot || !layout.overlay.is_empty() {
            let mut out = vec![0u8; layout.size as usize];
            let mut done = 0;
            while done < out.len() {
                let n = self.read_at(ino, done as u64, &mut out[done..])?;
                if n == 0 {
                    break;
                }
                done += n;
            }
            out.truncate(done);
            return Ok(out);
        }
        if let Some(v) = &layout.inline {
            return Ok(v.clone());
        }
        let mut out = uninit_vec(layout.size as usize);
        let base = out.as_mut_ptr() as usize;
        let list: Vec<(ChunkId, Loc)> = layout.extents.iter().map(|(_, id, loc)| (*id, *loc)).collect();
        let size = layout.size as usize;
        fetch_batch(&self.segs, Some(&*self.pool()), &list, &|i, data| {
            let off = layout.extents[i].0 as usize;
            ensure!(off + data.len() <= size, "extent beyond file size");
            // SAFETY: extents of one file are disjoint ranges inside `out`, which outlives the batch.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), (base + off) as *mut u8, data.len()) };
            Ok(())
        })?;
        Ok(out)
    }

    pub fn walk_files(&self) -> Result<Vec<(String, u64, u64)>> {
        let mut out = vec![];
        let mut stack = vec![(String::new(), ROOT_INO)];
        while let Some((prefix, ino)) = stack.pop() {
            for (name, child) in self.read_dir(ino)? {
                let path = format!("{prefix}/{}", String::from_utf8_lossy(&name));
                let i = self.stat(child)?;
                match i.kind {
                    Kind::Dir => stack.push((path, child)),
                    Kind::File => out.push((path, child, i.size)),
                    Kind::Symlink => {}
                }
            }
        }
        Ok(out)
    }

    /// The worker pool of the live profile (ingest, parallel reads, readahead). Work already
    /// running on a pool the profile switched away from finishes there.
    pub fn pool(&self) -> Arc<rayon::ThreadPool> {
        self.live.read().unwrap().pool.clone()
    }

    /// The pool of `threads` at `qos`, built once and kept (profile switches, the burst pool).
    fn pool_for(&self, threads: usize, qos: libc::qos_class_t) -> Result<Arc<rayon::ThreadPool>> {
        let key = (threads, qos as u32);
        let mut pools = self.pools.lock().unwrap();
        if let Some((_, pool)) = pools.iter().find(|(k, _)| *k == key) {
            return Ok(pool.clone());
        }
        let mut s = self.live_settings();
        s.threads = threads;
        s.qos = qos;
        let pool = Arc::new(s.thread_pool()?);
        pools.push((key, pool.clone()));
        Ok(pool)
    }

    /// The pool a streaming ingest step runs on: the live profile's — or, for a file in the
    /// staging ring while a writer is blocked on the ring (`ring_waiters`: an fsync drain,
    /// back-pressure in `write_at`), the max profile's (all cores, user-initiated QoS): that
    /// writer waits for exactly this work, and the balanced pool (half the P-cores) made a
    /// unique-data fsync ingest-bound at ~1.2 GB/s. Eco (battery, heat) keeps its own limits;
    /// the codec is the profile's either way. Chosen per `stream_windows` call (at most one
    /// publish step), so ingest returns to the profile's pool as soon as nobody waits.
    pub(crate) fn ingest_pool(&self, ring: bool) -> Arc<rayon::ThreadPool> {
        let live = self.pool();
        let pool = if ring && self.ring_waiters.load(SeqCst) > 0 && self.live_profile() != crate::profile::Profile::Eco {
            static BURST: std::sync::OnceLock<(usize, libc::qos_class_t)> = std::sync::OnceLock::new();
            let &(threads, qos) = BURST.get_or_init(|| {
                let m = crate::profile::Profile::Max.settings();
                (m.threads, m.qos)
            });
            match self.pool_for(threads, qos) {
                Ok(p) => {
                    self.burst_steps.fetch_add(1, Relaxed);
                    p
                }
                Err(_) => live,
            }
        } else {
            live
        };
        self.last_ingest_threads.store(pool.current_num_threads() as u64, Relaxed);
        pool
    }

    /// A writer blocked on the staging ring until the guard drops (see `ingest_pool`).
    pub(crate) fn ring_wait(&self) -> RingWait<'_> {
        self.ring_waiters.fetch_add(1, SeqCst);
        RingWait(&self.ring_waiters)
    }

    /// Diagnostics / tests: (ingest steps run on the burst pool so far, thread count of the pool
    /// of the last streaming ingest step).
    #[doc(hidden)]
    pub fn ingest_pool_stats(&self) -> (u64, usize) {
        (self.burst_steps.load(Relaxed), self.last_ingest_threads.load(Relaxed) as usize)
    }

    /// The settings in effect now (`settings` with the live profile's codec, threads, QoS and
    /// cache budget).
    pub fn live_settings(&self) -> Settings {
        self.live.read().unwrap().settings.clone()
    }

    /// The codec new chunks are compressed with (live profile).
    fn codec(&self) -> Codec {
        self.live.read().unwrap().settings.codec
    }

    pub fn live_profile(&self) -> crate::profile::Profile {
        self.live.read().unwrap().settings.profile
    }

    /// Switches the resource profile of a running store, without a restart and without
    /// stopping I/O: new chunks are compressed with the profile's codec, ingest and reads run on
    /// a pool with its thread count and QoS (pools are built once per (threads, QoS) and kept, so
    /// switching back is instant; tasks already running on the old pool finish there), and the
    /// decoded-chunk cache is resized in place to its budget (shrinking evicts). CDC parameters,
    /// inline threshold, direct I/O and parity never change live (they define what is on disk).
    /// A store opened without a chunk cache (`cache_bytes == 0`) keeps running without one.
    pub fn set_live_profile(&self, p: crate::profile::Profile) -> Result<()> {
        let want = p.settings();
        let pool = self.pool_for(want.threads, want.qos)?;
        let cache_bytes = if self.cache.is_some() { want.cache_bytes } else { 0 };
        let shrinks;
        {
            let mut live = self.live.write().unwrap();
            let s = &mut live.settings;
            shrinks = cache_bytes < s.cache_bytes;
            s.profile = p;
            s.threads = want.threads;
            s.qos = want.qos;
            s.codec = want.codec;
            s.cache_bytes = cache_bytes;
            live.pool = pool;
        }
        if let Some(c) = &self.cache {
            c.set_capacity(cache_bytes);
        }
        // A smaller budget must show at once, not when malloc next needs the pages. A larger one
        // (`auto` boosting as work starts) keeps what is cached.
        if shrinks {
            self.release_memory();
        }
        Ok(())
    }

    // ------------------------------------------------------------------ integrity

    /// Full scrub: every referenced chunk is read, checksum-verified, decoded and re-hashed
    /// with BLAKE3; refcounts are recomputed from extents and compared. Damage is reported,
    /// never repaired here (see `scrub_repair`); returns (chunks, bytes, errors).
    pub fn scrub(&self) -> Result<(u64, u64, Vec<String>)> {
        let (n, bytes, errors, _) = self.scrub_chunks()?;
        Ok((n, bytes, errors))
    }

    /// The chunk-level pass of a scrub; also returns the chunks whose record failed on the
    /// media (`(id, location, reason)`), for the file report of `scrub_repair`.
    #[allow(clippy::type_complexity)]
    fn scrub_chunks(&self) -> Result<(u64, u64, Vec<String>, Vec<(ChunkId, Loc, String)>)> {
        if self.j.shutdown.load(Relaxed) {
            bail!("shutdown requested");
        }
        let tx = self.j.db.begin_read()?;
        let chunks = tx.open_table(CHUNKS)?;
        let extents = tx.open_table(EXTENTS)?;
        let mut refs: HashMap<ChunkId, u64> = HashMap::new();
        for (idx, r) in extents.iter()?.enumerate() {
            if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            let (_, v) = r?;
            *refs.entry(decode_extent(v.value()).0).or_default() += 1;
        }
        let mut list = vec![];
        for (idx, r) in chunks.iter()?.enumerate() {
            if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            let (k, v) = r?;
            list.push((*k.value(), decode_chunk(v.value())));
        }
        let errors = Mutex::new(vec![]);
        let failed = Mutex::new(vec![]);
        // Chunks whose row is gone by the time they are read: dropped as garbage by a compaction
        // since the snapshot (a JPEG converted to JPEG XL, a file deleted) — checked once more
        // against the current extents at the end.
        let vanished = Mutex::new(vec![]);
        let bytes = AtomicU64::new(0);
        for (idx, id) in refs.keys().enumerate() {
            if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            if chunks.get(id).ok().flatten().is_none() {
                errors.lock().unwrap().push(format!("chunk {}: referenced by extents but missing from the chunk table", hex(&id[..8])));
            }
        }
        // Read RETIRED from the same snapshot and drop `tx` before running the test hook and
        // parallel chunk I/O (avoids false retired-segment errors on concurrent compaction and
        // avoids pinning old redb pages across the whole scrub).
        let retired: HashSet<u32> = match tx.open_table(RETIRED) {
            Ok(t) => t.iter()?.map(|r| r.map(|(k, _)| k.value())).collect::<std::result::Result<_, _>>()?,
            Err(redb::TableError::TableDoesNotExist(_)) => HashSet::new(),
            Err(e) => return Err(e.into()),
        };
        drop(chunks);
        drop(extents);
        drop(tx);
        for (idx, (id, (loc, _))) in list.iter().enumerate() {
            if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            if retired.contains(&loc.segment) {
                errors.lock().unwrap().push(format!("chunk {}: located in retired segment {}", hex(&id[..8]), loc.segment));
            }
        }
        let hook = self.scrub_hook.lock().unwrap().take();
        if let Some(f) = hook {
            f(self);
        }
        self.pool().install(|| -> Result<()> {
            list.par_iter().try_for_each(|(id, (loc, stored_refs))| -> Result<()> {
                if self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let mut buf = vec![0u8; loc.raw_len as usize];
                let mut loc = *loc;
                let mut res = self.segs.read_chunk_strict(id, loc, &mut buf);
                // Compacted since the snapshot (maybe more than once): verify the record where
                // the chunk lives now. Gone from the table: it was garbage when a compaction dropped
                // it (compaction drops only refcount-0 rows) — unless a file still points at it,
                // which the pass over the current extents below reports.
                for _ in 0..3 {
                    if !res.as_ref().is_err_and(is_stale_loc) {
                        break;
                    }
                    let now = (|| -> Result<Option<Loc>> { Ok(self.j.db.begin_read()?.open_table(CHUNKS)?.get(id)?.map(|v| decode_chunk(v.value()).0)) })();
                    match now {
                        Ok(Some(now)) if now != loc => {
                            loc = now;
                            res = self.segs.read_chunk_strict(id, loc, &mut buf);
                        }
                        Ok(None) => {
                            vanished.lock().unwrap().push(*id);
                            return Ok(());
                        }
                        _ => break,
                    }
                }
                let res = res.map_err(|e| {
                    // Name the missing dictionary rather than a generic decode error.
                    match self.segs.read_span(loc.segment, loc.offset, crate::segment::HEADER_LEN as u64).ok().and_then(|h| crate::segment::RecordHeader::decode(h.bytes()).ok()) {
                        Some(h) if matches!(h.codec, Codec::ZstdDict(d) if !codec::dict::is_loaded(d)) => e.context(format!("record needs a dictionary that is not loaded ({:?}; dicts/ incomplete)", h.codec)),
                        _ => e,
                    }
                });
                let res = res.and_then(|_| {
                    ensure!(blake3::hash(&buf).as_bytes() == id, "content hash mismatch");
                    let actual = refs.get(id).copied().unwrap_or(0);
                    ensure!(actual == *stored_refs, "refcount {stored_refs} != actual {actual}");
                    Ok(())
                });
                bytes.fetch_add(loc.raw_len as u64, Relaxed);
                if let Err(e) = res {
                    let msg = format!("{e:#}");
                    if crate::segment::is_corrupt(&e) || msg.contains("content hash mismatch") {
                        failed.lock().unwrap().push((*id, loc, msg.clone()));
                    }
                    errors.lock().unwrap().push(format!("chunk {}: {msg}", hex(&id[..8])));
                }
                Ok(())
            })
        })?;
        if self.j.shutdown.load(Relaxed) {
            bail!("shutdown requested");
        }
        let mut errors = errors.into_inner().unwrap();
        let vanished: HashSet<ChunkId> = vanished.into_inner().unwrap().into_iter().collect();
        if !vanished.is_empty() {
            let tx = self.j.db.begin_read()?;
            for (idx, r) in tx.open_table(EXTENTS)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let id = decode_extent(r?.1.value()).0;
                if vanished.contains(&id) {
                    errors.push(format!("chunk {}: referenced by a file but missing from the chunk table", hex(&id[..8])));
                }
            }
        }
        Ok((list.len() as u64, bytes.load(Relaxed), errors, failed.into_inner().unwrap()))
    }

    /// Namespace consistency check (metadata only, no data I/O): every dirent points at an
    /// existing inode, every directory's parent exists and is a directory, every extent points
    /// at a chunk of the right length, chunk refcounts match extents, hot flags and HOT rows
    /// agree, no inode is orphaned (unreachable from a dirent) or a directory linked twice.
    /// Returns the problems found (empty = consistent) and counts (inodes, dirents, extents).
    pub fn fsck(&self) -> Result<(Vec<String>, u64, u64, u64)> {
        let tx = self.j.db.begin_read()?;
        let inodes = tx.open_table(INODES)?;
        let dirents = tx.open_table(DIRENTS)?;
        let extents = tx.open_table(EXTENTS)?;
        let chunks = tx.open_table(CHUNKS)?;
        let hot = tx.open_table(HOT)?;
        let inline = tx.open_table(INLINE)?;
        let overlay = tx.open_table(OVERLAY)?;
        let media_rows = media::read_rows(&tx)?;
        let mut problems = vec![];
        let mut all: HashMap<u64, Inode> = HashMap::new();
        for r in inodes.iter()? {
            let (k, v) = r?;
            match Inode::decode(v.value()) {
                Ok(i) => { all.insert(k.value(), i); }
                Err(e) => problems.push(format!("inode {}: undecodable: {e}", k.value())),
            }
        }
        let mut links: HashMap<u64, u32> = HashMap::new();
        let mut n_dirents = 0u64;
        for r in dirents.iter()? {
            let (k, v) = r?;
            let (parent, name) = k.value();
            let child = v.value();
            n_dirents += 1;
            match all.get(&parent) {
                Some(p) if p.kind == Kind::Dir => {}
                Some(_) => problems.push(format!("dirent {parent}/{}: parent is not a directory", String::from_utf8_lossy(name))),
                None => problems.push(format!("dirent {parent}/{}: parent inode missing", String::from_utf8_lossy(name))),
            }
            match all.get(&child) {
                Some(c) => {
                    if c.kind == Kind::Dir && c.parent != parent && c.parent != 0 {
                        problems.push(format!("dir {child} at {parent}/{}: parent pointer says {}", String::from_utf8_lossy(name), c.parent));
                    }
                    *links.entry(child).or_default() += 1;
                }
                None => problems.push(format!("dirent {parent}/{} → missing inode {child}", String::from_utf8_lossy(name))),
            }
        }
        for (ino, i) in &all {
            let n = links.get(ino).copied().unwrap_or(0);
            if *ino == ROOT_INO {
                if i.kind != Kind::Dir { problems.push("root is not a directory".into()); }
                continue;
            }
            if n == 0 {
                problems.push(format!("inode {ino} ({:?}) is orphaned", i.kind));
            }
            if i.kind == Kind::Dir && n > 1 {
                problems.push(format!("directory {ino} has {n} names"));
            }
            if i.kind != Kind::Dir && n != i.nlink {
                problems.push(format!("inode {ino}: nlink {} but {n} dirents", i.nlink));
            }
            if i.kind == Kind::Dir && !all.get(&i.parent).is_some_and(|p| p.kind == Kind::Dir) {
                problems.push(format!("directory {ino}: parent {} missing or not a directory", i.parent));
            }
            let row = hot.get(*ino)?.map(|v| v.value());
            if (i.hot || i.cow) != row.is_some() {
                problems.push(format!("inode {ino}: hot flag {} cow {} but HOT row {}", i.hot, i.cow, row.is_some()));
            }
            if i.cow != row.is_some_and(|f| f & HOT_OVERLAY != 0) {
                problems.push(format!("inode {ino}: cow flag {} but HOT row flags {:?}", i.cow, row));
            }
            if i.hot && i.cow {
                problems.push(format!("inode {ino}: both hot and cow"));
            }
            if (i.hot || i.cow) && i.kind != Kind::File {
                problems.push(format!("inode {ino}: hot/cow but not a file"));
            }
            let jxl_row = matches!(media_rows.get(ino), Some(MediaRow::Jxl { .. }));
            if i.media != jxl_row || (i.media && (i.hot || i.cow || i.kind != Kind::File)) {
                problems.push(format!("inode {ino}: media flag {} but JPEG XL row {jxl_row} (hot {} cow {})", i.media, i.hot, i.cow));
            }
            if i.kind == Kind::Symlink && inline.get(*ino)?.is_none() {
                problems.push(format!("symlink {ino}: target missing"));
            }
            if i.kind == Kind::File {
                if let Some(v) = inline.get(*ino)? {
                    let v = v.value();
                    match v.get(..2).map(|h| Codec::from_tag(h[0], h[1] as i8)) {
                        Some(Ok(Codec::ZstdDict(id))) if !codec::dict::is_loaded(id) => problems.push(format!("file {ino}: inline data needs dictionary {id}, which is not loaded (dicts/ incomplete)")),
                        Some(Ok(_)) => {}
                        Some(Err(e)) => problems.push(format!("file {ino}: inline data has an unknown codec: {e}")),
                        None => problems.push(format!("file {ino}: inline row too short")),
                    }
                }
            }
        }
        let mut refs: HashMap<ChunkId, u64> = HashMap::new();
        let mut n_extents = 0u64;
        // Per sealed file: (offset, length, is_overlay) of every extent and overlay range; they
        // must tile [0, size) exactly.
        let mut pieces: HashMap<u64, Vec<(u64, u64, bool)>> = HashMap::new();
        for r in extents.iter()? {
            let (k, v) = r?;
            let (ino, off) = k.value();
            let (id, len) = decode_extent(v.value());
            n_extents += 1;
            *refs.entry(id).or_default() += 1;
            match chunks.get(&id)? {
                Some(c) => {
                    let (loc, _) = decode_chunk(c.value());
                    if loc.raw_len != len { problems.push(format!("extent {ino}@{off}: length {len} != chunk {}", loc.raw_len)); }
                }
                None => problems.push(format!("extent {ino}@{off} → missing chunk {}", hex(&id[..8]))),
            }
            match all.get(&ino) {
                Some(i) if i.kind == Kind::File && !i.hot => pieces.entry(ino).or_default().push((off, len as u64, false)),
                Some(i) => problems.push(format!("extent {ino}@{off}: inode is {:?} hot={}", i.kind, i.hot)),
                None => problems.push(format!("extent {ino}@{off}: inode missing")),
            }
        }
        for r in overlay.iter()? {
            let (k, v) = r?;
            let (ino, off) = k.value();
            let len = v.value();
            match all.get(&ino) {
                Some(i) if i.kind == Kind::File && i.cow => pieces.entry(ino).or_default().push((off, len, true)),
                Some(i) => problems.push(format!("overlay {ino}@{off}: inode is {:?} hot={} cow={}", i.kind, i.hot, i.cow)),
                None => problems.push(format!("overlay {ino}@{off}: inode missing")),
            }
            if len == 0 {
                problems.push(format!("overlay {ino}@{off}: empty range"));
            }
        }
        for (ino, i) in &all {
            if i.kind == Kind::File && !i.hot {
                let has_inline = inline.get(*ino)?.is_some();
                let mut list = pieces.remove(ino).unwrap_or_default();
                list.sort_unstable();
                let mut end = 0u64;
                let mut prev_overlay = false;
                for (off, len, ov) in &list {
                    if *off != end { problems.push(format!("{} {ino}@{off}: gap or overlap (expected offset {end})", if *ov { "overlay" } else { "extent" })); }
                    if *ov && prev_overlay { problems.push(format!("overlay {ino}@{off}: adjacent overlay ranges not merged")); }
                    prev_overlay = *ov;
                    end = off + len;
                }
                if has_inline && end != 0 { problems.push(format!("file {ino}: both inline data and extents")); }
                // A JPEG XL file's extents hold the JPEG XL bitstream, not the (larger) original.
                let expect = match media_rows.get(ino) {
                    Some(MediaRow::Jxl { orig_len, jxl_len, .. }) if i.media => {
                        if *orig_len != i.size { problems.push(format!("file {ino}: JPEG XL row says {orig_len} bytes, inode {}", i.size)); }
                        *jxl_len
                    }
                    _ => i.size,
                };
                if !has_inline && end != expect { problems.push(format!("file {ino}: extents/overlay cover {end} of {expect} bytes")); }
                if i.cow && !list.iter().any(|p| p.2) { problems.push(format!("file {ino}: cow flag but no overlay ranges")); }
                if i.cow && has_inline { problems.push(format!("file {ino}: cow flag on an inline file")); }
            }
        }
        let seg_files: HashMap<u32, u64> = self.segs.list_ids()?.into_iter().map(|sid| (sid, self.segs.file_len(sid).unwrap_or(0))).collect();
        let retired = match tx.open_table(RETIRED) {
            Ok(t) => t.iter()?.map(|r| r.map(|(k, _)| k.value())).collect::<std::result::Result<HashSet<u32>, _>>()?,
            Err(redb::TableError::TableDoesNotExist(_)) => HashSet::new(),
            Err(e) => return Err(e.into()),
        };
        for r in chunks.iter()? {
            let (k, v) = r?;
            let (loc, stored) = decode_chunk(v.value());
            let actual = refs.get(k.value()).copied().unwrap_or(0);
            if stored != actual { problems.push(format!("chunk {}: refcount {stored} != {actual} extents", hex(&k.value()[..8]))); }
            match seg_files.get(&loc.segment) {
                None => problems.push(format!("chunk {}: segment {} does not exist", hex(&k.value()[..8]), loc.segment)),
                Some(&len) if loc.offset + crate::segment::HEADER_LEN as u64 + loc.stored_len as u64 > len => {
                    problems.push(format!("chunk {}: record at seg {} off {} extends past the file ({len} bytes)", hex(&k.value()[..8]), loc.segment, loc.offset))
                }
                _ => {}
            }
            if retired.contains(&loc.segment) {
                problems.push(format!("chunk {}: points into retired segment {}", hex(&k.value()[..8]), loc.segment));
            }
        }
        // Folded-name index: every name is reachable through its folded key, every key names an
        // existing entry, and keys more than one spelling shares are marked (FOLD_VARIANTS).
        {
            let folded = tx.open_table(FOLDED)?;
            let marked: HashSet<(u64, Vec<u8>)> = match tx.open_table(FOLD_VARIANTS) {
                Ok(t) => t.iter()?.filter_map(|r| r.ok()).map(|(k, _)| (k.value().0, k.value().1.to_vec())).collect(),
                Err(_) => HashSet::new(),
            };
            let mut per_key: HashMap<(u64, Vec<u8>), u32> = HashMap::new();
            for r in dirents.iter()? {
                let (k, _) = r?;
                let (parent, name) = k.value();
                *per_key.entry((parent, fold_name(name))).or_default() += 1;
            }
            for ((parent, key), n) in &per_key {
                match folded.get((*parent, &key[..]))? {
                    None => problems.push(format!("dir {parent}: no folded-index entry for key {:?}", String::from_utf8_lossy(key))),
                    Some(v) if dirents.get((*parent, v.value()))?.is_none() => {
                        problems.push(format!("dir {parent}: folded key {:?} names missing {:?}", String::from_utf8_lossy(key), String::from_utf8_lossy(v.value())))
                    }
                    Some(_) => {}
                }
                if *n > 1 && !marked.contains(&(*parent, key.clone())) {
                    problems.push(format!("dir {parent}: {n} spellings share folded key {:?} but it is not marked", String::from_utf8_lossy(key)));
                }
            }
            for r in folded.iter()? {
                let (k, _) = r?;
                let (parent, key) = k.value();
                if !per_key.contains_key(&(parent, key.to_vec())) {
                    problems.push(format!("dir {parent}: stale folded-index entry {:?}", String::from_utf8_lossy(key)));
                }
            }
        }
        Ok((problems, all.len() as u64, n_dirents, n_extents))
    }

    /// Rebuilds the chunk table from the segments themselves: every record header carries the
    /// full chunk id, lengths and codec, and the payload checksum is verified before a record
    /// is trusted. Refcounts are recomputed from extents. Safe to run at any time; this is the
    /// recovery path if `kraken.redb`'s chunk table is damaged or lost.
    pub fn rebuild_chunk_index(&self) -> Result<(u64, u64, u64)> {
        let _ingest = self.ingest_lock.lock().unwrap();
        self.index_gen.fetch_add(1, SeqCst);
        self.segs.rotate()?;
        let retired = self.retired_segments()?;
        let mut found: HashMap<ChunkId, Loc> = HashMap::new();
        let mut rejected = 0u64;
        for sid in self.segs.list_ids()? {
            if retired.contains(&sid) {
                continue; // compacted: its live records have newer copies
            }
            self.segs.scan(sid, |off, h, payload| {
                if xxhash_rust::xxh3::xxh3_64(payload) != h.payload_xxh3 {
                    rejected += 1;
                    return Ok(());
                }
                // Newest copy wins: compaction only ever copies records into higher segment ids.
                found.insert(h.id, Loc { segment: sid, offset: off, stored_len: h.stored_len, raw_len: h.raw_len });
                Ok(())
            })?;
        }
        let referenced = self.durable_txn(|tx| {
            let mut referenced = 0u64;
            let mut refs: HashMap<ChunkId, u64> = HashMap::new();
            for r in tx.open_table(EXTENTS)?.iter()? {
                let (_, v) = r?;
                *refs.entry(decode_extent(v.value()).0).or_default() += 1;
            }
            let mut chunks = tx.open_table(CHUNKS)?;
            chunks.retain(|_, _| false)?;
            for (id, loc) in &found {
                let n = refs.get(id).copied().unwrap_or(0);
                referenced += (n > 0) as u64;
                chunks.insert(id, &encode_chunk(*loc, n))?;
            }
            for (id, _) in refs.iter().filter(|(id, _)| !found.contains_key(*id)) {
                bail!("extent references chunk {} which exists in no segment (data loss)", hex(&id[..8]));
            }
            let next = self.segs.list_ids()?.last().map(|m| m + 1).unwrap_or(1) as u64;
            tx.open_table(SUPER)?.insert("next_segment", next)?;
            Ok(referenced)
        }, || self.layout_cache.clear())?;
        Ok((found.len() as u64, referenced, rejected))
    }

    /// Instant copy-on-write snapshot of the metadata DB (APFS clonefile). Keeping a few
    /// generations gives a fallback if the live DB is ever damaged.
    pub fn snapshot_metadata(&self) -> Result<PathBuf> {
        self.checkpoint()?;
        let _w = self.j.wlock.lock().unwrap();
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
        let dst = self.root.join(format!("kraken.redb.snap-{ts}"));
        let (a, b) = (CString::new(self.root.join("kraken.redb").as_os_str().as_bytes())?, CString::new(dst.as_os_str().as_bytes())?);
        ensure!(unsafe { libc::clonefile(a.as_ptr(), b.as_ptr(), 0) } == 0, "clonefile: {}", std::io::Error::last_os_error());
        Ok(dst)
    }

    /// Per-table (entries, stored bytes) — grounds the RAM budget for metadata caching.
    pub fn table_sizes(&self) -> Result<Vec<(&'static str, u64, u64)>> {
        let tx = self.j.db.begin_read()?;
        let mut out = vec![];
        macro_rules! t { ($name:expr, $def:expr) => {{
            let t = tx.open_table($def)?;
            let st = t.stats()?;
            out.push(($name, t.len()?, st.stored_bytes() + st.metadata_bytes()));
        }}; }
        t!("chunks", CHUNKS); t!("inodes", INODES); t!("dirents", DIRENTS); t!("extents", EXTENTS); t!("inline", INLINE); t!("xattrs", XATTRS); t!("hot", HOT);
        Ok(out)
    }

    /// Exact space accounting (cached until the next mutation).
    pub fn stats(&self) -> Result<Stats> {
        self.stats_impl(false)
    }

    /// Space accounting for statfs: like `stats()`, but under a mutation storm a value younger
    /// than `STATS_TTL` (1 s) is served even if stale — libc `opendir()` calls `fstatfs()` for
    /// every directory, and a full recount per directory would dominate a `cp -R`.
    pub fn stats_fast(&self) -> Result<Stats> {
        self.stats_impl(true)
    }

    /// Test hook: `f` runs once, inside the next scrub, right after it took its snapshot of the
    /// chunk table — so that a deletion and a compaction race the scrub deterministically.
    pub fn test_after_scrub_snapshot(&self, f: impl FnOnce(&StoreInner) + Send + 'static) {
        *self.scrub_hook.lock().unwrap() = Some(Box::new(f));
    }

    /// Space accounting for statfs: the last computed value whatever its age — a scan only when
    /// there is none yet. When warm, `logical_bytes` and `inodes` are refreshed O(1) from
    /// `statfs_fast()`. Callers that only need `(logical_bytes, inodes)` should call
    /// `statfs_fast()` directly so cold startup never stalls on a 5-table scan.
    pub fn stats_cached(&self) -> Result<Stats> {
        if let Some((_, s, _)) = &self.stats_cache.lock().unwrap().0 {
            let mut s = s.clone();
            let (logical, inodes) = self.statfs_fast();
            s.logical_bytes = logical;
            s.inodes = inodes;
            return Ok(s);
        }
        self.stats_fast()
    }

    fn stats_impl(&self, allow_stale: bool) -> Result<Stats> {
        let want_exact = !allow_stale;
        let check_cache = || -> Option<Stats> {
            let c = self.stats_cache.lock().unwrap();
            if let Some((at, s, exact)) = &c.0 {
                let fresh_enough = !c.1 || (allow_stale && at.elapsed() < STATS_TTL);
                if fresh_enough && (!want_exact || *exact) {
                    return Some(s.clone());
                }
            }
            None
        };
        if let Some(s) = check_cache() {
            return Ok(s);
        }
        // Single-flight: concurrent callers share one scan instead of stampeding redb's cache.
        let _flight = self.stats_flight.lock().unwrap();
        if let Some(s) = check_cache() {
            return Ok(s);
        }
        let e0 = self.epoch.load(SeqCst);
        let s = self.compute_stats(want_exact)?;
        let mut c = self.stats_cache.lock().unwrap();
        let dirty = self.epoch.load(SeqCst) != e0;
        let keep_existing = !want_exact && !dirty && !c.1 && c.0.as_ref().is_some_and(|(_, _, ex)| *ex);
        if !keep_existing {
            c.0 = Some((Instant::now(), s.clone(), want_exact));
            c.1 = dirty;
        }
        Ok(s)
    }

    /// Number of inodes (O(1); for FSSTAT).
    pub fn inode_count(&self) -> Result<u64> {
        let tx = self.j.db.begin_read()?;
        Ok(tx.open_table(INODES)?.len()?)
    }

    /// `disk`: also stat every hot file for its allocated size (slow with many hot files;
    /// `stats_fast` reports hot_disk_bytes = hot_bytes instead).
    fn compute_stats(&self, disk: bool) -> Result<Stats> {
        if self.j.shutdown.load(Relaxed) {
            bail!("shutdown requested");
        }
        // Snapshot the read transaction together with zeroed calibration deltas under `wlock`
        // (~microseconds) so we can calibrate `j.statfs` accurately afterwards even if mutations
        // run concurrently during the table scan.
        let tx = {
            let _w = self.j.wlock.lock().unwrap();
            self.j.statfs.cal_logical.store(0, SeqCst);
            self.j.statfs.cal_inodes.store(0, SeqCst);
            self.j.db.begin_read()?
        };
        let mut s = Stats::default();
        let mut hot_inos = Vec::new();
        {
            for (idx, r) in tx.open_table(INODES)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let (k, v) = r?;
                let i = Inode::decode(v.value())?;
                s.inodes += 1;
                if i.kind == Kind::File {
                    s.files += 1;
                    s.logical_bytes += i.size;
                    if i.hot {
                        s.hot_files += 1;
                        s.hot_bytes += i.size;
                    }
                    if i.cow {
                        s.cow_files += 1;
                    }
                    if i.hot || i.cow {
                        if !disk {
                            s.hot_disk_bytes += if i.hot { i.size } else { 0 };
                        } else {
                            hot_inos.push(k.value());
                        }
                    }
                }
            }
            let inodes = tx.open_table(INODES)?;
            for (idx, r) in tx.open_table(DIRENTS)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let (k, v) = r?;
                if is_appledouble(k.value().1) {
                    if let Some(i) = inodes.get(v.value())? {
                        s.appledouble_files += (Inode::decode(i.value())?.kind == Kind::File) as u64;
                    }
                }
            }
            for (idx, r) in tx.open_table(OVERLAY)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let (_, v) = r?;
                s.cow_bytes += v.value();
            }
            if !disk {
                s.hot_disk_bytes += s.cow_bytes;
            }
            for (idx, r) in tx.open_table(HOT)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let (k, v) = r?;
                let ino = k.value();
                if v.value() & HOT_SEAL_DECLINED == 0 {
                    continue;
                }
                // Written since the decision (live state; generation 0 = untouched since open):
                // pending again until the next pass judges it.
                let rewritten = self.hot[(ino % self.hot.len() as u64) as usize].lock().unwrap().get(&ino).is_some_and(|st| {
                    let g = st.generation.load(SeqCst);
                    g > 0 && g != st.declined_generation.load(SeqCst)
                });
                if let (false, Some(i)) = (rewritten, inodes.get(ino)?) {
                    let i = Inode::decode(i.value())?;
                    if i.hot && i.kind == Kind::File {
                        s.hot_declined += 1;
                        s.hot_declined_bytes += i.size;
                    }
                }
            }
            for (idx, r) in tx.open_table(CHUNKS)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let (_, v) = r?;
                let (loc, refs) = decode_chunk(v.value());
                s.unique_chunks += 1;
                s.unique_raw_bytes += loc.raw_len as u64;
                s.stored_chunk_bytes += loc.stored_len as u64;
                s.referenced_chunk_bytes += loc.raw_len as u64 * refs;
                if refs == 0 {
                    s.garbage_chunks += 1;
                    s.garbage_bytes += loc.stored_len as u64 + crate::segment::HEADER_LEN as u64;
                }
                if refs >= 64 {
                    s.hot_chunks += 1;
                    s.hot_chunk_bytes += loc.stored_len as u64 + crate::segment::HEADER_LEN as u64;
                }
            }
        }
        // Drop the redb ReadTransaction BEFORE filesystem metadata/directory syscalls so we
        // never pin old redb pages or thrash its cache across slow stat/readdir calls.
        drop(tx);
        // Calibrate live O(1) STATFS counters from this exact snapshot + any concurrent deltas.
        {
            let _w = self.j.wlock.lock().unwrap();
            let exact_l = s.logical_bytes.saturating_add_signed(self.j.statfs.cal_logical.load(SeqCst));
            let exact_n = s.inodes.saturating_add_signed(self.j.statfs.cal_inodes.load(SeqCst));
            let prev_l = self.j.statfs.logical.swap(exact_l, SeqCst);
            let prev_n = self.j.statfs.inodes.swap(exact_n, SeqCst);
            if self.j.statfs.needs_sync.swap(false, SeqCst) || prev_l != exact_l || prev_n != exact_n {
                self.j.statfs.dirty_persist.store(true, SeqCst);
            }
        }
        for (idx, ino) in hot_inos.into_iter().enumerate() {
            if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            if let Ok(md) = std::fs::metadata(self.hot_path(ino)) {
                s.hot_disk_bytes += md.st_blocks() * 512;
            }
        }
        s.segment_bytes = self.segs.disk_usage()?;
        s.parity_bytes = self.parity_disk_usage();
        s.unindexed_bytes = s.segment_bytes.saturating_sub(s.stored_chunk_bytes + s.unique_chunks * crate::segment::HEADER_LEN as u64);
        s.metadata_bytes = std::fs::metadata(self.root.join("kraken.redb"))?.len();
        Ok(s)
    }
}

/// The dictionary set loaded into this process: (file name, BLAKE3 of its bytes), sorted.
static PROCESS_DICTS: Mutex<Option<Vec<(String, [u8; 32])>>> = Mutex::new(None);

/// Registers the store's dictionaries. The codec registry is process-wide and keyed by id, and
/// frames are only checked by id — so one process may only ever serve ONE dictionary set: a
/// second store with a different `dicts/` would either replace dictionaries the first store's
/// records decode with (silently wrong bytes) or write records against dictionaries it does not
/// have on disk (unreadable after a restart). Such an open is refused.
fn load_dictionaries(root: &Path) -> Result<()> {
    let dir = root.join("dicts");
    let mut set = vec![];
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd {
            let p = e?.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()).filter(|n| n.ends_with(".zdict")).map(str::to_string) else { continue };
            set.push((name, *blake3::hash(&std::fs::read(&p)?).as_bytes()));
        }
    }
    set.sort();
    let mut cur = PROCESS_DICTS.lock().unwrap();
    match &*cur {
        Some(loaded) if *loaded == set => Ok(()),
        Some(loaded) => bail!(
            "{} has compression dictionaries {:?}, but this process already serves a store with {:?}: open it in a separate process",
            root.display(), set.iter().map(|s| &s.0).collect::<Vec<_>>(), loaded.iter().map(|s| &s.0).collect::<Vec<_>>()
        ),
        None => {
            codec::dict::load_dir(&dir).with_context(|| format!("load dictionaries of {}", root.display()))?;
            *cur = Some(set);
            Ok(())
        }
    }
}

/// Adds `name` to the folded-name index unless another spelling holds that key already.
/// Indexes `name` under its folded key, unless another spelling already owns the key: then the
/// pair is recorded in FOLD_VARIANTS (see there).
pub(crate) fn folded_insert(tx: &redb::WriteTransaction, folded: &mut redb::Table<'_, (u64, &'static [u8]), &'static [u8]>, parent: u64, name: &[u8]) -> Result<()> {
    let key = fold_name(name);
    let owner = folded.get((parent, &key[..]))?.map(|v| v.value() != name);
    match owner {
        None => {
            folded.insert((parent, &key[..]), name)?;
        }
        Some(true) => {
            tx.open_table(FOLD_VARIANTS)?.insert((parent, &key[..]), 1)?;
        }
        Some(false) => {}
    }
    Ok(())
}

/// In-place format upgrade. v1 → v2: directories get parent pointers (".." resolution); the HOT
/// table is created. v2 → v3: the OVERLAY table is created (the inode `cow` bit is a previously
/// unused bit of the state byte, so v2 records decode unchanged). v4 → v5: the MEDIA table is
/// created (the inode `media` bit is another unused bit of the state byte).
fn migrate(db: &redb::Database) -> Result<()> {
    let fmt = db.begin_read()?.open_table(SUPER)?.get("format")?.map(|v| v.value()).unwrap_or(0);
    if fmt == FORMAT_VERSION {
        return Ok(());
    }
    let mut tx = db.begin_write()?;
    tx.set_durability(Durability::Immediate)?;
    tx.set_quick_repair(true);
    {
        if fmt < 2 {
            let mut inodes = tx.open_table(INODES)?;
            let mut updates = vec![];
            for r in tx.open_table(DIRENTS)?.iter()? {
                let (k, v) = r?;
                let (parent, child) = (k.value().0, v.value());
                let cur = inodes.get(child)?.map(|iv| Inode::decode(iv.value())).transpose()?;
                if let Some(mut i) = cur {
                    if i.parent == 0 {
                        i.parent = parent;
                        updates.push((child, i));
                    }
                }
            }
            for (ino, i) in updates {
                inodes.insert(ino, &i.encode()[..])?;
            }
            let root = inodes.get(ROOT_INO)?.map(|rv| Inode::decode(rv.value())).transpose()?;
            if let Some(mut r) = root {
                r.parent = ROOT_INO;
                inodes.insert(ROOT_INO, &r.encode()[..])?;
            }
            tx.open_table(HOT)?;
        }
        tx.open_table(OVERLAY)?;
        tx.open_table(RETIRED)?;
        if fmt < 4 {
            // (Re)build the folded-name index; the first name of a case-variant pair (possible
            // in a store written case-sensitively) wins, the other stays reachable exactly.
            let mut folded = tx.open_table(FOLDED)?;
            folded.retain(|_, _| false)?;
            for r in tx.open_table(DIRENTS)?.iter()? {
                let (k, _) = r?;
                let (parent, name) = k.value();
                let key = fold_name(name);
                if folded.get((parent, &key[..]))?.is_none() {
                    folded.insert((parent, &key[..]), name)?;
                }
            }
        }
        if fmt < 5 {
            // JPEG XL media rows (no existing data changes: no inode has the media bit yet).
            tx.open_table(MEDIA)?;
        }
        if fmt < 6 {
            // Record the folded keys that more than one spelling shares (usually none).
            let mut variants = tx.open_table(FOLD_VARIANTS)?;
            let mut seen: std::collections::HashSet<(u64, Vec<u8>)> = std::collections::HashSet::new();
            for r in tx.open_table(DIRENTS)?.iter()? {
                let (k, _) = r?;
                let (parent, name) = k.value();
                let key = fold_name(name);
                if !seen.insert((parent, key.clone())) {
                    variants.insert((parent, &key[..]), 1)?;
                }
            }
        }
        tx.open_table(SUPER)?.insert("format", FORMAT_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

/// Batched fetch: adjacent records are read with one large pread per run, runs are read in
/// parallel and every record is verified and decoded in parallel. `sink(i, data)` gets the
/// decoded bytes of `chunks[i]` (duplicates within `chunks` are all delivered). `pool` is None
/// when already running on a pool worker (background prefetch).
fn fetch_batch(segs: &Segments, pool: Option<&rayon::ThreadPool>, chunks: &[(ChunkId, Loc)], sink: &(dyn Fn(usize, &[u8]) -> Result<()> + Sync)) -> Result<()> {
    let locs: Vec<Loc> = chunks.iter().map(|c| c.1).collect();
    let mut by_pos: HashMap<(u32, u64), Vec<usize>> = HashMap::new();
    for (i, l) in locs.iter().enumerate() {
        by_pos.entry((l.segment, l.offset)).or_default().push(i);
    }
    let runs = crate::segment::plan_runs(&locs);
    let serve = |run: &Vec<usize>, parallel: bool| -> Result<()> {
        let first = locs[run[0]];
        let last = locs[*run.last().unwrap()];
        let span_end = last.offset + crate::segment::HEADER_LEN as u64 + last.stored_len as u64;
        let span = segs.read_span(first.segment, first.offset, span_end - first.offset)?;
        let one = |&i: &usize| -> Result<()> {
            let (id, loc) = chunks[i];
            let mut out = uninit_vec(loc.raw_len as usize);
            if let Err(e) = crate::segment::decode_record(&id, loc, &span.bytes()[(loc.offset - first.offset) as usize..], &mut out) {
                // Checksum failure inside a batched span: re-read this one record through
                // the parity-repairing path (or fail with the original error).
                if !(crate::segment::is_corrupt(&e) && segs.parity().enabled()) {
                    return Err(e);
                }
                segs.read_chunk(&id, loc, &mut out)?;
            }
            for &j in &by_pos[&(loc.segment, loc.offset)] {
                sink(j, &out)?;
            }
            Ok(())
        };
        if parallel { run.par_iter().try_for_each(one) } else { run.iter().try_for_each(one) }
    };
    // Small request (one run of ≤ 4 records, i.e. a small file): decoding on the calling
    // thread is cheaper than handing off to the pool — the hand-off costs more than a
    // zstd decode of a few KB, and a filesystem server already runs requests in parallel.
    if runs.len() == 1 && runs[0].len() <= 4 {
        return serve(&runs[0], false);
    }
    match pool {
        Some(p) => p.install(|| runs.par_iter().try_for_each(|r| serve(r, true))),
        None => runs.par_iter().try_for_each(|r| serve(r, true)),
    }
}

/// A buffer that is fully overwritten before it is read (pread / decode target): skips the
/// zeroing that `vec![0; n]` does for every chunk on the read path.
fn uninit_vec(n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n);
    // SAFETY: u8 has no invalid bit patterns; every caller writes all n bytes before reading.
    unsafe { v.set_len(n) };
    v
}

/// The error came from a location that no longer exists (a segment retired by compaction, or a
/// hot file / overlay deleted): the caller should re-resolve and retry.
/// An error a test hook (`stop_logged_publish_at`, `stop_ring_at`) raised on purpose: nothing
/// recovers from it in-process — the test simulates the crash next.
pub(crate) fn is_test_hook(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("(test hook)")
}

pub(crate) fn is_stale_loc(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

mod memory_pressure {
    #[repr(C)]
    struct DispatchSourceType(u8);
    type DispatchSource = *mut libc::c_void;
    type DispatchQueue = *mut libc::c_void;
    const DISPATCH_MEMORYPRESSURE_WARN: usize = 0x02;
    const DISPATCH_MEMORYPRESSURE_CRITICAL: usize = 0x04;

    unsafe extern "C" {
        static _dispatch_source_type_memorypressure: DispatchSourceType;
        fn dispatch_source_create(ty: *const DispatchSourceType, handle: usize, mask: usize, queue: DispatchQueue) -> DispatchSource;
        fn dispatch_source_set_event_handler_f(source: DispatchSource, handler: extern "C" fn(*mut libc::c_void));
        fn dispatch_set_context(object: DispatchSource, context: *mut libc::c_void);
        fn dispatch_get_context(object: DispatchSource) -> *mut libc::c_void;
        fn dispatch_source_get_data(source: DispatchSource) -> usize;
        fn dispatch_resume(object: DispatchSource);
        fn dispatch_get_global_queue(identifier: isize, flags: usize) -> DispatchQueue;
    }

    struct Ctx {
        on_pressure: Box<dyn Fn() + Send + Sync>,
        source: DispatchSource,
    }

    extern "C" fn on_pressure(ctx: *mut libc::c_void) {
        let ctx = unsafe { &*(ctx as *const Ctx) };
        let level = unsafe { dispatch_source_get_data(ctx.source) };
        if level & (DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL) != 0 {
            (ctx.on_pressure)();
        }
    }

    pub fn watch(on_pressure_cb: Box<dyn Fn() + Send + Sync>) {
        unsafe {
            let queue = dispatch_get_global_queue(libc::qos_class_t::QOS_CLASS_UTILITY as isize, 0);
            let source = dispatch_source_create(&_dispatch_source_type_memorypressure, 0, DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL, queue);
            if source.is_null() {
                return;
            }
            // Lives for the process lifetime, like the dispatch source itself.
            let ctx = Box::into_raw(Box::new(Ctx { on_pressure: on_pressure_cb, source }));
            dispatch_set_context(source, ctx as *mut _);
            dispatch_source_set_event_handler_f(source, on_pressure);
            let _ = dispatch_get_context(source);
            dispatch_resume(source);
        }
    }
}

/// See `mutate::mutprof`.
pub fn mutprof_report() -> String {
    mutate::mutprof::report()
}

/// The write-path profiles that are switched on (KRAKEN_IO_PROFILE → `ioprof`,
/// KRAKEN_MUT_PROFILE → `mutprof`), for the periodic ingest log line; None when both are off.
/// Reading resets the counters.
pub fn profile_report() -> Option<String> {
    let mut parts = vec![];
    if ioprof::on() {
        parts.push(format!("io profile: {}", ioprof::report()));
    }
    if mutate::mutprof::on() {
        parts.push(format!("mutation profile: {}", mutate::mutprof::report()));
    }
    (!parts.is_empty()).then(|| parts.join(" | "))
}

#[cfg(test)]
mod fold_variant_tests {
    use super::*;

    fn settings() -> Settings {
        let mut s = crate::profile::Profile::Balanced.settings();
        s.cache_bytes = 16 << 20;
        s.threads = 2;
        s
    }

    /// Two spellings of one folded key in a directory (a store written case-sensitively): the
    /// format-6 migration records the key, removing its owner hands it to the other spelling,
    /// and once one spelling is left the key is no longer marked. Keys held by one name are
    /// never marked (so renames and unlinks never scan their directory).
    #[test]
    fn a_shared_folded_key_passes_to_the_remaining_spelling() {
        let dir = std::env::temp_dir().join(format!("kraken-foldvar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::create(&dir, settings()).unwrap();
        let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
        let (a, _) = st.create_file(d, b"readme", 0o644, true).unwrap();
        st.create_file(d, b"other", 0o644, true).unwrap();
        let b = st.next_ino.fetch_add(1, SeqCst);
        {
            // A second spelling written directly (as an old case-sensitive store had it) and the
            // store put back to format 5.
            let tx = st.j.db.begin_write().unwrap();
            {
                let mut inodes = tx.open_table(INODES).unwrap();
                let bytes = inodes.get(a).unwrap().unwrap().value().to_vec();
                inodes.insert(b, &bytes[..]).unwrap();
                let mut hot = tx.open_table(HOT).unwrap();
                if let Some(v) = hot.get(a).unwrap().map(|v| v.value()) {
                    hot.insert(b, v).unwrap();
                }
                tx.open_table(DIRENTS).unwrap().insert((d, &b"README"[..]), b).unwrap();
                tx.open_table(SUPER).unwrap().insert("format", 5).unwrap();
                tx.open_table(SUPER).unwrap().insert("next_inode", b + 1).unwrap();
            }
            tx.commit().unwrap();
        }
        drop(st);
        let st = Store::open(&dir, settings()).unwrap();
        let marked = |st: &Store| -> Vec<(u64, Vec<u8>)> {
            let tx = st.j.db.begin_read().unwrap();
            let t = tx.open_table(FOLD_VARIANTS).unwrap();
            t.iter().unwrap().map(|r| { let (k, _) = r.unwrap(); (k.value().0, k.value().1.to_vec()) }).collect()
        };
        assert_eq!(marked(&st), vec![(d, fold_name(b"readme"))], "only the shared key is marked");
        assert!(dir.join("kraken.redb.format-5").exists(), "the format-5 metadata is kept");
        assert_eq!(st.fsck().unwrap().0, Vec::<String>::new(), "fsck: folded index consistent");
        assert_eq!(st.lookup_child(d, b"ReadMe").unwrap(), Some(a), "the first spelling owns the key");
        st.unlink(d, b"readme").unwrap();
        assert_eq!(st.lookup_child(d, b"ReadMe").unwrap(), Some(b), "the other spelling took the key over");
        assert!(marked(&st).is_empty(), "one spelling left: no longer shared");
        st.rename(d, b"README", d, b"notes").unwrap();
        assert_eq!(st.lookup_child(d, b"NOTES").unwrap(), Some(b));
        assert_eq!(st.lookup_child(d, b"readme").unwrap(), None);
        assert!(st.lookup_child(d, b"OTHER").unwrap().is_some());
        assert_eq!(st.fsck().unwrap().0, Vec::<String>::new());
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod deferred_delete_tests {
    use super::*;

    /// A deletion that became durable while another thread holds its inode's stripe (e.g. a
    /// truncate materializing a sealed file whose inode shares the stripe) must not make
    /// `run_deferred_deletes` wait for that stripe while it holds `delete_lock`: the stripe
    /// holder's own `mutate` ends in `run_deferred_deletes` too — the 29 Sep deadlock. The
    /// deletion is postponed, and done once the stripe is free.
    #[test]
    fn deferred_deletes_never_wait_for_a_stripe() {
        let dir = std::env::temp_dir().join(format!("kraken-defdel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = crate::profile::Profile::Balanced.settings();
        s.cache_bytes = 16 << 20;
        s.threads = 2;
        let st = Arc::new(Store::create(&dir, s).unwrap());
        let (a, _) = st.create_file(ROOT_INO, b"a", 0o644, true).unwrap();
        st.write_at(a, 0, b"hello").unwrap();
        let hot = st.hot_path(a);
        assert!(hot.exists());
        // Another thread holds a's stripe (as ensure_hot_locked does for a colliding inode).
        let guard = st.stripe(a).lock().unwrap();
        st.unlink(ROOT_INO, b"a").unwrap();
        // Make the removal durable and apply the ready deletions from another thread: it must
        // return although the stripe is held.
        let st2 = st.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            st2.checkpoint().unwrap();
            st2.run_deferred_deletes();
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("run_deferred_deletes waited for a stripe held elsewhere");
        assert!(hot.exists(), "postponed while the stripe is held");
        drop(guard);
        st.run_deferred_deletes();
        assert!(!hot.exists(), "deleted at the next pass");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
