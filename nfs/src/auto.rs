//! `kraken-nfs --auto`: everything a plain disk would do by itself.
//!
//! * **Real-time ingest, every profile**: the sealer thread parks in `Store::wait_for_work`
//!   (woken by writes, COMMITs, unlinks; 250 ms at most) and runs `seal_pass(SealConfig::realtime())`
//!   — files are compressed and deduplicated while they are being copied (a growing file is
//!   streamed into segments once it passes `stream_min_bytes`), a COMMITted file ~100 ms after its
//!   last write, anything else 1 s after its last write. No profile delays or skips ingest and no
//!   file is declined as a whole: incompressible chunks are stored Raw (free to read). Only
//!   thermal state critical pauses it. `--seal-after SECS` overrides the quiescence (tests).
//! * **Profiles apply live** (`Store::set_live_profile`: ingest/read pool size, write codec,
//!   cache budget): at start, on SIGHUP (`kraken disk set-profile`) and on `auto` transitions
//!   (balanced; eco on battery/UPS or thermal ≥ serious, probed every `tick`, default 30 s).
//!   Nothing waits for open files. If the engine refuses a profile whose base differs from the
//!   one this process was started with, the server stops cleanly with `disk::EXIT_RESTART` and
//!   the supervisor starts it again at once (file handles survive a restart).
//! * **Space reclamation, every profile**: the compactor looks every `compact_every` (30 s) and
//!   ~2 s after the last unlink/rename. Segments without live data are retired at once (no copy:
//!   allowed on battery, only thermal critical stops it); segments are compacted (live records
//!   copied) once reclaimable ≥ `compact_min` (64 MB) or ≥ 25 % of segment bytes, unless thermal
//!   ≥ serious, memory pressure, or ingest backlog (the copy would stall real-time ingest on
//!   `ingest_lock`; it runs as soon as the backlog drains).
//! * **Maintenance** (every `tick`): a full scrub with repair every 7 days (within the hour again
//!   after one that reported problems), a one-time training of
//!   zstd dictionaries once ≥ 2 000 small files exist, and deep recompression of chunks written
//!   with the fast real-time codec (`Store::recompress`, 256 MiB per call, repeated while idle) —
//!   all only while the volume has been idle ≥ 60 s, on AC power, below thermal state serious and
//!   without memory pressure; a scrub pauses between phases and recompression stops between calls
//!   as soon as that no longer holds.
//! * **Media** (`jpeg_xl` in disk.toml, `set_option` on the control socket, applied live): with
//!   the option on, every JPEG on the disk that is not converted yet is converted to JPEG XL in
//!   the background (lossless, verified bit-exact before it is published); with it off, every
//!   converted file is restored to plain chunks (only while ≥ 5 GB stay free on the SSD). Both
//!   run like idle recompression — only while the volume has been idle `idle_before`, on AC,
//!   cool, without memory pressure, on a utility-QoS pool; activity stops them within one
//!   file. The work list comes from the namespace and the MEDIA table (`Store::media_scan`), so
//!   the jobs are resumable and idempotent across restarts. Counts go to status `media`.
//! * **Status**: `<store>/status.json` every 5 s and after mutations (≥ 1 s apart), state in
//!   `<store>/maintenance.json`, events in `<store>/maintenance.log` (JSON lines).

use kraken_core::disk::{self, DiskConfig, DiskProfile, MaintenanceState, MediaStatus, ServerStatus, SpaceStats};
use kraken_core::profile::Profile;
use kraken_core::service::{self, PowerSource, Thermal};
use kraken_core::store::{CompactPolicy, MediaReport, MediaScan, RecompressPolicy, SealConfig, Store};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Time of the last user-visible operation (read, write, namespace change, lookup, listing).
pub struct Activity {
    t0: Instant,
    last_ms: AtomicU64,
    /// The demand loop sleeps until the next operation (`arm`); the operation wakes it.
    armed: AtomicBool,
    waiter: Mutex<Option<std::thread::Thread>>,
}

impl Activity {
    pub fn new() -> Self {
        Activity { t0: Instant::now(), last_ms: AtomicU64::new(0), armed: AtomicBool::new(false), waiter: Mutex::new(None) }
    }

    #[inline]
    pub fn touch(&self) {
        self.last_ms.store((self.t0.elapsed().as_millis() as u64).max(1), Relaxed);
        if self.armed.load(Relaxed) && self.armed.swap(false, Relaxed) {
            if let Some(t) = self.waiter.lock().unwrap().as_ref() {
                t.unpark();
            }
        }
    }

    /// The calling thread is woken (unparked) by the next `touch`.
    fn arm(&self) {
        *self.waiter.lock().unwrap() = Some(std::thread::current());
        self.armed.store(true, Relaxed);
    }

    pub fn idle(&self) -> Duration {
        Duration::from_millis((self.t0.elapsed().as_millis() as u64).saturating_sub(self.last_ms.load(Relaxed)))
    }

    /// An operation came in less than `d` ago (none yet: false — `idle` then counts from start).
    pub fn used_within(&self, d: Duration) -> bool {
        self.last_ms.load(Relaxed) != 0 && self.idle() < d
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Automatic maintenance (managed sealer/compactor, scrub, dictionaries).
    pub auto: bool,
    pub port: u16,
    /// Disk config re-read on SIGHUP for its profile line.
    pub config: Option<PathBuf>,
    pub seal: bool,
    /// Override of the real-time quiescence (`SealConfig::realtime().seal_after`, 1 s); same in
    /// every profile.
    pub seal_after: Option<Duration>,
    /// Compaction check interval (every profile); zero disables.
    pub compact_every: Duration,
    /// Reclaimable bytes that trigger a copying compaction (also: ≥ 25 % of segment bytes).
    pub compact_min: u64,
    /// Work bound of one idle recompression call (`RecompressPolicy::max_bytes`).
    pub recompress_bytes: u64,
    pub status_every: Duration,
    /// Zero: one scrub per process start.
    pub scrub_every: Duration,
    pub idle_before: Duration,
    pub dict_min_files: u64,
    /// Profile monitor and maintenance check interval.
    pub tick: Duration,
    /// Tests: treat power/thermal/memory as fine.
    pub ignore_conditions: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Conditions {
    pub power: PowerSource,
    pub thermal: Thermal,
    pub memory: Option<u32>,
    /// macOS Low Power Mode.
    pub low_power: bool,
}

impl Conditions {
    fn describe(&self) -> (String, String, String) {
        let power = match self.power { PowerSource::Ac => "ac", PowerSource::Battery => "battery", PowerSource::Ups => "ups", PowerSource::Unknown => "unknown" };
        let thermal = format!("{:?}", self.thermal).to_lowercase();
        let mem = match self.memory { Some(1) => "normal".to_string(), Some(2) => "warning".into(), Some(4) => "critical".into(), Some(l) => format!("level {l}"), None => "unknown".into() };
        (power.into(), thermal, mem)
    }
}

/// The pacing profile `configured` calls for under `cond`. `auto` follows demand: while the disk
/// is in use (`busy`: an operation less than `BOOST_HOLD` ago) it runs max — all cores, the full
/// prefetch window and cache — on AC and on battery (the work the user waits for finishes sooner
/// and the cores go back to sleep sooner); balanced under Low Power Mode. Quiet, it returns to
/// balanced on AC and eco on battery / UPS / Low Power Mode, where background work stays slow.
/// Heat (thermal serious or worse) means eco whatever the demand.
pub fn effective_profile(configured: DiskProfile, cond: &Conditions, busy: bool) -> Profile {
    match configured {
        DiskProfile::Auto if cond.thermal >= Thermal::Serious => Profile::Eco,
        DiskProfile::Auto if busy && cond.low_power => Profile::Balanced,
        DiskProfile::Auto if busy => Profile::Max,
        DiskProfile::Auto if matches!(cond.power, PowerSource::Battery | PowerSource::Ups) || cond.low_power => Profile::Eco,
        DiskProfile::Auto => Profile::Balanced,
        p => p.base(),
    }
}

/// Interval before a scrub that reported problems runs again (see `scrub_due`).
const SCRUB_RECHECK: Duration = Duration::from_secs(3600);

/// `auto` stays boosted this long after the last operation (bursts with pauses — a project that
/// opens, a build — keep it; see `demand_loop`).
pub const BOOST_HOLD: Duration = Duration::from_secs(30);

/// What the conditions allow right now (the same in every profile: profiles only size the pool).
struct Pacing {
    seal_paused: bool,
    /// Retiring segments without live data (no copy).
    retire_paused: bool,
    /// Copying compaction.
    compact_paused: bool,
}

/// Seal passes summed for the log (see `sealer_loop`).
#[derive(Default)]
struct SealTotals {
    since: Option<Instant>,
    passes: u64,
    sealed: u64,
    sealed_bytes: u64,
    inline: u64,
    streamed_bytes: u64,
    checkpoints: u64,
    declined: u64,
    raced: u64,
    retry: u64,
    failed: u64,
    chunks_new: u64,
    stored_bytes: u64,
    secs: f64,
    /// First per-file failure of the period (ino, error): retried next pass, but the cause must
    /// reach the log — a count alone ("40 failed") is not diagnosable.
    first_failure: Option<(u64, String)>,
}

impl SealTotals {
    fn add(&mut self, r: &kraken_core::store::SealReport, secs: f64) {
        self.since.get_or_insert_with(Instant::now);
        self.passes += 1;
        self.sealed += r.sealed;
        self.sealed_bytes += r.sealed_bytes;
        self.inline += r.inline;
        self.streamed_bytes += r.streamed_bytes;
        self.checkpoints += r.checkpoints;
        self.declined += r.declined;
        self.raced += r.raced;
        self.retry += r.retry;
        self.failed += r.failed.len() as u64;
        if self.first_failure.is_none() {
            self.first_failure = r.failed.first().cloned();
        }
        self.chunks_new += r.chunks_new;
        self.stored_bytes += r.stored_bytes;
        self.secs += secs;
    }
}

/// A copying compaction pays once a quarter of the segment bytes is dead, whatever the total.
const COMPACT_DEAD_FRACTION: f64 = 0.25;
/// Policy that only retires segments without live data: nothing qualifies by fraction (> 1.0) or
/// by unindexed bytes, and `compact` always takes `live_bytes == 0` segments — no record is copied.
fn retire_only_policy() -> CompactPolicy {
    CompactPolicy { min_garbage_fraction: 2.0, min_unindexed_bytes: u64::MAX, ..Default::default() }
}

struct ScrubOutcome {
    chunks: u64,
    bytes: u64,
    repaired: u64,
    unrepairable: u64,
    errors: Vec<String>,
    lost_files: Vec<String>,
    media_segments: u64,
}

pub struct Ctl {
    pub store: Arc<Store>,
    root: PathBuf,
    opts: Options,
    base: Profile,
    activity: Arc<Activity>,
    stop: AtomicBool,
    configured: Mutex<DiskProfile>,
    active: Mutex<Profile>,
    cond: Mutex<Conditions>,
    maint: Mutex<MaintenanceState>,
    sealing: AtomicBool,
    compacting: AtomicBool,
    scrubbing: AtomicBool,
    training: AtomicBool,
    recompressing: AtomicBool,
    /// The engine refused a live profile change that needs another base: restart requested.
    restart_needed: AtomicBool,
    /// Last unlink / rename not yet looked at by the compactor.
    unlinked_at: Mutex<Option<Instant>>,
    /// Store epoch after the last complete recompression run (u64::MAX = never / interrupted).
    recompressed_epoch: AtomicU64,
    scrubbed_this_process: AtomicBool,
    status_dirty: AtomicBool,
    started_at: i64,
    last_space: Mutex<SpaceStats>,
    /// Last completed seal pass: (start, wall clock ns; idle threshold s; sequence number).
    threads: Mutex<Vec<(&'static str, std::thread::JoinHandle<()>)>>,
    /// The JPEG XL option (disk.toml `jpeg_xl`, `set_option`).
    jpeg_xl: AtomicBool,
    /// Media counts and job state for the status (see `media_loop`).
    media: Mutex<MediaStatus>,
    /// Memory of the front-end given back with the store's when the disk is idle (`idle_release`):
    /// (time it has been unused, release).
    memory_users: Mutex<Vec<(Box<dyn Fn() -> Duration + Send + Sync>, Box<dyn Fn() + Send + Sync>)>>,
    /// Memory was given back and nothing has been used since.
    memory_released: AtomicBool,
}

/// Unused this long, the caches go (`idle_release`).
const IDLE_RELEASE: Duration = Duration::from_secs(90);

/// The SSD keeps at least this much free while converted JPEGs are restored.
const RESTORE_MIN_FREE: u64 = 5_000_000_000;
/// Files per conversion / restore step (conditions are re-checked between steps and files).
/// Each file of a step is converted on one of `MEDIA_THREADS` plain threads; libjxl's own
/// parallelism runs on the job's utility pool. The per-file work must NOT be a rayon task: a
/// worker that holds `ingest_lock` and waits for the store pool steals queued tasks of its own
/// pool meanwhile — another file's conversion, which then waits for that same lock forever.
const MEDIA_THREADS: usize = 4;
const MEDIA_BATCH: usize = 32;

const DICT_SAMPLE_DIR: &str = ".dict-sample";

impl Ctl {
    pub fn new(store: Arc<Store>, opts: Options, configured: DiskProfile, base: Profile, activity: Arc<Activity>) -> Arc<Ctl> {
        let root = store.root.clone();
        let mut maint = MaintenanceState::load(&root);
        if maint.first_seen_ts.is_none() {
            maint.first_seen_ts = Some(service::now_secs());
        }
        if maint.health == disk::HEALTH_REPAIRING {
            maint.health.clear(); // the process died mid-scrub: the scrub is still due and runs again
        }
        let _ = std::fs::remove_dir_all(root.join(DICT_SAMPLE_DIR));
        let ctl = Arc::new(Ctl {
            root,
            base,
            activity,
            stop: AtomicBool::new(false),
            configured: Mutex::new(configured),
            active: Mutex::new(base),
            cond: Mutex::new(Conditions { power: PowerSource::Unknown, thermal: Thermal::Nominal, memory: None, low_power: false }),
            maint: Mutex::new(maint),
            sealing: AtomicBool::new(false),
            compacting: AtomicBool::new(false),
            scrubbing: AtomicBool::new(false),
            training: AtomicBool::new(false),
            recompressing: AtomicBool::new(false),
            restart_needed: AtomicBool::new(false),
            unlinked_at: Mutex::new(None),
            recompressed_epoch: AtomicU64::new(u64::MAX),
            scrubbed_this_process: AtomicBool::new(false),
            status_dirty: AtomicBool::new(true),
            started_at: service::now_secs(),
            last_space: Mutex::new(SpaceStats::default()),
            threads: Mutex::new(vec![]),
            jpeg_xl: AtomicBool::new(opts.config.as_deref().and_then(|p| DiskConfig::load(p).ok()).is_some_and(|c| c.jpeg_xl)),
            media: Mutex::new(MediaStatus { job: "idle".into(), ..Default::default() }),
            memory_users: Mutex::new(Vec::new()),
            memory_released: AtomicBool::new(false),
            store,
            opts,
        });
        ctl.media.lock().unwrap().jpeg_xl = ctl.jpeg_xl.load(Relaxed);
        if ctl.opts.auto {
            ctl.save_maint();
        }
        let _ = ctl.reevaluate(false); // configured.base() == base here: never a restart
        ctl
    }

    fn stopped(&self) -> bool {
        self.stop.load(Relaxed)
    }

    fn event(&self, event: &str, fields: serde_json::Value) {
        if let Err(e) = disk::log_event(&self.root, event, fields) {
            eprintln!("kraken-nfs: maintenance log: {e:#}");
        }
    }

    fn save_maint(&self) {
        let m = self.maint.lock().unwrap().clone();
        if let Err(e) = m.save(&self.root) {
            eprintln!("kraken-nfs: cannot save {}: {e:#}", MaintenanceState::path(&self.root).display());
        }
        self.status_dirty.store(true, Relaxed);
    }

    fn spawn(self: &Arc<Self>, name: &'static str, f: fn(Arc<Ctl>)) {
        let me = self.clone();
        let h = std::thread::Builder::new().name(format!("kraken-{name}")).spawn(move || f(me)).expect("spawn maintenance thread");
        self.threads.lock().unwrap().push((name, h));
    }

    pub fn start(self: &Arc<Self>) {
        self.spawn("status", Self::status_loop);
        if self.opts.auto || *self.configured.lock().unwrap() == DiskProfile::Auto {
            self.spawn("monitor", Self::monitor_loop);
        }
        self.spawn("demand", Self::demand_loop);
        if self.opts.auto {
            if self.opts.seal {
                self.spawn("sealer", Self::sealer_loop);
            }
            if !self.opts.compact_every.is_zero() {
                self.spawn("compactor", Self::compactor_loop);
            }
            self.spawn("maintenance", Self::maintenance_loop);
            self.spawn("media", Self::media_loop);
        }
        let (power, thermal, memory) = self.cond.lock().unwrap().describe();
        self.event("start", json!({
            "auto": self.opts.auto, "port": self.opts.port, "profile": self.configured.lock().unwrap().as_str(),
            "active_profile": disk::profile_name(*self.active.lock().unwrap()), "base_profile": disk::profile_name(self.store.live_profile()),
            "threads": self.live_threads(), "cache_bytes": self.live_cache_bytes(), "realtime": true,
            "power": power, "thermal": thermal, "memory_pressure": memory,
        }));
    }

    // ----------------------------------------------------------------------- profile and pacing

    fn probe(&self) -> Conditions {
        if self.opts.ignore_conditions {
            return Conditions { power: PowerSource::Ac, thermal: Thermal::Nominal, memory: Some(1), low_power: false };
        }
        Conditions { power: service::power_source().0, thermal: service::thermal_state().0, memory: service::memory_pressure_level(), low_power: service::low_power_mode() }
    }

    /// Probes conditions and applies the profile they call for (live). Returns true if the
    /// engine refused a profile this process cannot run without a restart.
    fn reevaluate(&self, log: bool) -> bool {
        let cond = self.probe();
        *self.cond.lock().unwrap() = cond;
        let configured = *self.configured.lock().unwrap();
        let busy = self.busy();
        let new = effective_profile(configured, &cond, busy);
        let old = std::mem::replace(&mut *self.active.lock().unwrap(), new);
        let mut restart = false;
        if old != new || self.store.live_profile() != new {
            let (power, thermal, _) = cond.describe();
            let demand = if busy { "in use" } else { "quiet" };
            if log && old != new {
                eprintln!("kraken-nfs: profile {} -> {} (configured {}, disk {demand}, power {power}{}, thermal {thermal}): applied live", disk::profile_name(old), disk::profile_name(new), configured.as_str(), if cond.low_power { " low-power" } else { "" });
                self.event("profile", json!({"configured": configured.as_str(), "from": disk::profile_name(old), "to": disk::profile_name(new), "demand": demand, "power": power, "low_power": cond.low_power, "thermal": thermal, "applied": "live"}));
            }
            match self.apply_live(new) {
                Ok(()) => self.restart_needed.store(false, Relaxed),
                Err(e) => {
                    // Only a different base needs a new process: `auto` falling back to eco on a
                    // store that cannot switch keeps running balanced (a restart would too).
                    restart = configured.base() != self.base;
                    eprintln!("kraken-nfs: profile {} could not be applied live: {e:#}{}", disk::profile_name(new), if restart { "; restarting the server" } else { "" });
                    self.event("profile_apply_failed", json!({"profile": disk::profile_name(new), "error": format!("{e:#}"), "restart": restart}));
                    self.restart_needed.store(restart, Relaxed);
                }
            }
            if new == Profile::Eco && old != Profile::Eco {
                self.store.clear_cache();
            }
            self.wake();
        }
        self.status_dirty.store(true, Relaxed);
        restart
    }

    fn apply_live(&self, p: Profile) -> anyhow::Result<()> {
        // Test hook: exercise the restart path (a store that refuses live changes).
        if std::env::var_os("KRAKEN_TEST_REFUSE_LIVE_PROFILE").is_some() && p != self.base {
            anyhow::bail!("live profile change refused (KRAKEN_TEST_REFUSE_LIVE_PROFILE)");
        }
        self.store.set_live_profile(p)
    }

    fn live_threads(&self) -> usize {
        let p = self.store.live_profile();
        if p == self.store.settings.profile { self.store.settings.threads } else { p.settings().threads }
    }

    fn live_cache_bytes(&self) -> u64 {
        let p = self.store.live_profile();
        if p == self.store.settings.profile { self.store.settings.cache_bytes } else { p.settings().cache_bytes }
    }

    fn wake(&self) {
        for (_, h) in self.threads.lock().unwrap().iter() {
            h.thread().unpark();
        }
    }

    fn wake_one(&self, name: &str) {
        if let Some((_, h)) = self.threads.lock().unwrap().iter().find(|(n, _)| *n == name) {
            h.thread().unpark();
        }
    }

    /// An unlink, rmdir or rename (which may replace a file) happened: space may be reclaimable.
    /// Cheap; the compactor looks ~2 s after the last one (an `rm -rf` finishes first).
    pub fn note_unlink(&self) {
        *self.unlinked_at.lock().unwrap() = Some(Instant::now());
        self.wake_one("compactor");
    }

    /// SIGHUP: re-read the profile line of the disk config and apply it live. True = the engine
    /// refused it and the process must restart (the caller exits with `disk::EXIT_RESTART`).
    pub fn reload_config(&self) -> bool {
        let Some(path) = &self.opts.config else {
            eprintln!("kraken-nfs: SIGHUP without --config: nothing to reload");
            return false;
        };
        match DiskConfig::load(path) {
            Ok(cfg) => {
                if cfg.jpeg_xl != self.jpeg_xl.load(Relaxed) {
                    let _ = self.set_option("jpeg_xl", &json!(cfg.jpeg_xl));
                }
                let p = cfg.disk_profile();
                let old = std::mem::replace(&mut *self.configured.lock().unwrap(), p);
                eprintln!("kraken-nfs: profile {} -> {} (applied live)", old.as_str(), p.as_str());
                let restart = self.reevaluate(true);
                self.event("profile_reload", json!({"from": old.as_str(), "to": p.as_str(), "applied": if restart { "restart" } else { "live" }, "restart_needed": restart}));
                restart
            }
            Err(e) => {
                eprintln!("kraken-nfs: SIGHUP: {e:#}");
                self.event("profile_reload_failed", json!({"error": format!("{e:#}")}));
                false
            }
        }
    }

    fn pacing(&self) -> Pacing {
        let cond = *self.cond.lock().unwrap();
        Pacing {
            seal_paused: cond.thermal >= Thermal::Critical,
            retire_paused: cond.thermal >= Thermal::Critical,
            compact_paused: cond.thermal >= Thermal::Serious || cond.memory.is_some_and(|l| l >= 2),
        }
    }

    /// Why heavy maintenance must not run now.
    fn blocker(&self, need_idle: bool) -> Option<String> {
        let cond = if self.opts.ignore_conditions { *self.cond.lock().unwrap() } else { self.probe() };
        match cond.power {
            PowerSource::Battery => return Some("on battery power".into()),
            PowerSource::Ups => return Some("on UPS power".into()),
            _ => {}
        }
        if cond.thermal >= Thermal::Serious {
            return Some(format!("thermal state {}", format!("{:?}", cond.thermal).to_lowercase()));
        }
        if cond.memory.is_some_and(|l| l >= 2) {
            return Some("memory pressure".into());
        }
        let idle = self.activity.idle();
        if need_idle && idle < self.opts.idle_before {
            return Some(format!("volume in use (idle {:.0}s < {:.0}s)", idle.as_secs_f64(), self.opts.idle_before.as_secs_f64()));
        }
        None
    }

    fn busy(&self) -> bool {
        self.activity.used_within(BOOST_HOLD)
    }

    /// `auto` follows demand (`effective_profile`) without polling: quiet, this thread sleeps
    /// until the next operation wakes it (`Activity::arm`) and boosts at once; busy, it sleeps
    /// until `BOOST_HOLD` after the last operation and lets the boost go. Power and heat are the
    /// monitor's last probe (`reevaluate` probes again when it switches).
    fn demand_loop(self: Arc<Self>) {
        while !self.stopped() {
            let busy = self.busy();
            let want = effective_profile(*self.configured.lock().unwrap(), &self.cond.lock().unwrap(), busy);
            if want != *self.active.lock().unwrap() {
                self.reevaluate(true);
            }
            if busy {
                std::thread::park_timeout(BOOST_HOLD.saturating_sub(self.activity.idle()) + Duration::from_millis(100));
            } else {
                self.activity.arm();
                if !self.busy() {
                    std::thread::park_timeout(Duration::from_secs(3600));
                }
            }
        }
    }

    fn monitor_loop(self: Arc<Self>) {
        while !self.stopped() {
            std::thread::park_timeout(self.opts.tick);
            if self.stopped() {
                break;
            }
            self.reevaluate(true);
        }
    }

    /// Memory the front-end holds that is given back with the store's caches when the disk is
    /// idle (`unused`: how long it has not been used).
    pub fn add_memory_user(&self, unused: Box<dyn Fn() -> Duration + Send + Sync>, release: Box<dyn Fn() + Send + Sync>) {
        self.memory_users.lock().unwrap().push((unused, release));
    }

    /// Unused for `IDLE_RELEASE` (no namespace operation, no write, no read): every cache is
    /// emptied and malloc gives the pages back to macOS — once per idle period. The next use
    /// fills them again (a few cold reads).
    fn idle_release(&self) {
        let users = self.memory_users.lock().unwrap();
        let idle = users.iter().map(|u| (u.0)()).fold(self.activity.idle(), Duration::min);
        if idle < IDLE_RELEASE {
            self.memory_released.store(false, Relaxed);
            return;
        }
        if self.memory_released.swap(true, Relaxed) {
            return;
        }
        for u in users.iter() {
            (u.1)();
        }
        let freed = self.store.release_memory();
        eprintln!("kraken-nfs: idle for {:.0} s: caches released, {} MiB given back to macOS", idle.as_secs_f64(), freed >> 20);
    }

    // ----------------------------------------------------------------------- sealer, compactor

    /// Real-time ingest: identical in every profile (see the module doc).
    fn sealer_loop(self: Arc<Self>) {
        let rt = SealConfig::realtime();
        // ≤ 1 GB publish batches: a shutdown that arrives mid-pass waits for one batch at most.
        let cfg = SealConfig { seal_after: self.opts.seal_after.unwrap_or(rt.seal_after), max_batch_bytes: rt.max_batch_bytes.min(1 << 30), ..rt };
        // Experiments only: KRAKEN_STREAM_MIN_MB / KRAKEN_CHECKPOINT_MB override the streaming thresholds.
        let env_mb = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok()).map(|v| v << 20);
        let cfg = SealConfig { stream_min_bytes: env_mb("KRAKEN_STREAM_MIN_MB").unwrap_or(cfg.stream_min_bytes), checkpoint_bytes: env_mb("KRAKEN_CHECKPOINT_MB").unwrap_or(cfg.checkpoint_bytes), ..cfg };
        let cfg = SealConfig {
            commit_grace: std::env::var("KRAKEN_COMMIT_GRACE_MS").ok().and_then(|v| v.parse::<u64>().ok()).map(std::time::Duration::from_millis).unwrap_or(cfg.commit_grace),
            ..cfg
        };
        // During a copy a pass runs every 250 ms: passes are summed into one log line / event per
        // 5 s of activity (and one when the backlog drains), not one per pass.
        let mut acc = SealTotals::default();
        while !self.stopped() {
            self.store.wait_for_work(cfg.interval);
            if self.stopped() {
                break;
            }
            if self.pacing().seal_paused {
                continue;
            }
            // `sealing` (status) = a pass with data to ingest is running, not every idle poll.
            let busy = self.store.ingest_backlog().0 > 0;
            self.sealing.store(busy, Relaxed);
            let t0 = Instant::now();
            let r = self.store.seal_pass(&cfg);
            self.sealing.store(false, Relaxed);
            match r {
                Ok(r) => {
                    if r.sealed + r.declined + r.raced + r.retry > 0 || r.streamed_bytes > 0 || !r.failed.is_empty() {
                        acc.add(&r, t0.elapsed().as_secs_f64());
                        self.status_dirty.store(true, Relaxed);
                    }
                    // Logged as soon as the backlog is gone (looked at AFTER the pass: status shows
                    // "nothing pending" and the log says what was done at the same moment), or
                    // every 5 s during a long copy.
                    let drained = self.store.ingest_backlog().0 == 0;
                    if acc.passes > 0 && (drained || !busy || acc.since.is_some_and(|t| t.elapsed() >= Duration::from_secs(5)) || !r.failed.is_empty()) {
                        self.log_seal(&std::mem::take(&mut acc));
                    }
                }
                Err(e) => {
                    eprintln!("kraken: seal pass failed in {}: {e:#}", self.root.display());
                    self.event("seal_error", json!({"error": format!("{e:#}")}));
                    // Do not spin on a persistent error (e.g. ENOSPC) at the 250 ms poll rate.
                    std::thread::park_timeout(Duration::from_secs(2));
                }
            }
        }
        if acc.passes > 0 {
            self.log_seal(&acc);
        }
    }

    fn log_seal(&self, a: &SealTotals) {
        if a.sealed == 0 && a.failed == 0 && a.streamed_bytes == 0 {
            return;
        }
        let wall = a.since.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        eprintln!(
            "kraken: ingest: {} files sealed ({:.3} GB, {} inline), {:.3} GB streamed ({} checkpoints), {} raced, {} retry, {} failed, {} new chunks, {:.3} GB stored; {} passes, {:.1}s busy of {wall:.1}s",
            a.sealed, a.sealed_bytes as f64 / 1e9, a.inline, a.streamed_bytes as f64 / 1e9, a.checkpoints, a.raced, a.retry, a.failed, a.chunks_new, a.stored_bytes as f64 / 1e9, a.passes, a.secs
        );
        if let Some((ino, e)) = &a.first_failure {
            eprintln!("kraken: ingest: first failure (inode {ino}, retried next pass): {e}");
        }
        // KRAKEN_IO_PROFILE / KRAKEN_MUT_PROFILE: write-path timings since the last line.
        if let Some(p) = kraken_core::store::profile_report() {
            eprintln!("kraken: ingest: {p}");
        }
        self.event("seal", json!({
            "sealed": a.sealed, "sealed_bytes": a.sealed_bytes, "stored_bytes": a.stored_bytes, "streamed_bytes": a.streamed_bytes,
            "checkpoints": a.checkpoints, "declined": a.declined, "raced": a.raced, "failed": a.failed, "passes": a.passes,
            "secs": (a.secs * 100.0).round() / 100.0, "wall_secs": (wall * 100.0).round() / 100.0,
            "first_failure": a.first_failure.as_ref().map(|(ino, e)| json!({"ino": ino, "error": e})),
        }));
    }

    /// Space reclamation (see the module doc). A check that found nothing to do is not repeated
    /// until the accounting changes: `compact` closes the open segment, and doing that every 30 s
    /// for nothing would litter the store with small segments.
    fn compactor_loop(self: Arc<Self>) {
        let mut last = Instant::now();
        let mut idle_key: Option<(u64, u64, u64)> = None;
        while !self.stopped() {
            std::thread::park_timeout(Duration::from_secs(1).min(self.opts.compact_every));
            if self.stopped() {
                break;
            }
            // ~2 s after the last unlink (a recursive delete finishes first), else on the cadence.
            let unlink = self.unlinked_at.lock().unwrap().is_some_and(|t| t.elapsed() >= Duration::from_secs(2));
            if !unlink && last.elapsed() < self.opts.compact_every {
                continue;
            }
            if unlink {
                *self.unlinked_at.lock().unwrap() = None;
            }
            last = Instant::now();
            let p = self.pacing();
            if p.retire_paused {
                continue;
            }
            let Ok(st) = self.store.stats_fast() else { continue };
            let reclaimable = st.garbage_bytes + st.unindexed_bytes;
            let key = (st.garbage_bytes, st.unindexed_bytes, st.segment_bytes);
            if reclaimable == 0 || idle_key == Some(key) {
                continue;
            }
            let worth_copy = reclaimable >= self.opts.compact_min || reclaimable as f64 >= COMPACT_DEAD_FRACTION * st.segment_bytes as f64;
            let copy = worth_copy && !p.compact_paused && self.store.ingest_backlog().0 == 0;
            // Retiring only pays for garbage: unindexed bytes alone are an ingest in flight (or
            // crash leftovers, which the copying pass handles).
            if !copy && st.garbage_bytes == 0 {
                idle_key = Some(key);
                continue;
            }
            let policy = if copy { CompactPolicy { min_garbage_fraction: COMPACT_DEAD_FRACTION, ..Default::default() } } else { retire_only_policy() };
            self.compacting.store(true, Relaxed);
            self.status_dirty.store(true, Relaxed);
            let t0 = Instant::now();
            let r = self.store.compact(&policy);
            self.compacting.store(false, Relaxed);
            let secs = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;
            match r {
                Ok(r) if r.segments_compacted > 0 || !r.skipped.is_empty() => {
                    idle_key = None;
                    let mode = if copy { "compact" } else { "retire" };
                    eprintln!("kraken: compaction ({mode}): {} segment(s), {} records copied ({:.3} GB), {:.3} GB reclaimed, {} group(s) skipped, {secs:.1}s",
                        r.segments_compacted, r.records_copied, r.bytes_copied as f64 / 1e9, r.bytes_reclaimed() as f64 / 1e9, r.skipped.len());
                    self.event("compact", json!({
                        "mode": mode, "segments": r.segments_compacted, "records_copied": r.records_copied, "bytes_copied": r.bytes_copied,
                        "reclaimed_bytes": r.bytes_reclaimed(), "skipped": r.skipped.len(), "trigger": if unlink { "unlink" } else { "interval" }, "secs": secs,
                    }));
                    {
                        let mut m = self.maint.lock().unwrap();
                        m.last_compaction_ts = Some(service::now_secs());
                        m.last_compaction_reclaimed_bytes = r.bytes_reclaimed();
                    }
                    self.save_maint();
                }
                Ok(_) => {
                    // Nothing qualified: wait for the accounting to change (a copying pass that
                    // was deferred for backlog / conditions is retried: its key is not recorded).
                    if copy || !worth_copy {
                        idle_key = self.store.stats_fast().ok().map(|s| (s.garbage_bytes, s.unindexed_bytes, s.segment_bytes));
                    }
                }
                Err(e) => {
                    eprintln!("kraken: compaction failed in {}: {e:#}", self.root.display());
                    self.event("compact_error", json!({"error": format!("{e:#}")}));
                }
            }
        }
    }

    // ----------------------------------------------------------------------- maintenance

    fn scrub_due(&self) -> bool {
        if self.opts.scrub_every.is_zero() {
            return !self.scrubbed_this_process.load(Relaxed);
        }
        let m = self.maint.lock().unwrap();
        let since = m.last_scrub_ts.or(m.first_seen_ts).unwrap_or(self.started_at);
        // A scrub that found problems is repeated within the hour (same conditions: on AC, idle):
        // a real problem is confirmed quickly, and a false alarm does not stay red for a week.
        let every = if m.health == disk::HEALTH_ERRORS { self.opts.scrub_every.min(SCRUB_RECHECK) } else { self.opts.scrub_every };
        service::now_secs() - since >= every.as_secs() as i64
    }

    fn maintenance_loop(self: Arc<Self>) {
        let mut last_dict_check: Option<Instant> = None;
        let mut last_block: Option<String> = None;
        let dict_every = self.opts.tick * 120; // 1 h at the default tick
        while !self.stopped() {
            std::thread::park_timeout(self.opts.tick);
            if self.stopped() {
                break;
            }
            if self.scrub_due() {
                match self.blocker(true) {
                    None => {
                        last_block = None;
                        self.run_scrub();
                        continue;
                    }
                    Some(why) => {
                        if last_block.as_deref() != Some(why.as_str()) && !why.starts_with("volume in use") {
                            self.event("scrub_deferred", json!({"reason": why}));
                        }
                        last_block = Some(why);
                    }
                }
            }
            if last_dict_check.is_none_or(|t| t.elapsed() >= dict_every) && self.blocker(true).is_none() {
                last_dict_check = Some(Instant::now());
                self.maybe_train_dicts();
            }
            if self.recompressed_epoch.load(Relaxed) != self.store.epoch() && self.blocker(true).is_none() {
                self.run_recompress();
            }
        }
    }

    /// Idle-time deep recompression: `Store::recompress` in bounded calls (`recompress_bytes` of
    /// work each) for as long as the volume stays idle, on AC, cool and without memory pressure;
    /// conditions are checked between calls, so activity stops it within one call. A run that
    /// reaches the end (nothing left to examine, or 8 calls in a row that saved nothing) is not
    /// repeated until the store changes; an interrupted one resumes at the next idle period.
    fn run_recompress(&self) {
        let policy = RecompressPolicy { max_bytes: self.opts.recompress_bytes, ..Default::default() };
        let t0 = Instant::now();
        let (mut calls, mut examined, mut recompressed, mut before, mut after, mut retired) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
        let mut fruitless = 0;
        let mut stopped_by: Option<String> = None;
        let mut error: Option<String> = None;
        self.recompressing.store(true, Relaxed);
        self.status_dirty.store(true, Relaxed);
        loop {
            if self.stopped() {
                stopped_by = Some("shutdown".into());
                break;
            }
            if let Some(why) = self.blocker(true) {
                stopped_by = Some(why);
                break;
            }
            match self.store.recompress(&policy) {
                Ok(r) => {
                    calls += 1;
                    examined += r.chunks_examined;
                    recompressed += r.chunks_recompressed;
                    before += r.bytes_before;
                    after += r.bytes_after;
                    retired += r.segments_retired;
                    if r.chunks_examined == 0 {
                        break;
                    }
                    fruitless = if r.chunks_recompressed == 0 { fruitless + 1 } else { 0 };
                    if fruitless >= 8 {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("kraken-nfs: recompression failed: {e:#}");
                    error = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        self.recompressing.store(false, Relaxed);
        let complete = stopped_by.is_none() && error.is_none();
        if complete {
            self.recompressed_epoch.store(self.store.epoch(), Relaxed);
        }
        let saved = before.saturating_sub(after);
        let secs = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        if calls > 0 || error.is_some() {
            let result = match &error {
                Some(e) => format!("failed: {e}"),
                None => format!("{recompressed} of {examined} chunks recompressed, {:.1} MB saved{}", saved as f64 / 1e6, stopped_by.as_ref().map(|w| format!(" (paused: {w})")).unwrap_or_default()),
            };
            if saved > 0 || error.is_some() {
                eprintln!("kraken-nfs: recompression: {result} in {secs:.1}s");
            }
            {
                let mut m = self.maint.lock().unwrap();
                m.recompressed_saved_bytes += saved;
                m.recompressed_chunks += recompressed;
                m.last_recompress_ts = Some(service::now_secs());
                m.last_recompress_result = Some(result.clone());
            }
            self.save_maint();
            self.event(if error.is_some() { "recompress_failed" } else { "recompress_done" }, json!({
                "calls": calls, "chunks_examined": examined, "chunks_recompressed": recompressed, "bytes_before": before, "bytes_after": after,
                "saved_bytes": saved, "segments_retired": retired, "complete": complete, "stopped_by": stopped_by, "error": error, "secs": secs,
                "total_saved_bytes": self.maint.lock().unwrap().recompressed_saved_bytes,
            }));
        }
        self.status_dirty.store(true, Relaxed);
    }

    /// Waits while power/thermal/memory block heavy work; false if stopped or blocked for 6 h.
    fn wait_until_clear(&self) -> bool {
        let t0 = Instant::now();
        let mut logged = false;
        loop {
            if self.stopped() {
                return false;
            }
            let Some(why) = self.blocker(false) else { return true };
            if !logged {
                self.event("scrub_paused", json!({"reason": why}));
                logged = true;
            }
            if t0.elapsed() > Duration::from_secs(6 * 3600) {
                return false;
            }
            std::thread::park_timeout(Duration::from_secs(5));
        }
    }

    fn set_health(&self, h: &str) {
        self.maint.lock().unwrap().health = h.into();
        self.status_dirty.store(true, Relaxed);
    }

    fn run_scrub(&self) {
        if self.stopped() {
            return;
        }
        let t0 = Instant::now();
        let prev_health = self.maint.lock().unwrap().health.clone();
        self.scrubbing.store(true, Relaxed);
        self.status_dirty.store(true, Relaxed);
        self.event("scrub_start", json!({}));
        let r = self.scrub_phases();
        self.scrubbing.store(false, Relaxed);
        self.scrubbed_this_process.store(true, Relaxed);
        let now = service::now_secs();
        let secs = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        match r {
            Ok(Some(o)) => {
                let bad = !o.errors.is_empty() || o.unrepairable > 0;
                let gb = o.bytes as f64 / 1e9;
                let result = if bad {
                    format!("errors: {} problem(s), {} unrepairable stripe(s){}", o.errors.len(), o.unrepairable,
                        if o.lost_files.is_empty() { String::new() } else { format!(", {} damaged file(s)", o.lost_files.len()) })
                } else if o.repaired > 0 {
                    format!("repaired {} damaged stripe(s) from parity; {} chunks ({gb:.2} GB) verified", o.repaired, o.chunks)
                } else {
                    format!("ok: {} chunks ({gb:.2} GB) verified", o.chunks)
                };
                eprintln!("kraken-nfs: scrub {result} in {secs:.1}s");
                {
                    let mut m = self.maint.lock().unwrap();
                    m.last_scrub_ts = Some(now);
                    m.last_scrub = Some(service::iso8601(now));
                    m.last_scrub_result = Some(result.clone());
                    m.last_scrub_duration_s = Some(secs);
                    m.last_scrub_bytes = o.bytes;
                    m.last_scrub_repaired_stripes = o.repaired;
                    m.last_scrub_errors = o.errors.len() as u64 + o.unrepairable;
                    m.lost_files = o.lost_files.iter().take(100).cloned().collect();
                    m.health = if bad { disk::HEALTH_ERRORS.into() } else { disk::HEALTH_OK.into() };
                }
                self.save_maint();
                self.event("scrub_done", json!({
                    "result": result, "ok": !bad, "chunks": o.chunks, "bytes": o.bytes, "segments": o.media_segments, "repaired_stripes": o.repaired,
                    "unrepairable_stripes": o.unrepairable, "errors": o.errors.iter().take(20).collect::<Vec<_>>(), "lost_files": o.lost_files.iter().take(20).collect::<Vec<_>>(), "secs": secs,
                }));
            }
            Ok(None) => {
                self.set_health(&prev_health);
                self.event("scrub_aborted", json!({"secs": secs, "reason": if self.stopped() { "shutdown" } else { "conditions" }}));
            }
            Err(e) => {
                eprintln!("kraken-nfs: scrub failed: {e:#}");
                {
                    let mut m = self.maint.lock().unwrap();
                    m.last_scrub_ts = Some(now);
                    m.last_scrub = Some(service::iso8601(now));
                    m.last_scrub_result = Some(format!("failed: {e:#}"));
                    m.last_scrub_duration_s = Some(secs);
                    m.health = disk::HEALTH_ERRORS.into();
                }
                self.save_maint();
                self.event("scrub_failed", json!({"error": format!("{e:#}"), "secs": secs}));
            }
        }
    }

    /// Media pass with repair (parity), chunk pass (decode + BLAKE3 + refcounts), and only if the
    /// chunk pass found problems, `scrub_repair` for the list of affected files. None = aborted.
    fn scrub_phases(&self) -> anyhow::Result<Option<ScrubOutcome>> {
        let mut media = MediaReport::default();
        if self.store.parity_config().enabled() {
            media = self.store.parity_verify(true)?;
        }
        if media.damaged_stripes > 0 {
            self.set_health(disk::HEALTH_REPAIRING);
        }
        if !self.wait_until_clear() {
            return Ok(None);
        }
        let (chunks, bytes, mut errors) = self.store.scrub()?;
        errors.extend(media.errors.iter().cloned());
        let mut lost_files = vec![];
        let (mut repaired, mut unrepairable) = (media.repaired_stripes, media.unrepairable_stripes);
        if !errors.is_empty() || unrepairable > 0 {
            self.set_health(disk::HEALTH_REPAIRING);
            if !self.wait_until_clear() {
                return Ok(None);
            }
            let r = self.store.scrub_repair(true)?;
            repaired += r.media.repaired_stripes;
            unrepairable = r.media.unrepairable_stripes;
            errors = r.errors.clone();
            errors.extend(r.media.errors.iter().cloned());
            for l in &r.lost {
                for f in &l.files {
                    if !lost_files.contains(f) {
                        lost_files.push(f.clone());
                    }
                }
            }
        }
        Ok(Some(ScrubOutcome { chunks, bytes, repaired, unrepairable, errors, lost_files, media_segments: media.segments }))
    }

    fn dicts_present(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.root.join("dicts"))
            .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_str().filter(|n| n.ends_with(".zdict")).map(str::to_string)).collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// Dictionaries are write-once: trained only while `<store>/dicts` holds none, and retried
    /// (when a try produced none) only after the number of small files doubled.
    fn maybe_train_dicts(&self) {
        let present = self.dicts_present();
        if !present.is_empty() {
            let mut m = self.maint.lock().unwrap();
            if m.dicts != present {
                m.dicts = present;
                drop(m);
                self.save_maint();
            }
            return;
        }
        let files = match self.store.walk_files() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("kraken-nfs: dictionary check: {e:#}");
                return;
            }
        };
        let small: Vec<(String, u64, u64)> = files.into_iter().filter(|f| f.2 >= 64 && f.2 < 32 << 10).collect();
        let n = small.len() as u64;
        let last_attempt = self.maint.lock().unwrap().dicts_attempt_small_files;
        if n < self.opts.dict_min_files || (last_attempt > 0 && n < 2 * last_attempt) {
            return;
        }
        self.training.store(true, Relaxed);
        self.status_dirty.store(true, Relaxed);
        self.event("dicts_start", json!({"small_files": n}));
        let t0 = Instant::now();
        let r = self.train_dicts(&small);
        self.training.store(false, Relaxed);
        let secs = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        let now = service::now_secs();
        match r {
            Ok((exported, made)) => {
                let names: Vec<String> = made.iter().map(|(c, s, b)| format!("{c} ({s} samples, {b} bytes)")).collect();
                eprintln!("kraken-nfs: trained {} dictionaries from {exported} of {n} small files in {secs:.1}s", made.len());
                {
                    let mut m = self.maint.lock().unwrap();
                    m.dicts_attempt_ts = Some(now);
                    m.dicts_attempt_small_files = n;
                    m.dicts_result = Some(if made.is_empty() { format!("no class had enough samples ({n} small files)") } else { format!("trained {}", names.join(", ")) });
                    if !made.is_empty() {
                        m.dicts_trained_ts = Some(now);
                        m.dicts = self.dicts_present();
                    }
                }
                self.save_maint();
                self.event(if made.is_empty() { "dicts_none" } else { "dicts_trained" }, json!({"small_files": n, "exported": exported, "dictionaries": names, "secs": secs}));
            }
            Err(e) => {
                if self.stopped() {
                    return;
                }
                eprintln!("kraken-nfs: dictionary training failed: {e:#}");
                {
                    let mut m = self.maint.lock().unwrap();
                    m.dicts_attempt_ts = Some(now);
                    m.dicts_attempt_small_files = n;
                    m.dicts_result = Some(format!("failed: {e:#}"));
                }
                self.save_maint();
                self.event("dicts_failed", json!({"error": format!("{e:#}"), "secs": secs}));
            }
        }
    }

    /// Exports a spread sample (≤ 40 000 files, ≤ 256 MB, extensions kept for classification)
    /// to `<store>/.dict-sample`, trains into `<store>/dicts`, loads the result into this process.
    fn train_dicts(&self, small: &[(String, u64, u64)]) -> anyhow::Result<(usize, Vec<(String, usize, usize)>)> {
        let sample = self.root.join(DICT_SAMPLE_DIR);
        let _ = std::fs::remove_dir_all(&sample);
        std::fs::create_dir_all(&sample)?;
        let res = (|| -> anyhow::Result<(usize, Vec<(String, usize, usize)>)> {
            let step = small.len().div_ceil(40_000).max(1);
            let (mut total, mut exported) = (0u64, 0usize);
            for (i, (path, ino, size)) in small.iter().step_by(step).enumerate() {
                anyhow::ensure!(!self.stopped(), "stopped");
                if total + size > 256 << 20 {
                    break;
                }
                let Ok(data) = self.store.read_file(*ino) else { continue };
                let ext = Path::new(path).extension().and_then(|e| e.to_str()).filter(|e| (1..=10).contains(&e.len()) && e.chars().all(|c| c.is_ascii_alphanumeric()));
                let name = match ext { Some(e) => format!("{i:06}.{e}"), None => format!("{i:06}") };
                std::fs::write(sample.join(name), &data)?;
                total += data.len() as u64;
                exported += 1;
            }
            let dicts = self.root.join("dicts");
            let made = kraken_core::codec::dict::train_tree(&sample, &dicts, 20_000, 112 << 10)?;
            if !made.is_empty() {
                kraken_core::codec::dict::load_dir(&dicts)?;
            }
            Ok((exported, made.into_iter().map(|(c, s, b)| (c.name().to_string(), s, b)).collect()))
        })();
        let _ = std::fs::remove_dir_all(&sample);
        res
    }

    // ----------------------------------------------------------------------- media

    /// Control socket `{"cmd":"set_option","name":"jpeg_xl","value":true}` (and SIGHUP with a
    /// changed disk.toml): applied at once; the media job picks it up within a second.
    pub fn set_option(&self, name: &str, value: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        match name {
            "jpeg_xl" | "jpeg-xl" => {
                let on = value.as_bool().ok_or_else(|| anyhow::anyhow!("jpeg_xl: expected true or false"))?;
                let old = self.jpeg_xl.swap(on, Relaxed);
                self.media.lock().unwrap().jpeg_xl = on;
                if old != on {
                    eprintln!("kraken-nfs: JPEG XL {} (existing JPEGs are {} in the background)", if on { "on" } else { "off" }, if on { "converted" } else { "restored" });
                    self.event("media_option", json!({"jpeg_xl": on}));
                }
                self.status_dirty.store(true, Relaxed);
                self.wake_one("media");
                Ok(json!({"ok": true, "jpeg_xl": on}))
            }
            _ => anyhow::bail!("unknown option {name}"),
        }
    }

    fn media_publish(&self, scan: &MediaScan, job: &str) {
        let mut m = self.media.lock().unwrap();
        *m = MediaStatus {
            jpeg_xl: self.jpeg_xl.load(Relaxed),
            job: job.into(),
            jpeg_files: scan.jpeg_files,
            jpeg_converted: scan.jpeg_converted,
            jpeg_pending: scan.jpeg_pending,
            jpeg_saved_bytes: scan.jpeg_saved_bytes,
            audio_saved_bytes: scan.audio_saved_bytes,
        };
        self.status_dirty.store(true, Relaxed);
    }

    /// The media job (see the module doc). The namespace is rescanned when the store changed
    /// (at most every 10 s) and after every step; a step converts or restores `MEDIA_BATCH`
    /// files on a utility-QoS pool, checking the conditions before each file.
    fn media_loop(self: Arc<Self>) {
        let qos = libc::qos_class_t::QOS_CLASS_UTILITY;
        let Ok(pool) = rayon::ThreadPoolBuilder::new()
            .num_threads(self.store.settings.threads.max(2))
            .thread_name(|i| format!("kraken-media-{i}"))
            .start_handler(move |_| unsafe {
                libc::pthread_set_qos_class_self_np(qos, 0);
            })
            .build()
        else {
            eprintln!("kraken-nfs: media job: cannot build its thread pool");
            return;
        };
        let mut scan: Option<(MediaScan, Instant)> = None;
        let mut last_want = !self.jpeg_xl.load(Relaxed);
        let mut paused: Option<String> = None;
        let mut last_err: Option<String> = None;
        while !self.stopped() {
            let want = self.jpeg_xl.load(Relaxed);
            let fresh = scan.as_ref().is_some_and(|(s, at)| s.epoch == self.store.epoch() || at.elapsed() < Duration::from_secs(10));
            if !fresh || want != last_want {
                match self.store.media_scan() {
                    Ok(s) => {
                        self.media_publish(&s, "idle");
                        scan = Some((s, Instant::now()));
                    }
                    Err(e) => eprintln!("kraken-nfs: media scan: {e:#}"),
                }
                last_want = want;
            }
            let todo = scan.as_ref().map(|(s, _)| if want { s.pending.len() } else { s.converted.len() }).unwrap_or(0);
            let blocked = if todo == 0 { None } else { self.blocker(true) };
            if todo == 0 || blocked.is_some() {
                if let Some(why) = blocked {
                    if paused.as_deref() != Some(why.as_str()) && !why.starts_with("volume in use") {
                        self.event("media_paused", json!({"job": if want { "converting" } else { "restoring" }, "reason": why}));
                    }
                    paused = Some(why);
                }
                self.media.lock().unwrap().job = "idle".into();
                std::thread::park_timeout(Duration::from_secs(1).max(self.opts.tick.min(Duration::from_secs(5))));
                continue;
            }
            paused = None;
            let (s, _) = scan.take().unwrap();
            let t0 = Instant::now();
            let (done, bytes, err) = if want { self.media_convert_step(&s, &pool) } else { self.media_restore_step(&s, &pool) };
            let secs = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;
            // A repeated error (no space to restore, a damaged file) is logged once, not per step.
            let new_err = err.is_some() && err != last_err;
            if done > 0 || new_err {
                let kind = if want { "media_convert" } else { "media_restore" };
                if let (true, Some(e)) = (new_err, &err) {
                    eprintln!("kraken-nfs: {kind}: {e}");
                }
                self.event(kind, json!({"files": done, "bytes": bytes, "secs": secs, "error": err}));
            }
            last_err = err;
            if done == 0 {
                // Nothing moved (declined files, races, not enough space): do not spin.
                std::thread::park_timeout(Duration::from_secs(5));
            }
        }
    }

    /// Converts up to `MEDIA_BATCH` pending JPEGs in parallel. Returns (converted, bytes saved,
    /// first error).
    fn media_convert_step(&self, s: &MediaScan, pool: &rayon::ThreadPool) -> (u64, u64, Option<String>) {
        use kraken_core::store::ConvertOutcome;
        {
            let mut m = self.media.lock().unwrap();
            m.job = "converting".into();
        }
        self.status_dirty.store(true, Relaxed);
        let batch: Vec<u64> = s.pending.iter().take(MEDIA_BATCH).copied().collect();
        let results = on_threads(&batch, |ino| {
            if self.stopped() || !self.jpeg_xl.load(Relaxed) || self.activity.idle() < self.opts.idle_before {
                return Ok(ConvertOutcome::Ineligible("paused"));
            }
            self.store.jxl_convert(ino, pool)
        });
        let _ = self.store.jxl_flush();
        let (mut n, mut saved, mut err) = (0u64, 0u64, None);
        for r in results {
            match r {
                Ok(ConvertOutcome::Converted { orig, jxl }) => {
                    n += 1;
                    saved += orig.saturating_sub(jxl);
                }
                Ok(ConvertOutcome::Declined(why)) => {
                    if err.is_none() && std::env::var_os("KRAKEN_TRACE").is_some() {
                        eprintln!("kraken-nfs: JPEG XL declined: {why}");
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    err.get_or_insert(format!("{e:#}"));
                }
            }
        }
        (n, saved, err)
    }

    /// Restores up to `MEDIA_BATCH` converted files (decodes in parallel), keeping
    /// `RESTORE_MIN_FREE` free on the SSD. Returns (restored, bytes, first error).
    fn media_restore_step(&self, s: &MediaScan, _pool: &rayon::ThreadPool) -> (u64, u64, Option<String>) {
        {
            let mut m = self.media.lock().unwrap();
            m.job = "restoring".into();
        }
        self.status_dirty.store(true, Relaxed);
        // Restoring a file grows the store by about what JPEG XL saved on it (≈ 20 % of it).
        let avg_growth = s.jpeg_saved_bytes / s.jpeg_converted.max(1);
        let free = self.store.free_space();
        let room = free.saturating_sub(RESTORE_MIN_FREE) / avg_growth.max(1);
        if room == 0 {
            return (0, 0, Some(format!("paused: only {:.1} GB free on the SSD (restoring keeps {:.0} GB free)", free as f64 / 1e9, RESTORE_MIN_FREE as f64 / 1e9)));
        }
        let batch: Vec<u64> = s.converted.iter().take(MEDIA_BATCH.min(room as usize)).copied().collect();
        let results = on_threads(&batch, |ino| {
            if self.stopped() || self.jpeg_xl.load(Relaxed) || self.activity.idle() < self.opts.idle_before {
                return Ok(false);
            }
            self.store.jxl_restore(ino)
        });
        let (mut n, mut err) = (0u64, None);
        for r in results {
            match r {
                Ok(true) => n += 1,
                Ok(false) => {}
                Err(e) => {
                    err.get_or_insert(format!("{e:#}"));
                }
            }
        }
        (n, n * avg_growth, err)
    }

    // ----------------------------------------------------------------------- status and shutdown

    fn status_loop(self: Arc<Self>) {
        let mut last_write: Option<Instant> = None;
        let mut last_epoch = u64::MAX;
        let mut min_gap = Duration::from_secs(1);
        while !self.stopped() {
            let due = last_write.is_none_or(|t| t.elapsed() >= self.opts.status_every);
            let changed = self.store.epoch() != last_epoch || self.status_dirty.load(Relaxed);
            if due || (changed && last_write.is_some_and(|t| t.elapsed() >= min_gap)) {
                last_epoch = self.store.epoch();
                self.status_dirty.store(false, Relaxed);
                let t0 = Instant::now();
                self.write_status("running");
                min_gap = (t0.elapsed() * 20).clamp(Duration::from_secs(1), self.opts.status_every.max(Duration::from_secs(1)));
                last_write = Some(Instant::now());
            }
            self.idle_release();
            std::thread::park_timeout(Duration::from_millis(500));
        }
    }

    fn write_status(&self, state: &str) {
        let space = match self.store.stats_fast() {
            Ok(x) => {
                let s = SpaceStats::from(&x);
                *self.last_space.lock().unwrap() = s.clone();
                s
            }
            Err(_) => self.last_space.lock().unwrap().clone(),
        };
        let cond = *self.cond.lock().unwrap();
        let (power, thermal, memory) = cond.describe();
        let configured = *self.configured.lock().unwrap();
        let (backlog_files, backlog_bytes) = self.store.ingest_backlog();
        let maintenance = self.maint.lock().unwrap().clone();
        let s = ServerStatus {
            pid: std::process::id(),
            state: state.into(),
            store: self.root.to_string_lossy().into_owned(),
            port: self.opts.port,
            started_at: self.started_at,
            updated_at_ms: disk::now_ms(),
            auto: self.opts.auto,
            profile: configured.as_str().into(),
            active_profile: disk::profile_name(*self.active.lock().unwrap()).into(),
            base_profile: disk::profile_name(self.store.live_profile()).into(),
            restart_needed: self.restart_needed.load(Relaxed),
            realtime: true,
            ingest_backlog_files: backlog_files,
            ingest_backlog_bytes: backlog_bytes,
            recompressed_saved_bytes: maintenance.recompressed_saved_bytes,
            threads: self.live_threads(),
            cache_bytes: self.live_cache_bytes(),
            power,
            thermal,
            memory_pressure: memory,
            idle_s: (self.activity.idle().as_secs_f64() * 10.0).round() / 10.0,
            // Data is being compressed: a pass is running, or there is backlog it will take
            // within 250 ms (unless thermal state critical pauses ingest).
            sealing: self.sealing.load(Relaxed) || (self.opts.seal && backlog_files > 0 && !self.pacing().seal_paused),
            compacting: self.compacting.load(Relaxed),
            scrubbing: self.scrubbing.load(Relaxed),
            training_dicts: self.training.load(Relaxed),
            recompressing: self.recompressing.load(Relaxed),
            space,
            maintenance,
            media: self.media.lock().unwrap().clone(),
        };
        if let Err(e) = s.write(&self.root) {
            eprintln!("kraken-nfs: status: {e:#}");
        }
    }

    /// Stops the maintenance threads (a running seal pass, compaction group or recompression call
    /// finishes first; a scrub or dictionary training is abandoned — both are read-mostly and
    /// restart later),
    /// checkpoints the store and publishes the final status.
    pub fn shutdown(&self) -> anyhow::Result<()> {
        self.stop.store(true, Relaxed);
        let (sealing, compacting, scrubbing, training, recompressing) = (self.sealing.load(Relaxed), self.compacting.load(Relaxed), self.scrubbing.load(Relaxed), self.training.load(Relaxed), self.recompressing.load(Relaxed));
        self.event("stopping", json!({"sealing": sealing, "compacting": compacting, "scrubbing": scrubbing, "training_dicts": training, "recompressing": recompressing}));
        self.write_status("stopping");
        let threads: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for (_, h) in &threads {
            h.thread().unpark();
        }
        let t0 = Instant::now();
        for (name, h) in threads {
            if name == "maintenance" && (self.scrubbing.load(Relaxed) || self.training.load(Relaxed)) {
                eprintln!("kraken-nfs: not waiting for the running scrub / dictionary training");
                continue;
            }
            if name == "sealer" && self.sealing.load(Relaxed) {
                eprintln!("kraken-nfs: waiting for the running seal pass to finish");
            }
            if name == "compactor" && self.compacting.load(Relaxed) {
                eprintln!("kraken-nfs: waiting for the running compaction group to finish");
            }
            let _ = h.join();
        }
        let waited = t0.elapsed().as_secs_f64();
        let r = self.store.shutdown();
        self.write_status("stopped");
        self.event("stop", json!({"clean": r.is_ok(), "waited_s": (waited * 100.0).round() / 100.0, "error": r.as_ref().err().map(|e| format!("{e:#}"))}));
        r
    }
}

/// Runs `f` for every item on `MEDIA_THREADS` plain threads (see `MEDIA_THREADS`); results in
/// item order.
fn on_threads<T: Send>(items: &[u64], f: impl Fn(u64) -> anyhow::Result<T> + Sync) -> Vec<anyhow::Result<T>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out: Mutex<Vec<(usize, anyhow::Result<T>)>> = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|s| {
        for _ in 0..MEDIA_THREADS.min(items.len()) {
            s.spawn(|| {
                // Below foreground work, like the job's pool.
                unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
                loop {
                    let i = next.fetch_add(1, Relaxed);
                    let Some(&ino) = items.get(i) else { break };
                    let r = f(ino);
                    out.lock().unwrap().push((i, r));
                }
            });
        }
    });
    let mut v = out.into_inner().unwrap();
    v.sort_by_key(|e| e.0);
    v.into_iter().map(|e| e.1).collect()
}

/// Per-store random file-handle generation (`<store>/nfs-fsid`): handles stay valid across
/// server restarts, so a restarted server keeps serving the existing mount and open files.
/// (The WRITE verifier still changes per process: the client re-sends uncommitted writes.)
pub fn handle_generation(root: &Path) -> anyhow::Result<u64> {
    let p = root.join("nfs-fsid");
    if let Ok(s) = std::fs::read_to_string(&p) {
        if let Ok(v) = u64::from_str_radix(s.trim(), 16) {
            if v != 0 {
                return Ok(v);
            }
        }
    }
    let mut v = 0u64;
    while v == 0 {
        unsafe { libc::arc4random_buf(&mut v as *mut u64 as *mut libc::c_void, 8) };
    }
    disk::write_atomic(&p, format!("{v:016x}\n").as_bytes())?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `auto`: max while the disk is in use (balanced under Low Power Mode); quiet, balanced on AC
    /// and eco on battery / UPS / Low Power Mode; eco when hot. Fixed profiles ignore it all.
    #[test]
    fn auto_follows_demand_power_and_heat() {
        let c = |power, thermal, low_power| Conditions { power, thermal, memory: None, low_power };
        let (ac, bat) = (PowerSource::Ac, PowerSource::Battery);
        for busy in [false, true] {
            let quiet = |p| if busy { Profile::Max } else { p };
            assert_eq!(effective_profile(DiskProfile::Auto, &c(ac, Thermal::Nominal, false), busy), quiet(Profile::Balanced));
            assert_eq!(effective_profile(DiskProfile::Auto, &c(ac, Thermal::Fair, false), busy), quiet(Profile::Balanced));
            assert_eq!(effective_profile(DiskProfile::Auto, &c(PowerSource::Unknown, Thermal::Nominal, false), busy), quiet(Profile::Balanced));
            assert_eq!(effective_profile(DiskProfile::Auto, &c(bat, Thermal::Nominal, false), busy), quiet(Profile::Eco));
            assert_eq!(effective_profile(DiskProfile::Auto, &c(PowerSource::Ups, Thermal::Nominal, false), busy), quiet(Profile::Eco));
            let lpm = if busy { Profile::Balanced } else { Profile::Eco };
            assert_eq!(effective_profile(DiskProfile::Auto, &c(ac, Thermal::Nominal, true), busy), lpm);
            assert_eq!(effective_profile(DiskProfile::Auto, &c(bat, Thermal::Nominal, true), busy), lpm);
            assert_eq!(effective_profile(DiskProfile::Auto, &c(ac, Thermal::Serious, false), busy), Profile::Eco);
            assert_eq!(effective_profile(DiskProfile::Max, &c(bat, Thermal::Serious, true), busy), Profile::Max);
            assert_eq!(effective_profile(DiskProfile::Balanced, &c(bat, Thermal::Nominal, false), busy), Profile::Balanced);
        }
    }
}
