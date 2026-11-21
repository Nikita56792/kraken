//! Write-path timing counters (KRAKEN_IO_PROFILE=1), in the spirit of `mutate::mutprof`: how
//! long data writers wait for `seal_gate`, how long one WRITE takes in the store, and every
//! flush the engine issues (count + time per call site and strength). Off by default: one
//! relaxed load per event. `report` is printed with the periodic ingest log line.

use super::journal::SyncMode;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Where a flush is issued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Site {
    /// A segment closed at its 256 MiB rotation (or `rotate`).
    SegRotate = 0,
    /// `Segments::sync`: records before a publish / a log flush that covers an `Append`.
    SegSync = 1,
    /// Intent-log flush (`Journal::sync_log`).
    Log = 2,
    /// redb commit flushes (the storage backend's `sync_data`).
    Redb = 3,
    /// fsync / F_FULLFSYNC of a hot file on a client's request.
    HotFsync = 4,
    /// F_BARRIERFSYNC of an overlay before its copy-on-write range is logged.
    Overlay = 5,
    /// Parity sidecars (build, repair).
    Parity = 6,
}

const SITES: usize = 7;
const NAMES: [&str; SITES] = ["seg-rotate", "seg-sync", "log", "redb", "hot-fsync", "overlay", "parity"];
const MODES: [&str; 3] = ["fsync", "barrier", "full"];

/// (count, total ns, max ns) of one counter.
struct Stat([AtomicU64; 3]);

impl Stat {
    const fn new() -> Self {
        Stat([AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)])
    }
    fn add(&self, d: Duration) {
        let ns = d.as_nanos() as u64;
        self.0[0].fetch_add(1, Relaxed);
        self.0[1].fetch_add(ns, Relaxed);
        self.0[2].fetch_max(ns, Relaxed);
    }
    /// (count, total, max), reset.
    fn take(&self) -> (u64, u64, u64) {
        (self.0[0].swap(0, Relaxed), self.0[1].swap(0, Relaxed), self.0[2].swap(0, Relaxed))
    }
}

static FLUSH: [[Stat; 3]; SITES] = [const { [const { Stat::new() }; 3] }; SITES];
static GATE_WAIT: Stat = Stat::new();
static INODE_GATE_WAIT: Stat = Stat::new();
static WRITE: Stat = Stat::new();

pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KRAKEN_IO_PROFILE").is_some())
}

/// Start of a timed event (None when profiling is off).
pub fn start() -> Option<Instant> {
    on().then(Instant::now)
}

pub fn flush(site: Site, mode: SyncMode, t0: Option<Instant>) {
    if let Some(t0) = t0 {
        FLUSH[site as usize][mode as usize].add(t0.elapsed());
    }
}

/// Time a data writer waited for `seal_gate` (shared).
pub fn gate_wait(t0: Option<Instant>) {
    if let Some(t0) = t0 {
        GATE_WAIT.add(t0.elapsed());
    }
}

/// Time a data writer waited for its inode's gate (a logged streaming publish of the file).
pub fn inode_gate_wait(t0: Option<Instant>) {
    if let Some(t0) = t0 {
        INODE_GATE_WAIT.add(t0.elapsed());
    }
}

/// Service time of one `write_at`.
pub fn write(t0: Option<Instant>) {
    if let Some(t0) = t0 {
        WRITE.add(t0.elapsed());
    }
}

/// "write n=… avg … max …; gate wait …; seg-sync/barrier n=… …" since the last report; resets.
pub fn report() -> String {
    let fmt = |name: &str, (n, total, max): (u64, u64, u64)| format!("{name} n={n} avg {:.3} ms max {:.2} ms", total as f64 / n.max(1) as f64 / 1e6, max as f64 / 1e6);
    let mut parts = vec![fmt("write", WRITE.take()), fmt("seal_gate wait", GATE_WAIT.take()), fmt("inode gate wait", INODE_GATE_WAIT.take())];
    for (s, name) in NAMES.iter().enumerate() {
        for (m, mode) in MODES.iter().enumerate() {
            let v = FLUSH[s][m].take();
            if v.0 > 0 {
                parts.push(fmt(&format!("{name}/{mode}"), v));
            }
        }
    }
    parts.join("; ")
}
