//! Kernel file-system front-end (`--frontend kfs | macfuse`): the store served through a
//! FUSE-protocol kernel extension instead of NFS loopback.
//!
//!   kraken-nfs <store> --frontend kfs --mountpoint <dir> [--volname NAME] [--auto ...]
//!
//! * **kfs** (the Kraken kext, osxfuse 3.x protocol = FUSE 7.19 + macOS extensions): the first
//!   `/dev/krakenfsN` (N = 0..63) that opens read-write is handed as fd 3 (`KRAKENFS_COMMFD=3`)
//!   to the setuid helper `mount_krakenfs -o <options> <mountpoint>`
//!   (`/Library/Filesystems/krakenfs.fs/Contents/Resources/`, or `KRAKENFS_MOUNT_HELPER`); its
//!   exit status 0 means mounted. The FUSE session runs on our copy of the fd
//!   (`fuser::Session::from_fd`); the INIT handshake is served while the helper runs, so a
//!   kext whose mount(2) waits for INIT cannot deadlock.
//! * **macfuse** (tests on macFUSE's kext; `--features macfuse`): fuser's libfuse mount.
//!
//! Options: `volname=<name>,fsname=kraken,iosize=<bytes>,local,default_permissions,
//! daemon_timeout=<s>`; iosize 8 MiB (`KRAKENFS_IOSIZE`, a power of two,
//! 4 KiB–32 MiB), daemon_timeout 600 s (`KRAKENFS_DAEMON_TIMEOUT`; two missed deadlines make the kext declare the volume dead). max_write is negotiated at
//! 16 MiB (fuser's largest). Entries and attributes are valid for an hour (`KRAKENFS_TTL_SECS`),
//! files are opened with FOPEN_KEEP_CACHE; `KRAKENFS_THREADS` workers (2 × cores, 8–64) serve
//! the slow requests (adapter.rs); sequential reads of sealed files are prefetched
//! (prefetch.rs; `KRAKENFS_PREFETCH_MB` 64, `KRAKENFS_PREFETCH_BUDGET_MB` 1024). Session threads
//! (`KRAKENFS_SESSION_THREADS` 4) spin briefly after a reply (`KRAKENFS_SPIN_US` 50, 0 = off;
//! mount.rs `spin_config`).
//!
//! Request counters (fuser `stats`, always on): per opcode count, errors, average / largest
//! latency in the daemon and session-thread time, plus the session loop's spin / wait counts —
//! on the control socket (`{"cmd":"kfs_stats"}`, `"reset": true` zeroes them) and in the log
//! when the volume stops.
//!
//! Lifecycle: SIGTERM / SIGINT unmount the mountpoint (unmount(2); after 1.5 s of EBUSY with
//! MNT_FORCE) — the kernel flushes its dirty pages through us and ends the session — then the
//! workers drain, the maintenance stops and the store checkpoints (as in NFS mode), exit 0. An
//! unmount from outside (Finder, `umount`) ends the process the same way. Everything `--auto`
//! does runs exactly as in NFS mode (main.rs shares the setup); status.json reports port 0.

pub mod adapter;
pub mod core;
mod mount;
pub mod prefetch;
#[cfg(test)]
mod tests;

pub use mount::unmount;

use adapter::{KfsFs, Pool};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frontend {
    Kfs,
    Macfuse,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub frontend: Frontend,
    pub mountpoint: PathBuf,
    pub volname: String,
    pub iosize: u32,
    pub daemon_timeout: u32,
    pub threads: usize,
    pub ttl: Duration,
    /// Kext feature mount options (`kfs_async_writes`, …; disk.toml `kext_features`), only those
    /// the loaded kext knows (`kext_feature_options`).
    pub features: Vec<String>,
}

/// The sysctl whose presence marks the kext build that introduced a kext feature: build 8
/// `tunables.neg_cache` (async-writes, neg-cache, attr-identity), build 10 `counters.clones`
/// (clone, renamex), build 11 `counters.attr_replies` (attr-reply, complete-dirs).
pub fn kext_feature_marker(feature: &str) -> &'static str {
    match feature {
        "clone" | "renamex" => "vfs.generic.krakenfs.counters.clones",
        "attr-reply" | "complete-dirs" => "vfs.generic.krakenfs.counters.attr_replies",
        _ => "vfs.generic.krakenfs.tunables.neg_cache",
    }
}

/// The mount options for the kext features that the loaded krakenfs kext supports (each known
/// by its build's marker sysctl, `kext_feature_marker`). An older kext — e.g. right after a
/// package installed a newer mount helper but before the reboot that loads the new kext — gets
/// only what it knows, and the disk mounts as before.
pub fn kext_feature_options(features: &[String]) -> Vec<String> {
    let has = |name: &str| {
        let name = std::ffi::CString::new(name).unwrap();
        let (mut v, mut len) = (0u32, std::mem::size_of::<u32>());
        unsafe { libc::sysctlbyname(name.as_ptr(), &mut v as *mut u32 as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) == 0 }
    };
    kext_feature_options_with(features, has)
}

/// `kext_feature_options` with the sysctl probe given (tests).
pub fn kext_feature_options_with(features: &[String], has: impl Fn(&str) -> bool) -> Vec<String> {
    if features.is_empty() {
        return vec![];
    }
    let mut out = vec![];
    let mut missing = vec![];
    for f in features {
        match kraken_core::disk::KEXT_FEATURES.iter().find(|k| k.0 == f) {
            Some(k) if has(kext_feature_marker(k.0)) => out.push(k.1.to_string()),
            Some(k) => missing.push(k.0),
            None => eprintln!("kraken-nfs: unknown kext feature {f:?} in the disk config: ignored"),
        }
    }
    if !missing.is_empty() {
        eprintln!("kraken-nfs: kext features {missing:?} need a newer krakenfs kext (not loaded yet): mounting without them");
    }
    out
}

fn env_u64(k: &str) -> Option<u64> {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok())
}

impl Options {
    pub fn new(frontend: Frontend, mountpoint: PathBuf, volname: String) -> anyhow::Result<Options> {
        let iosize = env_u64("KRAKENFS_IOSIZE").unwrap_or(8 << 20);
        anyhow::ensure!(iosize.is_power_of_two() && (4096..=32 << 20).contains(&iosize), "KRAKENFS_IOSIZE={iosize}: must be a power of two between 4096 and 33554432");
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
        // A comma would end the option; the kext takes the rest of the string as the name.
        let volname = volname.replace(',', " ");
        anyhow::ensure!(!volname.trim().is_empty(), "--volname must not be empty");
        Ok(Options {
            frontend,
            mountpoint,
            volname,
            iosize: iosize as u32,
            daemon_timeout: env_u64("KRAKENFS_DAEMON_TIMEOUT").unwrap_or(600).clamp(5, 600) as u32,
            threads: env_u64("KRAKENFS_THREADS").map(|t| t as usize).unwrap_or(2 * cores).clamp(2, 256),
            ttl: Duration::from_secs(env_u64("KRAKENFS_TTL_SECS").unwrap_or(3600)),
            features: vec![],
        })
    }

    /// The mount options passed to the kext (kfs) or libfuse (macfuse).
    pub fn mount_options(&self) -> Vec<String> {
        let mut v = vec![
            format!("volname={}", self.volname),
            "fsname=kraken".into(),
            format!("iosize={}", self.iosize),
            "local".into(),
            "default_permissions".into(),
            // Other users — above all root-owned system services: Gatekeeper (syspolicyd),
            // taskgated, Spotlight — must be able to read the volume, with the kernel checking
            // file modes (default_permissions) as on APFS. Without it they were refused and
            // quarantined programs launched from the disk were killed ("Code Signature Invalid").
            // The kext allows it only for root and members of the admin group; skip it for
            // standard non-admin users so mount_krakenfs does not fail.
            // No `noappledouble`: osxfuse's option denies every access to `._*` AND `.DS_Store`
            // files, so ditto / cp -R / Free Up Space failed on any folder holding a .DS_Store
            // ("No such file or directory"). Extended attributes are native here, so macOS never
            // makes `._` companions on this volume; the ones a program writes are plain files.
            // Write-back like a local disk: write() lands in the page cache and reaches the
            // daemon at page-out or at the latest at close(), which pushes the file's dirty pages
            // synchronously (no nosynconclose): a closed file never depends on the page cache
            // alone, so a daemon crash cannot lose it, and a failed push (ENOSPC) reaches close()
            // and fsync().
            "nosyncwrites".into(),
            format!("daemon_timeout={}", self.daemon_timeout),
        ];
        if kraken_core::disk::can_use_allow_other() {
            v.insert(5, "allow_other".into());
        }
        if matches!(self.frontend, Frontend::Kfs) {
            // Extended attributes are native (the kext advertises VOL_CAP_INT_EXTENDED_ATTR, so
            // xnu marks the mount MNTK_EXTENDED_ATTRS): the kernel then skips its AppleDouble
            // bookkeeping — without it every create/rename/unlink/chmod/utimes looked up (and
            // would rename/remove/chmod) a "._name" companion: 10 411 of the 36 792 LOOKUPs of a
            // ditto of /Applications/Utilities. APFS behaves the same; a `._x` a program writes
            // stays a plain file. (kext/CHANGES.md, build 8)
            v.push("native_xattr".into());
            v.extend(self.features.iter().cloned());
        }
        // Experiments only (e.g. "negative_vncache"): comma-separated extra mount options.
        for o in std::env::var("KRAKENFS_EXTRA_OPTS").unwrap_or_default().split(',').filter(|o| !o.is_empty()) {
            if !v.iter().any(|x| x == o) {
                v.push(o.to_string());
            }
        }
        v
    }

    /// st_blksize: stdio sizes its buffers by it; the kernel does large I/O regardless.
    pub fn blksize(&self) -> u32 {
        env_u64("KRAKENFS_BLKSIZE").map(|v| v as u32).unwrap_or(self.iosize.min(1 << 20))
    }
}

/// Largest WRITE requested from the kernel (fuser's session buffer holds 16 MiB + headers).
pub const MAX_WRITE: u32 = 16 << 20;

/// A mounted volume being served.
pub struct Mounted {
    pub core: Arc<core::KfsCore>,
    pool: Arc<Pool>,
    pub mountpoint: PathBuf,
    session: std::thread::JoinHandle<std::io::Result<()>>,
    /// Negotiated protocol parameters (for the log).
    pub negotiated: String,
}

/// Mounts `core` at `opts.mountpoint` and starts serving it. Blocking; on success the kernel
/// has completed the INIT handshake. `done` fires when the session ends (unmounted).
pub fn mount(core: Arc<core::KfsCore>, opts: &Options, done: tokio::sync::oneshot::Sender<()>) -> anyhow::Result<Mounted> {
    install_logger();
    let pool = Pool::new(opts.threads);
    let negotiated = Arc::new(Mutex::new(None));
    // Short metadata ops on the session thread (adapter.rs `meta_inline`); KRAKEN_KFS_INLINE_META=0: on the pool.
    let inline_meta = std::env::var("KRAKEN_KFS_INLINE_META").map(|v| v != "0").unwrap_or(true);
    let inline_writes = std::env::var("KRAKEN_KFS_INLINE_WRITES").map(|v| v != "0").unwrap_or(true);
    // Kext build 11: mutations are answered with the attributes they left (adapter.rs).
    let attr_reply = matches!(opts.frontend, Frontend::Kfs) && opts.mount_options().iter().any(|o| o == "kfs_attr_reply");
    let fs = KfsFs { core: core.clone(), pool: pool.clone(), ttl: opts.ttl, max_write: MAX_WRITE, negotiated: negotiated.clone(), inline_meta, inline_writes, attr_reply };
    let session = match opts.frontend {
        Frontend::Kfs => mount::mount_kfs(fs, opts, done)?,
        Frontend::Macfuse => mount::mount_macfuse(fs, opts, done)?,
    };
    let negotiated = negotiated.lock().unwrap().clone().unwrap_or_default();
    Ok(Mounted { core, pool, mountpoint: opts.mountpoint.clone(), session, negotiated })
}

impl Mounted {
    /// Stop: unmount unless the session already ended, wait for it, then let every request the
    /// kernel sent before (dirty pages flushed by the unmount) finish.
    pub fn stop(self) {
        if !self.session.is_finished() {
            if let Err(e) = unmount(&self.mountpoint) {
                eprintln!("kraken-nfs: kfs: unmount {}: {e}", self.mountpoint.display());
            }
        }
        let t0 = std::time::Instant::now();
        while !self.session.is_finished() && t0.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.session.is_finished() {
            if let Ok(Err(e)) = self.session.join() {
                eprintln!("kraken-nfs: kfs: session ended with {e}");
            }
        } else {
            eprintln!("kraken-nfs: kfs: the session did not end within 20 s of the unmount; stopping anyway");
        }
        if !self.pool.drain(Duration::from_secs(60)) {
            eprintln!("kraken-nfs: kfs: requests still running after 60 s; stopping anyway");
        }
        eprint!("{}", request_stats_text());
    }
}

/// The request counters (fuser `stats`, always on) as JSON: the control socket's `kfs_stats`.
pub fn request_stats_json() -> serde_json::Value {
    let s = fuser::stats::snapshot();
    let ops: serde_json::Map<String, serde_json::Value> = s
        .ops
        .iter()
        .map(|o| {
            (o.name.to_string(), serde_json::json!({
                "count": o.received, "replied": o.replied, "errors": o.errors,
                "total_us": o.total_ns / 1000, "avg_us": (o.total_ns as f64 / o.replied.max(1) as f64 / 1e3 * 10.0).round() / 10.0,
                "max_us": o.max_ns / 1000, "session_us": o.session_ns / 1000,
            }))
        })
        .collect();
    let l = &s.session;
    serde_json::json!({
        "requests": s.requests(),
        "ops": ops,
        "session": {
            "spin_hits": l.spin_hits, "spin_misses": l.spin_misses, "spin_us": l.spin_ns / 1000,
            "waits": l.waits, "futile_wakeups": l.futile_wakeups, "blocking_reads": l.blocking_reads,
            "standby_promotions": l.promotions,
            // Reply → next request of the same session thread: counts per bucket, upper bounds in µs
            // (the last bucket is open).
            "gap_hist": l.gap_hist, "gap_bounds_us": &fuser::stats::GAP_BOUNDS_US[..fuser::stats::GAP_BUCKETS - 1],
        },
    })
}

/// The request counters as a table for the log (printed when the volume stops).
pub fn request_stats_text() -> String {
    use std::fmt::Write;
    let s = fuser::stats::snapshot();
    let mut ops = s.ops.clone();
    ops.sort_by_key(|o| std::cmp::Reverse(o.received));
    let l = &s.session;
    let mut out = format!(
        "kraken-nfs: kfs requests: {} (spin: {} hits, {} misses, {:.1} ms spinning; {} waits, {} futile wake-ups, {} reads after a wait, {} standby promotions)\n",
        s.requests(), l.spin_hits, l.spin_misses, l.spin_ns as f64 / 1e6, l.waits, l.futile_wakeups, l.blocking_reads, l.promotions
    );
    for o in &ops {
        let _ = writeln!(
            out,
            "kraken-nfs:   {:<13} {:>8}  err {:>7}  avg {:>7.1} µs  max {:>9.1} µs  session thread {:>8.1} ms",
            o.name, o.received, o.errors, o.total_ns as f64 / o.replied.max(1) as f64 / 1e3, o.max_ns as f64 / 1e3, o.session_ns as f64 / 1e6
        );
    }
    out
}

/// fuser logs through `log`: warnings and errors go to stderr (debug with KRAKEN_TRACE_OPS).
fn install_logger() {
    struct L;
    impl log::Log for L {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::max_level()
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                eprintln!("kraken-nfs: fuser {}: {}", r.level().as_str().to_lowercase(), r.args());
            }
        }
        fn flush(&self) {}
    }
    static LOGGER: L = L;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(if std::env::var_os("KRAKEN_TRACE_OPS").is_some() { log::LevelFilter::Debug } else { log::LevelFilter::Warn });
    }
}
