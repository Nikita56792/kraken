//! Sequential-read prefetch in the daemon: once a sealed file is read sequentially, the blocks
//! ahead of the reader are decoded on the store's worker pool (every block a task, and every
//! task decodes its chunks in parallel) so that later READs are a memcpy from memory.
//!
//! * **Detection**: per inode, a read that lands near the frontier of the previous ones (within a
//!   block ahead, a few blocks behind: the kernel's cluster reads can arrive out of order) is
//!   sequential. From the second such read on, blocks up to `block << streak` (capped at
//!   `ahead`, 64 MiB) beyond the reader are scheduled; the window doubles with every read.
//!   A header read at offset 0 followed by a jump schedules nothing.
//! * **Serving**: a READ fully covered by prefetched blocks is answered from them (a slice of one
//!   block without a copy). A block still queued is taken over by the reader (no duplicate
//!   decode, no wait behind other pool work); a block being decoded is waited for.
//! * **Memory**: blocks behind the reader (two blocks of slack) are dropped as it advances;
//!   the total is bounded by `budget` (1 GiB; a quarter in the eco profile), the least recently
//!   used files' blocks go first. A memory-pressure warning drops everything and pauses
//!   prefetching for a minute.
//! * **Invalidation**: every data change the front-end makes (write, truncate, unlink/replace)
//!   drops the inode's blocks after the change; a block decoded from older data can then no
//!   longer be found (a READ racing with the WRITE may see either, as on any file system).
//!   The sealer and compactor never change content, so nothing else invalidates.

use kraken_core::profile::Profile;
use kraken_core::store::Store;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Instant;

#[derive(Clone, Copy, Debug)]
pub struct PrefetchConfig {
    /// Unit of prefetch and of the memory accounting.
    pub block: u64,
    /// Largest window ahead of a sequential reader (0 disables prefetching).
    pub ahead: u64,
    /// All prefetched blocks together.
    pub budget: u64,
}

impl PrefetchConfig {
    /// Defaults: 4 MiB blocks (at most the kernel's I/O size), 64 MiB ahead, 1 GiB in total;
    /// `KRAKENFS_PREFETCH_MB` / `KRAKENFS_PREFETCH_BUDGET_MB` override (0 = off).
    pub fn from_env(iosize: u32) -> Self {
        let mb = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(d) << 20;
        PrefetchConfig { block: (iosize as u64).clamp(256 << 10, 4 << 20), ahead: mb("KRAKENFS_PREFETCH_MB", 64), budget: mb("KRAKENFS_PREFETCH_BUDGET_MB", 1024) }
    }
}

/// Bytes of a READ reply: a range of one prefetched block (no copy) or an owned buffer.
pub enum Data {
    Owned(Vec<u8>),
    Shared(Arc<Vec<u8>>, usize, usize),
}

impl std::ops::Deref for Data {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Data::Owned(v) => v,
            Data::Shared(b, lo, hi) => &b[*lo..*hi],
        }
    }
}

enum BState {
    Queued,
    Running,
    Ready(Arc<Vec<u8>>),
    Failed,
}

struct Block {
    off: u64,
    len: usize,
    /// Dropped from its file's map (evicted, invalidated): a queued task skips it.
    cancelled: AtomicBool,
    state: Mutex<BState>,
    cv: Condvar,
}

impl Block {
    fn is_ready(&self) -> bool {
        matches!(*self.state.lock().unwrap_or_else(|e| e.into_inner()), BState::Ready(_))
    }
}

struct FileState {
    epoch: u64,
    /// Size the blocks were planned for (the front-end invalidates on every size change).
    size: u64,
    /// End of the reads so far (u64::MAX: no read yet).
    next: u64,
    streak: u32,
    blocks: BTreeMap<u64, Arc<Block>>,
    last_use: u64,
}

#[derive(Default)]
struct Inner {
    files: HashMap<u64, FileState>,
    /// Bytes of all blocks in the maps (queued ones included: their buffers are coming).
    used: u64,
    tick: u64,
    next_epoch: u64,
    /// Next `files.len()` threshold at which idle file entries are pruned (avoids O(N) per read).
    prune_at: usize,
}

impl Inner {
    fn drop_block(&mut self, b: &Block) {
        b.cancelled.store(true, Relaxed);
        self.used -= b.len as u64;
    }

    /// Frees blocks of the least recently used files other than `except` (and if none remain,
    /// older behind-the-reader blocks of `except`, or farthest-ahead blocks when already over
    /// `budget` after a budget shrink such as Eco) until `need` more bytes fit into `budget`.
    fn make_room(&mut self, need: u64, budget: u64, except: u64, min_keep_idx: u64, evicted: &AtomicU64) -> bool {
        if need > budget {
            return false;
        }
        while self.used + need > budget {
            let victim = self.files.iter().filter(|(ino, f)| **ino != except && !f.blocks.is_empty()).min_by_key(|(_, f)| f.last_use).map(|(ino, _)| *ino);
            if let Some(v) = victim {
                let blocks = std::mem::take(&mut self.files.get_mut(&v).unwrap().blocks);
                for b in blocks.values() {
                    self.drop_block(b);
                }
                evicted.fetch_add(blocks.len() as u64, Relaxed);
                continue;
            }
            let over_budget = self.used > budget;
            let popped = self.files.get_mut(&except).and_then(|f| {
                if f.blocks.first_key_value().is_some_and(|(&k, _)| k < min_keep_idx) {
                    f.blocks.pop_first().map(|(_, b)| b)
                } else if over_budget {
                    f.blocks.pop_last().map(|(_, b)| b)
                } else {
                    None
                }
            });
            let Some(b) = popped else { return false };
            self.drop_block(&b);
            evicted.fetch_add(1, Relaxed);
        }
        true
    }
}

pub struct Prefetcher {
    store: Arc<Store>,
    pub cfg: PrefetchConfig,
    me: Weak<Prefetcher>,
    inner: Mutex<Inner>,
    t0: Instant,
    /// Memory pressure: no new prefetching before this (ms since `t0`).
    paused_until_ms: AtomicU64,
    /// Last READ seen (`now_ms`): reads do not count as volume activity, but memory must not be
    /// given back in the middle of a film.
    last_read_ms: AtomicU64,
    /// READs answered from prefetched blocks.
    pub hits: AtomicU64,
    /// Blocks decoded ahead (by the pool or by a reader that took a queued block over).
    pub blocks_filled: AtomicU64,
    pub bytes_filled: AtomicU64,
    /// Blocks dropped for the budget before they were read.
    pub evicted: AtomicU64,
    pub pressure_drops: AtomicU64,
    pressure_watcher: Mutex<Option<pressure::Watcher>>,
}

impl Prefetcher {
    pub fn new(store: Arc<Store>, cfg: PrefetchConfig) -> Arc<Self> {
        Arc::new_cyclic(|me| Prefetcher {
            store,
            cfg,
            me: me.clone(),
            inner: Mutex::new(Inner::default()),
            t0: Instant::now(),
            paused_until_ms: AtomicU64::new(0),
            last_read_ms: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            blocks_filled: AtomicU64::new(0),
            bytes_filled: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
            pressure_drops: AtomicU64::new(0),
            pressure_watcher: Mutex::new(None),
        })
    }

    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// (window cap, budget) in effect: the eco profile gets a quarter of both.
    fn limits(&self) -> (u64, u64) {
        if self.store.live_profile() == Profile::Eco { (self.cfg.ahead / 4, self.cfg.budget / 4) } else { (self.cfg.ahead, self.cfg.budget) }
    }

    /// Bytes held (tests).
    #[cfg(test)]
    pub fn used(&self) -> u64 {
        self.inner.lock().unwrap().used
    }

    /// Drops everything prefetched for `ino` (after a write, truncate, unlink or replace).
    pub fn invalidate(&self, ino: u64) {
        let mut g = self.inner.lock().unwrap();
        if let Some(f) = g.files.remove(&ino) {
            for b in f.blocks.values() {
                g.drop_block(b);
            }
        }
    }

    /// Time since the last READ.
    pub fn idle_for(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.now_ms().saturating_sub(self.last_read_ms.load(Relaxed)))
    }

    /// The disk is idle: give every block back (prefetching resumes with the next sequential read).
    pub fn release(&self) {
        let mut g = self.inner.lock().unwrap();
        let files = std::mem::take(&mut g.files);
        for f in files.values() {
            for b in f.blocks.values() {
                g.drop_block(b);
            }
        }
    }

    /// Memory pressure: drop every block and pause prefetching for a minute.
    pub fn on_pressure(&self) {
        self.paused_until_ms.store(self.now_ms() + 60_000, Relaxed);
        let mut g = self.inner.lock().unwrap();
        let files = std::mem::take(&mut g.files);
        for f in files.values() {
            for b in f.blocks.values() {
                g.drop_block(b);
            }
        }
        self.pressure_drops.fetch_add(1, Relaxed);
    }

    /// Answers [offset, offset + size) of `ino` from prefetched blocks, or None if they do not
    /// cover it. `wait`: take over queued blocks and wait for running ones (worker threads);
    /// otherwise only blocks already decoded count (the session thread must not block).
    pub fn serve(&self, ino: u64, offset: u64, size: u32, wait: bool) -> Option<Data> {
        self.last_read_ms.store(self.now_ms(), Relaxed);
        if self.cfg.ahead == 0 || size == 0 {
            return None;
        }
        let (blocks, epoch, fsize) = {
            let mut g = self.inner.lock().unwrap();
            g.tick += 1;
            let tick = g.tick;
            let f = g.files.get_mut(&ino)?;
            if offset >= f.size || f.blocks.is_empty() {
                return None;
            }
            let end = (offset + size as u64).min(f.size);
            let b = self.cfg.block;
            let mut v = Vec::with_capacity(((end - offset) / b + 2) as usize);
            for idx in offset / b..=(end - 1) / b {
                v.push(f.blocks.get(&idx)?.clone());
            }
            if !wait && !v.iter().all(|b| b.is_ready()) {
                return None;
            }
            f.last_use = tick;
            (v, f.epoch, f.size)
        };
        let mut parts = Vec::with_capacity(blocks.len());
        for b in &blocks {
            parts.push(self.block_data(ino, epoch, b, wait)?);
        }
        let end = (offset + size as u64).min(fsize);
        let data = if parts.len() == 1 {
            let lo = (offset - blocks[0].off) as usize;
            Data::Shared(parts.pop().unwrap(), lo, (end - blocks[0].off) as usize)
        } else {
            let mut out = Vec::with_capacity((end - offset) as usize);
            for (b, d) in blocks.iter().zip(&parts) {
                let lo = offset.max(b.off) - b.off;
                let hi = end.min(b.off + b.len as u64) - b.off;
                out.extend_from_slice(&d[lo as usize..hi as usize]);
            }
            Data::Owned(out)
        };
        self.hits.fetch_add(1, Relaxed);
        self.note_read(ino, offset, end - offset, fsize);
        Some(data)
    }

    /// The decoded bytes of `b` (see `serve` for `wait`); None if its decode failed.
    fn block_data(&self, ino: u64, epoch: u64, b: &Arc<Block>, wait: bool) -> Option<Arc<Vec<u8>>> {
        let mut st = b.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*st {
                BState::Ready(d) => return Some(d.clone()),
                BState::Failed => return None,
                BState::Queued if wait => {
                    *st = BState::Running;
                    drop(st);
                    self.fill(ino, epoch, b);
                    st = b.state.lock().unwrap_or_else(|e| e.into_inner());
                }
                BState::Running if wait => st = b.cv.wait(st).unwrap_or_else(|e| e.into_inner()),
                _ => return None,
            }
        }
    }

    /// Records a read of [offset, offset + len) of a sealed file of `size` bytes: advances the
    /// sequential state, drops blocks behind the reader and schedules the window ahead.
    pub fn note_read(&self, ino: u64, offset: u64, len: u64, size: u64) {
        if self.cfg.ahead == 0 || len == 0 {
            return;
        }
        let paused = self.now_ms() < self.paused_until_ms.load(Relaxed);
        let (ahead, budget) = self.limits();
        let b = self.cfg.block;
        let end = offset + len;
        let mut todo = vec![];
        let epoch;
        {
            let mut g = self.inner.lock().unwrap();
            g.tick += 1;
            let tick = g.tick;
            if !g.files.contains_key(&ino) {
                if paused {
                    return;
                }
                if g.files.len() >= g.prune_at.max(4096) {
                    // Forget idle files without blocks (their sequential state only).
                    g.files.retain(|_, f| !f.blocks.is_empty() || tick.saturating_sub(f.last_use) < 1024);
                    g.prune_at = (g.files.len() + 1024).max(4096);
                }
                g.next_epoch += 1;
                let epoch = g.next_epoch;
                g.files.insert(ino, FileState { epoch, size, next: u64::MAX, streak: 0, blocks: BTreeMap::new(), last_use: tick });
            }
            let f = g.files.get_mut(&ino).unwrap();
            if f.size != size {
                // Defensive (every size change invalidates first): start over.
                let old = std::mem::take(&mut f.blocks);
                f.size = size;
                for blk in old.values() {
                    g.drop_block(blk);
                }
            }
            let f = g.files.get_mut(&ino).unwrap();
            f.last_use = tick;
            let advance = f.next != u64::MAX
                && offset >= f.next.saturating_sub(b)
                && offset <= f.next + len.max(b)
                && end > f.next;
            let near = f.next != u64::MAX
                && offset <= f.next + len.max(b)
                && end + 2 * b >= f.next;
            if advance {
                f.streak = f.streak.saturating_add(1);
                f.next = end;
            } else if !near {
                f.streak = 0;
                f.next = end;
            }
            epoch = f.epoch;
            let streak = f.streak;
            // Blocks wholly behind the reader (two blocks of slack for reordered reads).
            let behind = offset.saturating_sub(2 * b) / b;
            let stale: Vec<u64> = f.blocks.range(..behind).map(|(k, _)| *k).collect();
            let mut dropped = vec![];
            for k in stale {
                dropped.push(f.blocks.remove(&k).unwrap());
            }
            for blk in &dropped {
                g.drop_block(blk);
            }
            let min_keep_idx = end / b;
            if g.used > budget {
                g.make_room(0, budget, ino, min_keep_idx, &self.evicted);
            }
            if paused || !advance || streak == 0 || end >= size {
                return;
            }
            let window = (b << streak.min(16)).min(ahead);
            let target = (end + window).min(size);
            for idx in min_keep_idx..=(target - 1) / b {
                if g.files[&ino].blocks.contains_key(&idx) {
                    continue;
                }
                let off = idx * b;
                let blen = b.min(size - off);
                if !g.make_room(blen, budget, ino, min_keep_idx, &self.evicted) {
                    break;
                }
                let blk = Arc::new(Block { off, len: blen as usize, cancelled: AtomicBool::new(false), state: Mutex::new(BState::Queued), cv: Condvar::new() });
                g.used += blen;
                g.files.get_mut(&ino).unwrap().blocks.insert(idx, blk.clone());
                todo.push(blk);
            }
        }
        if todo.is_empty() {
            return;
        }
        let Some(me) = self.me.upgrade() else { return };
        let pool = self.store.pool();
        for blk in todo {
            let me = me.clone();
            pool.spawn(move || {
                if blk.cancelled.load(Relaxed) {
                    return;
                }
                {
                    let mut st = blk.state.lock().unwrap();
                    if !matches!(*st, BState::Queued) {
                        return; // taken over by a reader
                    }
                    *st = BState::Running;
                }
                me.fill(ino, epoch, &blk);
            });
        }
    }

    /// Decodes a block the caller moved to Running and publishes the result.
    /// Uses an RAII drop guard so an unexpected panic never leaves `BState::Running` and deadlocks waiters.
    fn fill(&self, ino: u64, epoch: u64, b: &Arc<Block>) {
        struct FillGuard<'a> {
            block: &'a Block,
            published: bool,
        }
        impl Drop for FillGuard<'_> {
            fn drop(&mut self) {
                if !self.published {
                    let mut st = self.block.state.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(*st, BState::Running) {
                        *st = BState::Failed;
                    }
                    self.block.cv.notify_all();
                }
            }
        }
        let mut guard = FillGuard { block: b, published: false };
        if b.cancelled.load(Relaxed) {
            *b.state.lock().unwrap_or_else(|e| e.into_inner()) = BState::Failed;
            b.cv.notify_all();
            guard.published = true;
            return;
        }
        let mut buf = vec![0u8; b.len];
        let mut done = 0;
        let ok = loop {
            if done == b.len {
                break true;
            }
            if b.cancelled.load(Relaxed) {
                break false;
            }
            match self.store.read_at(ino, b.off + done as u64, &mut buf[done..]) {
                Ok(0) | Err(_) => break false, // shrank or vanished: the caller reads directly
                Ok(n) => done += n,
            }
        };
        if ok {
            self.blocks_filled.fetch_add(1, Relaxed);
            self.bytes_filled.fetch_add(b.len as u64, Relaxed);
        }
        *b.state.lock().unwrap_or_else(|e| e.into_inner()) = if ok { BState::Ready(Arc::new(buf)) } else { BState::Failed };
        b.cv.notify_all();
        guard.published = true;
        if !ok {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(f) = g.files.get_mut(&ino) else { return };
            if f.epoch == epoch && f.blocks.get(&(b.off / self.cfg.block)).is_some_and(|x| Arc::ptr_eq(x, b)) {
                f.blocks.remove(&(b.off / self.cfg.block));
                g.drop_block(b);
            }
        }
    }

    /// Starts listening for the kernel's memory-pressure notifications (warning or critical →
    /// `on_pressure`). Cleaned up automatically when the `Prefetcher` is dropped.
    pub fn watch_memory_pressure(self: &Arc<Self>) {
        let watcher = pressure::watch(Arc::downgrade(self));
        *self.pressure_watcher.lock().unwrap_or_else(|e| e.into_inner()) = watcher;
    }

    /// Diagnostics line (KRAKEN_TRACE).
    pub fn describe(&self) -> String {
        let g = self.inner.lock().unwrap();
        let files = g.files.values().filter(|f| !f.blocks.is_empty()).count();
        format!(
            "prefetch: {} hits, {} blocks ({:.1} MB) decoded ahead, {:.1} MB held for {files} file(s), {} evicted, {} pressure drops",
            self.hits.load(Relaxed), self.blocks_filled.load(Relaxed), self.bytes_filled.load(Relaxed) as f64 / 1e6,
            g.used as f64 / 1e6, self.evicted.load(Relaxed), self.pressure_drops.load(Relaxed)
        )
    }

    /// Waits until no block is queued or being decoded (tests).
    #[cfg(test)]
    pub fn quiesce(&self, timeout: std::time::Duration) -> bool {
        let t0 = Instant::now();
        loop {
            let busy = {
                let g = self.inner.lock().unwrap();
                g.files.values().flat_map(|f| f.blocks.values()).any(|b| matches!(*b.state.lock().unwrap(), BState::Queued | BState::Running))
            };
            if !busy {
                return true;
            }
            if t0.elapsed() > timeout {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

mod pressure {
    use super::Prefetcher;
    use std::sync::Weak;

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
        fn dispatch_source_set_cancel_handler_f(source: DispatchSource, handler: extern "C" fn(*mut libc::c_void));
        fn dispatch_source_cancel(source: DispatchSource);
        fn dispatch_release(object: DispatchSource);
        fn dispatch_set_context(object: DispatchSource, context: *mut libc::c_void);
        fn dispatch_source_get_data(source: DispatchSource) -> usize;
        fn dispatch_resume(object: DispatchSource);
        fn dispatch_get_global_queue(identifier: isize, flags: usize) -> DispatchQueue;
    }

    struct Ctx {
        prefetch: Weak<Prefetcher>,
        source: DispatchSource,
    }

    pub struct Watcher {
        source: DispatchSource,
    }

    // SAFETY: GCD dispatch sources are thread-safe to cancel and release from any thread.
    unsafe impl Send for Watcher {}
    unsafe impl Sync for Watcher {}

    impl Drop for Watcher {
        fn drop(&mut self) {
            unsafe {
                dispatch_source_cancel(self.source);
                dispatch_release(self.source);
            }
        }
    }

    extern "C" fn on_pressure(ctx: *mut libc::c_void) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if ctx.is_null() {
                return;
            }
            let ctx = unsafe { &*(ctx as *const Ctx) };
            let level = unsafe { dispatch_source_get_data(ctx.source) };
            if level & (DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL) != 0 {
                if let Some(p) = ctx.prefetch.upgrade() {
                    p.on_pressure();
                }
            }
        }));
    }

    extern "C" fn on_cancel(ctx: *mut libc::c_void) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !ctx.is_null() {
                unsafe { drop(Box::from_raw(ctx as *mut Ctx)) };
            }
        }));
    }

    pub fn watch(prefetch: Weak<Prefetcher>) -> Option<Watcher> {
        unsafe {
            let queue = dispatch_get_global_queue(libc::qos_class_t::QOS_CLASS_UTILITY as isize, 0);
            let source = dispatch_source_create(&_dispatch_source_type_memorypressure, 0, DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL, queue);
            if source.is_null() {
                return None;
            }
            let ctx = Box::into_raw(Box::new(Ctx { prefetch, source }));
            dispatch_set_context(source, ctx as *mut _);
            dispatch_source_set_event_handler_f(source, on_pressure);
            dispatch_source_set_cancel_handler_f(source, on_cancel);
            dispatch_resume(source);
            Some(Watcher { source })
        }
    }
}
