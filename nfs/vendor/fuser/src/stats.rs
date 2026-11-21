//! kraken: always-on request counters (per opcode) and session-loop counters.
//!
//! Per opcode: requests received, replies sent, error replies, total and largest latency in the
//! daemon (from the read(2) that delivered the request to the writev(2) of its reply, wherever
//! the reply is sent from: the session thread or a worker), and the time the session thread
//! spent in the filesystem method (the part of the latency that holds a session thread).
//! Loop counters: how requests were picked up (while spinning or after a wait in the kernel),
//! futile wake-ups and the CPU time spent spinning.
//!
//! Relaxed atomics only (a handful per request, cache-line padded per opcode): negligible next to
//! the ~20 µs kernel round trip. `snapshot()` reads them; `reset()` zeroes them (a measurement
//! window), without stopping anything.

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;

const SLOTS: usize = 64;
/// Slot of FUSE_KFS_CLONEFILE (opcode 3900); unused opcodes 48..60 hold no other.
const SLOT_CLONEFILE: usize = 50;
/// Anything else (CUSE_INIT, unknown opcodes).
const SLOT_OTHER: usize = 0;

#[repr(align(128))]
#[derive(Default)]
struct Slot {
    received: AtomicU64,
    replied: AtomicU64,
    errors: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    session_ns: AtomicU64,
}

#[repr(align(128))]
#[derive(Default)]
struct LoopCounters {
    /// Requests read while spinning after the previous reply (no sleep in the kernel).
    spin_hits: AtomicU64,
    /// Spins that ended without a request (budget used up).
    spin_misses: AtomicU64,
    /// Time spent spinning (CPU time burnt waiting for the next request).
    spin_ns: AtomicU64,
    /// Waits in the kernel (kevent/select) for the device to become readable.
    waits: AtomicU64,
    /// Reads after a wake-up that found nothing (another session thread took the request).
    futile_wakeups: AtomicU64,
    /// Requests read by a blocking read(2) (spinning off) or after a wait.
    blocking_reads: AtomicU64,
    /// A standby session thread started watching the device (the watchers stayed busy).
    promotions: AtomicU64,
    /// Time from a session thread's reply to the next request it read, log2 buckets of µs:
    /// <2, <4, <8, …, <512, ≥512 (with spinning off it includes the wake-up in the kernel).
    gap_hist: [AtomicU64; GAP_BUCKETS],
}

/// Buckets of `LoopCounters::gap_hist`.
pub const GAP_BUCKETS: usize = 10;

static SLOTS_TABLE: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];
static LOOP: LoopCounters = LoopCounters::new();

impl Slot {
    const fn new() -> Self {
        Slot {
            received: AtomicU64::new(0),
            replied: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
            session_ns: AtomicU64::new(0),
        }
    }
}

impl LoopCounters {
    const fn new() -> Self {
        LoopCounters {
            spin_hits: AtomicU64::new(0),
            spin_misses: AtomicU64::new(0),
            spin_ns: AtomicU64::new(0),
            waits: AtomicU64::new(0),
            futile_wakeups: AtomicU64::new(0),
            blocking_reads: AtomicU64::new(0),
            promotions: AtomicU64::new(0),
            gap_hist: [const { AtomicU64::new(0) }; GAP_BUCKETS],
        }
    }
}

/// The counter slot of an opcode.
#[inline]
pub(crate) fn slot_of(opcode: u32) -> u8 {
    match opcode {
        1..=47 | 61..=63 => opcode as u8,
        3900 => SLOT_CLONEFILE as u8,
        _ => SLOT_OTHER as u8,
    }
}

fn slot_name(slot: usize) -> &'static str {
    match slot {
        1 => "LOOKUP",
        2 => "FORGET",
        3 => "GETATTR",
        4 => "SETATTR",
        5 => "READLINK",
        6 => "SYMLINK",
        8 => "MKNOD",
        9 => "MKDIR",
        10 => "UNLINK",
        11 => "RMDIR",
        12 => "RENAME",
        13 => "LINK",
        14 => "OPEN",
        15 => "READ",
        16 => "WRITE",
        17 => "STATFS",
        18 => "RELEASE",
        20 => "FSYNC",
        21 => "SETXATTR",
        22 => "GETXATTR",
        23 => "LISTXATTR",
        24 => "REMOVEXATTR",
        25 => "FLUSH",
        26 => "INIT",
        27 => "OPENDIR",
        28 => "READDIR",
        29 => "RELEASEDIR",
        30 => "FSYNCDIR",
        31 => "GETLK",
        32 => "SETLK",
        33 => "SETLKW",
        34 => "ACCESS",
        35 => "CREATE",
        36 => "INTERRUPT",
        37 => "BMAP",
        38 => "DESTROY",
        39 => "IOCTL",
        40 => "POLL",
        41 => "NOTIFY_REPLY",
        42 => "BATCH_FORGET",
        43 => "FALLOCATE",
        44 => "READDIRPLUS",
        45 => "RENAME2",
        46 => "LSEEK",
        47 => "COPY_FILE_RANGE",
        61 => "SETVOLNAME",
        62 => "GETXTIMES",
        63 => "EXCHANGE",
        SLOT_CLONEFILE => "KFS_CLONEFILE",
        _ => "OTHER",
    }
}

#[inline]
pub(crate) fn received(slot: u8) {
    SLOTS_TABLE[slot as usize].received.fetch_add(1, Relaxed);
}

/// A reply was sent `ns` after its request was read; `error`: the reply's errno (0 = success).
#[inline]
pub(crate) fn replied(slot: u8, ns: u64, error: i32) {
    let s = &SLOTS_TABLE[slot as usize];
    s.replied.fetch_add(1, Relaxed);
    s.total_ns.fetch_add(ns, Relaxed);
    if ns > s.max_ns.load(Relaxed) {
        s.max_ns.fetch_max(ns, Relaxed);
    }
    if error != 0 {
        s.errors.fetch_add(1, Relaxed);
    }
}

/// The session thread spent `ns` in the filesystem method of a request.
#[inline]
pub(crate) fn session_time(slot: u8, ns: u64) {
    SLOTS_TABLE[slot as usize].session_ns.fetch_add(ns, Relaxed);
}

#[inline]
pub(crate) fn spin_hit(ns: u64) {
    LOOP.spin_hits.fetch_add(1, Relaxed);
    LOOP.spin_ns.fetch_add(ns, Relaxed);
}

#[inline]
pub(crate) fn spin_miss(ns: u64) {
    LOOP.spin_misses.fetch_add(1, Relaxed);
    LOOP.spin_ns.fetch_add(ns, Relaxed);
}

#[inline]
pub(crate) fn wait() {
    LOOP.waits.fetch_add(1, Relaxed);
}

#[inline]
pub(crate) fn futile_wakeup() {
    LOOP.futile_wakeups.fetch_add(1, Relaxed);
}

#[inline]
pub(crate) fn blocking_read() {
    LOOP.blocking_reads.fetch_add(1, Relaxed);
}

#[inline]
pub(crate) fn promotion() {
    LOOP.promotions.fetch_add(1, Relaxed);
}

/// A session thread read a request `ns` after its previous reply.
#[inline]
pub(crate) fn gap(ns: u64) {
    let us = ns / 1000;
    let b = if us < 2 { 0 } else { ((63 - us.leading_zeros()) as usize).min(GAP_BUCKETS - 1) };
    LOOP.gap_hist[b].fetch_add(1, Relaxed);
}

/// Upper bounds (µs) of the gap buckets; the last is open.
pub const GAP_BOUNDS_US: [u64; GAP_BUCKETS] = [2, 4, 8, 16, 32, 64, 128, 256, 512, u64::MAX];

/// Counters of one opcode.
#[derive(Debug, Clone, Default)]
pub struct OpStats {
    /// Opcode name (`LOOKUP`, …).
    pub name: &'static str,
    /// Requests read from the device.
    pub received: u64,
    /// Replies sent (FORGET / BATCH_FORGET have none).
    pub replied: u64,
    /// Replies carrying an error (ENOENT of a lookup counts too).
    pub errors: u64,
    /// Sum of the latencies (request read → reply written), ns.
    pub total_ns: u64,
    /// Largest latency, ns.
    pub max_ns: u64,
    /// Time the session thread spent in the filesystem method, ns.
    pub session_ns: u64,
}

/// Session-loop counters.
#[derive(Debug, Clone, Default)]
pub struct LoopStats {
    /// Requests read while spinning after the previous reply.
    pub spin_hits: u64,
    /// Spins that ended without a request.
    pub spin_misses: u64,
    /// CPU time spent spinning, ns.
    pub spin_ns: u64,
    /// Waits in the kernel for the device to become readable.
    pub waits: u64,
    /// Wake-ups that found no request (taken by another session thread).
    pub futile_wakeups: u64,
    /// Requests read by a blocking read or right after a wait.
    pub blocking_reads: u64,
    /// Standby session threads that started watching because the watchers stayed busy.
    pub promotions: u64,
    /// Reply → next request of the same thread, per bucket of `GAP_BOUNDS_US`.
    pub gap_hist: [u64; GAP_BUCKETS],
}

/// All counters (opcodes that saw no request are left out).
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Per opcode, in opcode order.
    pub ops: Vec<OpStats>,
    /// Session loop.
    pub session: LoopStats,
}

impl Snapshot {
    /// Requests received, all opcodes.
    pub fn requests(&self) -> u64 {
        self.ops.iter().map(|o| o.received).sum()
    }
}

/// Reads the counters.
pub fn snapshot() -> Snapshot {
    let ops = SLOTS_TABLE
        .iter()
        .enumerate()
        .filter(|(_, s)| s.received.load(Relaxed) > 0 || s.replied.load(Relaxed) > 0)
        .map(|(i, s)| OpStats {
            name: slot_name(i),
            received: s.received.load(Relaxed),
            replied: s.replied.load(Relaxed),
            errors: s.errors.load(Relaxed),
            total_ns: s.total_ns.load(Relaxed),
            max_ns: s.max_ns.load(Relaxed),
            session_ns: s.session_ns.load(Relaxed),
        })
        .collect();
    let l = &LOOP;
    Snapshot {
        ops,
        session: LoopStats {
            spin_hits: l.spin_hits.load(Relaxed),
            spin_misses: l.spin_misses.load(Relaxed),
            spin_ns: l.spin_ns.load(Relaxed),
            waits: l.waits.load(Relaxed),
            futile_wakeups: l.futile_wakeups.load(Relaxed),
            blocking_reads: l.blocking_reads.load(Relaxed),
            promotions: l.promotions.load(Relaxed),
            gap_hist: std::array::from_fn(|i| l.gap_hist[i].load(Relaxed)),
        },
    }
}

/// Zeroes every counter (starts a measurement window). Requests in flight may land half in the
/// old and half in the new window.
pub fn reset() {
    for s in &SLOTS_TABLE {
        for a in [&s.received, &s.replied, &s.errors, &s.total_ns, &s.max_ns, &s.session_ns] {
            a.store(0, Relaxed);
        }
    }
    let l = &LOOP;
    for a in [&l.spin_hits, &l.spin_misses, &l.spin_ns, &l.waits, &l.futile_wakeups, &l.blocking_reads, &l.promotions].into_iter().chain(l.gap_hist.iter()) {
        a.store(0, Relaxed);
    }
}
