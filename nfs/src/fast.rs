//! `FastUnpack`: instant unpack-on-use local shadow cache for NFS (no-kext) users.
//!
//! Sealed compressed files that are high-speed binaries/assets (executable bit, binary/asset
//! extensions, repeated access within 30 s) or explicitly pinned over the control socket are
//! unpacked in the background into `<store>/fast-cache/` as temporary read-only shadow copies.
//! Subsequent NFS READs verify `(size, mtime_ns, ctime_ns)` and serve directly via `pread(2)`
//! (zero decompression CPU, kernel page cache).
//!
//! Safety & zero-data-loss invariants:
//! - The compressed copy in segments is NEVER modified or removed; shadow files are disposable.
//! - `<store>/fast-cache/` (`0700`) is wiped completely on startup, `shutdown()`, and `Drop`.
//! - Every write, truncate, setattr (size/mtime), rename-overwrite, or unlink calls
//!   `invalidate(ino)` which cancels any in-flight unpack and unlinks the shadow file immediately.
//! - Before publishing an unpacked file, `(size, mtime_ns, ctime_ns, !hot, !cow)` and the
//!   per-unpack cancellation flag are re-checked under the state lock so concurrent writes can
//!   NEVER serve stale data.
//! - Enforces a strict total byte budget (LRU eviction), per-file size bounds, idle TTL eviction,
//!   and a minimum free SSD guard (evicting all shadow files immediately if SSD free space drops
//!   below the guard).

use kraken_core::meta::{Inode, Kind};
use kraken_core::store::Store;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// High-speed extensions that unpack immediately on first read.
const HOT_EXTENSIONS: &[&str] = &[
    "dylib",
    "so",
    "pak",
    "bundle",
    "unity3d",
    "assets",
    "bin",
    "gguf",
    "safetensors",
    "wasm",
    "dat",
];

const REPEAT_WINDOW: Duration = Duration::from_secs(30);
const MAX_QUEUED_JOBS: usize = 64;
const MAX_HOT_EXT_INOS: usize = 16_384;
const MAX_RECENT_ACCESS: usize = 8_192;

#[derive(Clone, Copy, Debug)]
pub struct FastUnpackConfig {
    /// Maximum total bytes held in `<store>/fast-cache/` (default 2 GiB; `KRAKEN_FAST_UNPACK_MB`).
    pub max_bytes: u64,
    /// Maximum number of open cached shadow files (FD cap; default 512).
    pub max_entries: usize,
    /// Maximum size of a single cached file (default 512 MiB).
    pub max_file_bytes: u64,
    /// Minimum size of a single auto-unpacked file (default 256 KiB).
    pub min_file_bytes: u64,
    /// Minimum free SSD bytes required to unpack or retain cached shadow files (default 4 GiB).
    pub min_free_bytes: u64,
    /// Number of background unpack worker threads (default 3, bounded 1..=4).
    pub workers: usize,
    /// Idle duration after which unused shadow files are evicted (default 10 min).
    pub idle_ttl: Duration,
}

impl Default for FastUnpackConfig {
    fn default() -> Self {
        Self {
            max_bytes: 2 << 30,
            max_entries: 512,
            max_file_bytes: 512 << 20,
            min_file_bytes: 256 << 10,
            min_free_bytes: 4 << 30,
            workers: 3,
            idle_ttl: Duration::from_secs(600),
        }
    }
}

impl FastUnpackConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("KRAKEN_FAST_UNPACK_MB") {
            if let Ok(mb) = v.trim().parse::<u64>() {
                cfg.max_bytes = mb << 20;
            }
        }
        cfg
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FastUnpackStats {
    pub enabled: bool,
    pub cached_files: usize,
    pub cached_bytes: u64,
    pub hits: u64,
    pub unpacks: u64,
}

impl FastUnpackStats {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.enabled,
            "cached_files": self.cached_files,
            "cached_bytes": self.cached_bytes,
            "hits": self.hits,
            "unpacks": self.unpacks,
        })
    }
}

struct Entry {
    #[allow(dead_code)]
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    path: PathBuf,
    file: Arc<File>,
    last_used: Instant,
}

struct UnpackJob {
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    store: Arc<Store>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<u64, Entry>,
    total_bytes: u64,
    in_flight: HashMap<u64, Arc<AtomicBool>>,
    hot_ext_inos: HashSet<u64>,
    recent_access: HashMap<u64, (Instant, u32)>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<UnpackJob>,
    stopped: bool,
}

struct WorkerState {
    queue: Mutex<Queue>,
    cv: Condvar,
}

struct ByteBudgetGuard<'a> {
    counter: &'a AtomicU64,
    bytes: u64,
}

impl Drop for ByteBudgetGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, SeqCst);
    }
}

pub struct FastUnpack {
    cache_dir: PathBuf,
    cfg: FastUnpackConfig,
    enabled: AtomicBool,
    stopped: AtomicBool,
    seq: AtomicU64,
    hits: AtomicU64,
    unpacks: AtomicU64,
    inflight_bytes: AtomicU64,
    t0: Instant,
    last_activity_ms: AtomicU64,
    inner: Mutex<Inner>,
    worker_state: Arc<WorkerState>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl FastUnpack {
    pub fn new(store_root: &Path, enabled: bool) -> Arc<Self> {
        Self::with_config(store_root, enabled, FastUnpackConfig::from_env())
    }

    pub fn with_config(store_root: &Path, enabled: bool, cfg: FastUnpackConfig) -> Arc<Self> {
        let cache_dir = store_root.join("fast-cache");
        // Always clean any leftover shadow files from a previous crash/run.
        let _ = std::fs::remove_dir_all(&cache_dir);
        if enabled {
            let _ = create_cache_dir(&cache_dir);
        }
        let worker_state = Arc::new(WorkerState {
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
        });
        let worker_count = cfg.workers.clamp(1, 4);
        let me = Arc::new(Self {
            cache_dir,
            cfg,
            enabled: AtomicBool::new(enabled),
            stopped: AtomicBool::new(false),
            seq: AtomicU64::new(1),
            hits: AtomicU64::new(0),
            unpacks: AtomicU64::new(0),
            inflight_bytes: AtomicU64::new(0),
            t0: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            inner: Mutex::new(Inner::default()),
            worker_state: worker_state.clone(),
            workers: Mutex::new(Vec::with_capacity(worker_count)),
        });
        let mut handles = Vec::with_capacity(worker_count);
        for i in 0..worker_count {
            let ws = worker_state.clone();
            let weak: Weak<FastUnpack> = Arc::downgrade(&me);
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("kraken-fast-{i}"))
                .spawn(move || worker_loop(ws, weak))
            {
                handles.push(h);
            }
        }
        *me.workers.lock().unwrap_or_else(|e| e.into_inner()) = handles;
        me
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        if on && self.stopped.load(SeqCst) {
            return;
        }
        let prev = self.enabled.swap(on, SeqCst);
        if on {
            if self.stopped.load(SeqCst) {
                self.enabled.store(false, SeqCst);
                return;
            }
            let _ = create_cache_dir(&self.cache_dir);
        } else if prev {
            self.evict_all();
        }
    }

    #[cfg(test)]
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    pub fn idle_ttl(&self) -> Duration {
        self.cfg.idle_ttl
    }

    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Time since the last cache hit or unpack; `Duration::MAX` when nothing is cached.
    pub fn idle_for(&self) -> Duration {
        let has_entries = !self.inner.lock().unwrap_or_else(|e| e.into_inner()).entries.is_empty();
        if !has_entries {
            return Duration::MAX;
        }
        Duration::from_millis(self.now_ms().saturating_sub(self.last_activity_ms.load(Relaxed)))
    }

    /// Records a filename for `ino` so high-speed binary/asset extensions unpack on first read.
    pub fn note_name(&self, ino: u64, name: &[u8]) {
        if !has_hot_extension(name) {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.hot_ext_inos.len() >= MAX_HOT_EXT_INOS && !g.hot_ext_inos.contains(&ino) {
            g.hot_ext_inos.clear();
        }
        g.hot_ext_inos.insert(ino);
    }

    /// Reads `[offset, offset + buf.len())` from the local unpacked shadow copy if present and its
    /// `(size, mtime_ns, ctime_ns)` metadata matches exactly. Returns `None` on cache miss or
    /// metadata mismatch (automatically invalidating stale entries).
    pub fn read_at(
        &self,
        ino: u64,
        size: u64,
        mtime_ns: i64,
        ctime_ns: i64,
        offset: u64,
        buf: &mut [u8],
    ) -> Option<usize> {
        if !self.is_enabled() || self.stopped.load(Relaxed) {
            return None;
        }
        let mut stale_path = None;
        let file = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let matches = g.entries.get(&ino).is_some_and(|e| {
                e.size == size && e.mtime_ns == mtime_ns && e.ctime_ns == ctime_ns
            });
            if !matches {
                if let Some(old) = g.entries.remove(&ino) {
                    g.total_bytes = g.total_bytes.saturating_sub(old.size);
                    stale_path = Some(old.path);
                }
                None
            } else {
                let e = g.entries.get_mut(&ino).unwrap();
                e.last_used = Instant::now();
                Some(e.file.clone())
            }
        };
        if let Some(p) = stale_path {
            let _ = std::fs::remove_file(&p);
            return None;
        }
        let file = file?;
        let want = buf.len().min(size.saturating_sub(offset) as usize);
        let mut filled = 0usize;
        while filled < want {
            match file.read_at(&mut buf[filled..want], offset + filled as u64) {
                Ok(0) => {
                    // Unexpected EOF on shadow file (truncated / damaged): invalidate and fall
                    // back to authoritative BLAKE3-verified Store::read_at.
                    self.invalidate(ino);
                    return None;
                }
                Ok(n) => filled += n,
                Err(_) => {
                    self.invalidate(ino);
                    return None;
                }
            }
        }
        if filled < want {
            self.invalidate(ino);
            return None;
        }
        self.hits.fetch_add(1, Relaxed);
        self.last_activity_ms.store(self.now_ms(), Relaxed);
        Some(filled)
    }

    /// Convenience wrapper for NFSv3 `read`: returns `(bytes, eof)` if served from the cache.
    pub fn try_read(&self, ino: u64, inode: &Inode, offset: u64, count: u32) -> Option<(Vec<u8>, bool)> {
        if !self.is_enabled() || self.stopped.load(Relaxed) {
            return None;
        }
        let want = (count as u64).min(inode.size.saturating_sub(offset)) as usize;
        let mut buf = vec![0u8; want];
        let n = self.read_at(ino, inode.size, inode.mtime_ns, inode.ctime_ns, offset, &mut buf)?;
        if n < want {
            self.invalidate(ino);
            return None;
        }
        buf.truncate(n);
        let eof = offset.saturating_add(n as u64) >= inode.size;
        Some((buf, eof))
    }

    /// Evaluates whether a sealed file should be unpacked in the background and queues a
    /// deduplicated unpack job if eligible.
    pub fn consider_unpack(&self, ino: u64, inode: &Inode, store: &Arc<Store>) {
        if !self.is_enabled() || self.stopped.load(Relaxed) || self.cfg.max_bytes == 0 || self.cfg.max_entries == 0 {
            return;
        }
        if inode.kind != Kind::File
            || inode.hot
            || inode.cow
            || inode.size < self.cfg.min_file_bytes
            || inode.size > self.cfg.max_file_bytes
            || inode.size > self.cfg.max_bytes
        {
            return;
        }

        let cancelled = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.entries.get(&ino).is_some_and(|e| {
                e.size == inode.size && e.mtime_ns == inode.mtime_ns && e.ctime_ns == inode.ctime_ns
            }) {
                return;
            }
            if g.in_flight.contains_key(&ino) {
                return;
            }
            let is_exec = (inode.mode & 0o111) != 0;
            let is_hot_ext = g.hot_ext_inos.contains(&ino);
            let now = Instant::now();
            if g.recent_access.len() >= MAX_RECENT_ACCESS && !g.recent_access.contains_key(&ino) {
                g.recent_access.retain(|_, (first, _)| now.saturating_duration_since(*first) <= REPEAT_WINDOW);
            }
            let count = match g.recent_access.get_mut(&ino) {
                Some((first, c)) if now.saturating_duration_since(*first) <= REPEAT_WINDOW => {
                    *c = c.saturating_add(1);
                    *c
                }
                _ => {
                    g.recent_access.insert(ino, (now, 1));
                    1
                }
            };
            let hot_repeat = count >= 2;
            if !(is_exec || is_hot_ext || hot_repeat) {
                return;
            }
            // Check SSD free space before committing an in-flight slot (release lock first if low).
            let free = self.free_space();
            if free < self.cfg.min_free_bytes {
                drop(g);
                self.evict_all();
                return;
            }
            let inflight = self.inflight_bytes.load(Relaxed);
            if free < self.cfg.min_free_bytes.saturating_add(inflight).saturating_add(inode.size) {
                return;
            }
            let c = Arc::new(AtomicBool::new(false));
            g.in_flight.insert(ino, c.clone());
            c
        };

        let job = UnpackJob {
            ino,
            size: inode.size,
            mtime_ns: inode.mtime_ns,
            ctime_ns: inode.ctime_ns,
            store: store.clone(),
            cancelled: cancelled.clone(),
        };
        let mut q = self.worker_state.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.stopped || q.jobs.len() >= MAX_QUEUED_JOBS {
            drop(q);
            self.remove_in_flight(ino, &cancelled);
            return;
        }
        q.jobs.push_back(job);
        self.worker_state.cv.notify_one();
    }

    /// Synchronously unpacks `ino` into the cache (control-socket `fast_unpack` command or tests).
    /// Bypasses the extension/exec/repeat heuristic while still enforcing enabled, sealed state,
    /// max file size, budget, and free-space guards.
    pub fn unpack_now(&self, ino: u64, store: &Arc<Store>) -> anyhow::Result<bool> {
        anyhow::ensure!(self.is_enabled(), "fast_unpack is disabled");
        anyhow::ensure!(!self.stopped.load(Relaxed), "fast_unpack is shut down");
        anyhow::ensure!(self.cfg.max_bytes > 0, "fast_unpack budget is 0");
        anyhow::ensure!(self.cfg.max_entries > 0, "fast_unpack max_entries is 0");
        let inode = store.stat(ino)?;
        anyhow::ensure!(inode.kind == Kind::File, "inode {ino} is not a regular file");
        anyhow::ensure!(!inode.hot && !inode.cow, "inode {ino} is not sealed");
        anyhow::ensure!(inode.size > 0, "inode {ino} is empty");
        anyhow::ensure!(
            inode.size <= self.cfg.max_file_bytes && inode.size <= self.cfg.max_bytes,
            "inode {ino} ({} bytes) exceeds fast_unpack limit",
            inode.size
        );
        let free = self.free_space();
        if free < self.cfg.min_free_bytes {
            self.evict_all();
            anyhow::bail!("free space ({} MiB) below fast_unpack guard ({} MiB)", free >> 20, self.cfg.min_free_bytes >> 20);
        }
        let inflight = self.inflight_bytes.load(Relaxed);
        anyhow::ensure!(
            free >= self.cfg.min_free_bytes.saturating_add(inflight).saturating_add(inode.size),
            "insufficient free space to unpack inode {ino}"
        );

        let cancelled = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.entries.get(&ino).is_some_and(|e| {
                e.size == inode.size && e.mtime_ns == inode.mtime_ns && e.ctime_ns == inode.ctime_ns
            }) {
                return Ok(true);
            }
            if g.in_flight.contains_key(&ino) {
                return Ok(true);
            }
            let c = Arc::new(AtomicBool::new(false));
            g.in_flight.insert(ino, c.clone());
            c
        };

        let ok = self.run_unpack(UnpackJob {
            ino,
            size: inode.size,
            mtime_ns: inode.mtime_ns,
            ctime_ns: inode.ctime_ns,
            store: store.clone(),
            cancelled,
        });
        Ok(ok)
    }

    /// Immediately invalidates any cached shadow copy for `ino` and cancels any in-flight unpack.
    pub fn invalidate(&self, ino: u64) {
        let removed_path = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = g.in_flight.get(&ino) {
                c.store(true, SeqCst);
            }
            g.recent_access.remove(&ino);
            g.entries.remove(&ino).map(|e| {
                g.total_bytes = g.total_bytes.saturating_sub(e.size);
                e.path
            })
        };
        if let Some(p) = removed_path {
            let _ = std::fs::remove_file(&p);
        }
    }

    /// Evicts entries unused for at least `max_idle` (or all entries if SSD free space dropped
    /// below `min_free_bytes`). Returns `(evicted_files, evicted_bytes)`.
    pub fn evict_idle(&self, max_idle: Duration) -> (usize, u64) {
        if self.free_space() < self.cfg.min_free_bytes {
            return self.evict_all();
        }
        let now = Instant::now();
        let mut to_unlink = Vec::new();
        let mut evicted_bytes = 0u64;
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.recent_access.retain(|_, (first, _)| now.saturating_duration_since(*first) <= REPEAT_WINDOW);
            let stale: Vec<u64> = g
                .entries
                .iter()
                .filter(|(_, e)| now.saturating_duration_since(e.last_used) >= max_idle)
                .map(|(&ino, _)| ino)
                .collect();
            for ino in stale {
                if let Some(e) = g.entries.remove(&ino) {
                    g.total_bytes = g.total_bytes.saturating_sub(e.size);
                    evicted_bytes += e.size;
                    to_unlink.push(e.path);
                }
            }
        }
        let count = to_unlink.len();
        for p in to_unlink {
            let _ = std::fs::remove_file(&p);
        }
        (count, evicted_bytes)
    }

    /// Evicts every cached shadow file immediately and cancels all in-flight unpacks.
    pub fn evict_all(&self) -> (usize, u64) {
        let (to_unlink, evicted_bytes) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for c in g.in_flight.values() {
                c.store(true, SeqCst);
            }
            let bytes = g.total_bytes;
            g.total_bytes = 0;
            let paths: Vec<PathBuf> = g.entries.drain().map(|(_, e)| e.path).collect();
            (paths, bytes)
        };
        let count = to_unlink.len();
        for p in to_unlink {
            let _ = std::fs::remove_file(&p);
        }
        (count, evicted_bytes)
    }

    pub fn stats(&self) -> FastUnpackStats {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        FastUnpackStats {
            enabled: self.is_enabled(),
            cached_files: g.entries.len(),
            cached_bytes: g.total_bytes,
            hits: self.hits.load(Relaxed),
            unpacks: self.unpacks.load(Relaxed),
        }
    }

    /// Stops background workers, closes all shadow files, and removes `<store>/fast-cache/`.
    /// Safe to call multiple times.
    pub fn shutdown(&self) {
        self.stopped.store(true, SeqCst);
        {
            let mut q = self.worker_state.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.stopped = true;
            for job in q.jobs.drain(..) {
                job.cancelled.store(true, SeqCst);
            }
            self.worker_state.cv.notify_all();
        }
        self.evict_all();
        let cur_id = std::thread::current().id();
        let handles: Vec<JoinHandle<()>> = self.workers.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        for h in handles {
            if h.thread().id() != cur_id {
                let _ = h.join();
            }
        }
        let _ = std::fs::remove_dir_all(&self.cache_dir);
    }

    /// Waits until all currently queued and in-flight unpacks finish (tests).
    #[cfg(test)]
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let t0 = Instant::now();
        loop {
            let busy = {
                let q_busy = !self.worker_state.queue.lock().unwrap().jobs.is_empty();
                let f_busy = !self.inner.lock().unwrap().in_flight.is_empty();
                q_busy || f_busy
            };
            if !busy {
                return true;
            }
            if t0.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn free_space(&self) -> u64 {
        let probe = if self.cache_dir.exists() {
            self.cache_dir.as_path()
        } else {
            self.cache_dir.parent().unwrap_or(self.cache_dir.as_path())
        };
        crate::free_space(probe)
    }

    fn remove_in_flight(&self, ino: u64, cancelled: &Arc<AtomicBool>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.in_flight.get(&ino).is_some_and(|c| Arc::ptr_eq(c, cancelled)) {
            g.in_flight.remove(&ino);
        }
    }

    fn try_reserve_inflight(&self, size: u64, free: u64) -> Option<ByteBudgetGuard<'_>> {
        let mut cur = self.inflight_bytes.load(SeqCst);
        loop {
            let next = cur.saturating_add(size);
            if next > self.cfg.max_bytes || free < self.cfg.min_free_bytes.saturating_add(next) {
                return None;
            }
            match self.inflight_bytes.compare_exchange_weak(cur, next, SeqCst, SeqCst) {
                Ok(_) => return Some(ByteBudgetGuard { counter: &self.inflight_bytes, bytes: size }),
                Err(actual) => cur = actual,
            }
        }
    }

    fn handle_io_err(&self, err: &std::io::Error) {
        if err.raw_os_error() == Some(libc::ENOSPC)
            || err.raw_os_error() == Some(libc::EDQUOT)
            || self.free_space() < self.cfg.min_free_bytes
        {
            self.evict_all();
        }
    }

    fn run_unpack(&self, job: UnpackJob) -> bool {
        struct InFlightGuard<'a> {
            fast: &'a FastUnpack,
            ino: u64,
            cancelled: Arc<AtomicBool>,
        }
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                self.fast.remove_in_flight(self.ino, &self.cancelled);
            }
        }
        let _guard = InFlightGuard {
            fast: self,
            ino: job.ino,
            cancelled: job.cancelled.clone(),
        };

        let abort = || job.cancelled.load(SeqCst) || self.stopped.load(SeqCst) || !self.is_enabled();
        if abort() || self.cfg.max_entries == 0 {
            return false;
        }
        let free = self.free_space();
        if free < self.cfg.min_free_bytes {
            self.evict_all();
            return false;
        }
        let Some(_budget_guard) = self.try_reserve_inflight(job.size, free) else {
            return false;
        };
        if create_cache_dir(&self.cache_dir).is_err() {
            return false;
        }

        let seq = self.seq.fetch_add(1, Relaxed);
        let tmp_path = self.cache_dir.join(format!("{}.{seq}.tmp", job.ino));
        let final_path = self.cache_dir.join(format!("{}.{seq}", job.ino));

        let mut tmp_file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
        {
            Ok(f) => f,
            Err(e) => {
                self.handle_io_err(&e);
                return false;
            }
        };

        // Read the file in 4 MiB chunks (Store::read_at decompresses overlapping chunks in parallel).
        const CHUNK: usize = 4 << 20;
        let mut buf = vec![0u8; (job.size as usize).min(CHUNK)];
        let mut off = 0u64;
        while off < job.size {
            if abort() {
                drop(tmp_file);
                let _ = std::fs::remove_file(&tmp_path);
                return false;
            }
            let want = (job.size - off).min(buf.len() as u64) as usize;
            let mut got = 0usize;
            while got < want {
                match job.store.read_at(job.ino, off + got as u64, &mut buf[got..want]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(_) => {
                        drop(tmp_file);
                        let _ = std::fs::remove_file(&tmp_path);
                        return false;
                    }
                }
            }
            if got == 0 {
                drop(tmp_file);
                let _ = std::fs::remove_file(&tmp_path);
                return false;
            }
            if let Err(e) = tmp_file.write_all(&buf[..got]) {
                drop(tmp_file);
                let _ = std::fs::remove_file(&tmp_path);
                self.handle_io_err(&e);
                return false;
            }
            off += got as u64;
        }
        drop(tmp_file);
        if off != job.size || abort() {
            let _ = std::fs::remove_file(&tmp_path);
            return false;
        }

        if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
            let _ = std::fs::remove_file(&tmp_path);
            self.handle_io_err(&e);
            return false;
        }
        let Ok(ro_file) = File::open(&final_path) else {
            let _ = std::fs::remove_file(&final_path);
            return false;
        };

        // Re-verify metadata against the store before publishing so concurrent writes never leave
        // stale data in the cache.
        let Ok(cur) = job.store.stat(job.ino) else {
            let _ = std::fs::remove_file(&final_path);
            return false;
        };
        if cur.size != job.size
            || cur.mtime_ns != job.mtime_ns
            || cur.ctime_ns != job.ctime_ns
            || cur.hot
            || cur.cow
        {
            let _ = std::fs::remove_file(&final_path);
            return false;
        }

        let mut to_unlink = Vec::new();
        let published = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if job.cancelled.load(SeqCst)
                || self.stopped.load(SeqCst)
                || !self.is_enabled()
                || job.size > self.cfg.max_bytes
                || self.cfg.max_entries == 0
            {
                false
            } else {
                if let Some(old) = g.entries.remove(&job.ino) {
                    g.total_bytes = g.total_bytes.saturating_sub(old.size);
                    to_unlink.push(old.path);
                }
                while g.total_bytes.saturating_add(job.size) > self.cfg.max_bytes
                    || g.entries.len() >= self.cfg.max_entries
                {
                    let Some(victim_ino) = g
                        .entries
                        .iter()
                        .min_by_key(|(_, e)| e.last_used)
                        .map(|(&ino, _)| ino)
                    else {
                        break;
                    };
                    if let Some(v) = g.entries.remove(&victim_ino) {
                        g.total_bytes = g.total_bytes.saturating_sub(v.size);
                        to_unlink.push(v.path);
                    }
                }
                if g.total_bytes.saturating_add(job.size) <= self.cfg.max_bytes
                    && g.entries.len() < self.cfg.max_entries
                {
                    g.total_bytes += job.size;
                    g.entries.insert(
                        job.ino,
                        Entry {
                            ino: job.ino,
                            size: job.size,
                            mtime_ns: job.mtime_ns,
                            ctime_ns: job.ctime_ns,
                            path: final_path.clone(),
                            file: Arc::new(ro_file),
                            last_used: Instant::now(),
                        },
                    );
                    true
                } else {
                    false
                }
            }
        };

        for p in to_unlink {
            let _ = std::fs::remove_file(&p);
        }
        if !published {
            let _ = std::fs::remove_file(&final_path);
            return false;
        }
        self.unpacks.fetch_add(1, Relaxed);
        self.last_activity_ms.store(self.now_ms(), Relaxed);
        true
    }
}

impl Drop for FastUnpack {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(ws: Arc<WorkerState>, weak: Weak<FastUnpack>) {
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
    }
    loop {
        let job = {
            let mut q = ws.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if q.stopped {
                    return;
                }
                if let Some(j) = q.jobs.pop_front() {
                    break j;
                }
                q = ws.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(fast) = weak.upgrade() else {
            return;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fast.run_unpack(job);
        }));
    }
}

fn create_cache_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

fn has_hot_extension(name: &[u8]) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let Ok(ext) = std::str::from_utf8(&name[dot + 1..]) else {
        return false;
    };
    HOT_EXTENSIONS.iter().any(|h| ext.eq_ignore_ascii_case(h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kraken_core::codec::Codec;
    use kraken_core::meta::ROOT_INO;
    use kraken_core::profile::Profile;
    use kraken_core::store::SealConfig;

    fn make_store(tag: &str) -> (PathBuf, Arc<Store>) {
        let dir = std::env::temp_dir().join(format!("kraken-fast-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Profile::Balanced.settings();
        s.codec = Codec::Zstd(3);
        s.threads = 2;
        s.cache_bytes = 16 << 20;
        let store = Arc::new(Store::create(&dir, s).unwrap());
        (dir, store)
    }

    fn put_sealed(store: &Store, name: &[u8], mode: u32, data: &[u8]) -> (u64, Inode) {
        let (ino, _) = store.create_file(ROOT_INO, name, mode, false).unwrap();
        store.write_at(ino, 0, data).unwrap();
        let r = store.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        let i = store.stat(ino).unwrap();
        assert!(!i.hot && !i.cow, "expected sealed inode");
        (ino, i)
    }

    fn payload(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add((i % 251) as u8)).collect()
    }

    #[test]
    fn auto_unpack_hit_invalidation_budget_and_shutdown() {
        let (dir, store) = make_store("lifecycle");
        let cfg = FastUnpackConfig {
            max_bytes: 1 << 20,      // 1 MiB budget
            max_entries: 512,
            max_file_bytes: 2 << 20,
            min_file_bytes: 256 << 10,
            min_free_bytes: 0,
            workers: 2,
            idle_ttl: Duration::from_secs(600),
        };
        let fast = FastUnpack::with_config(&dir, true, cfg);
        let cache_dir = fast.cache_dir().to_path_buf();
        assert!(cache_dir.exists());

        // 1. High-speed extension (.dylib) unpacks on first read.
        let d1 = payload(400 << 10, 11);
        let (ino1, i1) = put_sealed(&store, b"libfoo.dylib", 0o644, &d1);
        fast.note_name(ino1, b"libfoo.dylib");
        assert!(fast.try_read(ino1, &i1, 0, 4096).is_none(), "cold miss");
        fast.consider_unpack(ino1, &i1, &store);
        assert!(fast.wait_idle(Duration::from_secs(10)));
        let st = fast.stats();
        assert_eq!((st.enabled, st.cached_files, st.cached_bytes, st.unpacks), (true, 1, d1.len() as u64, 1));

        // 2. Subsequent reads hit the local shadow file and return exact bytes.
        let (got, eof) = fast.try_read(ino1, &i1, 0, d1.len() as u32).expect("cache hit");
        assert!(eof && got == d1);
        let (slice, eof2) = fast.try_read(ino1, &i1, 10_000, 1024).expect("slice hit");
        assert!(!eof2 && slice == d1[10_000..11_024]);
        assert_eq!(fast.stats().hits, 2);

        // 3. Repeated access (2x within 30s) triggers unpack for plain non-exec files too.
        let d2 = payload(400 << 10, 22);
        let (ino2, i2) = put_sealed(&store, b"plain.txt", 0o644, &d2);
        fast.consider_unpack(ino2, &i2, &store);
        assert!(fast.wait_idle(Duration::from_secs(10)));
        assert_eq!(fast.stats().cached_files, 1, "single read of plain.txt does not unpack");
        fast.consider_unpack(ino2, &i2, &store);
        assert!(fast.wait_idle(Duration::from_secs(10)));
        assert_eq!(fast.stats().cached_files, 2, "second read within 30s unpacks");
        let (got2, _) = fast.try_read(ino2, &i2, 0, d2.len() as u32).expect("ino2 hit");
        assert_eq!(got2, d2);

        // 4. Budget eviction: 3rd 400 KiB file pushes total > 1 MiB, evicting oldest (ino1).
        std::thread::sleep(Duration::from_millis(5));
        let _ = fast.try_read(ino2, &i2, 0, 16).unwrap(); // refresh ino2 last_used so ino1 is oldest
        let d3 = payload(400 << 10, 33);
        let (ino3, i3) = put_sealed(&store, b"tool", 0o755, &d3); // executable bit
        fast.consider_unpack(ino3, &i3, &store);
        assert!(fast.wait_idle(Duration::from_secs(10)));
        let st = fast.stats();
        assert_eq!(st.cached_files, 2, "LRU evicted oldest entry to stay <= 1 MiB");
        assert!(st.cached_bytes <= 1 << 20);
        assert!(fast.try_read(ino1, &i1, 0, 16).is_none(), "ino1 was evicted");
        assert!(fast.try_read(ino2, &i2, 0, 16).is_some(), "ino2 stayed");
        assert!(fast.try_read(ino3, &i3, 0, 16).is_some(), "ino3 cached");

        // 5. Immediate invalidation on write / truncate / unlink.
        store.write_at(ino2, 0, b"UPDATED").unwrap();
        let i2_new = store.stat(ino2).unwrap();
        // Even before explicit invalidate(), metadata check rejects stale cache immediately!
        assert!(fast.try_read(ino2, &i2_new, 0, 16).is_none(), "metadata mismatch invalidates");
        fast.invalidate(ino3);
        assert!(fast.try_read(ino3, &i3, 0, 16).is_none(), "explicit invalidate removes entry");
        assert_eq!(fast.stats().cached_files, 0);
        assert_eq!(fast.stats().cached_bytes, 0);

        // 6. Re-unpack via unpack_now(), then verify shutdown cleans up fast-cache completely.
        assert!(fast.unpack_now(ino1, &store).unwrap());
        assert_eq!(fast.stats().cached_files, 1);
        assert!(std::fs::read_dir(&cache_dir).unwrap().count() == 1);
        fast.shutdown();
        assert!(!cache_dir.exists(), "shutdown removes fast-cache directory completely");

        let _ = store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_entries_cap_and_truncated_shadow_invalidation() {
        let (dir, store) = make_store("cap-trunc");
        let cfg = FastUnpackConfig {
            max_bytes: 16 << 20,      // generous byte budget so max_entries drives eviction
            max_entries: 2,           // cap at 2 open shadow files
            max_file_bytes: 2 << 20,
            min_file_bytes: 64 << 10,
            min_free_bytes: 0,
            workers: 2,
            idle_ttl: Duration::from_secs(600),
        };
        let fast = FastUnpack::with_config(&dir, true, cfg);

        let d1 = payload(128 << 10, 1);
        let d2 = payload(128 << 10, 2);
        let d3 = payload(128 << 10, 3);
        let (ino1, i1) = put_sealed(&store, b"a.dylib", 0o644, &d1);
        let (ino2, i2) = put_sealed(&store, b"b.dylib", 0o644, &d2);
        let (ino3, i3) = put_sealed(&store, b"c.dylib", 0o644, &d3);

        assert!(fast.unpack_now(ino1, &store).unwrap());
        std::thread::sleep(Duration::from_millis(5));
        assert!(fast.unpack_now(ino2, &store).unwrap());
        assert_eq!(fast.stats().cached_files, 2);

        // Refresh ino2 so ino1 is strictly oldest; unpacking ino3 must evict ino1 via max_entries=2.
        std::thread::sleep(Duration::from_millis(5));
        let (got2, eof2) = fast.try_read(ino2, &i2, 0, d2.len() as u32).expect("ino2 cached");
        assert!(eof2 && got2 == d2);
        assert!(fast.unpack_now(ino3, &store).unwrap());
        assert_eq!(fast.stats().cached_files, 2, "max_entries=2 must cap open shadow files");
        assert!(fast.try_read(ino1, &i1, 0, 64).is_none(), "oldest entry (ino1) evicted by max_entries cap");
        assert!(fast.try_read(ino2, &i2, 0, 64).is_some(), "ino2 retained");
        assert!(fast.try_read(ino3, &i3, 0, 64).is_some(), "ino3 cached");

        // Truncated shadow-file short-read guard: truncate ino3's shadow file on disk to 1024 bytes.
        // Reading past 1024 bytes must detect unexpected EOF, invalidate ino3, and return None.
        let shadow_path = fast.inner.lock().unwrap().entries.get(&ino3).unwrap().path.clone();
        let f = OpenOptions::new().write(true).open(&shadow_path).unwrap();
        f.set_len(1024).unwrap();
        drop(f);

        assert!(
            fast.try_read(ino3, &i3, 0, d3.len() as u32).is_none(),
            "short read from truncated shadow file must return None, not truncated data"
        );
        assert_eq!(fast.stats().cached_files, 1, "truncated shadow entry must be invalidated");
        assert!(!shadow_path.exists(), "invalidated shadow file must be unlinked");

        // Post-shutdown guard: set_enabled(true) after shutdown must not recreate cache_dir.
        let cache_dir = fast.cache_dir().to_path_buf();
        fast.shutdown();
        assert!(!cache_dir.exists());
        fast.set_enabled(true);
        assert!(!cache_dir.exists(), "set_enabled(true) after shutdown must be a no-op");

        let _ = store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
