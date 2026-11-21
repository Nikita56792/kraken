//! Kraken Disk: one store mounted as an ordinary volume that looks after itself.
//!
//! * **Config** `~/Library/Application Support/Kraken/disk.toml`: store path, mountpoint, volume
//!   name, port, resource profile (`auto | max | balanced | eco`). The supervisor state
//!   (`disk-state.json`) and lock (`disk.lock`) live next to it.
//! * **LaunchAgent** `com.kraken.disk` (RunAtLoad, KeepAlive unless it exited successfully) runs
//!   `kraken disk serve` from a private copy of `kraken` + `kraken-nfs` in `bin/<label>/` next to
//!   the config (launchd jobs may not execute from ~/Desktop or ~/Documents).
//! * **Supervisor** (`serve`): starts `kraken-nfs --auto`, mounts it (retrying while the server
//!   comes up), restarts the server if it dies (file handles are stable across restarts, so the
//!   mount survives), forwards SIGHUP profile changes (the server applies them live: pool size,
//!   write codec, cache budget — no restart, open files are irrelevant), restarts the server at
//!   once if it exits with [`EXIT_RESTART`] (a profile it could not apply live; measured: an
//!   open reader saw 0 errors across a kill -9 restart), unmounts and stops the server on
//!   SIGTERM, and exits (successfully, so launchd leaves it stopped) when the user ejects the
//!   volume.
//! * **Front-ends** (`frontend = auto | kext | nfs` in the config, `kraken disk set-frontend`):
//!   `kext` = `kraken-nfs --frontend kfs` mounts the volume itself through the krakenfs kext
//!   (native extended attributes, no NFS client in between) and unmounts it on SIGTERM; `nfs` =
//!   the loopback NFS mount above. `auto` (default) takes the kext when it is loaded and its
//!   mount helper is installed. NFS is the fallback: when the kext cannot be used, or fails to
//!   mount [`KEXT_ATTEMPTS`] times in a row, the supervisor serves NFS for the rest of its life
//!   and says why (`disk status`: `frontend`, `frontend_fallback`). A kext mount lives only as
//!   long as its server, so there is no handoff: `upgrade` and `set-frontend` stop and start the
//!   disk (refusing while files on it are open unless `--force`), at the same mountpoint.
//! * **Server files in the store**: `status.json` (every 5 s and after mutations, read by
//!   `disk status` while the server holds the store), `maintenance.json` (scrub / dictionary /
//!   compaction state), `maintenance.log` (JSON lines, rotated at 4 MB).
//!
//! `kraken stats --json` and `kraken disk status --json` share [`SpaceStats`] field names.
//!
//! **Never touch the volume from the supervisor.** A process started by launchd (and every
//! child it is responsible for, e.g. `umount`, `lsof`) goes through the TCC "Network Volumes"
//! consent the first time it opens, lists or stats anything inside an NFS mount (measured:
//! `tccd AUTHREQ service=kTCCServiceSystemPolicyNetworkVolumes`); while that consent is
//! pending every such call blocks — for minutes when nobody answers — and then fails with
//! EPERM. `unmount(2)`, `mount_nfs`, `getmntinfo` and libproc queries do not trigger it. So the
//! supervisor reads the mount table only, finds open files with libproc (fsid of each vnode),
//! unmounts with `unmount(2)`, and runs every call that names the mountpoint on a helper thread
//! with a deadline.

use crate::profile::Profile;
use crate::service::{self, create_dirs, expand_tilde, home_dir, iso8601, now_secs};
use crate::store::{Stats, Store};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub const DEFAULT_LABEL: &str = "com.kraken.disk";
pub const DEFAULT_PORT: u16 = 11111;
pub const DEFAULT_NAME: &str = "Kraken Disk";
pub const STATUS_FILE: &str = "status.json";
pub const MAINT_STATE_FILE: &str = "maintenance.json";
pub const MAINT_LOG_FILE: &str = "maintenance.log";
pub const MAINT_LOG_ROTATE_BYTES: u64 = 4 << 20;
pub const HEALTH_OK: &str = "OK";
pub const HEALTH_REPAIRING: &str = "repairing";
pub const HEALTH_ERRORS: &str = "errors";
/// Exit status of a `kraken-nfs` that stopped cleanly because a profile change could not be
/// applied live: the supervisor starts it again at once with the configured profile.
pub const EXIT_RESTART: i32 = 75;
/// kraken-nfs exit status when its metadata database failed on I/O (a full volume) and must be
/// reopened: the supervisor restarts it like after a crash (store/space.rs).
pub const EXIT_STORE_REOPEN: i32 = 76;
/// A volume name set in Finder, left in the store by the server for the supervisor to put into
/// the config (see `Supervisor::apply_volname_request`).
pub const VOLNAME_PENDING: &str = "volname.pending";

/// `mount_nfs` options (as in nfs/kraken-mount.sh): 1 MiB transfers, readahead 64, READDIRPLUS,
/// client-side locks (single-client loopback), soft (a wedged server fails calls instead of
/// hanging processes forever).
/// `noatime`: without it the macOS client sends 100–285 SETATTR(atime) per app launch (measured
/// by the app agent: warm GUI launches 0.44 / 2.6–3.1 s bimodal; with noatime 380–397 ms, APFS
/// 366–380 ms).
pub fn mount_options(port: u16) -> String {
    format!("vers=3,tcp,port={port},mountport={port},locallocks,soft,noatime,rsize=1048576,wsize=1048576,readahead=64,rdirplus")
}

/// Mount spec. Finder names the volume after the mountpoint directory; `NSURLVolumeNameKey`
/// (and apps using it) after the export path — the server exports its root as `/<name>`.
pub fn mount_spec(name: &str) -> String {
    format!("127.0.0.1:/{name}")
}

// ---------------------------------------------------------------------------------------------
// Profiles

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskProfile {
    /// Balanced; eco pacing on battery or when the thermal state is serious or worse.
    Auto,
    Max,
    Balanced,
    Eco,
}

impl DiskProfile {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim() {
            "auto" => Self::Auto,
            "max" => Self::Max,
            "balanced" => Self::Balanced,
            "eco" => Self::Eco,
            other => bail!("unknown profile {other:?} (auto | max | balanced | eco)"),
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Max => "max",
            Self::Balanced => "balanced",
            Self::Eco => "eco",
        }
    }

    /// What a server process is started with (thread pool, QoS, cache size, write codec). The
    /// running server switches all of them live (`Store::set_live_profile`) when the configured
    /// profile changes or `auto` moves between max, balanced and eco; ingest is real-time in every
    /// profile — a profile only changes how many cores and how much cache it may use.
    pub fn base(self) -> Profile {
        match self {
            Self::Auto | Self::Balanced => Profile::Balanced,
            Self::Max => Profile::Max,
            Self::Eco => Profile::Eco,
        }
    }
}

pub fn profile_name(p: Profile) -> &'static str {
    match p {
        Profile::Max => "max",
        Profile::Balanced => "balanced",
        Profile::Eco => "eco",
    }
}

// ---------------------------------------------------------------------------------------------
// Config

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskConfig {
    pub store: String,
    pub mountpoint: String,
    pub name: String,
    #[serde(default = "d_port")]
    pub port: u16,
    #[serde(default = "d_profile")]
    pub profile: String,
    /// auto | kext | nfs. Not written while `auto`, so such a file stays readable by versions
    /// before front-ends existed (they reject unknown keys).
    #[serde(default = "d_frontend", skip_serializing_if = "is_auto")]
    pub frontend: String,
    /// Store JPEG files as JPEG XL (lossless, bit-exact reconstruction on read): turning it on
    /// converts every JPEG on the disk in the background, turning it off restores them. Written
    /// only when on (like `frontend`), so an off file stays readable by older versions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub jpeg_xl: bool,
    /// Features of the krakenfs kext (build 8+) the daemon asks for when it mounts, by
    /// `KEXT_FEATURES` name, on top of the built-in ones (`KEXT_BUILTIN`); "no-<name>" switches a
    /// built-in one off (emergency only). `kraken disk set-option kext-<name> on|off`; a running
    /// disk takes it at its next mount. Not written while empty (older versions reject unknown
    /// keys).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kext_features: Vec<String>,
}

/// Kext features every disk mounts with unless its disk.toml says "no-<name>" (28 Sep, kext
/// build 8): asynchronous write-behind passed bench/kfs_async.sh (smoke, kill -9 ×10 during 4 GiB
/// writes, kill -STOP watchdog, SIGTERM, exec after copy); the negative name cache and the
/// identity attribute cache passed bench/kfs_caches.sh (same answers with and without for names,
/// case and normalization variants, attributes after every metadata operation, git, a tree copy;
/// requests of a Utilities copy 55.7k → 41.8k).
/// Build 10 (28 Sep): clonefile(2) and renamex_np(2) RENAME_SWAP / RENAME_EXCL through the
/// daemon.
/// Build 11 (29 Sep): mutations answered with the attributes they left (attr-reply) and
/// directories made through the kext answering never-created names in the kernel (complete-dirs);
/// passed only when the loaded kext has `counters.attr_replies` (nfs kext_feature_options).
/// Build 11's attr-reply and complete-dirs are NOT built in yet: switched on per disk
/// (`kraken disk set-option kext-attr-reply on`, `kext-complete-dirs on`) once they passed their
/// tests on this Mac with build 11 loaded, then made built in by a daemon release.
pub const KEXT_BUILTIN: &[&str] = &["async-writes", "neg-cache", "attr-identity", "clone", "renamex"];

/// The kext features a disk with these disk.toml `kext_features` mounts with, in table order:
/// the built-in ones not switched off, plus the ones switched on (unknown names kept, so the
/// daemon can report them).
pub fn effective_kext_features(cfg: &[String]) -> Vec<String> {
    let off = |f: &str| cfg.iter().any(|c| c.strip_prefix("no-") == Some(f));
    let mut out: Vec<String> = KEXT_BUILTIN.iter().filter(|f| !off(f)).map(|f| f.to_string()).collect();
    for f in cfg {
        if !f.starts_with("no-") && !out.contains(f) {
            out.push(f.clone());
        }
    }
    out.sort_by_key(|f| KEXT_FEATURES.iter().position(|k| k.0 == f).unwrap_or(usize::MAX));
    out
}

/// Kext features (disk.toml `kext_features`): (name, krakenfs mount option). kext/PROTOCOL.md.
pub const KEXT_FEATURES: &[(&str, &str)] = &[
    // asynchronous write-behind: several WRITEs in flight instead of one per writer
    ("async-writes", "kfs_async_writes"),
    // names the daemon said are absent answered in the kernel until one like them is created
    ("neg-cache", "kfs_neg_cache"),
    // mode/owner/flags-only getattrs answered from the kernel's cache
    ("attr-identity", "kfs_attr_identity"),
    // clonefile(2): copies sharing the source's chunks (Finder ▸ Duplicate, cp -c)
    ("clone", "kfs_clone"),
    // renamex_np(2) RENAME_SWAP / RENAME_EXCL (safe saves, atomic replaces)
    ("renamex", "kfs_renamex"),
    // build 11: mutations answered with the attributes they left (no GETATTR afterwards)
    ("attr-reply", "kfs_attr_reply"),
    // build 11: directories made through the kext know every name created in them
    ("complete-dirs", "kfs_complete_dirs"),
];

fn d_port() -> u16 {
    DEFAULT_PORT
}
fn d_profile() -> String {
    "auto".into()
}
fn d_frontend() -> String {
    "auto".into()
}
fn is_auto(s: &str) -> bool {
    s == "auto"
}

const CONFIG_HEADER: &str = "# Kraken Disk (managed by `kraken disk setup` / `kraken disk set-profile`).\n\
# store: where the compressed data lives; mountpoint: where the volume appears (Finder shows its\n\
# folder name); port: loopback NFS port; profile: auto | max | balanced | eco;\n\
# frontend (absent = auto): auto | kext | nfs; jpeg_xl (absent = false): store JPEGs as JPEG XL\n\
# (`kraken disk set-option jpeg-xl on|off`); kext_features (absent = the built-in async-writes,\n\
# neg-cache, attr-identity, clone, renamex, attr-reply, complete-dirs; \"no-<feature>\" switches\n\
# one off:\n\
# `kraken disk set-option kext-<f> off`).\n";

impl DiskConfig {
    pub fn defaults() -> Result<Self> {
        let home = home_dir()?;
        Ok(DiskConfig {
            store: home.join("Library/Kraken/Disk").to_string_lossy().into_owned(),
            mountpoint: home.join(DEFAULT_NAME).to_string_lossy().into_owned(),
            name: DEFAULT_NAME.into(),
            port: DEFAULT_PORT,
            profile: "auto".into(),
            frontend: "auto".into(),
            jpeg_xl: false,
            kext_features: vec![],
        })
    }

    pub fn parse(text: &str) -> Result<Self> {
        let c: DiskConfig = toml::from_str(text).context("parse disk config")?;
        c.validate()?;
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("config {}", path.display()))
    }

    pub fn validate(&self) -> Result<()> {
        DiskProfile::parse(&self.profile)?;
        Frontend::parse(&self.frontend)?;
        ensure!(self.port >= 1024, "port {} is privileged (use 1024-65535)", self.port);
        validate_name(&self.name)?;
        for (what, p) in [("store", &self.store), ("mountpoint", &self.mountpoint)] {
            ensure!(!p.is_empty(), "{what} path is empty");
            let e = expand_tilde(p)?;
            ensure!(e.is_absolute(), "{what} path {p:?} must be absolute or start with ~/");
        }
        let (s, m) = (self.store_path()?, self.mountpoint_path()?);
        ensure!(!s.starts_with(&m) && !m.starts_with(&s), "store {} and mountpoint {} must not contain each other", s.display(), m.display());
        Ok(())
    }

    pub fn store_path(&self) -> Result<PathBuf> {
        expand_tilde(&self.store)
    }

    pub fn mountpoint_path(&self) -> Result<PathBuf> {
        expand_tilde(&self.mountpoint)
    }

    pub fn disk_profile(&self) -> DiskProfile {
        DiskProfile::parse(&self.profile).unwrap_or(DiskProfile::Auto)
    }

    pub fn disk_frontend(&self) -> Frontend {
        Frontend::parse(&self.frontend).unwrap_or(Frontend::Auto)
    }

    pub fn render(&self) -> Result<String> {
        Ok(format!("{CONFIG_HEADER}{}", toml::to_string(self)?))
    }

    /// Atomic replace (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(d) = path.parent() {
            create_dirs(d)?;
        }
        write_atomic(path, self.render()?.as_bytes())
    }
}

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(!name.trim().is_empty(), "volume name is empty");
    ensure!(name.len() <= 64, "volume name longer than 64 bytes");
    ensure!(!name.contains('/') && !name.contains(':') && !name.chars().any(char::is_control), "volume name {name:?} must not contain '/', ':' or control characters");
    ensure!(name != "." && name != "..", "invalid volume name {name:?}");
    Ok(())
}

/// Rewrites the profile line of the config (everything else unchanged).
pub fn set_profile_in_config(path: &Path, profile: DiskProfile) -> Result<DiskConfig> {
    let mut c = DiskConfig::load(path)?;
    c.profile = profile.as_str().into();
    c.save(path)?;
    Ok(c)
}

// ---------------------------------------------------------------------------------------------
// Front-ends

/// `f_fstypename` of a krakenfs (kext) mount.
pub const KFS_FSTYPE: &str = "krakenfs";
/// Present while the kext is loaded (override: `KRAKEN_KFS_DEVICE`, for tests).
pub const KFS_DEVICE: &str = "/dev/krakenfs0";
/// The setuid mount helper the kext front-end mounts with (override: `KRAKENFS_MOUNT_HELPER`).
pub const KFS_MOUNT_HELPER: &str = "/Library/Filesystems/krakenfs.fs/Contents/Resources/mount_krakenfs";
/// Kext starts that fail in a row before a supervisor serves NFS for the rest of its life.
pub const KEXT_ATTEMPTS: u32 = 3;
/// How long a kext server may take to mount (it absorbs AppleDouble files first, once).
pub const KEXT_MOUNT_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frontend {
    /// Kext when available, else NFS.
    Auto,
    Kext,
    Nfs,
}

impl Frontend {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim() {
            "auto" => Self::Auto,
            "kext" => Self::Kext,
            "nfs" => Self::Nfs,
            other => bail!("unknown front-end {other:?} (auto | kext | nfs)"),
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Kext => "kext",
            Self::Nfs => "nfs",
        }
    }

    /// The front-end to start: `Kext` or `Nfs`, and why NFS although the kext was asked for
    /// (`kext`, or `auto` with a kext that is loaded but unusable). `auto` without the kext is
    /// plain NFS, not a fallback.
    pub fn resolve(self) -> (Frontend, Option<String>) {
        self.resolve_with(&kext_check())
    }

    pub fn resolve_with(self, kext: &KextCheck) -> (Frontend, Option<String>) {
        match (self, kext) {
            (Self::Nfs, _) => (Self::Nfs, None),
            (_, KextCheck::Ready) => (Self::Kext, None),
            (Self::Kext, KextCheck::NotLoaded(why) | KextCheck::Unusable(why)) => (Self::Nfs, Some(format!("kext front-end requested but unavailable: {why}"))),
            (_, KextCheck::Unusable(why)) => (Self::Nfs, Some(why.clone())),
            (_, KextCheck::NotLoaded(_)) => (Self::Nfs, None),
        }
    }
}

/// Whether the kext front-end can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KextCheck {
    Ready,
    /// No device node: the kext is not installed or not loaded (yet: it loads after a reboot).
    NotLoaded(String),
    /// Loaded, but the mount helper is missing.
    Unusable(String),
}

pub fn kfs_device() -> PathBuf {
    std::env::var_os("KRAKEN_KFS_DEVICE").filter(|v| !v.is_empty()).map_or_else(|| PathBuf::from(KFS_DEVICE), PathBuf::from)
}

pub fn kfs_mount_helper() -> PathBuf {
    std::env::var_os("KRAKENFS_MOUNT_HELPER").filter(|v| !v.is_empty()).map_or_else(|| PathBuf::from(KFS_MOUNT_HELPER), PathBuf::from)
}

/// The kext front-end can be used when its device node exists (the kext is loaded) and the
/// mount helper is an executable file.
pub fn kext_check() -> KextCheck {
    kext_check_at(&kfs_device(), &kfs_mount_helper())
}

/// At login the LaunchAgent may start before the boot-time LaunchDaemon has loaded the kext. A
/// store that was served by the kext keeps its extended attributes natively, and over NFS they
/// would be invisible (quarantine included), so do not fall back at the first look: wait for the
/// device node — up to 120 s when `kext` is configured, 15 s for `auto` when the kext is
/// installed (its mount helper exists); `KRAKEN_KFS_WAIT_SECS` overrides both (tests).
pub fn wait_for_kext(configured: Frontend, say: &mut dyn FnMut(String)) {
    let secs = match configured {
        Frontend::Nfs => return,
        Frontend::Kext => 120,
        Frontend::Auto if kfs_mount_helper().exists() => 15,
        Frontend::Auto => return,
    };
    let secs = std::env::var("KRAKEN_KFS_WAIT_SECS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(secs);
    wait_for_device(&kfs_device(), Duration::from_secs(secs), say);
}

/// Polls for `dev` for up to `max`; true once it exists.
pub fn wait_for_device(dev: &Path, max: Duration, say: &mut dyn FnMut(String)) -> bool {
    if dev.exists() {
        return true;
    }
    if max.is_zero() {
        return false;
    }
    say(format!("waiting up to {:.0} s for the krakenfs kext ({} not present yet)", max.as_secs_f64(), dev.display()));
    let t0 = Instant::now();
    while t0.elapsed() < max && !TERM.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        if dev.exists() {
            say(format!("krakenfs kext ready after {:.1} s", t0.elapsed().as_secs_f64()));
            return true;
        }
    }
    say(format!("krakenfs kext still not loaded after {:.1} s", t0.elapsed().as_secs_f64()));
    false
}

pub fn kext_check_at(device: &Path, helper: &Path) -> KextCheck {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::symlink_metadata(device).is_err() {
        return KextCheck::NotLoaded(format!("{} not present (the krakenfs kext is not loaded)", device.display()));
    }
    match std::fs::metadata(helper) {
        Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => KextCheck::Ready,
        _ => KextCheck::Unusable(format!("the krakenfs kext is loaded ({}) but its mount helper {} is missing", device.display(), helper.display())),
    }
}

#[derive(Debug, Clone)]
pub struct DiskPaths {
    pub config: PathBuf,
    /// Supervisor state (JSON).
    pub state: PathBuf,
    /// Held by the running supervisor.
    pub lock: PathBuf,
    /// stdout/stderr of the LaunchAgent (supervisor + server).
    pub log: PathBuf,
    /// Private binary copies, one directory per label.
    pub bin_dir: PathBuf,
}

impl DiskPaths {
    pub fn default_config() -> Result<PathBuf> {
        Ok(home_dir()?.join("Library/Application Support/Kraken/disk.toml"))
    }

    pub fn new(config: &Path) -> Result<Self> {
        let config = if config.is_absolute() { config.to_path_buf() } else { std::env::current_dir()?.join(config) };
        let dir = config.parent().context("config path has no parent directory")?.to_path_buf();
        let stem = config.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "disk".into());
        let log = if config == Self::default_config()? { home_dir()?.join("Library/Logs/Kraken/disk.log") } else { dir.join(format!("{stem}.log")) };
        Ok(DiskPaths { state: dir.join(format!("{stem}-state.json")), lock: dir.join(format!("{stem}.lock")), log, bin_dir: dir.join("bin"), config })
    }

    pub fn agent_bin_dir(&self, label: &str) -> PathBuf {
        self.bin_dir.join(label)
    }
}

// ---------------------------------------------------------------------------------------------
// Shared JSON documents

/// Space accounting. Field names are the contract shared by `kraken stats --json`,
/// `<store>/status.json` and `kraken disk status --json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpaceStats {
    /// User-visible files: AppleDouble `._*` entries excluded (see `appledouble_files`).
    pub files: u64,
    pub appledouble_files: u64,
    pub inodes: u64,
    /// Bytes of all files as the user sees them.
    pub logical_bytes: u64,
    /// segment_bytes + parity_bytes + hot_disk_bytes + metadata_bytes.
    pub on_disk_bytes: u64,
    /// logical_bytes - on_disk_bytes (0 if negative).
    pub saved_bytes: u64,
    /// logical_bytes / on_disk_bytes (1.0 for an empty store).
    pub ratio: f64,
    pub segment_bytes: u64,
    pub parity_bytes: u64,
    pub hot_disk_bytes: u64,
    pub metadata_bytes: u64,
    /// Files written but not yet compressed (the hot tier) and their logical bytes.
    pub hot_files: u64,
    pub hot_bytes: u64,
    /// Hot files the sealer declined (incompressible; stay plain).
    pub hot_declined: u64,
    /// Written but not yet judged by the sealer (they will be compressed or declined), plus
    /// copy-on-write overlay bytes waiting to be re-sealed.
    pub pending_files: u64,
    pub pending_bytes: u64,
    /// Judged incompressible by the sealer (and unchanged since): kept uncompressed.
    pub plain_files: u64,
    pub plain_bytes: u64,
    /// garbage_bytes + unindexed_bytes: space compaction will return.
    pub reclaimable_bytes: u64,
    pub garbage_bytes: u64,
    pub unindexed_bytes: u64,
    pub unique_chunks: u64,
    pub unique_raw_bytes: u64,
    pub stored_chunk_bytes: u64,
    pub cow_files: u64,
    pub cow_bytes: u64,
}

impl From<&Stats> for SpaceStats {
    fn from(x: &Stats) -> Self {
        let on_disk = x.segment_bytes + x.parity_bytes + x.hot_disk_bytes + x.metadata_bytes;
        SpaceStats {
            files: x.files.saturating_sub(x.appledouble_files),
            appledouble_files: x.appledouble_files,
            inodes: x.inodes,
            logical_bytes: x.logical_bytes,
            on_disk_bytes: on_disk,
            saved_bytes: x.logical_bytes.saturating_sub(on_disk),
            ratio: if x.logical_bytes == 0 || on_disk == 0 { 1.0 } else { ((x.logical_bytes as f64 / on_disk as f64) * 1000.0).round() / 1000.0 },
            segment_bytes: x.segment_bytes,
            parity_bytes: x.parity_bytes,
            hot_disk_bytes: x.hot_disk_bytes,
            metadata_bytes: x.metadata_bytes,
            hot_files: x.hot_files,
            hot_bytes: x.hot_bytes,
            hot_declined: x.hot_declined,
            pending_files: x.hot_files.saturating_sub(x.hot_declined),
            pending_bytes: x.hot_bytes.saturating_sub(x.hot_declined_bytes) + x.cow_bytes,
            plain_files: x.hot_declined,
            plain_bytes: x.hot_declined_bytes,
            reclaimable_bytes: x.garbage_bytes + x.unindexed_bytes,
            garbage_bytes: x.garbage_bytes,
            unindexed_bytes: x.unindexed_bytes,
            unique_chunks: x.unique_chunks,
            unique_raw_bytes: x.unique_raw_bytes,
            stored_chunk_bytes: x.stored_chunk_bytes,
            cow_files: x.cow_files,
            cow_bytes: x.cow_bytes,
        }
    }
}

impl SpaceStats {
    pub fn of_store(store: &Store) -> Result<Self> {
        Ok(Self::from(&store.stats()?))
    }
}

/// Automatic maintenance bookkeeping, persisted in `<store>/maintenance.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaintenanceState {
    /// First time a maintaining server ran on this store (the scrub schedule starts here).
    pub first_seen_ts: Option<i64>,
    pub last_scrub_ts: Option<i64>,
    pub last_scrub: Option<String>,
    pub last_scrub_result: Option<String>,
    pub last_scrub_duration_s: Option<f64>,
    pub last_scrub_bytes: u64,
    pub last_scrub_repaired_stripes: u64,
    pub last_scrub_errors: u64,
    /// Files with data that could not be verified or repaired (at most 100).
    pub lost_files: Vec<String>,
    /// OK | repairing | errors (empty = OK).
    pub health: String,
    pub dicts: Vec<String>,
    pub dicts_trained_ts: Option<i64>,
    pub dicts_attempt_ts: Option<i64>,
    pub dicts_attempt_small_files: u64,
    pub dicts_result: Option<String>,
    pub last_compaction_ts: Option<i64>,
    pub last_compaction_reclaimed_bytes: i64,
    /// Total bytes returned by idle-time deep recompression (all runs), chunks rewritten.
    pub recompressed_saved_bytes: u64,
    pub recompressed_chunks: u64,
    pub last_recompress_ts: Option<i64>,
    pub last_recompress_result: Option<String>,
}

impl MaintenanceState {
    pub fn path(store: &Path) -> PathBuf {
        store.join(MAINT_STATE_FILE)
    }

    /// Missing or unreadable state = defaults (maintenance simply runs again).
    pub fn load(store: &Path) -> Self {
        std::fs::read(Self::path(store)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, store: &Path) -> Result<()> {
        write_atomic(&Self::path(store), &serde_json::to_vec_pretty(self)?)
    }

    pub fn health(&self) -> &str {
        if self.health.is_empty() { HEALTH_OK } else { &self.health }
    }
}

/// Media-aware storage state (status.json `media`, `kraken disk status --json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaStatus {
    /// The JPEG XL option (disk.toml `jpeg_xl`).
    pub jpeg_xl: bool,
    /// idle | converting | restoring (the background job; paused while the disk is in use).
    pub job: String,
    /// Files named .jpg/.jpeg/.jpe/.jfif, of them stored as JPEG XL, and not yet converted
    /// (declined ones — libjxl refused them — are neither).
    pub jpeg_files: u64,
    pub jpeg_converted: u64,
    pub jpeg_pending: u64,
    /// Bytes saved by JPEG XL (original − JPEG XL size of the converted files).
    pub jpeg_saved_bytes: u64,
    /// Bytes saved on WAV/AIFF files (logical − stored; lossless PCM codec).
    pub audio_saved_bytes: u64,
}

/// `<store>/status.json`, written by the running server.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerStatus {
    pub pid: u32,
    /// running | stopping | stopped
    pub state: String,
    pub store: String,
    pub port: u16,
    pub started_at: i64,
    pub updated_at_ms: i64,
    /// Started with `--auto` (automatic maintenance).
    pub auto: bool,
    /// Configured profile: auto | max | balanced | eco.
    pub profile: String,
    /// Profile in effect now: max | balanced | eco (auto: balanced, eco on battery / heat).
    pub active_profile: String,
    /// Thread pool / QoS / cache / codec the engine runs with now (applied live): max | balanced | eco.
    pub base_profile: String,
    /// The configured profile could not be applied live: the server is restarting to apply it.
    /// False in normal operation.
    pub restart_needed: bool,
    /// Compression + dedup happen as data is written (every profile). Always true.
    pub realtime: bool,
    /// Written but not yet compressed/deduplicated (hot and copy-on-write overlay data): the
    /// work the real-time ingest is doing right now.
    pub ingest_backlog_files: u64,
    pub ingest_backlog_bytes: u64,
    /// Total bytes saved by idle-time deep recompression (== maintenance.recompressed_saved_bytes).
    pub recompressed_saved_bytes: u64,
    pub threads: usize,
    pub cache_bytes: u64,
    pub power: String,
    pub thermal: String,
    pub memory_pressure: String,
    /// Seconds since the last read, write or namespace operation on the volume.
    pub idle_s: f64,
    pub sealing: bool,
    pub compacting: bool,
    pub scrubbing: bool,
    pub training_dicts: bool,
    pub recompressing: bool,
    #[serde(flatten)]
    pub space: SpaceStats,
    pub maintenance: MaintenanceState,
    pub media: MediaStatus,
}

impl ServerStatus {
    pub fn path(store: &Path) -> PathBuf {
        store.join(STATUS_FILE)
    }

    pub fn load(store: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(Self::path(store)).ok()?).ok()
    }

    pub fn write(&self, store: &Path) -> Result<()> {
        write_atomic_nosync(&Self::path(store), &serde_json::to_vec_pretty(self)?)
    }

    pub fn age_s(&self) -> f64 {
        ((now_ms() - self.updated_at_ms) as f64 / 1000.0).max(0.0)
    }

    /// The process that wrote this file is alive and is a kraken-nfs.
    pub fn server_alive(&self) -> bool {
        self.pid != 0 && self.state != "stopped" && is_process_named(self.pid, "kraken-nfs")
    }

    /// Written by a live server of the store at `store` (not a reused pid of another server).
    pub fn server_alive_for(&self, store: &Path) -> bool {
        let same = Path::new(&self.store) == store || std::fs::canonicalize(&self.store).ok() == std::fs::canonicalize(store).ok();
        same && self.server_alive()
    }
}

/// `<config dir>/disk-state.json`, written by the supervisor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorState {
    pub pid: Option<u32>,
    pub started_at: Option<i64>,
    pub updated_at: i64,
    pub server_pid: Option<u32>,
    /// Profile the running server was started with or last told to apply (live).
    pub server_profile: Option<String>,
    pub mounted: bool,
    pub mount_spec: String,
    pub restarts: u64,
    pub last_restart: Option<String>,
    pub last_restart_reason: Option<String>,
    /// Legacy (servers that needed a restart for a new profile and deferred it while files
    /// were open). Profiles apply live now: never set, kept so older state files parse.
    pub restart_pending: Option<String>,
    pub restart_deferred_since: Option<i64>,
    pub last_error: Option<String>,
    /// Why the supervisor last exited (stopped | ejected | error: ...).
    pub exit_reason: Option<String>,
    /// Front-end of this supervisor: kext | nfs (absent: a version before front-ends = nfs).
    pub frontend: Option<String>,
    /// Why it serves NFS although the kext front-end was wanted.
    pub frontend_fallback: Option<String>,
}

impl SupervisorState {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&mut self, path: &Path) -> Result<()> {
        self.updated_at = now_secs();
        write_atomic_nosync(path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn supervisor_alive(&self) -> bool {
        self.pid.is_some_and(|p| p != std::process::id() && is_process_named(p, "kraken"))
    }
}

/// `kraken disk status --json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskStatus {
    /// A config file exists.
    pub configured: bool,
    pub config: String,
    pub label: String,
    /// The LaunchAgent plist is present (starts at login).
    pub installed: bool,
    /// launchd has the job loaded.
    pub agent_loaded: bool,
    pub mounted: bool,
    pub mountpoint: String,
    pub name: String,
    pub store: String,
    pub port: u16,
    /// Configured profile: auto | max | balanced | eco.
    pub profile: String,
    /// Profile in effect now (from the running server): max | balanced | eco.
    pub active_profile: Option<String>,
    /// The server could not apply a profile change live and is restarting to apply it (seconds).
    /// False in normal operation: profiles apply live.
    pub restart_pending: bool,
    /// Compression + dedup happen while data is written, in every profile. Always true.
    pub realtime: bool,
    /// Written but not yet compressed/deduplicated: what the real-time ingest is working on.
    pub ingest_backlog_files: u64,
    pub ingest_backlog_bytes: u64,
    /// Total bytes saved by idle-time deep recompression.
    pub recompressed_saved_bytes: u64,
    pub server_running: bool,
    pub server_pid: Option<u32>,
    pub supervisor_pid: Option<u32>,
    /// Front-end serving the mounted volume: kext | nfs (null while not mounted).
    pub frontend: Option<String>,
    /// Configured front-end: auto | kext | nfs.
    pub frontend_config: String,
    /// Why NFS serves although the kext front-end was wanted (set by the running supervisor).
    pub frontend_fallback: Option<String>,
    #[serde(flatten)]
    pub space: SpaceStats,
    pub last_scrub: Option<String>,
    pub last_scrub_ts: Option<i64>,
    pub last_scrub_result: Option<String>,
    /// OK | repairing | errors
    pub health: String,
    /// Where the numbers come from: server (status.json of the running server), store (opened
    /// directly, no server), stale (status.json of a server that is not running), none.
    pub source: String,
    pub status_age_s: Option<f64>,
    pub sealing: bool,
    pub compacting: bool,
    pub scrubbing: bool,
    pub recompressing: bool,
    pub media: MediaStatus,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// Small helpers

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn tmp_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.tmp-{}-{:?}", std::process::id(), std::thread::current().id()).replace(['(', ')'], ""))
}

/// temp + fsync + rename + directory fsync.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = tmp_path(path);
    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    if let Some(d) = path.parent().and_then(|d| std::fs::File::open(d).ok()) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// temp + rename (for files rewritten every few seconds whose loss costs nothing).
pub fn write_atomic_nosync(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = tmp_path(path);
    std::fs::write(&tmp, data).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Appends one JSON line `{"ts", "t", "pid", "event", ...fields}` to `<store>/maintenance.log`,
/// rotating it to `maintenance.log.1` beyond 4 MB. One `write(2)` per line (O_APPEND), so the
/// supervisor and the server can both append.
pub fn log_event(store: &Path, event: &str, fields: serde_json::Value) -> Result<()> {
    log_event_to(&store.join(MAINT_LOG_FILE), MAINT_LOG_ROTATE_BYTES, event, fields)
}

pub fn log_event_to(path: &Path, rotate_bytes: u64, event: &str, fields: serde_json::Value) -> Result<()> {
    let t = now_secs();
    let mut obj = serde_json::Map::new();
    obj.insert("ts".into(), iso8601(t).into());
    obj.insert("t".into(), t.into());
    obj.insert("pid".into(), std::process::id().into());
    obj.insert("event".into(), event.into());
    if let serde_json::Value::Object(m) = fields {
        obj.extend(m);
    }
    let mut line = serde_json::to_string(&obj)?;
    line.push('\n');
    if std::fs::metadata(path).is_ok_and(|m| m.len() > rotate_bytes) {
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        let _ = std::fs::rename(path, PathBuf::from(rotated));
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).with_context(|| format!("open {}", path.display()))?;
    f.write_all(line.as_bytes())?;
    Ok(())
}

pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe { libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

pub fn process_path(pid: u32) -> Option<PathBuf> {
    let mut buf = vec![0u8; 4096];
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr() as *mut _, buf.len() as u32) };
    (n > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..n as usize])))
}

/// Alive and its executable is called `name` (guards against pid reuse).
pub fn is_process_named(pid: u32, name: &str) -> bool {
    pid_alive(pid) && process_path(pid).is_some_and(|p| p.file_name().is_some_and(|f| f == name))
}

/// Runs a command with a deadline (output collected on a helper thread; killed on timeout).
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().with_context(|| format!("run {cmd:?}"))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => Ok(r?),
        Err(_) => {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            bail!("{cmd:?} timed out after {:.0}s", timeout.as_secs_f64())
        }
    }
}

pub fn port_listening(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(300)).is_ok()
}

// ---------------------------------------------------------------------------------------------
// Mounts

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub from: String,
    pub on: PathBuf,
    pub fstype: String,
    pub fsid: [i32; 2],
}

/// `fsid_t` is `{ int32_t val[2]; }` (its field is private in the libc crate).
fn fsid_val(f: &libc::fsid_t) -> [i32; 2] {
    unsafe { std::ptr::read(f as *const libc::fsid_t as *const [i32; 2]) }
}

fn cstr_field(buf: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The kernel mount table (`getmntinfo(MNT_NOWAIT)`: never contacts a file server).
pub fn mounts() -> Vec<MountEntry> {
    let mut p: *mut libc::statfs = std::ptr::null_mut();
    let n = unsafe { libc::getmntinfo(&mut p, libc::MNT_NOWAIT) };
    if n <= 0 || p.is_null() {
        return vec![];
    }
    let list = unsafe { std::slice::from_raw_parts(p, n as usize) };
    list.iter().map(|s| MountEntry { from: cstr_field(&s.f_mntfromname), on: PathBuf::from(cstr_field(&s.f_mntonname)), fstype: cstr_field(&s.f_fstypename), fsid: fsid_val(&s.f_fsid) }).collect()
}

/// `path` with its parent resolved (symlinks such as /tmp → /private/tmp) without touching
/// `path` itself, which may be a mount of an unresponsive server.
pub fn resolve_mountpoint(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent).map(|p| p.join(name)).unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    }
}

/// What is mounted exactly at `path`, if anything.
pub fn mount_at(path: &Path) -> Option<MountEntry> {
    let want = resolve_mountpoint(path);
    mounts().into_iter().rev().find(|m| m.on == want || m.on == path)
}

/// A loopback NFS mount at `path` (ours or a stale one of an earlier server).
pub fn nfs_mounted_at(path: &Path) -> bool {
    mount_at(path).is_some_and(|m| m.fstype == "nfs" && m.from.starts_with("127.0.0.1:"))
}

/// A krakenfs (kext front-end) mount at `path`.
pub fn kfs_mounted_at(path: &Path) -> bool {
    mount_at(path).is_some_and(|m| m.fstype == KFS_FSTYPE)
}

/// The front-end serving what is mounted at `path`, if it is one of ours.
pub fn serving_frontend(path: &Path) -> Option<Frontend> {
    match mount_at(path)? {
        m if m.fstype == KFS_FSTYPE => Some(Frontend::Kext),
        m if m.fstype == "nfs" && m.from.starts_with("127.0.0.1:") => Some(Frontend::Nfs),
        _ => None,
    }
}

/// The disk is mounted at `path` (either front-end).
pub fn disk_mounted_at(path: &Path) -> bool {
    serving_frontend(path).is_some()
}

pub fn mount_volume(cfg: &DiskConfig) -> Result<()> {
    let mnt = cfg.mountpoint_path()?;
    let out = output_with_timeout(
        Command::new("/sbin/mount_nfs").arg("-o").arg(mount_options(cfg.port)).arg(mount_spec(&cfg.name)).arg(&mnt),
        // Measured: a first mount_nfs right after a server restart occasionally hangs while an
        // immediate second one succeeds at once — retry quickly instead of waiting.
        Duration::from_secs(10),
    )?;
    ensure!(out.status.success(), "mount_nfs {}: {}{}", mnt.display(), String::from_utf8_lossy(&out.stderr).trim(), String::from_utf8_lossy(&out.stdout).trim());
    Ok(())
}

/// Runs `f` on a helper thread; None if it did not finish within `timeout` (the thread is left
/// behind: a call blocked in the kernel cannot be cancelled).
pub fn with_deadline<T: Send + 'static>(timeout: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).ok()
}

fn sys_unmount(mnt: &Path, flags: libc::c_int, timeout: Duration) -> Result<(), String> {
    let c = std::ffi::CString::new(mnt.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    match with_deadline(timeout, move || if unsafe { libc::unmount(c.as_ptr(), flags) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error().to_string()) }) {
        Some(r) => r,
        None => Err(format!("unmount(2) did not return within {:.0}s", timeout.as_secs_f64())),
    }
}

/// `unmount(2)` (retried for ~10 s while the volume is busy); with `force`, then `MNT_FORCE` and
/// `diskutil unmount force`. Every stage has a deadline and its failure is reported. Returns the
/// number of attempts and the first error seen (diagnostics for a slow unmount).
pub fn unmount_volume(mnt: &Path, force: bool) -> Result<(u32, Option<String>)> {
    let mut stages: Vec<String> = vec![];
    let t0 = Instant::now();
    let mut attempts = 0;
    let mut last = String::new();
    let mut first: Option<String> = None;
    while mount_at(mnt).is_some() {
        attempts += 1;
        match sys_unmount(mnt, 0, Duration::from_secs(15)) {
            Ok(()) => return Ok((attempts, first)),
            Err(e) => {
                if first.is_none() {
                    let open = open_files_on(mnt).unwrap_or_default();
                    first = Some(format!("{e}; open by user processes: {}", if open.is_empty() { "none".to_string() } else { open.iter().take(5).cloned().collect::<Vec<_>>().join(", ") }));
                }
                last = e;
            }
        }
        if t0.elapsed() > Duration::from_secs(10) {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if mount_at(mnt).is_none() {
        return Ok((attempts, first));
    }
    stages.push(format!("unmount x{attempts}: {last} (first: {})", first.clone().unwrap_or_default()));
    if force {
        match sys_unmount(mnt, libc::MNT_FORCE, Duration::from_secs(15)) {
            Ok(()) => return Ok((attempts + 1, first)),
            Err(_) if mount_at(mnt).is_none() => return Ok((attempts + 1, first)),
            Err(e) => stages.push(format!("unmount MNT_FORCE: {e}")),
        }
        match output_with_timeout(Command::new("/usr/sbin/diskutil").args(["unmount", "force"]).arg(mnt), Duration::from_secs(20)) {
            _ if mount_at(mnt).is_none() => return Ok((attempts + 2, first)),
            Ok(o) => stages.push(format!("diskutil unmount force: {}{}", String::from_utf8_lossy(&o.stderr).trim(), String::from_utf8_lossy(&o.stdout).trim())),
            Err(e) => stages.push(format!("diskutil unmount force: {e:#}")),
        }
    }
    bail!("unmount {}: {}", mnt.display(), stages.join("; "))
}

#[cfg(test)]
mod tests {
    #[test]
    fn libproc_struct_layout_matches_the_sdk() {
        // Measured with the macOS SDK: sizeof(struct vnode_fdinfowithpath) = 1200,
        // offsetof(pvip) = 24, sizeof(struct proc_vnodepathinfo) = 2352.
        assert_eq!(std::mem::size_of::<super::VnodeFdInfoWithPath>(), 1200);
        assert_eq!(std::mem::offset_of!(super::VnodeFdInfoWithPath, pvip), 24);
        assert_eq!(std::mem::size_of::<libc::proc_vnodepathinfo>(), 2352);
        assert_eq!(std::mem::size_of::<libc::fsid_t>(), 8);
    }
}

#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

/// `struct vnode_fdinfowithpath` (sys/proc_info.h; 1200 bytes).
#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

fn vip_path(p: &libc::vnode_info_path) -> String {
    let bytes: Vec<u8> = p.vip_path.iter().flatten().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn proc_label(pid: i32) -> String {
    let mut buf = [0u8; 256];
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr() as *mut _, buf.len() as u32) };
    format!("{}[{pid}]", if n > 0 { String::from_utf8_lossy(&buf[..n as usize]).into_owned() } else { "?".into() })
}

/// Processes with a file or working directory on the volume mounted at `mnt`, as
/// "command[pid]: path". Uses libproc (the fsid of every vnode a process holds) — never the file
/// system itself; like `lsof` without root it sees the user's own processes only.
/// Processes that run a program from under `dir`, have a file open there, or have their working
/// directory there, as "command[pid]: path" (libproc; the user's own processes, like `lsof`).
pub fn processes_using(dir: &Path) -> Result<Vec<String>> {
    let prefix = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let inside = |p: &str| {
        let p = Path::new(p);
        p.starts_with(&prefix) || p.starts_with(dir)
    };
    let me = std::process::id() as i32;
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    ensure!(n > 0, "proc_listallpids: {}", std::io::Error::last_os_error());
    let mut pids = vec![0i32; n as usize * 2 + 64];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut _, (pids.len() * std::mem::size_of::<i32>()) as i32) };
    ensure!(n > 0, "proc_listallpids: {}", std::io::Error::last_os_error());
    pids.truncate(n as usize);
    let mut found = vec![];
    for pid in pids.into_iter().filter(|&p| p > 0 && p != me) {
        let mut buf = [0u8; 4096];
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut _, buf.len() as u32) };
        if len > 0 {
            let exe = String::from_utf8_lossy(&buf[..len as usize]).into_owned();
            if inside(&exe) {
                found.push(format!("{}: runs {exe}", proc_label(pid)));
                continue;
            }
        }
        let size = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if size > 0 {
            let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(size as usize / std::mem::size_of::<libc::proc_fdinfo>() + 16);
            let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr() as *mut _, (fds.capacity() * std::mem::size_of::<libc::proc_fdinfo>()) as i32) };
            if got > 0 {
                unsafe { fds.set_len(got as usize / std::mem::size_of::<libc::proc_fdinfo>()) };
                for fd in fds.iter().filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
                    let mut vi: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
                    let sz = std::mem::size_of::<VnodeFdInfoWithPath>() as i32;
                    let r = unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, &mut vi as *mut _ as *mut _, sz) };
                    if r == sz && inside(&vip_path(&vi.pvip)) {
                        found.push(format!("{}: {}", proc_label(pid), vip_path(&vi.pvip)));
                        break;
                    }
                }
            }
        }
        let mut cwd: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
        if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut cwd as *mut _ as *mut _, sz) } == sz && inside(&vip_path(&cwd.pvi_cdir)) {
            found.push(format!("{} cwd: {}", proc_label(pid), vip_path(&cwd.pvi_cdir)));
        }
    }
    Ok(found)
}

pub fn open_files_on(mnt: &Path) -> Result<Vec<String>> {
    let Some(m) = mount_at(mnt) else { return Ok(vec![]) };
    let me = std::process::id() as i32;
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    ensure!(n > 0, "proc_listallpids: {}", std::io::Error::last_os_error());
    let mut pids = vec![0i32; n as usize * 2 + 64];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut _, (pids.len() * std::mem::size_of::<i32>()) as i32) };
    ensure!(n > 0, "proc_listallpids: {}", std::io::Error::last_os_error());
    pids.truncate(n as usize);
    let mut found = vec![];
    for pid in pids.into_iter().filter(|&p| p > 0 && p != me) {
        let size = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if size > 0 {
            let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(size as usize / std::mem::size_of::<libc::proc_fdinfo>() + 16);
            let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr() as *mut _, (fds.capacity() * std::mem::size_of::<libc::proc_fdinfo>()) as i32) };
            if got > 0 {
                unsafe { fds.set_len(got as usize / std::mem::size_of::<libc::proc_fdinfo>()) };
                for fd in fds.iter().filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
                    let mut vi: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
                    let sz = std::mem::size_of::<VnodeFdInfoWithPath>() as i32;
                    let r = unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, &mut vi as *mut _ as *mut _, sz) };
                    if r == sz && fsid_val(&vi.pvip.vip_vi.vi_fsid) == m.fsid {
                        found.push(format!("{}: {}", proc_label(pid), vip_path(&vi.pvip)));
                    }
                }
            }
        }
        let mut cwd: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
        if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut cwd as *mut _ as *mut _, sz) } == sz {
            for (what, v) in [("cwd", &cwd.pvi_cdir), ("root", &cwd.pvi_rdir)] {
                if fsid_val(&v.vip_vi.vi_fsid) == m.fsid {
                    found.push(format!("{} {what}: {}", proc_label(pid), vip_path(v)));
                }
            }
        }
    }
    Ok(found)
}

// ---------------------------------------------------------------------------------------------
// Binaries and LaunchAgent

/// `KRAKEN_NFS_BIN`, else `kraken-nfs` next to `exe`, else the development layout
/// (`core/target/<profile>/kraken` → `nfs/target/<profile>/kraken-nfs`).
pub fn locate_nfs_bin(exe: &Path) -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("KRAKEN_NFS_BIN").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        ensure!(p.is_file(), "KRAKEN_NFS_BIN={} is not a file", p.display());
        return Ok(p);
    }
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let dir = exe.parent().context("executable has no directory")?;
    let next = dir.join("kraken-nfs");
    if next.is_file() {
        return Ok(next);
    }
    if let (Some(profile), Some(target)) = (dir.file_name(), dir.parent()) {
        if let Some(root) = target.parent().and_then(|core| core.parent()) {
            let dev = root.join("nfs/target").join(profile).join("kraken-nfs");
            if dev.is_file() {
                return Ok(dev);
            }
        }
    }
    bail!("kraken-nfs not found next to {} (set KRAKEN_NFS_BIN or build nfs/)", exe.display())
}

pub fn plist_path(label: &str) -> Result<PathBuf> {
    service::plist_path(label)
}

pub fn render_plist(label: &str, program: &Path, config: &Path, log: &Path) -> String {
    let x = |s: &str| service::xml_escape(s);
    let args = [program.to_string_lossy().into_owned(), "--config".into(), config.to_string_lossy().into_owned(), "disk".into(), "serve".into()];
    let args: String = args.iter().map(|a| format!("\t\t<string>{}</string>\n", x(a))).collect();
    let log = x(&log.to_string_lossy());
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
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>5</integer>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>ExitTimeOut</key>
	<integer>120</integer>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        label = x(label)
    )
}

fn copy_binary(src: &Path, dest: &Path) -> Result<()> {
    let src = std::fs::canonicalize(src).with_context(|| format!("locate {}", src.display()))?;
    if std::fs::canonicalize(dest).ok().as_deref() == Some(src.as_path()) {
        return Ok(());
    }
    let dir = dest.parent().context("destination has no directory")?;
    create_dirs(dir)?;
    let tmp = dir.join(format!(".{}.tmp-{}", dest.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    std::fs::copy(&src, &tmp).with_context(|| format!("copy {} -> {}", src.display(), tmp.display()))?;
    std::fs::rename(&tmp, dest)?; // never overwrite a binary a running process has mapped
    Ok(())
}

/// Copies `kraken` (`exe`) and `kraken-nfs` into `bin/<label>/`; returns the agent's program.
pub fn install_binaries(paths: &DiskPaths, label: &str, exe: &Path) -> Result<PathBuf> {
    let dir = paths.agent_bin_dir(label);
    let nfs = locate_nfs_bin(exe)?;
    copy_binary(&nfs, &dir.join("kraken-nfs"))?;
    let program = dir.join("kraken");
    copy_binary(exe, &program)?;
    Ok(program)
}

fn write_plist_and_bootstrap(paths: &DiskPaths, label: &str, program: &Path) -> Result<PathBuf> {
    let plist = plist_path(label)?;
    if let Some(d) = paths.log.parent() {
        create_dirs(d)?;
    }
    let config = std::fs::canonicalize(&paths.config).with_context(|| format!("config {}", paths.config.display()))?;
    let body = render_plist(label, program, &config, &paths.log);
    create_dirs(plist.parent().context("plist has no directory")?)?;
    let tmp = plist.with_extension(format!("plist.tmp-{}", std::process::id()));
    std::fs::write(&tmp, body)?;
    if let Ok(o) = Command::new("/usr/bin/plutil").arg("-lint").arg(&tmp).output() {
        if !o.status.success() {
            let _ = std::fs::remove_file(&tmp);
            bail!("generated plist is invalid: {}", String::from_utf8_lossy(&o.stdout));
        }
    }
    std::fs::rename(&tmp, &plist)?;
    service::launchctl(&["bootstrap", &service::gui_domain(), &plist.to_string_lossy()])?;
    ensure!(service::launchctl_print(label).is_some(), "launchctl bootstrap succeeded but {label} is not loaded");
    Ok(plist)
}

fn log_tail(path: &Path, lines: usize) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let v: Vec<&str> = text.lines().collect();
    v[v.len().saturating_sub(lines)..].join("\n")
}

/// Waits until the supervisor reports the volume mounted and the mount table agrees.
pub fn wait_mounted(paths: &DiskPaths, cfg: &DiskConfig, timeout: Duration) -> Result<()> {
    let mnt = cfg.mountpoint_path()?;
    let t0 = Instant::now();
    loop {
        let st = SupervisorState::load(&paths.state);
        if st.mounted && st.pid.is_some_and(pid_alive) && disk_mounted_at(&mnt) {
            return Ok(());
        }
        if t0.elapsed() > timeout {
            bail!("{} was not mounted within {:.0}s{}; log {}:\n{}", mnt.display(), timeout.as_secs_f64(),
                st.last_error.map(|e| format!(" (last error: {e})")).unwrap_or_default(), paths.log.display(), log_tail(&paths.log, 15));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------------------------------
// Commands

#[derive(Debug, Clone, Default)]
pub struct SetupOptions {
    pub store: Option<PathBuf>,
    pub mountpoint: Option<PathBuf>,
    pub name: Option<String>,
    pub profile: Option<String>,
    pub port: Option<u16>,
}

pub struct SetupReport {
    pub config: DiskConfig,
    pub created_store: bool,
    pub replaced_agent: bool,
    pub plist: PathBuf,
    pub program: PathBuf,
}

/// Engine settings for short administrative opens (create, status): small cache, 2 threads.
pub fn light_settings() -> crate::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    s.threads = 2;
    s
}

fn abs(p: &Path) -> Result<String> {
    let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir()?.join(p) };
    Ok(p.to_string_lossy().into_owned())
}

/// The config `setup` would write: `opts` over the existing config (or the defaults).
pub fn merge_setup(existing: Option<&DiskConfig>, opts: &SetupOptions) -> Result<DiskConfig> {
    let mut cfg = existing.cloned().map_or_else(DiskConfig::defaults, Ok)?;
    if let Some(n) = &opts.name {
        // A new disk is mounted at ~/<name>. An existing one keeps its path when renamed: every
        // link into it (Free Up Space, Create Link) holds that path, and Finder shows the
        // volume's name anyway (kext front-end).
        cfg.name = n.clone();
        if opts.mountpoint.is_none() && existing.is_none() {
            cfg.mountpoint = home_dir()?.join(n).to_string_lossy().into_owned();
        }
    }
    if let Some(s) = &opts.store {
        cfg.store = abs(s)?;
    }
    if let Some(m) = &opts.mountpoint {
        cfg.mountpoint = abs(m)?;
    }
    if let Some(p) = &opts.profile {
        cfg.profile = DiskProfile::parse(p)?.as_str().into();
    }
    if let Some(p) = opts.port {
        cfg.port = p;
    }
    cfg.validate()?;
    Ok(cfg)
}

/// Merges options over an existing config (or the defaults), prepares store and mountpoint,
/// installs the binaries and the LaunchAgent, and waits for the volume to be mounted.
/// `progress` receives a short stage name before each step (the CLI prints `progress: <stage>`).
pub fn setup(paths: &DiskPaths, label: &str, opts: &SetupOptions, exe: &Path, wait: Duration, progress: &dyn Fn(&str)) -> Result<SetupReport> {
    ensure!(unsafe { libc::geteuid() } != 0, "set up Kraken Disk as your own user, without sudo");
    service::validate_label(label)?;
    progress("checking configuration");
    let existing = if paths.config.exists() { Some(DiskConfig::load(&paths.config)?) } else { None };
    let cfg = merge_setup(existing.as_ref(), opts)?;
    let (store, mnt) = (cfg.store_path()?, cfg.mountpoint_path()?);
    if mnt.starts_with("/Volumes") && unsafe { libc::geteuid() } != 0 {
        eprintln!("note: mounting under /Volumes normally needs root; ~/{} is user-mountable", cfg.name);
    }

    // Stop a running instance first: frees the store lock, the port and the mountpoint (the old
    // supervisor unmounts it and removes the empty folder; a rename leaves no stale mount).
    progress("stopping the running disk");
    let replaced_agent = service::bootout_and_wait(label)?;
    let old_mnt = existing.as_ref().and_then(|c| c.mountpoint_path().ok());
    for m in old_mnt.iter().chain(std::iter::once(&mnt)) {
        if disk_mounted_at(m) {
            unmount_volume(m, true).with_context(|| format!("unmount stale volume at {}", m.display()))?;
        }
    }
    if let Some(old) = old_mnt.as_ref().filter(|o| **o != mnt) {
        remove_bare_mountpoint(old);
    }
    if let Some(m) = mount_at(&mnt) {
        bail!("{} is already a mount point ({} from {}); choose another mountpoint", mnt.display(), m.fstype, m.from);
    }
    if mnt.is_dir() && std::fs::read_dir(&mnt)?.next().is_some() {
        bail!("mountpoint {} is a non-empty directory (mounting would hide its contents)", mnt.display());
    }
    ensure!(!mnt.exists() || mnt.is_dir(), "mountpoint {} exists and is not a directory", mnt.display());

    progress("preparing the store");
    let created_store = if store.join("kraken.redb").exists() {
        false
    } else {
        if store.is_dir() && std::fs::read_dir(&store)?.next().is_some() {
            bail!("{} exists, is not empty and is not a Kraken store", store.display());
        }
        create_dirs(store.parent().context("store path has no parent")?)?;
        drop(Store::create(&store, light_settings()).with_context(|| format!("create store at {}", store.display()))?);
        true
    };
    if port_listening(cfg.port) {
        bail!("port {} on 127.0.0.1 is already in use by another program; pass --port", cfg.port);
    }
    progress("writing the configuration");
    cfg.save(&paths.config)?;
    progress("installing binaries");
    let program = install_binaries(paths, label, exe)?;
    progress("starting the agent");
    let plist = write_plist_and_bootstrap(paths, label, &program)?;
    progress("waiting for the volume");
    wait_mounted(paths, &cfg, wait)?;
    progress("mounted");
    Ok(SetupReport { config: cfg, created_store, replaced_agent, plist, program })
}

/// Loads the agent again after `stop` (or after the volume was ejected).
pub fn start(paths: &DiskPaths, label: &str, exe: &Path, wait: Duration, progress: &dyn Fn(&str)) -> Result<String> {
    progress("checking configuration");
    let cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let sup = SupervisorState::load(&paths.state);
    let mnt = cfg.mountpoint_path()?;
    if service::launchctl_print(label).is_some() {
        if sup.supervisor_alive() && disk_mounted_at(&mnt) {
            return Ok(format!("already running: {} mounted at {}", cfg.name, mnt.display()));
        }
        progress("starting the agent");
        service::launchctl(&["kickstart", &format!("{}/{label}", service::gui_domain())])?;
    } else {
        progress("starting the agent");
        let program = paths.agent_bin_dir(label).join("kraken");
        let program = if program.is_file() && paths.agent_bin_dir(label).join("kraken-nfs").is_file() { program } else { install_binaries(paths, label, exe)? };
        write_plist_and_bootstrap(paths, label, &program)?;
    }
    progress("waiting for the volume");
    wait_mounted(paths, &cfg, wait)?;
    progress("mounted");
    Ok(format!("started: {} mounted at {}", cfg.name, mnt.display()))
}

/// Update of an installed disk (what the installer runs): refreshes the agent's binary copies
/// from `exe` (atomic renames, so running processes keep the old ones) and restarts the agent only
/// when nothing on the volume is open — an update never pulls files out from under a program;
/// otherwise the new binaries start with the next login or `disk start`. A stopped disk stays
/// stopped. A volume served by the kext front-end cannot be handed over (its mount ends with its
/// server): the disk is stopped and started, which `force` allows while files on it are open.
pub fn upgrade(paths: &DiskPaths, label: &str, exe: &Path, wait: Duration, force: bool, progress: &dyn Fn(&str)) -> Result<String> {
    service::validate_label(label)?;
    progress("checking configuration");
    let cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let mnt = cfg.mountpoint_path()?;
    progress("installing binaries");
    let program = install_binaries(paths, label, exe)?;
    if !plist_path(label)?.exists() {
        return Ok(format!("updated {}: the disk is stopped and stays stopped until `kraken disk start`", cfg.name));
    }
    if kfs_mounted_at(&mnt) {
        refuse_if_busy(&mnt, force, "updating the kext front-end restarts the volume", "the new version starts with the next login or `kraken disk start`; `kraken disk upgrade --force` restarts now")?;
        progress("restarting the disk");
        stop(paths, label)?;
        let started = start(paths, label, exe, wait, progress)?;
        return Ok(format!("updated {}: {started}", cfg.name));
    }
    // Hand over without unmounting. An unmount (or `launchctl bootout`, whose SIGTERM makes the
    // supervisor unmount) by the LaunchAgent is a TCC "Network Volumes" access: for our ad-hoc
    // signed binaries — every build a new identity — macOS prompts and the call hangs until the
    // prompt times out (measured 2026-09-25: tccd AUTHREQ_PROMPTING
    // kTCCServiceSystemPolicyNetworkVolumes; `disk stop` 50 s under launchd, 0.5 s for the same
    // supervisor run from a shell). SIGUSR1: the supervisor stops its server and exits
    // unsuccessfully, launchd restarts the job from the replaced binaries, the new supervisor
    // keeps the mount. A supervisor built before SIGUSR1 existed dies of it (unsuccessful too);
    // the new one stops its orphaned server as stale.
    let sup = SupervisorState::load(&paths.state);
    let old_server = ServerStatus::load(&cfg.store_path()?).filter(|s| s.server_alive_for(&cfg.store_path().unwrap_or_default())).map(|s| s.pid);
    match sup.pid.filter(|_| sup.supervisor_alive()) {
        Some(pid) => {
            progress("handing over to the new version");
            ensure!(unsafe { libc::kill(pid as i32, libc::SIGUSR1) } == 0, "signal supervisor {pid}: {}", std::io::Error::last_os_error());
            let store = cfg.store_path()?;
            let t0 = Instant::now();
            loop {
                let now = SupervisorState::load(&paths.state);
                let new_sup = now.pid.is_some_and(|p| p != pid) && now.supervisor_alive();
                let server = ServerStatus::load(&store).filter(|s| s.server_alive_for(&store) && Some(s.pid) != old_server);
                if new_sup && server.is_some() && nfs_mounted_at(&mnt) {
                    break;
                }
                ensure!(t0.elapsed() < wait, "the new version did not take over within {:.0}s (see {})", wait.as_secs_f64(), paths.log.display());
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        None => {
            progress("restarting the disk");
            if service::launchctl_print(label).is_some() {
                service::launchctl(&["kickstart", &format!("{}/{label}", service::gui_domain())])?;
            } else {
                write_plist_and_bootstrap(paths, label, &program)?;
            }
            wait_mounted(paths, &cfg, wait)?;
        }
    }
    progress("mounted");
    Ok(format!("updated {}: new version running, mounted at {}", cfg.name, mnt.display()))
}

/// Err unless nothing on the volume at `mnt` is in use (or `force`): "<what>: in use by ...; <hint>".
/// A kext volume is looked at by path (`processes_using`: also programs running from it); an NFS
/// volume only by fsid (`open_files_on`: resolving a path inside it may wait on a TCC prompt).
fn refuse_if_busy(mnt: &Path, force: bool, what: &str, hint: &str) -> Result<()> {
    let busy = if kfs_mounted_at(mnt) { processes_using(mnt)? } else { open_files_on(mnt)? };
    ensure!(force || busy.is_empty(), "{what}, and {} is in use by: {}; {hint}", mnt.display(), busy.iter().take(8).cloned().collect::<Vec<_>>().join(", "));
    Ok(())
}

/// Unloads the agent (the supervisor unmounts and stops the server cleanly) and removes the
/// plist, so the volume stays stopped across logins until `start`. With the kext front-end the
/// server unmounts the volume itself on the supervisor's SIGTERM; programs keeping it busy are
/// reported.
pub fn stop(paths: &DiskPaths, label: &str) -> Result<String> {
    service::validate_label(label)?;
    // Unmount from THIS process (the user's Terminal, the Kraken app, the uninstaller) before
    // the agent is unloaded: done by the LaunchAgent itself, the unmount waits on a TCC prompt
    // for its ad-hoc identity (see `upgrade`). The supervisor then sees an eject and stops its
    // server; if this unmount fails (busy), the supervisor still unmounts on SIGTERM.
    if let Some(m) = DiskConfig::load(&paths.config).ok().and_then(|c| c.mountpoint_path().ok()).filter(|m| nfs_mounted_at(m)) {
        let _ = sys_unmount(&m, 0, Duration::from_secs(10));
    }
    let kext = DiskConfig::load(&paths.config).ok().and_then(|c| c.mountpoint_path().ok()).filter(|m| kfs_mounted_at(m));
    let busy = kext.as_ref().and_then(|m| processes_using(m).ok()).unwrap_or_default();
    let was_loaded = service::bootout_and_wait(label)?;
    let plist = plist_path(label)?;
    let removed = std::fs::remove_file(&plist).is_ok();
    let mnt = DiskConfig::load(&paths.config).ok().and_then(|c| c.mountpoint_path().ok());
    let still = mnt.as_ref().is_some_and(|m| if kext.is_some() { disk_mounted_at(m) } else { nfs_mounted_at(m) });
    let busy = if busy.is_empty() { String::new() } else { format!(" (in use by: {})", busy.iter().take(8).cloned().collect::<Vec<_>>().join(", ")) };
    Ok(format!("{label}: {}{}{}", if was_loaded { "stopped" } else { "was not running" }, if removed { ", will not start at login" } else { "" },
        if still { format!("; WARNING: {} is still mounted{busy}", mnt.unwrap().display()) } else { String::new() }))
}

/// Renames the disk: the name Finder shows. The mountpoint path stays as it is, so links into
/// the disk (Free Up Space, Create Link) keep working. Served by the kext, the mounted volume is
/// renamed at once (setattrlist ATTR_VOL_NAME, as Finder does); over NFS Finder shows the
/// mountpoint folder's name, the new name is used from the next start.
pub fn rename(paths: &DiskPaths, name: &str) -> Result<String> {
    validate_name(name)?;
    let mut cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let mnt = cfg.mountpoint_path()?;
    let old = std::mem::replace(&mut cfg.name, name.to_string());
    cfg.save(&paths.config)?;
    let sup = SupervisorState::load(&paths.state);
    if let Some(pid) = sup.pid.filter(|_| sup.supervisor_alive()) {
        unsafe { libc::kill(pid as i32, libc::SIGHUP) };
    }
    if kfs_mounted_at(&mnt) {
        set_volume_name(&mnt, name).with_context(|| format!("rename the mounted volume at {}", mnt.display()))?;
        return Ok(format!("renamed {old:?} to {name:?}; the disk stays at {}", mnt.display()));
    }
    Ok(format!("renamed {old:?} to {name:?} (shown from the next start; over NFS Finder shows the folder name {:?}); the disk stays at {}",
        mnt.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), mnt.display()))
}

/// setattrlist(ATTR_VOL_NAME) on a mounted volume's root.
fn set_volume_name(root: &Path, name: &str) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_VOL_INFO: u32 = 0x8000_0000;
    const ATTR_VOL_NAME: u32 = 0x0000_2000;
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = ATTR_BIT_MAP_COUNT;
    al.volattr = ATTR_VOL_INFO | ATTR_VOL_NAME;
    // attrreference_t { attr_dataoffset: i32 (from itself), attr_length: u32 } + name + NUL
    let mut buf = Vec::with_capacity(8 + name.len() + 1);
    buf.extend_from_slice(&8i32.to_ne_bytes());
    buf.extend_from_slice(&((name.len() + 1) as u32).to_ne_bytes());
    buf.extend_from_slice(name.as_bytes());
    buf.push(0);
    // The kernel refuses (EINVAL) a buffer that ends exactly with the name (measured: it needs
    // bufferSize > offset + length); one spare byte, rounded up to 4.
    buf.resize((buf.len() + 1).next_multiple_of(4), 0);
    let c = std::ffi::CString::new(root.as_os_str().as_bytes())?;
    let r = unsafe { libc::setattrlist(c.as_ptr(), &mut al as *mut _ as *mut libc::c_void, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
    ensure!(r == 0, "setattrlist: {}", std::io::Error::last_os_error());
    Ok(())
}

/// Removes the (read-only, see `seal_mountpoint`) mountpoint folder if nothing is mounted there
/// and it is empty. Best effort.
pub fn remove_bare_mountpoint(m: &Path) {
    if mount_at(m).is_some() {
        return;
    }
    let dir = m.to_path_buf();
    let _ = with_deadline(Duration::from_secs(3), move || {
        if std::fs::read_dir(&dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
            let _ = std::fs::remove_dir(&dir);
        }
    });
}

/// Err while programs use files on the mounted disk ("in use by: …"); Ok when it is idle or not
/// mounted. The same check `upgrade` makes before a kext-mode restart.
pub fn ensure_idle(paths: &DiskPaths) -> Result<()> {
    let Some(mnt) = DiskConfig::load(&paths.config).ok().and_then(|c| c.mountpoint_path().ok()) else { return Ok(()) };
    if mount_at(&mnt).is_none() {
        return Ok(());
    }
    refuse_if_busy(&mnt, false, "not stopping the disk", "quit those programs and try again")
}

/// Removes the LaunchAgent and the binary copies. Config, store and logs stay.
pub fn uninstall(paths: &DiskPaths, label: &str) -> Result<String> {
    ensure!(unsafe { libc::geteuid() } != 0, "uninstall as your own user, without sudo");
    let msg = stop(paths, label)?;
    if let Some(m) = DiskConfig::load(&paths.config).ok().and_then(|c| c.mountpoint_path().ok()) {
        remove_bare_mountpoint(&m);
    }
    let dir = paths.agent_bin_dir(label);
    let removed_bin = dir.exists();
    if removed_bin {
        std::fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
        let _ = std::fs::remove_dir(&paths.bin_dir);
    }
    let plist = plist_path(label)?;
    ensure!(!plist.exists() && service::launchctl_print(label).is_none(), "{label} is still installed");
    Ok(format!("{msg}; uninstalled (plist {}, binaries {}); kept config {} and the store", plist.display(), if removed_bin { "removed" } else { "not present" }, paths.config.display()))
}

/// Updates the config and tells a running supervisor (SIGHUP).
pub fn set_profile(paths: &DiskPaths, profile: DiskProfile) -> Result<String> {
    let old = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let cfg = set_profile_in_config(&paths.config, profile)?;
    let sup = SupervisorState::load(&paths.state);
    if !sup.supervisor_alive() {
        return Ok(format!("profile {} -> {} (disk not running; applies at next start)", old.profile, cfg.profile));
    }
    let pid = sup.pid.unwrap();
    ensure!(unsafe { libc::kill(pid as i32, libc::SIGHUP) } == 0, "signal supervisor {pid}: {}", std::io::Error::last_os_error());
    Ok(format!("profile {} -> {} (sent to running disk, supervisor pid {pid}): applied live, no restart", old.profile, cfg.profile))
}

/// Sets the front-end in the config. A running disk served by another front-end than the new
/// setting resolves to is stopped and started again at the same mountpoint (links into it keep
/// working); refused while files on it are open unless `force`.
pub fn set_frontend(paths: &DiskPaths, label: &str, frontend: Frontend, exe: &Path, wait: Duration, force: bool, progress: &dyn Fn(&str)) -> Result<String> {
    service::validate_label(label)?;
    let mut cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let old = cfg.frontend.clone();
    let mnt = cfg.mountpoint_path()?;
    let (want, why) = frontend.resolve();
    let why = why.map(|w| format!("; {w}")).unwrap_or_default();
    let serving = serving_frontend(&mnt).filter(|_| SupervisorState::load(&paths.state).supervisor_alive());
    let Some(serving) = serving else {
        cfg.frontend = frontend.as_str().into();
        cfg.save(&paths.config)?;
        return Ok(format!("front-end {old} -> {} (disk not running; {} at next start{why})", cfg.frontend, want.as_str()));
    };
    if serving == want {
        cfg.frontend = frontend.as_str().into();
        cfg.save(&paths.config)?;
        return Ok(format!("front-end {old} -> {}: already served by {}{why}", cfg.frontend, want.as_str()));
    }
    refuse_if_busy(&mnt, force, &format!("switching from {} to {} remounts the volume", serving.as_str(), want.as_str()), "close them, or pass --force")?;
    cfg.frontend = frontend.as_str().into();
    cfg.save(&paths.config)?;
    progress("stopping the disk");
    stop(paths, label)?;
    start(paths, label, exe, wait, progress)?;
    let now = serving_frontend(&mnt).map_or("-", |f| f.as_str());
    Ok(format!("front-end {old} -> {}: remounted at {} (served by {now}{why})", cfg.frontend, mnt.display()))
}

/// Options `kraken disk set-option` knows: (CLI name, disk.toml / control-socket name); also
/// `kext-<feature>` for every `KEXT_FEATURES` entry.
pub const OPTIONS: &[(&str, &str)] = &[("jpeg-xl", "jpeg_xl")];

/// `kraken disk set-option kext-<feature> on|off`: edits disk.toml `kext_features`. The kext takes
/// mount options only at mount time, so a running disk keeps what it has until it is mounted
/// again (`kraken disk stop --if-idle` + `kraken disk start`, a restart, a login).
fn set_kext_feature(paths: &DiskPaths, feature: &str, on: bool) -> Result<String> {
    let mut cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let old = effective_kext_features(&cfg.kext_features).iter().any(|f| f == feature);
    let neg = format!("no-{feature}");
    cfg.kext_features.retain(|f| *f != feature && *f != neg);
    match (KEXT_BUILTIN.contains(&feature), on) {
        (true, false) => cfg.kext_features.push(neg),
        (false, true) => cfg.kext_features.push(feature.to_string()),
        _ => {}
    }
    cfg.kext_features.sort_by_key(|f| KEXT_FEATURES.iter().position(|k| k.0 == f.trim_start_matches("no-")));
    cfg.save(&paths.config)?;
    let state = |b: bool| if b { "on" } else { "off" };
    Ok(format!("kext-{feature} {} -> {} (takes effect when the disk is next mounted)", state(old), state(on)))
}

/// `kraken disk set-option NAME on|off`: writes the config, then tells a running server over its
/// control socket (`{"cmd":"set_option","name":"jpeg_xl","value":true}`), which applies it live
/// (JPEG XL on: existing JPEGs are converted in the background; off: restored).
pub fn set_option(paths: &DiskPaths, name: &str, value: &str) -> Result<String> {
    let on = |v: &str| match v.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        v => Err(anyhow::anyhow!("{name}: expected on or off, got {v}")),
    };
    if let Some(f) = name.strip_prefix("kext-").and_then(|f| KEXT_FEATURES.iter().find(|k| k.0 == f)) {
        return set_kext_feature(paths, f.0, on(value)?);
    }
    let key = OPTIONS.iter().find(|(cli, key)| *cli == name || *key == name).map(|o| o.1).with_context(|| format!("unknown option {name} (known: {})", OPTIONS.iter().map(|o| o.0.to_string()).chain(KEXT_FEATURES.iter().map(|k| format!("kext-{}", k.0))).collect::<Vec<_>>().join(", ")))?;
    let on = match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => true,
        "off" | "false" | "no" | "0" => false,
        v => bail!("{name}: expected on or off, got {v}"),
    };
    let mut cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let old = cfg.jpeg_xl;
    cfg.jpeg_xl = on;
    cfg.save(&paths.config)?;
    let state = |b: bool| if b { "on" } else { "off" };
    let store = cfg.store_path()?;
    match send_control(&store, &serde_json::json!({"cmd": "set_option", "name": key, "value": on})) {
        Ok(_) => Ok(format!("{name} {} -> {} (applied live by the running disk{})", state(old), state(on), if on { ": JPEGs are converted in the background while the disk is idle" } else { ": converted JPEGs are restored in the background" })),
        Err(e) if ServerStatus::load(&store).is_some_and(|s| s.server_alive_for(&store)) => Err(e.context(format!("{name} saved in {}, but the running server did not take it", paths.config.display()))),
        Err(_) => Ok(format!("{name} {} -> {} (disk not running; applies at next start)", state(old), state(on))),
    }
}

/// One request on the server's control socket; returns its JSON reply (errors as Err).
pub fn send_control(store: &Path, req: &serde_json::Value) -> Result<serde_json::Value> {
    let mut s = std::os::unix::net::UnixStream::connect(control_socket_path(store)).with_context(|| format!("connect {}", control_socket_path(store).display()))?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.write_all(format!("{req}\n").as_bytes())?;
    let mut reply = String::new();
    s.read_to_string(&mut reply)?;
    let v: serde_json::Value = serde_json::from_str(reply.trim()).context("reply from kraken-nfs")?;
    if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        bail!("{e}");
    }
    Ok(v)
}

/// Collects the status without disturbing a running server.
pub fn status(paths: &DiskPaths, label: &str) -> Result<DiskStatus> {
    let mut st = DiskStatus {
        config: paths.config.to_string_lossy().into_owned(),
        label: label.into(),
        installed: plist_path(label).is_ok_and(|p| p.exists()),
        agent_loaded: service::validate_label(label).is_ok() && service::launchctl_print(label).is_some(),
        health: HEALTH_OK.into(),
        source: "none".into(),
        realtime: true,
        ..Default::default()
    };
    if !paths.config.exists() {
        return Ok(st);
    }
    let cfg = match DiskConfig::load(&paths.config) {
        Ok(c) => c,
        Err(e) => {
            st.error = Some(format!("{e:#}"));
            st.health = HEALTH_ERRORS.into();
            return Ok(st);
        }
    };
    st.configured = true;
    let (store, mnt) = (cfg.store_path()?, cfg.mountpoint_path()?);
    st.mountpoint = mnt.to_string_lossy().into_owned();
    st.store = store.to_string_lossy().into_owned();
    st.name = cfg.name.clone();
    st.port = cfg.port;
    st.profile = cfg.profile.clone();
    st.media = MediaStatus { jpeg_xl: cfg.jpeg_xl, job: "idle".into(), ..Default::default() };
    st.frontend_config = cfg.frontend.clone();
    let serving = serving_frontend(&mnt);
    st.mounted = serving.is_some();
    st.frontend = serving.map(|f| f.as_str().to_string());
    let sup = SupervisorState::load(&paths.state);
    if sup.supervisor_alive() {
        st.supervisor_pid = sup.pid;
        st.error = sup.last_error.clone();
        st.frontend_fallback = sup.frontend_fallback.clone();
    }
    let server = ServerStatus::load(&store);
    let fill_from_server = |st: &mut DiskStatus, s: &ServerStatus| {
        st.space = s.space.clone();
        st.active_profile = Some(s.active_profile.clone()).filter(|p| !p.is_empty());
        st.status_age_s = Some((s.age_s() * 10.0).round() / 10.0);
        st.sealing = s.sealing;
        st.compacting = s.compacting;
        st.scrubbing = s.scrubbing;
        st.recompressing = s.recompressing;
        st.restart_pending = s.restart_needed;
        // Servers before the real-time engine did not publish a backlog: their pending tier is it.
        (st.ingest_backlog_files, st.ingest_backlog_bytes) = if s.realtime { (s.ingest_backlog_files, s.ingest_backlog_bytes) } else { (s.space.pending_files, s.space.pending_bytes) };
        fill_maintenance(st, &s.maintenance);
        if !s.media.job.is_empty() {
            st.media = s.media.clone();
        }
    };
    match &server {
        Some(s) if s.server_alive_for(&store) => {
            st.server_running = true;
            st.server_pid = Some(s.pid);
            st.source = "server".into();
            fill_from_server(&mut st, s);
        }
        _ if st.supervisor_pid.is_some() => {
            // The supervisor is (re)starting the server: do not compete for the store lock.
            if let Some(s) = &server {
                st.source = "stale".into();
                fill_from_server(&mut st, s);
            }
        }
        _ if !store.join("kraken.redb").exists() => {
            st.error = Some(format!("no store at {}", store.display()));
            st.health = HEALTH_ERRORS.into();
        }
        _ => match Store::open(&store, light_settings()).and_then(|s| Ok((SpaceStats::of_store(&s)?, s.media_scan()?))) {
            Ok((space, m)) => {
                st.media = MediaStatus {
                    jpeg_files: m.jpeg_files, jpeg_converted: m.jpeg_converted, jpeg_pending: m.jpeg_pending,
                    jpeg_saved_bytes: m.jpeg_saved_bytes, audio_saved_bytes: m.audio_saved_bytes, ..st.media.clone()
                };
                // No server: whatever is not ingested yet is compressed as soon as it starts.
                (st.ingest_backlog_files, st.ingest_backlog_bytes) = (space.pending_files, space.pending_bytes);
                st.space = space;
                st.source = "store".into();
                fill_maintenance(&mut st, &MaintenanceState::load(&store));
            }
            Err(e) => {
                let locked = format!("{e:#}").contains("already open");
                if let Some(s) = &server {
                    st.source = "stale".into();
                    fill_from_server(&mut st, s);
                }
                if !locked {
                    st.error = Some(format!("open store: {e:#}"));
                    st.health = HEALTH_ERRORS.into();
                }
            }
        },
    }
    Ok(st)
}

fn fill_maintenance(st: &mut DiskStatus, m: &MaintenanceState) {
    st.last_scrub = m.last_scrub.clone();
    st.last_scrub_ts = m.last_scrub_ts;
    st.last_scrub_result = m.last_scrub_result.clone();
    st.health = m.health().to_string();
    st.recompressed_saved_bytes = m.recompressed_saved_bytes;
}

pub fn print_status(st: &DiskStatus) {
    let hb = service::human_bytes;
    if !st.configured {
        println!("Kraken Disk is not set up ({}): run `kraken disk setup`", st.config);
        if let Some(e) = &st.error {
            println!("  error: {e}");
        }
        return;
    }
    let state = match (st.mounted, st.server_running) {
        (true, true) => "mounted",
        (true, false) => "mounted, server restarting",
        (false, true) => "server running, not mounted",
        (false, false) if st.supervisor_pid.is_some() => "starting",
        _ => "stopped",
    };
    println!("{}: {state} at {}", st.name, st.mountpoint);
    println!("  frontend: {} (configured {}){}", st.frontend.as_deref().unwrap_or("-"), st.frontend_config, st.frontend_fallback.as_ref().map(|f| format!("; NFS fallback: {f}")).unwrap_or_default());
    println!("  profile:  {}{}{}", st.profile, st.active_profile.as_ref().map(|a| format!(" (active: {a})")).unwrap_or_default(), if st.restart_pending { "; server restarting to apply it" } else { "" });
    println!("  files:    {} files, {} as stored by apps", st.space.files, hb(st.space.logical_bytes));
    println!("  on disk:  {} (segments {} + parity {} + uncompressed {} + metadata {})", hb(st.space.on_disk_bytes), hb(st.space.segment_bytes), hb(st.space.parity_bytes), hb(st.space.hot_disk_bytes), hb(st.space.metadata_bytes));
    println!("  saved:    {} ({:.2}x)", hb(st.space.saved_bytes), st.space.ratio);
    if st.ingest_backlog_bytes > 0 || st.ingest_backlog_files > 0 {
        println!("  compressing: {:.0} MB in progress ({} files; real-time, as they are written)", st.ingest_backlog_bytes as f64 / 1e6, st.ingest_backlog_files);
    } else {
        println!("  compressing: nothing waiting (real-time: files are compressed and deduplicated as they are written)");
    }
    let plain = if st.space.plain_files > 0 { format!("{} files ({}) stored uncompressed by an older version; ", st.space.plain_files, hb(st.space.plain_bytes)) } else { String::new() };
    let recompressed = if st.recompressed_saved_bytes > 0 { format!("; idle recompression saved {}", hb(st.recompressed_saved_bytes)) } else { String::new() };
    println!("  space:    {plain}reclaimable {}{}{recompressed}", hb(st.space.reclaimable_bytes), if st.compacting { " (reclaiming now)" } else { "" });
    let m = &st.media;
    let job = match m.job.as_str() { "converting" => " (converting now)", "restoring" => " (restoring JPEGs now)", _ => "" };
    println!("  media:    JPEG XL {}{job}: {} of {} JPEGs converted, {} pending, {} saved; audio codec saved {}", if m.jpeg_xl { "on" } else { "off" },
        m.jpeg_converted, m.jpeg_files, m.jpeg_pending, hb(m.jpeg_saved_bytes), hb(m.audio_saved_bytes));
    println!("  health:   {}; last check: {}{}", st.health, st.last_scrub.as_deref().unwrap_or("never"), st.last_scrub_result.as_ref().map(|r| format!(" ({r})")).unwrap_or_default());
    println!("  server:   {}; supervisor: {}; data from {}{}", st.server_pid.map(|p| format!("pid {p}")).unwrap_or_else(|| "not running".into()),
        st.supervisor_pid.map(|p| format!("pid {p}")).unwrap_or_else(|| "not running".into()), st.source, st.status_age_s.map(|a| format!(" ({a:.1}s old)")).unwrap_or_default());
    println!("  agent:    {} {}{}", st.label, if st.agent_loaded { "loaded" } else { "not loaded" }, if st.installed { ", starts at login" } else { "" });
    println!("  store:    {} (port {}); config {}", st.store, st.port, st.config);
    if let Some(e) = &st.error {
        println!("  error:    {e}");
    }
}

// ---------------------------------------------------------------------------------------------
// Supervisor

static TERM: AtomicBool = AtomicBool::new(false);
static HUP: AtomicBool = AtomicBool::new(false);
static HANDOFF: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERM.store(true, Relaxed);
}
extern "C" fn on_hup(_: libc::c_int) {
    HUP.store(true, Relaxed);
}
extern "C" fn on_usr1(_: libc::c_int) {
    HANDOFF.store(true, Relaxed);
}

fn say(msg: impl AsRef<str>) {
    eprintln!("{} kraken disk[{}]: {}", iso8601(now_secs()), std::process::id(), msg.as_ref());
}

struct Supervisor<'a> {
    paths: &'a DiskPaths,
    cfg: DiskConfig,
    store: PathBuf,
    mnt: PathBuf,
    nfs_bin: PathBuf,
    state: SupervisorState,
    server: Option<Child>,
    /// When the running server was started, and whether it has served a mounted volume since.
    server_started: Option<Instant>,
    /// Front-end of this session: `Kext` or `Nfs` (NFS for good after a fallback).
    frontend: Frontend,
    /// Kext starts that failed in a row.
    kext_failures: u32,
}

/// A kext start that retrying cannot fix (the server has no kext front-end, the mountpoint holds
/// an NFS mount): fall back to NFS at once.
#[derive(Debug)]
struct NoKext(String);

impl std::fmt::Display for NoKext {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NoKext {}

impl Supervisor<'_> {
    fn event(&self, event: &str, fields: serde_json::Value) {
        let _ = log_event(&self.store, event, fields);
    }

    fn save(&mut self) {
        self.state.server_pid = self.server.as_ref().map(|c| c.id());
        self.state.mounted = self.mounted();
        if let Err(e) = self.state.save(&self.paths.state) {
            say(format!("cannot write {}: {e:#}", self.paths.state.display()));
        }
    }

    /// Our volume is mounted at the mountpoint (by the front-end of this session).
    fn mounted(&self) -> bool {
        match self.frontend {
            Frontend::Kext => kfs_mounted_at(&self.mnt),
            _ => nfs_mounted_at(&self.mnt),
        }
    }

    fn fail(&mut self, msg: String) {
        say(&msg);
        self.state.last_error = Some(msg);
        self.save();
    }

    /// Sleeps in small steps; false if a stop was requested.
    fn pause(&self, d: Duration) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < d {
            if TERM.load(Relaxed) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        !TERM.load(Relaxed)
    }

    /// A server left over from a supervisor that died without stopping it.
    fn stop_stale_server(&mut self) {
        let Some(s) = ServerStatus::load(&self.store) else { return };
        if !s.server_alive_for(&self.store) || Some(s.pid) == self.server.as_ref().map(|c| c.id()) {
            return;
        }
        say(format!("stopping stale kraken-nfs pid {} of {}", s.pid, self.store.display()));
        unsafe { libc::kill(s.pid as i32, libc::SIGTERM) };
        let t0 = Instant::now();
        while pid_alive(s.pid) && t0.elapsed() < Duration::from_secs(110) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if pid_alive(s.pid) {
            unsafe { libc::kill(s.pid as i32, libc::SIGKILL) };
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn spawn_server(&mut self) -> Result<()> {
        let profile = self.cfg.disk_profile();
        let mut cmd = Command::new(&self.nfs_bin);
        cmd.arg(&self.store).arg("--auto").arg("--port").arg(self.cfg.port.to_string()).arg("--profile").arg(profile.as_str())
            .arg("--config").arg(&self.paths.config).arg("--export-name").arg(&self.cfg.name).stdin(Stdio::null());
        if self.frontend == Frontend::Kext {
            // It mounts the volume itself (no TCP listener) and unmounts it on SIGTERM.
            cmd.arg("--frontend").arg("kfs").arg("--mountpoint").arg(&self.mnt).arg("--volname").arg(&self.cfg.name);
        }
        if let Ok(extra) = std::env::var("KRAKEN_DISK_SERVER_ARGS") {
            cmd.args(extra.split_whitespace());
        }
        let child = cmd.spawn().with_context(|| format!("start {}", self.nfs_bin.display()))?;
        match self.frontend {
            Frontend::Kext => say(format!("started kraken-nfs pid {} (profile {}, kext front-end at {})", child.id(), profile.as_str(), self.mnt.display())),
            _ => say(format!("started kraken-nfs pid {} (profile {}, port {})", child.id(), profile.as_str(), self.cfg.port)),
        }
        self.state.server_profile = Some(profile.as_str().into());
        self.state.restart_pending = None;
        self.state.restart_deferred_since = None;
        self.server = Some(child);
        self.server_started = Some(Instant::now());
        self.save();
        Ok(())
    }

    /// Waits until the server accepts connections; Err if it exited or never listened.
    fn wait_listening(&mut self, timeout: Duration) -> Result<()> {
        let t0 = Instant::now();
        loop {
            if TERM.load(Relaxed) {
                bail!("stop requested");
            }
            if let Some(child) = self.server.as_mut() {
                if let Some(status) = child.try_wait()? {
                    self.server = None;
                    bail!("kraken-nfs exited during startup ({status})");
                }
            }
            if port_listening(self.cfg.port) && ServerStatus::load(&self.store).is_some_and(|s| Some(s.pid) == self.server.as_ref().map(|c| c.id())) {
                return Ok(());
            }
            ensure!(t0.elapsed() < timeout, "kraken-nfs did not listen on port {} within {:.0}s", self.cfg.port, timeout.as_secs_f64());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Mounts (retrying for 30 s: at login the server may not be ready yet). An existing loopback
    /// mount is kept as it is: file handles are stable across server restarts, so the restarted
    /// server serves it (and every file open on it). It is deliberately not probed — a request
    /// that was in flight when the old server died can block in the kernel client for minutes —
    /// and never unmounted, which would break open files.
    fn ensure_mounted(&mut self) -> Result<()> {
        if nfs_mounted_at(&self.mnt) {
            return Ok(());
        }
        self.create_mountpoint()?;
        if let Some(m) = mount_at(&self.mnt) {
            bail!("{} is occupied by another mount ({} from {})", self.mnt.display(), m.fstype, m.from);
        }
        self.seal_mountpoint();
        let t0 = Instant::now();
        loop {
            match mount_volume(&self.cfg) {
                Ok(()) => break,
                Err(_) if nfs_mounted_at(&self.mnt) => break, // the timed-out attempt got through
                Err(e) if t0.elapsed() < Duration::from_secs(30) && !TERM.load(Relaxed) && !nfs_mounted_at(&self.mnt) => {
                    say(format!("mount failed, retrying: {e:#}"));
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(e) => return Err(e),
            }
        }
        say(format!("mounted {} at {}", mount_spec(&self.cfg.name), self.mnt.display()));
        self.event("mounted", serde_json::json!({"mountpoint": self.mnt, "spec": mount_spec(&self.cfg.name)}));
        self.state.mount_spec = mount_spec(&self.cfg.name);
        self.state.last_error = None;
        self.save();
        Ok(())
    }

    /// Kext front-end: prepares the mountpoint, starts the server (which mounts the volume) and
    /// waits until the mount table shows a krakenfs mount there. `NoKext` for failures that
    /// retrying cannot fix.
    fn start_kext(&mut self) -> Result<()> {
        self.create_mountpoint()?;
        if nfs_mounted_at(&self.mnt) {
            return Err(NoKext(format!("{} is mounted over NFS", self.mnt.display())).into());
        }
        self.clear_dead_kext_mount();
        if let Some(m) = mount_at(&self.mnt) {
            bail!("{} is occupied by another mount ({} from {})", self.mnt.display(), m.fstype, m.from);
        }
        self.seal_mountpoint();
        self.spawn_server()?;
        let t0 = Instant::now();
        loop {
            if TERM.load(Relaxed) {
                bail!("stop requested");
            }
            if let Some(child) = self.server.as_mut() {
                if let Some(status) = child.try_wait()? {
                    self.server = None;
                    bail!("kraken-nfs exited before mounting {} ({status})", self.mnt.display());
                }
            }
            if let Some(m) = mount_at(&self.mnt).filter(|m| m.fstype == KFS_FSTYPE) {
                say(format!("mounted {} at {} (kext front-end, {:.1}s)", m.from, self.mnt.display(), t0.elapsed().as_secs_f64()));
                self.event("mounted", serde_json::json!({"mountpoint": self.mnt, "spec": m.from, "frontend": "kext"}));
                self.state.mount_spec = m.from;
                self.state.last_error = None;
                self.save();
                return Ok(());
            }
            // A kraken-nfs without the kext front-end ignores --frontend and serves NFS.
            if port_listening(self.cfg.port) && ServerStatus::load(&self.store).is_some_and(|s| Some(s.pid) == self.server.as_ref().map(|c| c.id())) {
                return Err(NoKext(format!("{} has no kext front-end (it serves NFS on port {})", self.nfs_bin.display(), self.cfg.port)).into());
            }
            ensure!(t0.elapsed() < KEXT_MOUNT_TIMEOUT, "kraken-nfs did not mount {} within {:.0}s", self.mnt.display(), KEXT_MOUNT_TIMEOUT.as_secs_f64());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn create_mountpoint(&self) -> Result<()> {
        let dir = self.mnt.clone();
        match with_deadline(Duration::from_secs(5), move || std::fs::create_dir_all(&dir)) {
            Some(r) => r.with_context(|| format!("create mountpoint {}", self.mnt.display())),
            None => bail!("creating mountpoint {} did not return within 5s", self.mnt.display()),
        }
    }

    /// Makes the bare mountpoint directory read-only (0555) just before mounting over it. While
    /// the volume is not mounted — before login, after an eject, during the fraction of a second
    /// a restart takes — a program writing through a link into the disk (`mkdir -p` of a cache
    /// directory) would otherwise create its files in that plain directory, where the next mount
    /// hides them; now it gets EACCES. Mounting needs only ownership, not write access (XNU and
    /// mount_krakenfs). Anything already hidden there is reported. Only called while nothing is
    /// mounted there (a chmod would otherwise change the volume's root).
    fn seal_mountpoint(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.mnt.clone();
        let r = with_deadline(Duration::from_secs(5), move || -> std::io::Result<Vec<String>> {
            // A mount there after all (the mount table can lag): its root is on another device.
            use std::os::unix::fs::MetadataExt;
            let md = std::fs::metadata(&dir)?;
            if let Some(parent) = dir.parent() {
                if md.dev() != std::fs::metadata(parent)?.dev() {
                    return Ok(vec![]);
                }
            }
            if md.permissions().mode() & 0o7777 != 0o555 {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))?;
            }
            Ok(std::fs::read_dir(&dir)?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != ".DS_Store").collect())
        });
        match r {
            Some(Ok(hidden)) if !hidden.is_empty() => {
                let names: Vec<&str> = hidden.iter().take(5).map(String::as_str).collect();
                say(format!("{} item(s) in the bare mountpoint directory {} will be hidden by the mount (written while the disk was not mounted): {}{}",
                    hidden.len(), self.mnt.display(), names.join(", "), if hidden.len() > 5 { ", …" } else { "" }));
                self.event("hidden_under_mountpoint", serde_json::json!({"count": hidden.len(), "examples": names}));
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => say(format!("mountpoint {}: could not make it read-only: {e}", self.mnt.display())),
            None => say(format!("mountpoint {}: chmod did not return within 5s", self.mnt.display())),
        }
    }

    /// A krakenfs mount at the mountpoint with no server of ours behind it (the server died, or
    /// a supervisor before us left it): its vnodes can only fail. Unmounted, best effort.
    fn clear_dead_kext_mount(&mut self) {
        if self.server.is_some() || !kfs_mounted_at(&self.mnt) {
            return;
        }
        // Forced at once: every file still open on it keeps a plain unmount busy (it was retried
        // for 10 s, the volume unusable meanwhile), and its vnodes can only fail anyway.
        if sys_unmount(&self.mnt, libc::MNT_FORCE, Duration::from_secs(15)).is_ok() || !kfs_mounted_at(&self.mnt) {
            say(format!("unmounted a dead krakenfs mount at {}", self.mnt.display()));
            return;
        }
        match unmount_volume(&self.mnt, true) {
            Ok(_) => say(format!("unmounted a dead krakenfs mount at {}", self.mnt.display())),
            Err(e) => say(format!("dead krakenfs mount at {}: {e:#}", self.mnt.display())),
        }
    }

    /// The kext front-end cannot serve this session: NFS from now on.
    fn fall_back_to_nfs(&mut self, why: String) {
        say(format!("kext front-end unavailable ({why}): serving over NFS for this session"));
        self.event("frontend_fallback", serde_json::json!({"from": "kext", "to": "nfs", "reason": why}));
        self.frontend = Frontend::Nfs;
        self.state.frontend = Some(Frontend::Nfs.as_str().into());
        self.state.frontend_fallback = Some(why);
        self.save();
    }

    /// SIGTERM, wait (the server finishes a seal batch and checkpoints), SIGKILL as last resort.
    fn stop_server(&mut self, timeout: Duration) {
        let Some(mut child) = self.server.take() else { return };
        let pid = child.id();
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let t0 = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    say(format!("kraken-nfs pid {pid} stopped ({status}) in {:.1}s", t0.elapsed().as_secs_f64()));
                    break;
                }
                Ok(None) if t0.elapsed() < timeout => std::thread::sleep(Duration::from_millis(100)),
                _ => {
                    say(format!("kraken-nfs pid {pid} did not stop within {:.0}s: killing it", timeout.as_secs_f64()));
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        self.server_started = None;
        self.save();
    }

    /// A rename done in Finder (`VOLNAME_PENDING`, written by the server): into the config — the
    /// name only; the mountpoint stays.
    fn apply_volname_request(&mut self) {
        let p = self.store.join(VOLNAME_PENDING);
        let Ok(name) = std::fs::read_to_string(&p) else { return };
        let _ = std::fs::remove_file(&p);
        let name = name.trim().to_string();
        if validate_name(&name).is_err() || name == self.cfg.name {
            return;
        }
        match DiskConfig::load(&self.paths.config) {
            Ok(mut cfg) => {
                let old = std::mem::replace(&mut cfg.name, name.clone());
                if let Err(e) = cfg.save(&self.paths.config) {
                    return self.fail(format!("rename to {name:?}: {e:#}"));
                }
                say(format!("renamed {old:?} to {name:?} in Finder; the disk stays at {}", self.mnt.display()));
                self.event("renamed", serde_json::json!({"from": old, "to": name, "by": "finder"}));
                self.cfg.name = name;
                self.save();
            }
            Err(e) => self.fail(format!("rename to {name:?}: {e:#}")),
        }
    }

    /// SIGHUP: re-read the config and forward the profile to the server, which applies it live
    /// (`Store::set_live_profile`: pool size, write codec, cache budget). Nothing waits for the
    /// volume to become idle; if the server cannot apply it live it exits with `EXIT_RESTART`
    /// and `serve` starts it again at once with the new profile.
    fn reload(&mut self) {
        let cfg = match DiskConfig::load(&self.paths.config) {
            Ok(c) => c,
            Err(e) => return self.fail(format!("reload config: {e:#}")),
        };
        let new = cfg.disk_profile();
        if cfg.store_path().ok() != Some(self.store.clone()) || cfg.mountpoint_path().ok() != Some(self.mnt.clone()) || cfg.port != self.cfg.port {
            say("store, mountpoint or port changed: run `kraken disk setup` to apply them (only the profile and the name are applied live)");
        }
        // `disk rename` renamed the mounted volume itself; the next start mounts with this name.
        self.cfg.name = cfg.name.clone();
        if cfg.frontend != self.cfg.frontend {
            say(format!("front-end set to {}: applies at the next start (`kraken disk set-frontend` remounts)", cfg.frontend));
        }
        self.cfg.profile = new.as_str().into();
        if let Some(child) = &self.server {
            unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
        }
        let running = self.state.server_profile.clone();
        say(format!("profile set to {} (server ran {}): applied live", new.as_str(), running.as_deref().unwrap_or("-")));
        if self.server.is_some() {
            self.state.server_profile = Some(new.as_str().into());
        }
        self.state.restart_pending = None;
        self.state.restart_deferred_since = None;
        self.event("profile_config", serde_json::json!({"profile": new.as_str(), "from": running, "applied": "live"}));
        self.save();
    }

    fn shutdown(&mut self, reason: &str) {
        say(format!("stopping ({reason})"));
        self.event("disk_stop", serde_json::json!({"reason": reason}));
        if self.frontend == Frontend::Kext {
            // The server unmounts on SIGTERM; report who keeps the volume busy if it cannot.
            if kfs_mounted_at(&self.mnt) {
                let busy = processes_using(&self.mnt).unwrap_or_default();
                if !busy.is_empty() {
                    say(format!("{} is in use by: {}", self.mnt.display(), busy.join(", ")));
                    self.event("busy", serde_json::json!({"processes": busy}));
                }
            }
            self.stop_server(Duration::from_secs(110));
            self.clear_dead_kext_mount();
        } else if nfs_mounted_at(&self.mnt) {
            let t0 = Instant::now();
            match unmount_volume(&self.mnt, true) {
                Ok((n, first)) => {
                    say(format!("unmounted {} in {:.1}s ({n} attempt(s){})", self.mnt.display(), t0.elapsed().as_secs_f64(), first.as_ref().map(|f| format!("; first failure: {f}")).unwrap_or_default()));
                    self.event("unmounted", serde_json::json!({"secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0, "attempts": n, "first_failure": first}));
                }
                Err(e) => {
                    say(format!("{e:#}"));
                    self.event("unmount_failed", serde_json::json!({"error": format!("{e:#}")}));
                }
            }
        }
        self.stop_server(Duration::from_secs(110));
        if mount_at(&self.mnt).is_none() && self.mnt.is_dir() {
            // Kept, read-only: while the disk is stopped, a program writing through a link into it
            // gets EACCES instead of recreating the folder and writing files the next mount hides.
            // `disk uninstall` and a mountpoint change remove it.
            self.seal_mountpoint();
        }
        self.state.pid = None;
        self.state.restart_pending = None;
        self.state.exit_reason = Some(reason.into());
        self.save();
    }
}

/// `kraken disk serve`: runs until SIGTERM/SIGINT (clean unmount + server stop, exit 0) or until
/// the user ejects the volume (exit 0, so launchd does not restart it).
pub fn serve(paths: &DiskPaths) -> Result<()> {
    let cfg = DiskConfig::load(&paths.config)?;
    let _lock = service::RunLock::acquire(&paths.lock).map_err(|e| anyhow::anyhow!("another `kraken disk serve` is running for {}: {e:#}", paths.config.display()))?;
    unsafe {
        libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_hup as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, on_usr1 as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
    let exe = std::env::current_exe()?;
    let nfs_bin = locate_nfs_bin(&exe)?;
    let (store, mnt) = (cfg.store_path()?, cfg.mountpoint_path()?);
    ensure!(store.join("kraken.redb").exists(), "no Kraken store at {} (run `kraken disk setup`)", store.display());
    let prev = SupervisorState::load(&paths.state);
    // A volume still mounted over NFS (handed over by `disk upgrade`) is kept served as it is, so
    // there is nothing to wait for: waiting would leave it unserved (hung) meanwhile.
    if !nfs_mounted_at(&mnt) {
        wait_for_kext(cfg.disk_frontend(), &mut |m| say(m));
    }
    let (mut frontend, mut fallback) = cfg.disk_frontend().resolve();
    if frontend == Frontend::Kext && nfs_mounted_at(&mnt) {
        // Handed over mounted by `disk upgrade` (or left by a supervisor that died): keep it
        // served, as ever. Unmounting it here would break open files (and wait on TCC).
        (frontend, fallback) = (Frontend::Nfs, Some(format!("{} was still mounted over NFS; the kext front-end takes over at the next start", mnt.display())));
    }
    let mut sv = Supervisor {
        paths,
        state: SupervisorState {
            pid: Some(std::process::id()),
            started_at: Some(now_secs()),
            restarts: prev.restarts,
            frontend: Some(frontend.as_str().into()),
            frontend_fallback: fallback.clone(),
            ..Default::default()
        },
        cfg,
        store,
        mnt,
        nfs_bin,
        server: None,
        server_started: None,
        frontend,
        kext_failures: 0,
    };
    say(format!("serving {} at {} ({})", sv.store.display(), sv.mnt.display(), sv.nfs_bin.display()));
    sv.event("disk_start", serde_json::json!({"mountpoint": sv.mnt, "profile": sv.cfg.profile, "port": sv.cfg.port}));
    if let Some(why) = &fallback {
        say(format!("front-end {}: serving over NFS ({why})", sv.cfg.frontend));
        sv.event("frontend_fallback", serde_json::json!({"from": "kext", "to": "nfs", "reason": why}));
    } else if frontend == Frontend::Kext {
        say("front-end: kext");
    }
    sv.save();
    sv.stop_stale_server();
    sv.clear_dead_kext_mount();

    let mut backoff = Duration::from_millis(500);
    let mut was_mounted = false;
    let mut last_save = Instant::now();
    loop {
        if TERM.load(Relaxed) {
            sv.shutdown("stopped");
            return Ok(());
        }
        if HUP.swap(false, Relaxed) {
            sv.reload();
        }
        sv.apply_volname_request();
        if HANDOFF.load(Relaxed) {
            // `disk upgrade`: the binaries were replaced in place; stop the server and exit
            // unsuccessfully so launchd starts the job again — the new supervisor keeps the
            // existing mount (`ensure_mounted`) and starts the new server on it. No unmount, so
            // no TCC "Network Volumes" prompt (see `upgrade`); open files survive, as they do a
            // server restart.
            say("update: handing the mounted volume over to the new binaries");
            sv.event("handoff", serde_json::json!({}));
            sv.stop_server(Duration::from_secs(110));
            sv.state.pid = None;
            sv.state.exit_reason = Some("update".into());
            sv.save();
            std::process::exit(EXIT_RESTART);
        }
        if sv.server.is_none() && sv.frontend == Frontend::Kext {
            match sv.start_kext() {
                Ok(()) => {
                    was_mounted = true;
                    sv.kext_failures = 0;
                }
                Err(e) => {
                    if TERM.load(Relaxed) {
                        continue;
                    }
                    sv.stop_server(Duration::from_secs(30));
                    sv.clear_dead_kext_mount();
                    sv.kext_failures += 1;
                    if e.downcast_ref::<NoKext>().is_some() {
                        sv.fall_back_to_nfs(format!("{e:#}"));
                        continue;
                    }
                    if sv.kext_failures >= KEXT_ATTEMPTS {
                        sv.fall_back_to_nfs(format!("kext front-end failed {} time(s), last: {e:#}", sv.kext_failures));
                        continue;
                    }
                    sv.fail(format!("kext start failed ({}/{KEXT_ATTEMPTS}): {e:#}; retrying in {:.1}s", sv.kext_failures, backoff.as_secs_f64()));
                    sv.pause(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            }
        }
        if sv.server.is_none() {
            let started = sv.spawn_server().and_then(|_| sv.wait_listening(Duration::from_secs(300))).and_then(|_| sv.ensure_mounted());
            match started {
                Ok(()) => {
                    was_mounted = true;
                }
                Err(e) => {
                    if TERM.load(Relaxed) {
                        continue;
                    }
                    sv.fail(format!("start failed: {e:#}; retrying in {:.1}s", backoff.as_secs_f64()));
                    if sv.server.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_none()) && port_listening(sv.cfg.port) {
                        // Server is fine, only the mount failed: keep it and retry the mount.
                    } else {
                        sv.stop_server(Duration::from_secs(30));
                    }
                    sv.pause(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            }
        }
        // Server running: supervise.
        if let Some(child) = sv.server.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) if status.code() == Some(EXIT_RESTART) => {
                    // A clean stop to apply a profile it could not switch live: start it again
                    // now (the mount stays; file handles are valid across server processes).
                    let pid = child.id();
                    sv.server = None;
                    sv.server_started = None;
                    sv.state.restarts += 1;
                    sv.state.last_restart = Some(iso8601(now_secs()));
                    sv.state.last_restart_reason = Some(format!("profile {} could not be applied live", sv.cfg.profile));
                    say(format!("kraken-nfs pid {pid} stopped to apply profile {}: restarting it now", sv.cfg.profile));
                    sv.event("restart", serde_json::json!({"reason": "profile", "profile": sv.cfg.profile, "server_pid": pid}));
                    sv.save();
                    continue;
                }
                Ok(Some(status)) if sv.frontend == Frontend::Kext && status.success() && was_mounted && !kfs_mounted_at(&sv.mnt) => {
                    // The kext server unmounts and exits cleanly when the volume is ejected.
                    sv.server = None;
                    sv.shutdown("ejected");
                    return Ok(());
                }
                Ok(Some(status)) => {
                    let pid = child.id();
                    sv.server = None;
                    sv.server_started = None;
                    sv.state.restarts += 1;
                    sv.state.last_restart = Some(iso8601(now_secs()));
                    sv.state.last_restart_reason = Some(format!("kraken-nfs pid {pid} exited: {status}"));
                    if status.code() == Some(EXIT_STORE_REOPEN) {
                        sv.fail(format!("kraken-nfs pid {pid}: its metadata database failed on I/O (volume full?): restarting to reopen it"));
                    } else {
                        sv.fail(format!("kraken-nfs pid {pid} exited unexpectedly ({status}): restarting"));
                    }
                    sv.event("server_exited", serde_json::json!({"server_pid": pid, "status": status.to_string()}));
                    continue;
                }
                Ok(None) => {}
                Err(e) => say(format!("wait for kraken-nfs: {e}")),
            }
        }
        if sv.server_started.is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
            backoff = Duration::from_millis(500);
        }
        let mounted = sv.mounted();
        if was_mounted && !mounted && sv.server.is_some() {
            // Unmounted from outside while the server was healthy: the user ejected the volume.
            sv.shutdown("ejected");
            return Ok(());
        }
        if !mounted && sv.frontend == Frontend::Kext {
            // Only the server mounts a kext volume: one that runs without it is restarted.
            say("kext volume not mounted while its server runs: restarting the server");
            sv.stop_server(Duration::from_secs(30));
            continue;
        }
        if !mounted {
            if let Err(e) = sv.ensure_mounted() {
                sv.fail(format!("mount: {e:#}"));
                sv.pause(Duration::from_secs(2));
                continue;
            }
            was_mounted = true;
        }
        if last_save.elapsed() >= Duration::from_secs(5) {
            last_save = Instant::now();
            sv.save();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Reads at most `max` bytes of a text file (log excerpts).
pub fn read_head(path: &Path, max: usize) -> String {
    let mut s = String::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(max as u64).read_to_string(&mut s);
    }
    s
}

// ---------------------------------------------------------------------------------------------
// Space map ("where does the space go, how well is it compressed")

/// Unix socket on which `kraken-nfs` answers space-map queries: `<store>/kraken.sock`, or a
/// per-user path in /tmp when that would exceed the 104-byte `sun_path` limit.
pub fn control_socket_path(store: &Path) -> PathBuf {
    let p = store.join("kraken.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let h = blake3::hash(store.as_os_str().as_bytes()).to_hex();
    PathBuf::from(format!("/tmp/kraken-{}-{}.sock", unsafe { libc::getuid() }, &h[..12]))
}

/// A space-map query: `{"cmd":"usage","path":"/KiCad","depth":2,"limit":30}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRequest {
    pub cmd: String,
    #[serde(default = "root_path")]
    pub path: String,
    #[serde(default = "one")]
    pub depth: u32,
    #[serde(default = "thirty")]
    pub limit: usize,
}
fn root_path() -> String {
    "/".into()
}
fn one() -> u32 {
    1
}
fn thirty() -> usize {
    30
}

/// Answers a query from a usage map of `store` (resolving `path` case-insensitively).
pub fn answer_usage(store: &crate::store::StoreInner, map: &crate::store::UsageMap, req: &UsageRequest) -> Result<serde_json::Value> {
    let path = if req.path.is_empty() { "/".to_string() } else { req.path.clone() };
    let ino = store.lookup(&path)?.with_context(|| format!("{path}: not on the disk"))?;
    let name = if path == "/" { String::new() } else { path.rsplit('/').next().unwrap_or("").to_string() };
    let tree = map.tree(store, ino, &name, &path, req.depth.min(8), req.limit.clamp(1, 500))?;
    let mut v = serde_json::to_value(tree)?;
    v["map_secs"] = serde_json::json!((map.secs * 100.0).round() / 100.0);
    Ok(v)
}

/// `kraken disk usage`: asks the running server (it keeps the map in memory), or, when the
/// disk is stopped, opens the store itself.
pub fn usage(paths: &DiskPaths, path: &str, depth: u32, limit: usize) -> Result<serde_json::Value> {
    let cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let store = cfg.store_path()?;
    let req = UsageRequest { cmd: "usage".into(), path: path.to_string(), depth, limit };
    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(control_socket_path(&store)) {
        s.set_read_timeout(Some(Duration::from_secs(120)))?;
        s.write_all(format!("{}\n", serde_json::to_string(&req)?).as_bytes())?;
        let mut reply = String::new();
        s.read_to_string(&mut reply)?;
        let v: serde_json::Value = serde_json::from_str(reply.trim()).context("reply from kraken-nfs")?;
        if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
            bail!("{e}");
        }
        return Ok(v);
    }
    ensure!(!ServerStatus::load(&store).is_some_and(|s| s.server_alive_for(&store)), "the server runs but does not answer on {}", control_socket_path(&store).display());
    let st = Store::open(&store, light_settings())?;
    let map = st.usage_map()?;
    answer_usage(&st, &map, &req)
}

/// One JSON request line to the server's control socket, one JSON reply (`{"error": ...}` = Err).
/// None: nothing listens there.
pub fn control_request(store: &Path, req: &serde_json::Value, timeout: Duration) -> Result<Option<serde_json::Value>> {
    let Ok(mut s) = std::os::unix::net::UnixStream::connect(control_socket_path(store)) else { return Ok(None) };
    s.set_read_timeout(Some(timeout))?;
    s.write_all(format!("{req}\n").as_bytes())?;
    let mut reply = String::new();
    s.read_to_string(&mut reply)?;
    let v: serde_json::Value = serde_json::from_str(reply.trim()).context("reply from kraken-nfs")?;
    if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        bail!("{e}");
    }
    Ok(Some(v))
}

/// Control-socket request of `kraken absorb-appledouble`: `{"cmd":"absorb_appledouble",
/// "dry_run":false,"force":false}`; the reply is an `AbsorbStats`. A server serving NFS refuses
/// it without `force` (the macOS NFS client sees extended attributes only in `._` files).
pub const ABSORB_CMD: &str = "absorb_appledouble";

/// Control-socket request of `kraken disk estimate-jpeg-xl`: `{"cmd":"jpeg_xl_estimate"}`; the
/// reply is a `JxlEstimate`.
pub const JXL_ESTIMATE_CMD: &str = "jpeg_xl_estimate";

/// What turning the JPEG XL option on would free / turning it off would cost, from the running
/// disk (the store has one writer).
pub fn jpeg_xl_estimate(paths: &DiskPaths) -> Result<crate::store::JxlEstimate> {
    let cfg = DiskConfig::load(&paths.config).context("not set up (run `kraken disk setup`)")?;
    let store = cfg.store_path()?;
    let v = control_request(&store, &serde_json::json!({"cmd": JXL_ESTIMATE_CMD}), Duration::from_secs(600))?
        .context("Kraken Disk is not running (start it to estimate)")?;
    serde_json::from_value(v).context("estimate reply")
}

/// `kraken absorb-appledouble`: through the running server of `store` (the store has one
/// writer), else by opening the store. Returns the stats and "server" | "store".
pub fn absorb_appledouble(store: &Path, dry_run: bool, force: bool) -> Result<(crate::store::AbsorbStats, &'static str)> {
    let req = serde_json::json!({"cmd": ABSORB_CMD, "dry_run": dry_run, "force": force});
    if let Some(v) = control_request(store, &req, Duration::from_secs(3600))? {
        return Ok((serde_json::from_value(v).context("absorb reply")?, "server"));
    }
    ensure!(!ServerStatus::load(store).is_some_and(|s| s.server_alive_for(store)), "the server runs but does not answer on {}", control_socket_path(store).display());
    let st = Store::open(store, light_settings())?;
    let r = st.absorb_appledouble(dry_run)?;
    drop(st);
    Ok((r, "store"))
}

/// Text rendering of a usage tree (sizes, on-SSD bytes, ratio, a bar per child).
pub fn print_usage(v: &serde_json::Value) {
    let gb = |b: u64| if b >= 1 << 30 { format!("{:.2} GB", b as f64 / 1e9) } else if b >= 1 << 20 { format!("{:.1} MB", b as f64 / 1e6) } else { format!("{:.0} KB", b as f64 / 1e3) };
    let n = |v: &serde_json::Value, k: &str| v[k].as_u64().unwrap_or(0);
    let total = n(v, "logical").max(1);
    println!("{}  {} -> {} on SSD ({:.2}x), {} files, {} folders", if v["path"] == "/" { "Kraken Disk".to_string() } else { v["path"].as_str().unwrap_or("").to_string() },
        gb(n(v, "logical")), gb(n(v, "stored")), v["ratio"].as_f64().unwrap_or(1.0), n(v, "files"), n(v, "dirs"));
    fn walk(v: &serde_json::Value, indent: usize, total: u64, gb: &dyn Fn(u64) -> String) {
        for c in v["children"].as_array().into_iter().flatten() {
            let l = c["logical"].as_u64().unwrap_or(0);
            let bar = "█".repeat(((l as f64 / total as f64) * 24.0).round() as usize);
            let label = match c["kind"].as_str() {
                Some("dir") => format!("{}/", c["name"].as_str().unwrap_or("")),
                _ => c["name"].as_str().unwrap_or("").to_string(),
            };
            println!("  {:>10} {:>10} {:>6.2}x  {:<24} {}{}", gb(l), gb(c["stored"].as_u64().unwrap_or(0)), c["ratio"].as_f64().unwrap_or(1.0), bar, "  ".repeat(indent), label);
            walk(c, indent + 1, total, gb);
        }
    }
    walk(v, 0, total, &gb);
}
