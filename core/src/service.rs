//! Tier 1 as a set-and-forget background service for one user (LaunchAgent).
//!
//! * **Config** `~/Library/Application Support/Kraken/tier1.toml`: `[[path]]` trees with per-tree
//!   options (codec, min_age, excludes, dedup), `[schedule] interval`, `[resources]` policy.
//!   State (`tier1-state.json`) and the lock (`tier1.lock`) live next to the config file.
//! * **Incremental**: the state keeps (dev, ino, size, mtime, ctime) + verdict of every file a run
//!   handled (compressed, cloned, already compressed, incompressible, ineligible). A rerun only
//!   touches new or changed files; unchanged size classes are not re-hashed for dedup, and
//!   duplicates that already share all blocks with their source are never re-proposed.
//! * **Resource policy** (checked before the run and every ~2 s between files; a blocked
//!   condition pauses the workers, a pause longer than `max_pause` ends the run early):
//!   AC power via IOKit `IOPSGetProvidingPowerSourceType` (`pmset -g ps` fallback), thermal
//!   state via `NSProcessInfo.thermalState` (`pmset -g therm` fallback), memory pressure via
//!   `kern.memorystatus_vm_pressure_level`. IOKit/Foundation/libobjc are loaded with dlopen, so
//!   the library (and the C static lib) gain no link-time framework dependencies.
//!   Workers run at `QOS_CLASS_BACKGROUND`; the CLI also throttles process disk I/O
//!   (`setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE)`).
//! * **Safety**: `BUILTIN_EXCLUDES` (system, iCloud/File Provider, Photos/Mail/Messages/Keychains,
//!   disk images, VMs, databases) always apply and configured roots under them are refused; the
//!   walk never leaves the root's volume; one run at a time (flock); SIGTERM/SIGINT finish the
//!   file in progress (its temp file is removed by the `Temp` guard) and stop.

use crate::apfs::{self, DcCodec, Hooks, Verdict};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_void, CStr, CString};
use std::fs::Metadata;
use std::io::{Read, Write};
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub const DEFAULT_LABEL: &str = "com.kraken.tier1";
const STATE_VERSION: u32 = 1;
const LOG_ROTATE_BYTES: u64 = 8 << 20;
const CHECK_EVERY: Duration = Duration::from_secs(2);

/// Never optimized, whatever the config says (globs with `Options::exclude` semantics: `*`
/// crosses `/`, tested against the full path and the entry name). A configured root inside
/// one of these is refused.
pub const BUILTIN_EXCLUDES: &[&str] = &[
    // System locations (the sealed system volume is read-only anyway).
    "/System", "/Library/Apple", "/bin", "/sbin", "/usr/bin", "/usr/sbin", "/usr/lib", "/usr/libexec", "/usr/share",
    "/usr/standalone", "/private/var/db", "/private/var/vm", "/private/var/protected", "/cores", "/dev",
    // iCloud Drive and File Provider trees (Dropbox, OneDrive, Google Drive...): a rewrite re-uploads.
    "*/Library/Mobile Documents", "*/Library/CloudStorage",
    // Stores managed by their app.
    "*.photoslibrary", "*.photolibrary", "*.aplibrary", "*/Library/Mail", "*/Library/Containers/com.apple.mail",
    "*/Library/Messages", "*/Library/Keychains", "*/Library/Group Containers/*.Office/Outlook", "*.mbox", "*.emlx",
    // Disk images, backups, virtual machines.
    "*.dmg", "*.sparsebundle", "*.sparseimage", "*.backupbundle", "Backups.backupdb", "*.vmwarevm", "*.pvm", "*.utm",
    "*.vmdk", "*.vdi", "*.qcow2", "*.vhd", "*.vhdx", "Docker.raw", "*/Library/Containers/com.docker.docker",
    // Databases and their journals.
    "*.sqlite*", "*.db", "*.db-*", "*-wal", "*-shm", "*-journal", "*.realm",
];

// ---------------------------------------------------------------------------------------------
// Config

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub schedule: Schedule,
    pub resources: Resources,
    pub service: ServiceSection,
    #[serde(rename = "path")]
    pub paths: Vec<PathConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Schedule {
    /// launchd StartInterval, e.g. "6h".
    pub interval: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Resources {
    pub ac_power_only: bool,
    pub skip_thermal: bool,
    pub skip_memory_pressure: bool,
    pub background_priority: bool,
    pub max_threads: usize,
    pub max_pause: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServiceSection {
    /// Log file; default ~/Library/Logs/Kraken/tier1.log (or `<config stem>.log` next to a
    /// non-default config).
    pub log: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathConfig {
    pub path: String,
    #[serde(default = "d_codec")]
    pub codec: String,
    #[serde(default = "d_min_age")]
    pub min_age: String,
    #[serde(default, alias = "exclude")]
    pub excludes: Vec<String>,
    #[serde(default = "d_true")]
    pub dedup: bool,
    #[serde(default = "d_true")]
    pub compress: bool,
    #[serde(default = "d_min_gain")]
    pub min_gain: f64,
    #[serde(default = "d_true")]
    pub skip_open: bool,
}

fn d_codec() -> String {
    "auto".into()
}
fn d_min_age() -> String {
    "1h".into()
}
fn d_true() -> bool {
    true
}
fn d_min_gain() -> f64 {
    0.10
}

impl Default for Config {
    fn default() -> Self {
        Config { schedule: Schedule::default(), resources: Resources::default(), service: ServiceSection::default(), paths: vec![] }
    }
}
impl Default for Schedule {
    fn default() -> Self {
        Schedule { interval: "6h".into() }
    }
}
impl Default for Resources {
    fn default() -> Self {
        Resources { ac_power_only: true, skip_thermal: true, skip_memory_pressure: true, background_priority: true, max_threads: 4, max_pause: "15m".into() }
    }
}

pub const DEFAULT_CONFIG_TEXT: &str = r#"# Kraken Tier 1 background optimizer.
#
# Replaces identical files with APFS clones and rewrites compressible files with Apple's
# transparent (decmpfs) compression, in place. Every rewrite is verified by reading it back
# through the kernel before an atomic rename; any failure leaves the original untouched.
# Undo for a tree: kraken apfs-decompress <dir> --apply
#
# State (<name>-state.json) and the run lock (<name>.lock) are kept next to this file.
# Built-in never-touch list (always on): /System, /Library/Apple, iCloud Drive / CloudStorage,
# Photos libraries, Mail, Messages, Keychains, disk images, VM disks, databases (*.sqlite*,
# *.db, *-wal, *-shm, ...). Walks never cross into another volume.

[schedule]
# How often launchd starts a run (`kraken service install` writes it as StartInterval).
interval = "6h"

[resources]
ac_power_only = true         # skip (and pause) while on battery or UPS power
skip_thermal = true          # skip/pause while the thermal state is serious or critical
skip_memory_pressure = true  # skip/pause while the kernel reports memory pressure
background_priority = true   # background QoS threads (efficiency cores) + throttled disk I/O
max_threads = 4
max_pause = "15m"            # a pause longer than this ends the run; the next run resumes

# [service]
# log = "~/Library/Logs/Kraken/tier1.log"

# One [[path]] table per directory tree. Nothing is optimized until you add one.
# Files owned by other users (e.g. apps installed by a .pkg) need `sudo kraken service run-once`.
#
# [[path]]
# path = "~/Applications"
# codec = "auto"          # auto (LZBITMAP for files >= 1 MiB, LZFSE below) | lzfse | lzbitmap
# min_age = "1h"          # leave files modified more recently than this alone
# dedup = true            # replace identical files with APFS clones
# compress = true         # transparent compression
# min_gain = 0.10         # rewrite only if at least 10% of the allocation is saved
# skip_open = true        # leave files another process has open
# excludes = ["*/Caches/*", "*.log"]
"#;

impl Config {
    pub fn parse(text: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(text).context("invalid config")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read config {} (create one with `kraken service config --init`)", path.display()))?;
        Config::parse(&text).with_context(|| format!("config {}", path.display()))
    }

    pub fn interval(&self) -> Result<Duration> {
        parse_duration(&self.schedule.interval).context("[schedule] interval")
    }

    pub fn max_pause(&self) -> Result<Duration> {
        parse_duration(&self.resources.max_pause).context("[resources] max_pause")
    }

    fn validate(&self) -> Result<()> {
        let iv = self.interval()?;
        ensure!(iv >= Duration::from_secs(60) && iv <= Duration::from_secs(30 * 86400), "[schedule] interval must be between 60s and 30d");
        self.max_pause()?;
        ensure!((1..=64).contains(&self.resources.max_threads), "[resources] max_threads must be 1..=64");
        for (i, p) in self.paths.iter().enumerate() {
            p.options(false).with_context(|| format!("[[path]] #{} ({:?})", i + 1, p.path))?;
        }
        Ok(())
    }
}

impl PathConfig {
    /// Optimizer options for this tree (built-in excludes included).
    pub fn options(&self, apply: bool) -> Result<apfs::Options> {
        ensure!(!self.path.trim().is_empty(), "path is empty");
        ensure!(self.min_gain.is_finite() && (0.0..1.0).contains(&self.min_gain), "min_gain must be in [0, 1)");
        let mut exclude: Vec<String> = BUILTIN_EXCLUDES.iter().map(|s| s.to_string()).collect();
        for e in &self.excludes {
            ensure!(!e.is_empty() && !e.contains('\0'), "invalid exclude {e:?}");
            exclude.push(e.clone());
        }
        Ok(apfs::Options {
            codec: DcCodec::parse(&self.codec)?,
            apply,
            dedup: self.dedup,
            compress: self.compress,
            min_gain: self.min_gain,
            min_age: parse_duration(&self.min_age).context("min_age")?,
            exclude,
            skip_open: self.skip_open,
        })
    }

    /// Options that change per-file verdicts; state recorded under another fingerprint is ignored.
    pub fn fingerprint(&self) -> String {
        format!("v{STATE_VERSION} codec={} dedup={} compress={} min_gain={}", self.codec, self.dedup, self.compress, self.min_gain)
    }
}

/// "90s", "10m", "6h", "1d", "1h30m", "0".
pub fn parse_duration(s: &str) -> Result<Duration> {
    let bad = || anyhow::anyhow!("invalid duration {s:?} (examples: \"90s\", \"10m\", \"6h\", \"1d\", \"1h30m\", \"0\")");
    let t = s.trim();
    if t == "0" {
        return Ok(Duration::ZERO);
    }
    let (mut total, mut num, mut any) = (0u64, String::new(), false);
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        if c.is_whitespace() {
            continue;
        }
        let mut unit = String::from(c);
        while let Some(&n) = chars.peek() {
            if !n.is_ascii_alphabetic() {
                break;
            }
            unit.push(n);
            chars.next();
        }
        let mult = match unit.as_str() {
            "s" | "sec" | "secs" => 1,
            "m" | "min" | "mins" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86400,
            "w" | "week" | "weeks" => 604800,
            _ => return Err(bad()),
        };
        let n: u64 = num.parse().map_err(|_| bad())?;
        total = total.checked_add(n.checked_mul(mult).ok_or_else(bad)?).ok_or_else(bad)?;
        num.clear();
        any = true;
    }
    if !num.is_empty() || !any {
        return Err(bad());
    }
    Ok(Duration::from_secs(total))
}

// ---------------------------------------------------------------------------------------------
// Locations

/// The invoking user's home; under `sudo` the home of `SUDO_USER`, so `sudo kraken service
/// run-once` uses the same config and state as the user.
pub fn home_dir() -> Result<PathBuf> {
    if unsafe { libc::geteuid() } == 0 {
        if let Some(h) = std::env::var("SUDO_USER").ok().filter(|u| !u.is_empty()).and_then(|u| pw_home_by_name(&u)) {
            return Ok(h);
        }
    }
    let uid = unsafe { libc::getuid() };
    if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        if uid == 0 || Path::new(&h) != Path::new("/var/root") {
            return Ok(h.into());
        }
    }
    pw_home_by_uid(uid).context("cannot determine home directory")
}

fn pw_home_by_name(name: &str) -> Option<PathBuf> {
    let cname = CString::new(name).ok()?;
    let mut size = 4096usize;
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; size];
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe { libc::getpwnam_r(cname.as_ptr(), &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
        if rc == libc::ERANGE && size < 65536 {
            size *= 2;
            continue;
        }
        if rc != 0 || res.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let dir = unsafe { CStr::from_ptr(pwd.pw_dir) };
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())));
    }
}

fn pw_uid_by_name(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut size = 4096usize;
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; size];
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe { libc::getpwnam_r(cname.as_ptr(), &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
        if rc == libc::ERANGE && size < 65536 {
            size *= 2;
            continue;
        }
        if rc != 0 || res.is_null() {
            return None;
        }
        return Some(pwd.pw_uid);
    }
}

fn pw_home_by_uid(uid: u32) -> Option<PathBuf> {
    let mut size = 4096usize;
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; size];
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
        if rc == libc::ERANGE && size < 65536 {
            size *= 2;
            continue;
        }
        if rc != 0 || res.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let dir = unsafe { CStr::from_ptr(pwd.pw_dir) };
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())));
    }
}

pub fn expand_tilde(p: &str) -> Result<PathBuf> {
    if p == "~" {
        return home_dir();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return Ok(home_dir()?.join(rest));
    }
    ensure!(!p.starts_with('~'), "{p:?}: only ~/ is supported, not ~user");
    Ok(PathBuf::from(p))
}

/// (uid, gid) of the sudo caller when running as root through sudo.
fn sudo_owner() -> Option<(u32, u32)> {
    if unsafe { libc::geteuid() } != 0 {
        return None;
    }
    Some((std::env::var("SUDO_UID").ok()?.parse().ok()?, std::env::var("SUDO_GID").ok()?.parse().ok()?))
}

/// Files the service creates under sudo are handed back to the user, so later runs as the user
/// can still update them.
fn fix_owner(p: &Path) {
    if let (Some((u, g)), Ok(c)) = (sudo_owner(), CString::new(p.as_os_str().as_bytes())) {
        unsafe { libc::lchown(c.as_ptr(), u, g) };
    }
}

pub fn create_dirs(dir: &Path) -> Result<()> {
    let mut missing = vec![];
    let mut d = dir;
    while !d.exists() {
        missing.push(d.to_path_buf());
        match d.parent() {
            Some(p) => d = p,
            None => break,
        }
    }
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    for m in missing {
        fix_owner(&m);
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ServicePaths {
    pub config: PathBuf,
    pub state: PathBuf,
    pub lock: PathBuf,
    pub log: PathBuf,
    /// Where `install` keeps the agent's own copy of the binary (per label below it).
    pub bin_dir: PathBuf,
}

impl ServicePaths {
    pub fn default_config() -> Result<PathBuf> {
        Ok(home_dir()?.join("Library/Application Support/Kraken/tier1.toml"))
    }

    pub fn new(config: &Path, cfg: Option<&Config>) -> Result<Self> {
        let config = if config.is_absolute() { config.to_path_buf() } else { std::env::current_dir()?.join(config) };
        let dir = config.parent().context("config path has no parent directory")?.to_path_buf();
        let stem = config.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "tier1".into());
        let log = match cfg.and_then(|c| c.service.log.as_deref()) {
            Some(l) => expand_tilde(l)?,
            None if config == Self::default_config()? => home_dir()?.join("Library/Logs/Kraken/tier1.log"),
            None => dir.join(format!("{stem}.log")),
        };
        Ok(ServicePaths { state: dir.join(format!("{stem}-state.json")), lock: dir.join(format!("{stem}.lock")), log, bin_dir: dir.join("bin"), config })
    }
}

/// Canonical directory for a configured path; refuses protected locations.
pub fn resolve_root(p: &str) -> Result<PathBuf> {
    let expanded = expand_tilde(p)?;
    ensure!(expanded.is_absolute(), "path {p:?} must be absolute or start with ~/");
    let root = std::fs::canonicalize(&expanded).with_context(|| format!("path {p:?}"))?;
    ensure!(std::fs::symlink_metadata(&root)?.is_dir(), "{} is not a directory", root.display());
    if let Some(why) = protected_reason(&root) {
        bail!("{why}; refusing to optimize it");
    }
    Ok(root)
}

/// `Some(reason)` if `path` or one of its ancestors matches a built-in exclude (or is `/`).
pub fn protected_reason(path: &Path) -> Option<String> {
    if path == Path::new("/") {
        return Some("/ is protected (filesystem root)".into());
    }
    for anc in path.ancestors().filter(|a| a.as_os_str() != "/") {
        for pat in BUILTIN_EXCLUDES {
            if apfs::glob_excluded(&[pat.to_string()], anc).unwrap_or(true) {
                return Some(format!("{} is protected (built-in exclude {pat:?} matches {})", path.display(), anc.display()));
            }
        }
    }
    None
}

fn fnmatch_escape(p: &Path) -> String {
    let mut out = String::new();
    for c in p.to_string_lossy().chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Lock

/// Exclusive `flock` on the lock file for the lifetime of a run. The kernel drops it when the
/// process exits in any way, so a crash never leaves a stale lock.
pub struct RunLock {
    _file: std::fs::File,
}

impl RunLock {
    pub fn acquire(path: &Path) -> Result<RunLock> {
        if let Some(d) = path.parent() {
            create_dirs(d)?;
        }
        let mut f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).custom_flags(libc::O_NOFOLLOW).open(path)
            .with_context(|| format!("open lock {}", path.display()))?;
        fix_owner(path);
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                let mut pid = String::new();
                let _ = f.read_to_string(&mut pid);
                bail!("another kraken service run is in progress (pid {}, lock {})", pid.trim(), path.display());
            }
            bail!("lock {}: {err}", path.display());
        }
        f.set_len(0)?;
        let _ = write!(f, "{}", std::process::id());
        Ok(RunLock { _file: f })
    }

    /// PID of the process holding the lock, if a run is in progress.
    pub fn holder(path: &Path) -> Option<String> {
        let mut f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).ok()?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
            return None;
        }
        let mut pid = String::new();
        let _ = f.read_to_string(&mut pid);
        Some(pid.trim().to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// State

/// (dev, ino, size, mtime ns, ctime ns, verdict code) of a file an earlier run handled.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRec(pub u64, pub u64, pub u64, pub i64, pub i64, pub char);

impl FileRec {
    pub fn of(md: &Metadata, v: Verdict) -> FileRec {
        FileRec(md.st_dev() as u32 as u64, md.st_ino(), md.st_size(), ns(md.st_mtime(), md.st_mtime_nsec()), ns(md.st_ctime(), md.st_ctime_nsec()), v.code() as char)
    }
    pub fn matches(&self, md: &Metadata) -> bool {
        let now = FileRec::of(md, Verdict::Unique);
        (self.0, self.1, self.2, self.3, self.4) == (now.0, now.1, now.2, now.3, now.4)
    }
}

fn ns(s: i64, n: i64) -> i64 {
    s.saturating_mul(1_000_000_000).saturating_add(n)
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct RootState {
    pub fingerprint: String,
    /// Path relative to the root -> record.
    pub files: HashMap<String, FileRec>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(default)]
pub struct State {
    pub version: u32,
    /// Applied runs that processed their paths (ok / partial / stopped).
    pub runs: u64,
    pub files_compressed: u64,
    pub files_cloned: u64,
    pub bytes_saved: u64,
    pub first_run: Option<i64>,
    pub last_run: Option<RunSummary>,
    /// Latest invocation of any kind (including skipped ones).
    pub last_attempt: Option<RunSummary>,
    pub roots: BTreeMap<String, RootState>,
}

impl State {
    fn read_nofollow(path: &Path) -> Result<Option<Vec<u8>>> {
        let mut f = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("read state {}", path.display())),
        };
        let mut data = Vec::new();
        f.read_to_end(&mut data).with_context(|| format!("read state {}", path.display()))?;
        Ok(Some(data))
    }

    /// Read-only load (for `status`): never renames or mutates a corrupt state file.
    pub fn load_readonly(path: &Path) -> Result<(State, Option<String>)> {
        let Some(data) = Self::read_nofollow(path)? else {
            return Ok((State { version: STATE_VERSION, ..Default::default() }, None));
        };
        match serde_json::from_slice::<State>(&data) {
            Ok(s) if s.version <= STATE_VERSION => Ok((s, None)),
            res => {
                let why = match res { Err(e) => e.to_string(), Ok(s) => format!("unsupported version {}", s.version) };
                Ok((State { version: STATE_VERSION, ..Default::default() }, Some(format!("state {} unreadable ({why})", path.display()))))
            }
        }
    }

    /// Missing file -> empty state. A corrupt file is moved aside (never silently reused) and
    /// the run starts from scratch, which is safe: every file is simply re-examined.
    pub fn load(path: &Path) -> Result<(State, Option<String>)> {
        let Some(data) = Self::read_nofollow(path)? else {
            return Ok((State { version: STATE_VERSION, ..Default::default() }, None));
        };
        match serde_json::from_slice::<State>(&data) {
            Ok(s) if s.version <= STATE_VERSION => Ok((s, None)),
            res => {
                let aside = path.with_extension(format!("json.corrupt-{}", now_secs()));
                std::fs::rename(path, &aside).with_context(|| format!("move aside {}", path.display()))?;
                let why = match res { Err(e) => e.to_string(), Ok(s) => format!("unsupported version {}", s.version) };
                Ok((State { version: STATE_VERSION, ..Default::default() }, Some(format!("state {} unreadable ({why}); moved to {}", path.display(), aside.display()))))
            }
        }
    }

    /// Atomic replace: temp file + fsync + rename.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(d) = path.parent() {
            create_dirs(d)?;
        }
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, Relaxed);
        let ns = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let mut tmp_os = path.as_os_str().to_owned();
        tmp_os.push(format!(".tmp-{}-{seq}-{:x}", std::process::id(), ns & 0xffff_ffff));
        let tmp = PathBuf::from(tmp_os);
        let res = (|| -> Result<()> {
            let f = std::fs::OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
            let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
            serde_json::to_writer(&mut w, self)?;
            w.flush()?;
            w.get_ref().sync_all()?;
            drop(w);
            fix_owner(&tmp);
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.with_context(|| format!("write state {}", path.display()))
    }

    pub fn tracked_files(&self) -> usize {
        self.roots.values().map(|r| r.files.len()).sum()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(default)]
pub struct RunSummary {
    /// Start time, ISO 8601 UTC.
    pub ts: String,
    /// Start time, Unix seconds.
    pub start: i64,
    pub duration_s: f64,
    /// ok | partial (some files failed) | stopped (signal / pause limit) | skipped | idle
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub dry_run: bool,
    pub files: u64,
    pub unchanged: u64,
    pub compressed: u64,
    pub cloned: u64,
    pub bytes_saved: u64,
    pub errors: u64,
    pub paused_s: f64,
    pub paths: Vec<PathSummary>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(default)]
pub struct PathSummary {
    pub path: String,
    pub files: u64,
    pub unchanged: u64,
    pub compressed: u64,
    pub cloned: u64,
    pub already_shared: u64,
    pub bytes_saved: u64,
    pub skipped: BTreeMap<String, u64>,
    pub errors: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub error_samples: Vec<String>,
    /// The whole tree was not processed (missing, protected, not APFS, unreadable...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fatal: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// System conditions

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSource {
    Ac,
    Battery,
    Ups,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Thermal {
    Nominal,
    Fair,
    Serious,
    Critical,
}

/// kIOPMACPowerKey / kIOPMBatteryPowerKey / kIOPMUPSPowerKey.
pub fn parse_power_source_type(s: &str) -> PowerSource {
    match s.trim() {
        "AC Power" => PowerSource::Ac,
        "Battery Power" => PowerSource::Battery,
        "UPS Power" => PowerSource::Ups,
        _ => PowerSource::Unknown,
    }
}

/// `pmset -g ps`: first line "Now drawing from 'AC Power'".
pub fn parse_pmset_ps(out: &str) -> PowerSource {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("Now drawing from "))
        .map(|rest| parse_power_source_type(rest.trim().trim_matches('\'')))
        .unwrap_or(PowerSource::Unknown)
}

/// NSProcessInfoThermalState raw value.
pub fn thermal_from_raw(v: isize) -> Thermal {
    match v {
        i if i <= 0 => Thermal::Nominal,
        1 => Thermal::Fair,
        2 => Thermal::Serious,
        _ => Thermal::Critical,
    }
}

fn last_number(s: &str) -> Option<u64> {
    s.split(|c: char| !c.is_ascii_digit()).filter(|x| !x.is_empty()).last()?.parse().ok()
}

/// `pmset -g therm`. With nothing recorded it prints only "Note: No ... has been recorded"
/// lines (nominal). Otherwise: "Thermal Warning Level = N" (IOPMLib: 0 normal, 5 danger,
/// 10 crisis), "Performance Warning Level = N", and a "CPU Power notify" block with
/// "CPU_Speed_Limit = N" (percent).
pub fn parse_pmset_therm(out: &str) -> Thermal {
    let mut t = Thermal::Nominal;
    for line in out.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if lower.starts_with("note:") || lower.starts_with("error:") {
            continue;
        }
        let Some(n) = last_number(&lower) else { continue };
        let level = if lower.contains("thermal warning level") {
            match n { 0 => Thermal::Nominal, 1..=4 => Thermal::Fair, 5..=9 => Thermal::Serious, _ => Thermal::Critical }
        } else if lower.contains("performance warning level") {
            if n > 0 { Thermal::Fair } else { Thermal::Nominal }
        } else if lower.contains("cpu_speed_limit") {
            match n { 100.. => Thermal::Nominal, 51..=99 => Thermal::Fair, 26..=50 => Thermal::Serious, _ => Thermal::Critical }
        } else {
            continue;
        };
        t = t.max(level);
    }
    t
}

fn dlopen(path: &CStr) -> *mut c_void {
    unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) }
}

fn dlsym(h: *mut c_void, name: &CStr) -> Option<usize> {
    if h.is_null() {
        return None;
    }
    let p = unsafe { libc::dlsym(h, name.as_ptr()) };
    (!p.is_null()).then_some(p as usize)
}

/// IOKit power-source API, loaded at run time.
fn power_source_iokit() -> PowerSource {
    static SYMS: OnceLock<Option<[usize; 4]>> = OnceLock::new();
    let syms = SYMS.get_or_init(|| {
        let iokit = dlopen(c"/System/Library/Frameworks/IOKit.framework/IOKit");
        let cf = dlopen(c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation");
        Some([
            dlsym(iokit, c"IOPSCopyPowerSourcesInfo")?,
            dlsym(iokit, c"IOPSGetProvidingPowerSourceType")?,
            dlsym(cf, c"CFStringGetCString")?,
            dlsym(cf, c"CFRelease")?,
        ])
    });
    let Some([copy, get, cstr, release]) = *syms else { return PowerSource::Unknown };
    unsafe {
        let copy: extern "C" fn() -> *const c_void = std::mem::transmute(copy);
        let get: extern "C" fn(*const c_void) -> *const c_void = std::mem::transmute(get);
        let cstr: extern "C" fn(*const c_void, *mut c_char, isize, u32) -> u8 = std::mem::transmute(cstr);
        let release: extern "C" fn(*const c_void) = std::mem::transmute(release);
        let snapshot = copy();
        if snapshot.is_null() {
            return PowerSource::Unknown;
        }
        let ty = get(snapshot); // CFStringRef, Get rule: owned by the snapshot
        let mut buf = [0 as c_char; 64];
        const KCF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
        let res = if !ty.is_null() && cstr(ty, buf.as_mut_ptr(), buf.len() as isize, KCF_STRING_ENCODING_UTF8) != 0 {
            parse_power_source_type(&CStr::from_ptr(buf.as_ptr()).to_string_lossy())
        } else {
            PowerSource::Unknown
        };
        release(snapshot);
        res
    }
}

/// `[NSProcessInfo processInfo].thermalState` through the Objective-C runtime, loaded at run time.
fn thermal_objc() -> Option<Thermal> {
    process_info_int(c"thermalState").map(thermal_from_raw)
}

/// Low Power Mode (`[NSProcessInfo processInfo].isLowPowerModeEnabled`): the user asked macOS to
/// save energy, on battery or on AC.
pub fn low_power_mode() -> bool {
    process_info_bool(c"isLowPowerModeEnabled").unwrap_or(false)
}

fn objc_process_info_syms() -> Option<[usize; 5]> {
    static SYMS: OnceLock<Option<[usize; 5]>> = OnceLock::new();
    *SYMS.get_or_init(|| {
        let objc = dlopen(c"/usr/lib/libobjc.A.dylib");
        let _foundation = dlopen(c"/System/Library/Frameworks/Foundation.framework/Foundation"); // registers NSProcessInfo
        Some([
            dlsym(objc, c"objc_getClass")?,
            dlsym(objc, c"sel_registerName")?,
            dlsym(objc, c"objc_msgSend")?,
            dlsym(objc, c"objc_autoreleasePoolPush")?,
            dlsym(objc, c"objc_autoreleasePoolPop")?,
        ])
    })
}

/// An NSInteger property of `[NSProcessInfo processInfo]`.
fn process_info_int(property: &CStr) -> Option<isize> {
    let [get_class, sel, msg, push, pop] = objc_process_info_syms()?;
    unsafe {
        let get_class: extern "C" fn(*const c_char) -> *mut c_void = std::mem::transmute(get_class);
        let sel: extern "C" fn(*const c_char) -> *mut c_void = std::mem::transmute(sel);
        let send_obj: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void = std::mem::transmute(msg);
        let send_int: extern "C" fn(*mut c_void, *mut c_void) -> isize = std::mem::transmute(msg);
        let push: extern "C" fn() -> *mut c_void = std::mem::transmute(push);
        let pop: extern "C" fn(*mut c_void) = std::mem::transmute(pop);
        let cls = get_class(c"NSProcessInfo".as_ptr());
        if cls.is_null() {
            return None;
        }
        let pool = push();
        let info = send_obj(cls, sel(c"processInfo".as_ptr()));
        let res = (!info.is_null()).then(|| send_int(info, sel(property.as_ptr())));
        pop(pool);
        res
    }
}

/// A BOOL (`u8`) property of `[NSProcessInfo processInfo]`.
fn process_info_bool(property: &CStr) -> Option<bool> {
    let [get_class, sel, msg, push, pop] = objc_process_info_syms()?;
    unsafe {
        let get_class: extern "C" fn(*const c_char) -> *mut c_void = std::mem::transmute(get_class);
        let sel: extern "C" fn(*const c_char) -> *mut c_void = std::mem::transmute(sel);
        let send_obj: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void = std::mem::transmute(msg);
        let send_bool: extern "C" fn(*mut c_void, *mut c_void) -> u8 = std::mem::transmute(msg);
        let push: extern "C" fn() -> *mut c_void = std::mem::transmute(push);
        let pop: extern "C" fn(*mut c_void) = std::mem::transmute(pop);
        let cls = get_class(c"NSProcessInfo".as_ptr());
        if cls.is_null() {
            return None;
        }
        let pool = push();
        let info = send_obj(cls, sel(c"processInfo".as_ptr()));
        let res = (!info.is_null()).then(|| send_bool(info, sel(property.as_ptr())) != 0);
        pop(pool);
        res
    }
}

fn command_output(prog: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(prog);
    cmd.args(args);
    let out = crate::disk::output_with_timeout(&mut cmd, Duration::from_secs(5)).ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// (source, how it was determined).
pub fn power_source() -> (PowerSource, &'static str) {
    match power_source_iokit() {
        PowerSource::Unknown => (command_output("/usr/bin/pmset", &["-g", "ps"]).map(|o| parse_pmset_ps(&o)).unwrap_or(PowerSource::Unknown), "pmset -g ps"),
        p => (p, "IOKit"),
    }
}

pub fn thermal_state() -> (Thermal, &'static str) {
    match thermal_objc() {
        Some(t) => (t, "NSProcessInfo"),
        None => (command_output("/usr/bin/pmset", &["-g", "therm"]).map(|o| parse_pmset_therm(&o)).unwrap_or(Thermal::Nominal), "pmset -g therm"),
    }
}

/// kern.memorystatus_vm_pressure_level: 1 normal, 2 warning, 4 critical.
pub fn memory_pressure_level() -> Option<u32> {
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let rc = unsafe { libc::sysctlbyname(c"kern.memorystatus_vm_pressure_level".as_ptr(), &mut v as *mut i32 as *mut _, &mut len, std::ptr::null_mut(), 0) };
    (rc == 0).then_some(v as u32)
}

#[derive(Debug, Clone, Copy)]
pub struct Conditions {
    pub power: Option<PowerSource>,
    pub thermal: Option<Thermal>,
    pub memory_level: Option<u32>,
}

impl Conditions {
    /// Probes only what `res` asks for (`all` probes everything, for status output).
    pub fn probe(res: &Resources, all: bool) -> Conditions {
        Conditions {
            power: (all || res.ac_power_only).then(|| power_source().0),
            thermal: (all || res.skip_thermal).then(|| thermal_state().0),
            memory_level: if all || res.skip_memory_pressure { memory_pressure_level() } else { None },
        }
    }

    /// Why a run must not proceed right now under policy `res`.
    pub fn blocker(&self, res: &Resources) -> Option<String> {
        if res.ac_power_only {
            match self.power {
                Some(PowerSource::Battery) => return Some("on battery power".into()),
                Some(PowerSource::Ups) => return Some("on UPS power".into()),
                _ => {}
            }
        }
        if res.skip_thermal {
            if let Some(t @ (Thermal::Serious | Thermal::Critical)) = self.thermal {
                return Some(format!("thermal state {}", format!("{t:?}").to_lowercase()));
            }
        }
        if res.skip_memory_pressure {
            match self.memory_level {
                Some(l) if l >= 4 => return Some("memory pressure critical".into()),
                Some(l) if l >= 2 => return Some("memory pressure warning".into()),
                _ => {}
            }
        }
        None
    }

    pub fn describe(&self) -> String {
        let p = match self.power { Some(PowerSource::Ac) => "AC power", Some(PowerSource::Battery) => "battery", Some(PowerSource::Ups) => "UPS", _ => "power unknown" };
        let t = self.thermal.map(|t| format!("thermal {}", format!("{t:?}").to_lowercase())).unwrap_or_else(|| "thermal unknown".into());
        let m = match self.memory_level { Some(1) => "memory normal".into(), Some(2) => "memory pressure warning".into(), Some(4) => "memory pressure critical".into(), Some(l) => format!("memory level {l}"), None => "memory unknown".into() };
        format!("{p}, {t}, {m}")
    }
}

// ---------------------------------------------------------------------------------------------
// Process policy and signals

unsafe extern "C" {
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}
const IOPOL_TYPE_DISK: libc::c_int = 0;
const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
const IOPOL_THROTTLE: libc::c_int = 3;

/// Background QoS for the calling thread and throttled disk I/O for the whole process.
pub fn apply_background_policy() -> Result<()> {
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
        ensure!(setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE) == 0, "setiopolicy_np: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

/// Set by SIGTERM / SIGINT / SIGHUP once `install_signal_handlers` ran.
pub static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    if sig == libc::SIGINT && STOP.load(Relaxed) {
        unsafe { libc::_exit(130) }; // second Ctrl-C; the next run removes the stale temp file
    }
    STOP.store(true, Relaxed);
}

pub fn install_signal_handlers() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Run

pub struct RunOptions<'a> {
    pub dry_run: bool,
    /// Ignore power / thermal / memory conditions for this run.
    pub force: bool,
    /// Overrides `[resources] max_threads`.
    pub threads: Option<usize>,
    pub stop: &'a AtomicBool,
    pub progress: &'a (dyn Fn(&str) + Sync),
}

/// Between-file gate: stop on signal; pause while a resource condition blocks; give up after
/// `max_pause` of continuous pausing.
struct Governor<'a> {
    res: &'a Resources,
    force: bool,
    stop: &'a AtomicBool,
    max_pause: Duration,
    last_check: Mutex<Instant>,
    paused: Mutex<Duration>,
    reason: Mutex<Option<String>>,
    gave_up: AtomicBool,
}

impl Governor<'_> {
    fn stopped(&self) -> bool {
        self.stop.load(Relaxed) || self.gave_up.load(Relaxed)
    }

    fn gate(&self) -> bool {
        if self.stopped() {
            return true;
        }
        if self.force {
            return false;
        }
        // Workers queue on this mutex while one of them waits out a pause.
        let mut last = self.last_check.lock().unwrap();
        if self.stopped() {
            return true;
        }
        if last.elapsed() < CHECK_EVERY {
            return false;
        }
        let t0 = Instant::now();
        let mut waited = false;
        loop {
            let Some(why) = Conditions::probe(self.res, false).blocker(self.res) else {
                *last = Instant::now();
                if waited {
                    *self.paused.lock().unwrap() += t0.elapsed();
                }
                return false;
            };
            waited = true;
            if t0.elapsed() >= self.max_pause {
                *self.reason.lock().unwrap() = Some(format!("paused longer than max_pause: {why}"));
                self.gave_up.store(true, Relaxed);
                *self.paused.lock().unwrap() += t0.elapsed();
                return true;
            }
            for _ in 0..20 {
                if self.stop.load(Relaxed) {
                    *self.paused.lock().unwrap() += t0.elapsed();
                    return true;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Unix seconds -> "YYYY-MM-DDTHH:MM:SSZ".
pub fn iso8601(secs: i64) -> String {
    let (days, sod) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", sod / 3600, sod % 3600 / 60, sod % 60)
}

fn build_pool(threads: usize, background: bool) -> Result<rayon::ThreadPool> {
    Ok(rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("kraken-tier1-{i}"))
        .start_handler(move |_| {
            if background {
                unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0) };
            }
        })
        .build()?)
}

/// One incremental run over every configured tree. Takes the run lock, honours the resource
/// policy, updates state (unless `dry_run`) and appends a one-line JSON summary to the log.
pub fn run_once(paths: &ServicePaths, cfg: &Config, ro: &RunOptions) -> Result<RunSummary> {
    let _lock = RunLock::acquire(&paths.lock)?;
    let t0 = Instant::now();
    let start = now_secs();
    let (mut state, warning) = State::load(&paths.state)?;
    if let Some(w) = &warning {
        (ro.progress)(w);
    }
    let mut sum = RunSummary { ts: iso8601(start), start, dry_run: ro.dry_run, status: "ok".into(), ..Default::default() };
    let blocker = if ro.force { None } else { Conditions::probe(&cfg.resources, false).blocker(&cfg.resources) };
    if cfg.paths.is_empty() {
        sum.status = "idle".into();
        sum.reason = Some("no [[path]] configured".into());
        if !ro.dry_run {
            state.roots.clear();
        }
    } else if let Some(why) = blocker {
        sum.status = "skipped".into();
        sum.reason = Some(why);
    } else {
        let threads = ro.threads.unwrap_or(cfg.resources.max_threads).clamp(1, 64);
        let pool = build_pool(threads, cfg.resources.background_priority)?;
        let gov = Governor {
            res: &cfg.resources,
            force: ro.force,
            stop: ro.stop,
            max_pause: cfg.max_pause()?,
            last_check: Mutex::new(Instant::now()),
            paused: Mutex::new(Duration::ZERO),
            reason: Mutex::new(None),
            gave_up: AtomicBool::new(false),
        };
        // The service's own files are never optimized (its log may be our open stdout).
        let own: Vec<String> = [
            paths.config.parent().map(Path::to_path_buf),
            Some(paths.log.clone()),
            Some(rotated_log_path(&paths.log)),
            Some(launchd_err_log(&paths.log)),
        ]
            .into_iter().flatten().map(|p| fnmatch_escape(&p)).collect();
        let roots: Vec<Result<PathBuf>> = cfg.paths.iter().map(|p| resolve_root(&p.path)).collect();
        for (i, pc) in cfg.paths.iter().enumerate() {
            if gov.stopped() {
                break;
            }
            let root = match &roots[i] {
                Ok(r) => match roots[..i].iter().chain(&roots[i + 1..]).flatten().find(|o| *o != r && r.starts_with(o)) {
                    Some(outer) => Err(anyhow::anyhow!("{} is inside another configured path {}", r.display(), outer.display())),
                    None if roots[..i].iter().flatten().any(|o| o == r) => Err(anyhow::anyhow!("{} is configured twice", r.display())),
                    None => Ok(r.clone()),
                },
                Err(e) => Err(anyhow::anyhow!("{e:#}")),
            };
            let ps = run_path(pc, root, &own, &mut state, &pool, &gov, ro);
            sum.files += ps.files;
            sum.unchanged += ps.unchanged;
            sum.compressed += ps.compressed;
            sum.cloned += ps.cloned;
            sum.bytes_saved += ps.bytes_saved;
            sum.errors += ps.errors;
            sum.paths.push(ps);
            if !ro.dry_run {
                state.save(&paths.state)?; // checkpoint after every tree
            }
        }
        // Prune state entries for `[[path]]` roots removed from the config (keep roots that are
        // still configured, including any temporarily missing/unmounted root).
        if !ro.dry_run && !gov.stopped() {
            let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (i, pc) in cfg.paths.iter().enumerate() {
                if let Ok(ref r) = roots[i] {
                    keep.insert(r.display().to_string());
                } else if let Ok(exp) = expand_tilde(&pc.path) {
                    keep.insert(exp.display().to_string());
                }
            }
            state.roots.retain(|k, _| keep.contains(k));
        }
        sum.paused_s = gov.paused.lock().unwrap().as_secs_f64();
        if gov.stopped() {
            sum.status = "stopped".into();
            sum.reason = gov.reason.lock().unwrap().clone().or_else(|| Some("signal".into()));
        } else if sum.errors > 0 {
            sum.status = "partial".into();
        }
    }
    if let Some(w) = warning {
        sum.reason = Some(match sum.reason.take() { Some(r) => format!("{r}; {w}"), None => w });
    }
    sum.duration_s = (t0.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    if !ro.dry_run {
        if matches!(sum.status.as_str(), "ok" | "partial" | "stopped") {
            state.runs += 1;
            state.files_compressed += sum.compressed;
            state.files_cloned += sum.cloned;
            state.bytes_saved += sum.bytes_saved;
            state.first_run.get_or_insert(start);
            state.last_run = Some(sum.clone());
        }
        state.last_attempt = Some(sum.clone());
        state.version = STATE_VERSION;
        state.save(&paths.state)?;
    }
    append_log(&paths.log, &sum)?;
    Ok(sum)
}

fn run_path(pc: &PathConfig, root: Result<PathBuf>, own: &[String], state: &mut State, pool: &rayon::ThreadPool, gov: &Governor, ro: &RunOptions) -> PathSummary {
    let mut ps = PathSummary { path: pc.path.clone(), ..Default::default() };
    let root = match root {
        Ok(r) => r,
        Err(e) => {
            ps.fatal = Some(format!("{e:#}"));
            ps.errors = 1;
            return ps;
        }
    };
    ps.path = root.display().to_string();
    let mut opt = match pc.options(!ro.dry_run) {
        Ok(o) => o,
        Err(e) => {
            ps.fatal = Some(format!("{e:#}"));
            ps.errors = 1;
            return ps;
        }
    };
    opt.exclude.extend(own.iter().cloned());
    let key = root.display().to_string();
    let fingerprint = pc.fingerprint();
    let previous = state.roots.remove(&key);
    let empty = HashMap::new();
    let old = previous.as_ref().filter(|r| r.fingerprint == fingerprint).map(|r| &r.files).unwrap_or(&empty);
    let new_files: Mutex<HashMap<String, FileRec>> = Mutex::new(HashMap::with_capacity(old.len()));
    let rel = |p: &Path| p.strip_prefix(&root).ok().and_then(|r| r.to_str()).map(str::to_owned);
    let known = |p: &Path, md: &Metadata| -> bool {
        let Some(k) = rel(p) else { return false };
        match old.get(&k) {
            Some(rec) if rec.matches(md) => {
                new_files.lock().unwrap().insert(k, *rec);
                true
            }
            _ => false,
        }
    };
    let done = |p: &Path, md: &Metadata, v: Verdict| {
        if let Some(k) = rel(p) {
            new_files.lock().unwrap().insert(k, FileRec::of(md, v));
        }
    };
    let gate = || gov.gate();
    let hooks = Hooks { known: Some(&known), done: Some(&done), gate: Some(&gate), on_progress: None };
    let progress = |s: &str| (ro.progress)(&format!("{}: {s}", root.display()));
    match apfs::optimize_with(&root, &opt, pool, &progress, &hooks) {
        Ok(rep) => {
            ps.files = rep.files;
            ps.unchanged = rep.unchanged;
            ps.compressed = rep.compressed_files;
            ps.cloned = rep.dup_files;
            ps.already_shared = rep.already_shared;
            ps.bytes_saved = rep.compress_saved + rep.dup_saved;
            ps.skipped = rep.skipped.iter().map(|(k, v)| (k.to_string(), *v)).collect();
            if rep.stale_temps_removed > 0 {
                ps.skipped.insert("stale temp files removed".into(), rep.stale_temps_removed);
            }
            ps.errors = rep.errors.len() as u64;
            ps.error_samples = rep.errors.iter().take(5).cloned().collect();
            if !ro.dry_run {
                state.roots.insert(key, RootState { fingerprint, files: new_files.into_inner().unwrap() });
            } else if let Some(p) = previous {
                state.roots.insert(key, p);
            }
        }
        Err(e) => {
            ps.fatal = Some(format!("{e:#}"));
            ps.errors = 1;
            if let Some(p) = previous {
                state.roots.insert(key, p);
            }
        }
    }
    ps
}

fn rotated_log_path(log: &Path) -> PathBuf {
    let mut s = log.as_os_str().to_owned();
    s.push(".1");
    PathBuf::from(s)
}

fn launchd_err_log(log: &Path) -> PathBuf {
    let mut s = log.as_os_str().to_owned();
    s.push(".err");
    PathBuf::from(s)
}

fn append_log(path: &Path, sum: &RunSummary) -> Result<()> {
    if let Some(d) = path.parent() {
        create_dirs(d)?;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && m.len() > LOG_ROTATE_BYTES) {
        let _ = std::fs::rename(path, rotated_log_path(path));
    }
    let mut line = serde_json::to_string(sum)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new().create(true).append(true).custom_flags(libc::O_NOFOLLOW).open(path).with_context(|| format!("open log {}", path.display()))?;
    f.write_all(line.as_bytes())?;
    fix_owner(path);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// LaunchAgent

pub fn validate_label(label: &str) -> Result<()> {
    ensure!(!label.is_empty() && label.len() <= 200 && label.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')), "invalid label {label:?} (letters, digits, '.', '-', '_')");
    Ok(())
}

pub fn plist_path(label: &str) -> Result<PathBuf> {
    validate_label(label)?;
    Ok(home_dir()?.join("Library/LaunchAgents").join(format!("{label}.plist")))
}

pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn render_plist(label: &str, program: &Path, config: &Path, log: &Path, interval: Duration) -> String {
    let args = [program.to_string_lossy().into_owned(), "--config".into(), config.to_string_lossy().into_owned(), "service".into(), "run-once".into(), "--quiet".into()];
    let args: String = args.iter().map(|a| format!("\t\t<string>{}</string>\n", xml_escape(a))).collect();
    // Keep launchd's stdout/stderr separate from the structured JSON-lines log so rotation
    // and plain-text errors never corrupt `tier1.log`.
    let err_log = xml_escape(&launchd_err_log(log).to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
{args}	</array>
	<key>StartInterval</key>
	<integer>{interval}</integer>
	<key>RunAtLoad</key>
	<false/>
	<key>ProcessType</key>
	<string>Background</string>
	<key>LowPriorityIO</key>
	<true/>
	<key>LowPriorityBackgroundIO</key>
	<true/>
	<key>Nice</key>
	<integer>10</integer>
	<key>ExitTimeOut</key>
	<integer>120</integer>
	<key>StandardOutPath</key>
	<string>{err_log}</string>
	<key>StandardErrorPath</key>
	<string>{err_log}</string>
</dict>
</plist>
"#,
        label = xml_escape(label),
        interval = interval.as_secs()
    )
}

pub fn gui_domain() -> String {
    let uid = if unsafe { libc::geteuid() } == 0 {
        std::env::var("SUDO_UID")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .or_else(|| {
                std::env::var("SUDO_USER")
                    .ok()
                    .filter(|u| !u.is_empty())
                    .and_then(|u| pw_uid_by_name(&u))
            })
            .unwrap_or_else(|| unsafe { libc::getuid() })
    } else {
        unsafe { libc::getuid() }
    };
    format!("gui/{uid}")
}

/// `launchctl print gui/$UID/<label>` output if the job is loaded.
pub fn launchctl_print(label: &str) -> Option<String> {
    let out = Command::new("/bin/launchctl").arg("print").arg(format!("{}/{label}", gui_domain())).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn launchctl(args: &[&str]) -> Result<()> {
    let out = Command::new("/bin/launchctl").args(args).output().context("run launchctl")?;
    ensure!(out.status.success(), "launchctl {}: {}{}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim(), String::from_utf8_lossy(&out.stdout).trim());
    Ok(())
}

pub fn bootout_and_wait(label: &str) -> Result<bool> {
    if launchctl_print(label).is_none() {
        return Ok(false);
    }
    let _ = launchctl(&["bootout", &format!("{}/{label}", gui_domain())]);
    // bootout returns before a running job has exited (it gets SIGTERM + ExitTimeOut).
    let t0 = Instant::now();
    while launchctl_print(label).is_some() {
        ensure!(t0.elapsed() < Duration::from_secs(150), "launchd job {label} did not unload");
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(true)
}

pub struct InstallInfo {
    pub plist: PathBuf,
    pub program: PathBuf,
    pub log: PathBuf,
    pub interval: Duration,
    pub replaced: bool,
}

/// Copies the binary next to the config (the agent must not depend on a build directory, and
/// ~/Desktop / ~/Documents are privacy-protected for launchd jobs), writes the plist and loads it.
pub fn install(paths: &ServicePaths, cfg: &Config, label: &str, exe: &Path) -> Result<InstallInfo> {
    ensure!(unsafe { libc::geteuid() } != 0, "install the LaunchAgent as your own user, without sudo");
    validate_label(label)?;
    let interval = cfg.interval()?;
    let plist = plist_path(label)?;
    let dest_dir = paths.bin_dir.join(label);
    let program = dest_dir.join("kraken");
    let exe = std::fs::canonicalize(exe).context("locate current executable")?;
    if std::fs::canonicalize(&program).ok().as_deref() != Some(exe.as_path()) {
        create_dirs(&dest_dir)?;
        let tmp = dest_dir.join(format!(".kraken.tmp-{}", std::process::id()));
        std::fs::copy(&exe, &tmp).with_context(|| format!("copy {} -> {}", exe.display(), tmp.display()))?;
        std::fs::rename(&tmp, &program)?; // never overwrite a binary a running job has mapped
    }
    if let Some(d) = paths.log.parent() {
        create_dirs(d)?;
    }
    let config = std::fs::canonicalize(&paths.config).with_context(|| format!("config {}", paths.config.display()))?;
    let body = render_plist(label, &program, &config, &paths.log, interval);
    let replaced = bootout_and_wait(label)?;
    create_dirs(plist.parent().unwrap())?;
    let tmp = plist.with_extension(format!("plist.tmp-{}", std::process::id()));
    std::fs::write(&tmp, body)?;
    let lint = Command::new("/usr/bin/plutil").arg("-lint").arg(&tmp).output();
    if let Ok(o) = &lint {
        if !o.status.success() {
            let _ = std::fs::remove_file(&tmp);
            bail!("generated plist is invalid: {}", String::from_utf8_lossy(&o.stdout));
        }
    }
    std::fs::rename(&tmp, &plist)?;
    let _ = launchctl(&["enable", &format!("{}/{label}", gui_domain())]);
    launchctl(&["bootstrap", &gui_domain(), &plist.to_string_lossy()])?;
    ensure!(launchctl_print(label).is_some(), "launchctl bootstrap succeeded but {label} is not loaded");
    Ok(InstallInfo { plist, program, log: paths.log.clone(), interval, replaced })
}

pub struct UninstallInfo {
    pub was_loaded: bool,
    pub removed_plist: Option<PathBuf>,
    pub removed_program: Option<PathBuf>,
}

/// Unloads the agent (a running job finishes its current file) and removes its plist and binary
/// copy. Config, state and log are kept.
pub fn uninstall(paths: &ServicePaths, label: &str) -> Result<UninstallInfo> {
    ensure!(unsafe { libc::geteuid() } != 0, "uninstall the LaunchAgent as your own user, without sudo");
    let plist = plist_path(label)?;
    let was_loaded = bootout_and_wait(label)?;
    let removed_plist = match std::fs::remove_file(&plist) {
        Ok(()) => Some(plist),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("remove {}", plist.display())),
    };
    let dir = paths.bin_dir.join(label);
    let removed_program = dir.exists().then(|| dir.join("kraken"));
    if removed_program.is_some() {
        std::fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
        let _ = std::fs::remove_dir(&paths.bin_dir); // only if now empty
    }
    ensure!(launchctl_print(label).is_none(), "{label} is still loaded");
    Ok(UninstallInfo { was_loaded, removed_plist, removed_program })
}

pub fn human_bytes(b: u64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.2} GB", b as f64 / 1e9),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / 1e6),
        b => format!("{:.1} KB", b as f64 / 1e3),
    }
}

pub fn human_duration(secs: u64) -> String {
    match secs {
        s if s >= 86400 => format!("{}d {}h", s / 86400, s % 86400 / 3600),
        s if s >= 3600 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{s}s"),
    }
}

fn describe_run(s: &RunSummary) -> String {
    let ago = human_duration((now_secs() - s.start).max(0) as u64);
    let mut out = format!("{} ({ago} ago), {}{}, {:.1}s", s.ts, s.status, s.reason.as_ref().map(|r| format!(" ({r})")).unwrap_or_default(), s.duration_s);
    if !matches!(s.status.as_str(), "skipped" | "idle") {
        out += &format!(": {} files processed ({} compressed, {} cloned), {} unchanged, {} saved, {} errors",
            s.compressed + s.cloned, s.compressed, s.cloned, s.unchanged, human_bytes(s.bytes_saved), s.errors);
    }
    out
}

/// Human-readable status: config, agent, last run, cumulative totals, next run, conditions.
pub fn status(paths: &ServicePaths, label: &str) -> Result<String> {
    let mut o = String::new();
    let cfg = if paths.config.exists() { Some(Config::load(&paths.config)) } else { None };
    match &cfg {
        None => o += &format!("config:      {} (missing; create it with `kraken service config --init`)\n", paths.config.display()),
        Some(Err(e)) => o += &format!("config:      {} INVALID: {e:#}\n", paths.config.display()),
        Some(Ok(c)) => o += &format!("config:      {} ({} paths, interval {})\n", paths.config.display(), c.paths.len(), c.schedule.interval),
    }
    let (state, state_warn) = if paths.state.exists() { State::load_readonly(&paths.state)? } else { (State::default(), None) };
    o += &format!("state:       {} ({} files tracked in {} trees{})\n", paths.state.display(), state.tracked_files(), state.roots.len(),
        state_warn.as_ref().map(|w| format!("; WARNING: {w}")).unwrap_or_default());
    o += &format!("log:         {}\n", paths.log.display());
    let plist = plist_path(label)?;
    let print = launchctl_print(label);
    let agent = match (&print, plist.exists()) {
        (Some(p), _) => {
            let field = |k: &str| {
                let prefix = format!("{k} = ");
                p.lines().map(str::trim).find_map(|l| l.strip_prefix(&prefix).map(|v| v.trim().to_string()))
            };
            let mut parts = vec![];
            for k in ["state", "runs", "last exit code", "pid"] {
                if let Some(v) = field(k) {
                    parts.push(format!("{k} = {v}"));
                }
            }
            format!("loaded ({})", parts.join(", "))
        }
        (None, true) => format!("installed at {} but NOT loaded (run `kraken service install` again)", plist.display()),
        (None, false) => "not installed".into(),
    };
    o += &format!("agent:       {label}: {agent}\n");
    o += &format!("running now: {}\n", RunLock::holder(&paths.lock).map(|p| format!("yes (pid {p})")).unwrap_or_else(|| "no".into()));
    o += &format!("last run:    {}\n", state.last_run.as_ref().map(describe_run).unwrap_or_else(|| "never".into()));
    if let Some(a) = &state.last_attempt {
        if state.last_run.as_ref().map(|r| r.start) != Some(a.start) {
            o += &format!("last try:    {}\n", describe_run(a));
        }
    }
    o += &format!("cumulative:  {} runs, {} files compressed, {} cloned, {} saved{}\n", state.runs, state.files_compressed, state.files_cloned,
        human_bytes(state.bytes_saved), state.first_run.map(|t| format!(" since {}", iso8601(t))).unwrap_or_default());
    if let (Some(Ok(c)), Some(_)) = (&cfg, &print) {
        let iv = c.interval()?.as_secs() as i64;
        let loaded_at = std::fs::metadata(&plist).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(now_secs());
        let base = state.last_attempt.as_ref().map(|a| a.start).unwrap_or(0).max(loaded_at);
        let now = now_secs();
        let next = if base + iv > now { base + iv } else { now + iv - (now - base) % iv };
        o += &format!("next run:    ~{} (in {}; launchd StartInterval {})\n", iso8601(next), human_duration((next - now) as u64), c.schedule.interval);
    }
    let res = match &cfg { Some(Ok(c)) => c.resources.clone(), _ => Resources::default() };
    let cond = Conditions::probe(&res, true);
    o += &format!("conditions:  {} -> {}\n", cond.describe(), cond.blocker(&res).map(|w| format!("a run now would be skipped ({w})")).unwrap_or_else(|| "a run now would proceed".into()));
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmset_ps_parser() {
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=7995491)\t100%; charged; 0:00 remaining present: true\n";
        let batt = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=7995491)\t45%; discharging; 2:22 remaining present: true\n";
        let desktop = "Now drawing from 'AC Power'\n";
        let ups = "Now drawing from 'UPS Power'\n -CyberPower (id=1)\t90%; discharging; (no estimate) present: true\n";
        assert_eq!(parse_pmset_ps(ac), PowerSource::Ac);
        assert_eq!(parse_pmset_ps(batt), PowerSource::Battery);
        assert_eq!(parse_pmset_ps(desktop), PowerSource::Ac);
        assert_eq!(parse_pmset_ps(ups), PowerSource::Ups);
        assert_eq!(parse_pmset_ps(""), PowerSource::Unknown);
        assert_eq!(parse_pmset_ps("garbage\n"), PowerSource::Unknown);
        assert_eq!(parse_power_source_type("AC Power"), PowerSource::Ac);
        assert_eq!(parse_power_source_type("Battery Power"), PowerSource::Battery);
        assert_eq!(parse_power_source_type("Off Line"), PowerSource::Unknown);
    }

    #[test]
    fn pmset_therm_parser() {
        let calm = "Note: No thermal warning level has been recorded\nNote: No performance warning level has been recorded\nNote: No CPU power status has been recorded\n";
        assert_eq!(parse_pmset_therm(calm), Thermal::Nominal);
        assert_eq!(parse_pmset_therm("Thermal Warning Level = 0\n"), Thermal::Nominal);
        assert_eq!(parse_pmset_therm("Thermal Warning Level = 5\n"), Thermal::Serious);
        assert_eq!(parse_pmset_therm("Thermal warning level set to 10.\n"), Thermal::Critical);
        assert_eq!(parse_pmset_therm("Performance Warning Level = 1\n"), Thermal::Fair);
        let throttled = "Note: No thermal warning level has been recorded\nCPU Power notify\n\tCPU_Scheduler_Limit \t= 100\n\tCPU_Available_CPUs \t= 16\n\tCPU_Speed_Limit \t= 45\n";
        assert_eq!(parse_pmset_therm(throttled), Thermal::Serious);
        let full = "CPU Power notify\n\tCPU_Scheduler_Limit \t= 100\n\tCPU_Available_CPUs \t= 16\n\tCPU_Speed_Limit \t= 100\n";
        assert_eq!(parse_pmset_therm(full), Thermal::Nominal);
        assert_eq!(parse_pmset_therm("\tCPU_Speed_Limit \t= 80\n"), Thermal::Fair);
        assert_eq!(parse_pmset_therm("\tCPU_Speed_Limit \t= 20\n"), Thermal::Critical);
        assert_eq!(thermal_from_raw(0), Thermal::Nominal);
        assert_eq!(thermal_from_raw(2), Thermal::Serious);
        assert_eq!(thermal_from_raw(3), Thermal::Critical);
    }

    #[test]
    fn live_probes_return_something() {
        // On a Mac both native paths must work (no silent fallback to "unknown").
        assert_ne!(power_source_iokit(), PowerSource::Unknown);
        assert!(thermal_objc().is_some());
        assert!(matches!(memory_pressure_level(), Some(1 | 2 | 4)));
    }

    #[test]
    fn blocker_policy() {
        let res = Resources::default();
        let ok = Conditions { power: Some(PowerSource::Ac), thermal: Some(Thermal::Fair), memory_level: Some(1) };
        assert_eq!(ok.blocker(&res), None);
        assert_eq!(Conditions { power: Some(PowerSource::Battery), ..ok }.blocker(&res).as_deref(), Some("on battery power"));
        assert_eq!(Conditions { thermal: Some(Thermal::Serious), ..ok }.blocker(&res).as_deref(), Some("thermal state serious"));
        assert_eq!(Conditions { memory_level: Some(2), ..ok }.blocker(&res).as_deref(), Some("memory pressure warning"));
        assert_eq!(Conditions { memory_level: Some(4), ..ok }.blocker(&res).as_deref(), Some("memory pressure critical"));
        let lax = Resources { ac_power_only: false, skip_thermal: false, skip_memory_pressure: false, ..Resources::default() };
        assert_eq!(Conditions { power: Some(PowerSource::Battery), thermal: Some(Thermal::Critical), memory_level: Some(4) }.blocker(&lax), None);
        // Unknown power (e.g. probe failed) does not block.
        assert_eq!(Conditions { power: Some(PowerSource::Unknown), ..ok }.blocker(&res), None);
    }

    #[test]
    fn durations_and_times() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("6h").unwrap(), Duration::from_secs(21600));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        for bad in ["", "10", "5x", "h", "1h5"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso8601(1_789_463_784), "2026-09-15T09:16:24Z");
    }

    #[test]
    fn config_parsing() {
        let c = Config::parse(DEFAULT_CONFIG_TEXT).unwrap();
        assert!(c.paths.is_empty());
        assert_eq!(c.interval().unwrap(), Duration::from_secs(6 * 3600));
        assert!(c.resources.ac_power_only && c.resources.skip_thermal && c.resources.skip_memory_pressure && c.resources.background_priority);
        assert_eq!(c.resources.max_threads, 4);
        let c = Config::parse("[[path]]\npath = \"~/Applications\"\ncodec = \"lzfse\"\nmin_age = \"2d\"\nexcludes = [\"*.log\"]\ndedup = false\n").unwrap();
        let o = c.paths[0].options(true).unwrap();
        assert_eq!((o.codec, o.dedup, o.apply, o.min_age), (DcCodec::Lzfse, false, true, Duration::from_secs(172_800)));
        assert!(o.exclude.iter().any(|e| e == "*.sqlite*") && o.exclude.last().unwrap() == "*.log");
        // Typos must not silently disable a setting.
        assert!(Config::parse("[[path]]\npath = \"/x\"\nexclud = [\"*.db\"]\n").is_err());
        assert!(Config::parse("[resources]\nac_power = false\n").is_err());
        assert!(Config::parse("[[path]]\npath = \"/x\"\ncodec = \"zstd\"\n").is_err());
        assert!(Config::parse("[schedule]\ninterval = \"10s\"\n").is_err());
    }

    #[test]
    fn protected_locations() {
        let home = home_dir().unwrap();
        for p in ["/System/Library", "/Library/Apple/usr", "/usr/lib"] {
            assert!(protected_reason(Path::new(p)).is_some(), "{p}");
        }
        for p in ["Library/Mobile Documents/com~apple~CloudDocs", "Pictures/Photos Library.photoslibrary/originals", "Library/Mail/V10", "Library/CloudStorage/Dropbox"] {
            assert!(protected_reason(&home.join(p)).is_some(), "{p}");
        }
        for p in ["/Applications", "/usr/local/lib", "/private/tmp/x"] {
            assert!(protected_reason(Path::new(p)).is_none(), "{p}");
        }
        assert!(protected_reason(&home.join("Applications")).is_none());
        assert!(resolve_root("/System/Library").is_err());
    }

    #[test]
    fn plist_is_valid() {
        let body = render_plist("com.kraken.tier1.unit", Path::new("/a b/kraken"), Path::new("/c&d/tier1.toml"), Path::new("/e/tier1.log"), Duration::from_secs(21600));
        let dir = std::env::temp_dir().join(format!("kraken-plist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.plist");
        std::fs::write(&p, &body).unwrap();
        let out = Command::new("/usr/bin/plutil").arg("-lint").arg(&p).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        assert!(body.contains("<integer>21600</integer>") && body.contains("/c&amp;d/tier1.toml"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(validate_label("com.kraken.tier1.test").is_ok());
        assert!(validate_label("../evil").is_err());
    }
}
