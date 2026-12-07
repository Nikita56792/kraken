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
use std::sync::{Arc, Condvar, Mutex};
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
    /// Fast unpack mode (defaults to `true` in NFS mode for non-kext users, `false` in kext mode;
    /// override with `kraken disk set-option fast-unpack on|off|auto`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_unpack: Option<bool>,
}

/// Kext features every disk mounts with unless its disk.toml says "no-<name>":
/// Build 8 (28 Sep): async-writes, neg-cache, attr-identity.
/// Build 10 (28 Sep): clonefile(2) and renamex_np(2) RENAME_SWAP / RENAME_EXCL through the daemon.
/// Build 11/12 (29 Sep+): mutations answered with the attributes they left (attr-reply) and
/// directories made through the kext answering never-created names in the kernel (complete-dirs);
/// passed only when the loaded kext supports them (`nfs kext_feature_options`).
pub const KEXT_BUILTIN: &[&str] = &["async-writes", "neg-cache", "attr-identity", "clone", "renamex", "attr-reply", "complete-dirs"];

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
# (`kraken disk set-option jpeg-xl on|off`); fast_unpack (absent = auto: on in NFS, off in kext):\n\
# `kraken disk set-option fast-unpack on|off|auto`; kext_features (absent = built-in features;\n\
# \"no-<feature>\" switches one off: `kraken disk set-option kext-<f> off`).\n";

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
            fast_unpack: None,
        })
    }

    pub fn fast_unpack_enabled(&self, is_nfs: bool) -> bool {
        self.fast_unpack.unwrap_or(is_nfs)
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

    pub fn load_for_home(path: &Path, home: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let c: DiskConfig = toml::from_str(&text).context("parse disk config").with_context(|| format!("config {}", path.display()))?;
        c.validate_for_home(home).with_context(|| format!("config {}", path.display()))?;
        Ok(c)
    }

    pub fn validate(&self) -> Result<()> {
        let home = home_dir()?;
        self.validate_for_home(&home)
    }

    pub fn validate_for_home(&self, home: &Path) -> Result<()> {
        DiskProfile::parse(&self.profile)?;
        Frontend::parse(&self.frontend)?;
        ensure!(self.port >= 1024, "port {} is privileged (use 1024-65535)", self.port);
        validate_name(&self.name)?;
        for (what, p) in [("store", &self.store), ("mountpoint", &self.mountpoint)] {
            ensure!(!p.is_empty(), "{what} path is empty");
            let e = expand_tilde_for(p, home)?;
            ensure!(e.is_absolute(), "{what} path {p:?} must be absolute or start with ~/");
        }
        let (s, m) = (self.store_path_for(home)?, self.mountpoint_path_for(home)?);
        ensure!(!s.starts_with(&m) && !m.starts_with(&s), "store {} and mountpoint {} must not contain each other", s.display(), m.display());
        Ok(())
    }

    pub fn store_path(&self) -> Result<PathBuf> {
        expand_tilde(&self.store)
    }

    pub fn store_path_for(&self, home: &Path) -> Result<PathBuf> {
        expand_tilde_for(&self.store, home)
    }

    pub fn mountpoint_path(&self) -> Result<PathBuf> {
        expand_tilde(&self.mountpoint)
    }

    pub fn mountpoint_path_for(&self, home: &Path) -> Result<PathBuf> {
        expand_tilde_for(&self.mountpoint, home)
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

    /// Atomic replace (temp file + rename). When running as root, restores ownership to the
    /// target user / config parent directory owner so `disk.toml` never becomes `root:wheel`.
    pub fn save(&self, path: &Path) -> Result<()> {
        let owner = config_target_owner(path);
        if let Some((_, _, ref home)) = owner {
            self.validate_for_home(home)?;
        } else {
            self.validate()?;
        }
        if let Some(d) = path.parent() {
            if let Some((uid, gid, ref home)) = owner {
                create_dirs_owned_under(d, home, uid, gid)?;
            } else {
                create_dirs(d)?;
            }
        }
        write_atomic_owned(path, self.render()?.as_bytes(), owner.map(|(u, g, _)| (u, g)))
    }
}

/// When running as root (`geteuid() == 0`), returns `(uid, gid, home)` of the target user owning
/// `path` (or its parent dir / `/Users/<name>` / `SUDO_USER`) so saved configs stay user-owned.
fn config_target_owner(path: &Path) -> Option<(u32, u32, PathBuf)> {
    if unsafe { libc::geteuid() } != 0 {
        return None;
    }
    use std::os::unix::fs::MetadataExt;
    if let Ok(md) = std::fs::symlink_metadata(path) {
        if md.uid() != 0 {
            let home = lookup_user_by_uid(md.uid()).map(|r| r.home).unwrap_or_else(|_| PathBuf::from("/"));
            return Some((md.uid(), md.gid(), home));
        }
    }
    if let Some(parent) = path.parent() {
        if let Ok(md) = std::fs::metadata(parent) {
            if md.uid() != 0 {
                let home = lookup_user_by_uid(md.uid()).map(|r| r.home).unwrap_or_else(|_| PathBuf::from("/"));
                return Some((md.uid(), md.gid(), home));
            }
        }
    }
    if let Ok(rec) = resolve_target_user(None, DEFAULT_LABEL, Some(path)) {
        if rec.uid != 0 {
            return Some((rec.uid, rec.gid, rec.home));
        }
    }
    None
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

/// Boot-time LaunchDaemon that loads the krakenfs kext via `kmutil load`.
pub const KFS_LOAD_DAEMON_LABEL: &str = "com.kraken.krakenfs.load";
pub const KFS_LOAD_DAEMON_PLIST: &str = "/Library/LaunchDaemons/com.kraken.krakenfs.load.plist";

/// Checks whether `system/com.kraken.krakenfs.load` is not loaded in this boot session or
/// already exited with a non-zero exit code / signal (e.g. kext pending user approval or error),
/// returning a description if so.
fn kfs_load_job_failed() -> Option<String> {
    let Some(out) = system_launchctl_print(KFS_LOAD_DAEMON_LABEL) else {
        return Some("not loaded in this boot session".into());
    };
    kfs_load_job_failed_from_print(&out)
}

fn kfs_load_job_failed_from_print(out: &str) -> Option<String> {
    let field = |k: &str| {
        let prefix = format!("{k} = ");
        out.lines().map(str::trim).find_map(|l| l.strip_prefix(&prefix).map(|v| v.trim().to_string()))
    };
    let state = field("state").unwrap_or_default();
    if matches!(state.as_str(), "running" | "spawn scheduled" | "spawning" | "exiting") {
        return None;
    }
    let code_str = field("last exit code")?;
    if code_str.contains("never exited") || code_str.contains("never ran") {
        return None;
    }
    let num = code_str.split(|c: char| !c.is_ascii_digit() && c != '-').next().unwrap_or("");
    match num.parse::<i32>() {
        Ok(0) => None,
        Ok(_) => Some(format!("{KFS_LOAD_DAEMON_LABEL} exited with code {code_str}")),
        Err(_) if !code_str.is_empty() => Some(format!("{KFS_LOAD_DAEMON_LABEL} failed: {code_str}")),
        Err(_) => None,
    }
}

/// At login (or boot) the supervisor may start before the boot-time LaunchDaemon has loaded the
/// kext. A store that was served by the kext keeps its extended attributes natively, and over NFS
/// they would be invisible (quarantine included), so do not fall back at the first look: wait for
/// the device node — up to 120 s when the kext-loader LaunchDaemon plist is installed (stopping
/// early after 3 s if the loader job already exited non-zero), or at most 3 s when no loader plist
/// is installed (nothing will load the kext automatically); `KRAKEN_KFS_WAIT_SECS` overrides both.
pub fn wait_for_kext(configured: Frontend, say: &mut dyn FnMut(String)) {
    let has_load_plist = Path::new(KFS_LOAD_DAEMON_PLIST).exists();
    let secs = match configured {
        Frontend::Nfs => return,
        Frontend::Kext | Frontend::Auto if has_load_plist => 120,
        Frontend::Kext => 3,
        Frontend::Auto if kfs_mount_helper().exists() => 3,
        Frontend::Auto => return,
    };
    let secs = std::env::var("KRAKEN_KFS_WAIT_SECS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(secs);
    let check_loader = has_load_plist && std::env::var_os("KRAKEN_KFS_DEVICE").is_none();
    wait_for_device_inner(&kfs_device(), Duration::from_secs(secs), check_loader, say);
}

/// Polls for `dev` for up to `max`; true once it exists.
pub fn wait_for_device(dev: &Path, max: Duration, say: &mut dyn FnMut(String)) -> bool {
    wait_for_device_inner(dev, max, false, say)
}

fn wait_for_device_inner(dev: &Path, max: Duration, check_loader: bool, say: &mut dyn FnMut(String)) -> bool {
    if dev.exists() {
        return true;
    }
    if max.is_zero() {
        return false;
    }
    say(format!("waiting up to {:.0} s for the krakenfs kext ({} not present yet)", max.as_secs_f64(), dev.display()));
    let t0 = Instant::now();
    let mut last_job_check: Option<Instant> = None;
    while t0.elapsed() < max && !TERM.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        if dev.exists() {
            say(format!("krakenfs kext ready after {:.1} s", t0.elapsed().as_secs_f64()));
            return true;
        }
        if check_loader
            && t0.elapsed() >= Duration::from_secs(3)
            && last_job_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            last_job_check = Some(Instant::now());
            if let Some(why) = kfs_load_job_failed() {
                if !dev.exists() {
                    say(format!("krakenfs kext did not load ({why}); stopping wait after {:.1} s", t0.elapsed().as_secs_f64()));
                    return false;
                }
            }
        }
    }
    say(format!("krakenfs kext still not loaded after {:.1} s", t0.elapsed().as_secs_f64()));
    false
}

/// True if the calling process may pass `allow_other` to `mount_krakenfs` (`geteuid() == 0` or
/// membership in `vfs.generic.krakenfs.tunables.admin_group`, falling back to the `admin` group).
pub fn can_use_allow_other() -> bool {
    if unsafe { libc::geteuid() } == 0 {
        return true;
    }
    let mut admin_gid: i32 = -1;
    let mut len = std::mem::size_of::<i32>();
    let target_gid = if unsafe {
        libc::sysctlbyname(
            c"vfs.generic.krakenfs.tunables.admin_group".as_ptr(),
            &mut admin_gid as *mut i32 as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } == 0
        && admin_gid >= 0
    {
        admin_gid as u32
    } else if let Ok(g) = validate_group("admin") {
        g
    } else {
        return false;
    };
    if unsafe { libc::getegid() } == target_gid {
        return true;
    }
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if n <= 0 {
        return false;
    }
    let mut groups = vec![0 as libc::gid_t; n as usize];
    let got = unsafe { libc::getgroups(n, groups.as_mut_ptr()) };
    if got <= 0 {
        return false;
    }
    groups[..got as usize].contains(&target_gid)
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
    /// Target user's home directory (used for `~/` expansion and log resolution).
    pub home: PathBuf,
    /// Explicit target macOS username (from `--user` or root target resolution) so boot-daemon
    /// and launchd lookups never lose the target user when `--config` is outside `/Users/`.
    pub target_user: Option<String>,
}

impl DiskPaths {
    pub fn default_config() -> Result<PathBuf> {
        Ok(Self::default_config_for_home(&home_dir()?))
    }

    pub fn default_config_for_home(home: &Path) -> PathBuf {
        home.join("Library/Application Support/Kraken/disk.toml")
    }

    pub fn new(config: &Path) -> Result<Self> {
        let mut target_user = None;
        let home = if unsafe { libc::geteuid() } == 0 {
            match resolve_target_user(None, DEFAULT_LABEL, Some(config)).ok().filter(|r| r.uid != 0) {
                Some(r) => {
                    target_user = Some(r.name);
                    r.home
                }
                None => home_dir()?,
            }
        } else {
            home_dir()?
        };
        Ok(Self::new_for_home(config, &home)?.with_target_user(target_user))
    }

    pub fn new_for_home(config: &Path, home: &Path) -> Result<Self> {
        let config = if config.is_absolute() { config.to_path_buf() } else { std::env::current_dir()?.join(config) };
        let dir = config.parent().context("config path has no parent directory")?.to_path_buf();
        let stem = config.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "disk".into());
        let def = Self::default_config_for_home(home);
        let is_default = config == def
            || std::fs::canonicalize(&config).ok().zip(std::fs::canonicalize(&def).ok()).is_some_and(|(a, b)| a == b);
        let log = if is_default {
            home.join("Library/Logs/Kraken/disk.log")
        } else {
            dir.join(format!("{stem}.log"))
        };
        Ok(DiskPaths {
            state: dir.join(format!("{stem}-state.json")),
            lock: dir.join(format!("{stem}.lock")),
            log,
            bin_dir: dir.join("bin"),
            config,
            home: home.to_path_buf(),
            target_user: None,
        })
    }

    pub fn with_target_user(mut self, user: Option<String>) -> Self {
        self.target_user = user;
        self
    }

    pub fn agent_bin_dir(&self, label: &str) -> PathBuf {
        self.bin_dir.join(label)
    }

    pub fn load_config(&self) -> Result<DiskConfig> {
        DiskConfig::load_for_home(&self.config, &self.home)
    }

    pub fn store_path(&self, cfg: &DiskConfig) -> Result<PathBuf> {
        cfg.store_path_for(&self.home)
    }

    pub fn mountpoint_path(&self, cfg: &DiskConfig) -> Result<PathBuf> {
        cfg.mountpoint_path_for(&self.home)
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
            pending_files: x.hot_files.saturating_sub(x.hot_declined) + x.cow_files,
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

/// Fast-unpack NFS local cache stats (status.json `fast_unpack`, `kraken disk status --json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FastUnpackStatus {
    pub enabled: bool,
    pub cached_files: u64,
    pub cached_bytes: u64,
    pub hits: u64,
    pub unpacks: u64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_unpack: Option<FastUnpackStatus>,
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
        let same = (!self.store.is_empty() && Path::new(&self.store) == store)
            || std::fs::canonicalize(&self.store).ok().zip(std::fs::canonicalize(store).ok()).is_some_and(|(a, b)| a == b);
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
    /// True when managed by a boot-time LaunchDaemon (`/Library/LaunchDaemons/com.kraken.disk.<user>.plist`).
    pub boot_daemon: bool,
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
    /// Effective fast-unpack mode (live server value when running, else config + frontend default).
    pub fast_unpack: bool,
    /// Live fast-unpack cache statistics when reported by the running NFS server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_unpack_stats: Option<FastUnpackStatus>,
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
    write_atomic_owned(path, data, None)
}

fn write_atomic_owned(path: &Path, data: &[u8], owner: Option<(u32, u32)>) -> Result<()> {
    let tmp = tmp_path(path);
    let res = (|| -> Result<()> {
        {
            let mut f = std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        if let Some((uid, gid)) = owner {
            chown_path(&tmp, uid, gid);
        }
        std::fs::rename(&tmp, path).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
        if let Some(d) = path.parent().and_then(|d| std::fs::File::open(d).ok()) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// temp + rename (for files rewritten every few seconds whose loss costs nothing).
pub fn write_atomic_nosync(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = tmp_path(path);
    let res = (|| -> Result<()> {
        std::fs::write(&tmp, data).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Appends one JSON line `{"ts", "t", "pid", "event", ...fields}` to `<store>/maintenance.log`,
/// rotating it to `maintenance.log.1` beyond 4 MB. One `write(2)` per line (O_APPEND), so the
/// supervisor and the server can both append.
pub fn log_event(store: &Path, event: &str, fields: serde_json::Value) -> Result<()> {
    log_event_to(&store.join(MAINT_LOG_FILE), MAINT_LOG_ROTATE_BYTES, event, fields)
}

pub fn log_event_to(path: &Path, rotate_bytes: u64, event: &str, fields: serde_json::Value) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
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
    let mut lock_os = path.as_os_str().to_owned();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let _lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .ok()
        .inspect(|lf| {
            unsafe { libc::flock(lf.as_raw_fd(), libc::LOCK_EX) };
        });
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

/// The kernel mount table (`getfsstat(MNT_NOWAIT)`: thread-safe, never contacts a file server).
pub fn mounts() -> Vec<MountEntry> {
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return vec![];
    }
    let mut cap = count as usize + 16;
    for attempt in 0..3 {
        let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; cap];
        let byte_len = (buf.len() * std::mem::size_of::<libc::statfs>()).min(libc::c_int::MAX as usize) as libc::c_int;
        let n = unsafe { libc::getfsstat(buf.as_mut_ptr(), byte_len, libc::MNT_NOWAIT) };
        if n <= 0 {
            return vec![];
        }
        if (n as usize) < cap || attempt == 2 {
            buf.truncate((n as usize).min(cap));
            return buf
                .iter()
                .map(|s| MountEntry {
                    from: cstr_field(&s.f_mntfromname),
                    on: PathBuf::from(cstr_field(&s.f_mntonname)),
                    fstype: cstr_field(&s.f_fstypename),
                    fsid: fsid_val(&s.f_fsid),
                })
                .collect();
        }
        cap *= 2;
    }
    vec![]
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
    mount_volume_at(cfg, &mnt)
}

fn mount_volume_at(cfg: &DiskConfig, mnt: &Path) -> Result<()> {
    let out = output_with_timeout(
        Command::new("/sbin/mount_nfs").arg("-o").arg(mount_options(cfg.port)).arg(mount_spec(&cfg.name)).arg(mnt),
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
        if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut cwd as *mut _ as *mut _, sz) } == sz {
            for (what, v) in [("cwd", &cwd.pvi_cdir), ("root", &cwd.pvi_rdir)] {
                let vp = vip_path(v);
                if !vp.is_empty() && inside(&vp) {
                    found.push(format!("{} {what}: {vp}", proc_label(pid)));
                }
            }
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

fn plist_path_for_home(home: &Path, label: &str) -> Result<PathBuf> {
    service::validate_label(label)?;
    Ok(home.join("Library/LaunchAgents").join(format!("{label}.plist")))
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
    let _ = service::launchctl(&["enable", &format!("{}/{label}", service::gui_domain())]);
    service::launchctl(&["bootstrap", &service::gui_domain(), &plist.to_string_lossy()])?;
    ensure!(service::launchctl_print(label).is_some(), "launchctl bootstrap succeeded but {label} is not loaded");
    Ok(plist)
}

fn log_tail(path: &Path, lines: usize) -> String {
    use std::io::Seek;
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(65536);
    if start > 0 && f.seek(std::io::SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    let _ = f.read_to_end(&mut buf);
    let slice = if start > 0 {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => &buf[..],
        }
    } else {
        &buf[..]
    };
    let text = String::from_utf8_lossy(slice);
    let v: Vec<&str> = text.lines().collect();
    v[v.len().saturating_sub(lines)..].join("\n")
}

/// Waits until the supervisor reports the volume mounted and the mount table agrees.
pub fn wait_mounted(paths: &DiskPaths, cfg: &DiskConfig, timeout: Duration) -> Result<()> {
    let mnt = paths.mountpoint_path(cfg)?;
    wait_mounted_at(paths, &mnt, timeout)
}

fn wait_mounted_at(paths: &DiskPaths, mnt: &Path, timeout: Duration) -> Result<()> {
    let t0 = Instant::now();
    loop {
        let st = SupervisorState::load(&paths.state);
        if st.mounted && st.pid.is_some_and(pid_alive) && disk_mounted_at(mnt) {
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
    let expanded = expand_tilde(&p.to_string_lossy())?;
    let p = if expanded.is_absolute() { expanded } else { std::env::current_dir()?.join(expanded) };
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
    if let Some(bl) = boot_daemon_for(paths, label) {
        bail!("Kraken Disk is managed by boot LaunchDaemon {bl}; manage it with `sudo kraken disk boot-daemon ...` (or run `sudo kraken disk boot-daemon uninstall` to switch back to a per-user LaunchAgent)");
    }
    ensure!(unsafe { libc::geteuid() } != 0, "set up Kraken Disk as your own user, without sudo");
    service::validate_label(label)?;
    progress("checking configuration");
    let existing = if paths.config.exists() { Some(paths.load_config()?) } else { None };
    let cfg = merge_setup(existing.as_ref(), opts)?;
    let (store, mnt) = (paths.store_path(&cfg)?, paths.mountpoint_path(&cfg)?);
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
    match std::fs::symlink_metadata(&mnt) {
        Ok(m) if !m.file_type().is_dir() => bail!("mountpoint {} exists and is not a directory", mnt.display()),
        Ok(_) => {
            if std::fs::read_dir(&mnt)?.filter_map(|e| e.ok()).any(|e| e.file_name() != ".DS_Store") {
                bail!("mountpoint {} is a non-empty directory (mounting would hide its contents)", mnt.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("stat {}", mnt.display())),
    }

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
    if cfg.disk_frontend().resolve().0 == Frontend::Nfs && port_listening(cfg.port) {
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
    if let Some(bl) = boot_daemon_for(paths, label) {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "Kraken Disk is managed by boot LaunchDaemon {bl}; start it with `sudo kraken disk start` (or `sudo kraken disk boot-daemon install`)"
        );
        progress("checking configuration");
        let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
        let sup = SupervisorState::load(&paths.state);
        let mnt = paths.mountpoint_path(&cfg)?;
        if system_launchctl_print(&bl).is_some() {
            if sup.supervisor_alive() && disk_mounted_at(&mnt) {
                return Ok(format!("already running: {} mounted at {}", cfg.name, mnt.display()));
            }
            progress("starting the daemon");
            service::launchctl(&["kickstart", &format!("system/{bl}")])?;
        } else {
            progress("starting the daemon");
            let plist = boot_daemon_plist_path(&bl)?;
            let _ = service::launchctl(&["enable", &format!("system/{bl}")]);
            service::launchctl(&["bootstrap", "system", &plist.to_string_lossy()])?;
            ensure!(system_launchctl_print(&bl).is_some(), "launchctl bootstrap succeeded but system/{bl} is not loaded");
        }
        progress("waiting for the volume");
        wait_mounted(paths, &cfg, wait)?;
        progress("mounted");
        return Ok(format!("started: {} mounted at {}", cfg.name, mnt.display()));
    }
    ensure!(unsafe { libc::geteuid() } != 0, "start Kraken Disk as your own user, without sudo");
    progress("checking configuration");
    let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let sup = SupervisorState::load(&paths.state);
    let mnt = paths.mountpoint_path(&cfg)?;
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
    if let Some(bl) = boot_daemon_for(paths, label) {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "Kraken Disk is managed by boot LaunchDaemon {bl}; upgrade it with `sudo kraken disk upgrade`"
        );
        progress("checking configuration");
        let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
        let mnt = paths.mountpoint_path(&cfg)?;
        progress("installing binaries");
        let rec = boot_daemon_user_record(&bl, &paths.config);
        let bin_dir = paths.agent_bin_dir(&bl);
        let created_bin_parent = !paths.bin_dir.exists();
        let created_bin_dir = !bin_dir.exists();
        if let Some(ref r) = rec {
            create_dirs_owned_under(&bin_dir, &r.home, r.uid, r.gid)?;
        }
        let program = install_binaries(paths, &bl, exe)?;
        if let Some(ref r) = rec {
            if created_bin_parent || is_strictly_under(&paths.bin_dir, &r.home) {
                chown_path(&paths.bin_dir, r.uid, r.gid);
            }
            if created_bin_dir || is_strictly_under(&bin_dir, &r.home) {
                chown_path(&bin_dir, r.uid, r.gid);
            }
            chown_path(&program, r.uid, r.gid);
            chown_path(&bin_dir.join("kraken-nfs"), r.uid, r.gid);
        }
        if kfs_mounted_at(&mnt) {
            refuse_if_busy(&mnt, force, "updating the kext front-end restarts the volume", "the new version starts with the next reboot or `sudo kraken disk start`; `sudo kraken disk upgrade --force` restarts now")?;
            progress("restarting the disk");
            stop(paths, label)?;
            let started = start(paths, label, exe, wait, progress)?;
            return Ok(format!("updated {}: {started}", cfg.name));
        }
        let sup = SupervisorState::load(&paths.state);
        let store = paths.store_path(&cfg)?;
        let old_server = ServerStatus::load(&store).filter(|s| s.server_alive_for(&store)).map(|s| s.pid);
        match sup.pid.filter(|_| sup.supervisor_alive()) {
            Some(pid) => {
                progress("handing over to the new version");
                ensure!(unsafe { libc::kill(pid as i32, libc::SIGUSR1) } == 0, "signal supervisor {pid}: {}", std::io::Error::last_os_error());
                let t0 = Instant::now();
                loop {
                    let now = SupervisorState::load(&paths.state);
                    let new_sup = now.pid.is_some_and(|p| p != pid) && now.supervisor_alive();
                    let server = ServerStatus::load(&store).filter(|s| s.server_alive_for(&store) && Some(s.pid) != old_server);
                    let mounted_ok = match cfg.disk_frontend() {
                        Frontend::Nfs => nfs_mounted_at(&mnt),
                        Frontend::Kext | Frontend::Auto => kfs_mounted_at(&mnt) || nfs_mounted_at(&mnt),
                    };
                    if new_sup && server.is_some() && mounted_ok {
                        break;
                    }
                    ensure!(t0.elapsed() < wait, "the new version did not take over within {:.0}s (see {})", wait.as_secs_f64(), paths.log.display());
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            None => {
                if system_launchctl_print(&bl).is_none() {
                    return Ok(format!("updated {}: the boot daemon is stopped and stays stopped until `sudo kraken disk start`", cfg.name));
                }
                progress("restarting the disk");
                service::launchctl(&["kickstart", &format!("system/{bl}")])?;
                wait_mounted(paths, &cfg, wait)?;
            }
        }
        progress("mounted");
        return Ok(format!("updated {}: new version running, mounted at {}", cfg.name, mnt.display()));
    }
    ensure!(unsafe { libc::geteuid() } != 0, "upgrade Kraken Disk as your own user, without sudo");
    service::validate_label(label)?;
    progress("checking configuration");
    let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let mnt = paths.mountpoint_path(&cfg)?;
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
    let store = paths.store_path(&cfg)?;
    let old_server = ServerStatus::load(&store).filter(|s| s.server_alive_for(&store)).map(|s| s.pid);
    match sup.pid.filter(|_| sup.supervisor_alive()) {
        Some(pid) => {
            progress("handing over to the new version");
            ensure!(unsafe { libc::kill(pid as i32, libc::SIGUSR1) } == 0, "signal supervisor {pid}: {}", std::io::Error::last_os_error());
            let t0 = Instant::now();
            loop {
                let now = SupervisorState::load(&paths.state);
                let new_sup = now.pid.is_some_and(|p| p != pid) && now.supervisor_alive();
                let server = ServerStatus::load(&store).filter(|s| s.server_alive_for(&store) && Some(s.pid) != old_server);
                let mounted_ok = match cfg.disk_frontend() {
                    Frontend::Nfs => nfs_mounted_at(&mnt),
                    Frontend::Kext | Frontend::Auto => kfs_mounted_at(&mnt) || nfs_mounted_at(&mnt),
                };
                if new_sup && server.is_some() && mounted_ok {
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
    if let Some(bl) = boot_daemon_for(paths, label) {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "Kraken Disk is managed by boot LaunchDaemon {bl}; stop it with `sudo kraken disk stop` (or `sudo kraken disk boot-daemon uninstall`)"
        );
        if let Some(m) = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok()).filter(|m| nfs_mounted_at(m)) {
            let _ = sys_unmount(&m, 0, Duration::from_secs(10));
        }
        let kext = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok()).filter(|m| kfs_mounted_at(m));
        let busy = kext.as_ref().and_then(|m| processes_using(m).ok()).unwrap_or_default();
        let was_loaded = system_bootout_and_wait(&bl)?;
        let mnt = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok());
        let still = mnt.as_ref().is_some_and(|m| if kext.is_some() { disk_mounted_at(m) } else { nfs_mounted_at(m) });
        let busy = if busy.is_empty() { String::new() } else { format!(" (in use by: {})", busy.iter().take(8).cloned().collect::<Vec<_>>().join(", ")) };
        return Ok(format!(
            "{bl}: {}{}",
            if was_loaded { "stopped (boot daemon unloaded)" } else { "was not running" },
            if still { format!("; WARNING: {} is still mounted{busy}", mnt.unwrap().display()) } else { String::new() }
        ));
    }
    ensure!(unsafe { libc::geteuid() } != 0, "stop Kraken Disk as your own user, without sudo");
    service::validate_label(label)?;
    // Unmount from THIS process (the user's Terminal, the Kraken app, the uninstaller) before
    // the agent is unloaded: done by the LaunchAgent itself, the unmount waits on a TCC prompt
    // for its ad-hoc identity (see `upgrade`). The supervisor then sees an eject and stops its
    // server; if this unmount fails (busy), the supervisor still unmounts on SIGTERM.
    if let Some(m) = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok()).filter(|m| nfs_mounted_at(m)) {
        let _ = sys_unmount(&m, 0, Duration::from_secs(10));
    }
    let kext = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok()).filter(|m| kfs_mounted_at(m));
    let busy = kext.as_ref().and_then(|m| processes_using(m).ok()).unwrap_or_default();
    let was_loaded = service::bootout_and_wait(label)?;
    let plist = plist_path(label)?;
    let removed = std::fs::remove_file(&plist).is_ok();
    let mnt = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok());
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
    let mut cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let mnt = paths.mountpoint_path(&cfg)?;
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
/// and it is empty (ignoring Finder's `.DS_Store`). Best effort.
pub fn remove_bare_mountpoint(m: &Path) {
    if mount_at(m).is_some() {
        return;
    }
    let dir = m.to_path_buf();
    let _ = with_deadline(Duration::from_secs(3), move || {
        let Ok(md) = std::fs::symlink_metadata(&dir) else { return };
        if !md.file_type().is_dir() {
            return;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        let mut has_ds_store = false;
        for e in rd {
            let Ok(e) = e else { return };
            if e.file_name() == ".DS_Store" {
                has_ds_store = true;
            } else {
                return;
            }
        }
        if has_ds_store {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_file(dir.join(".DS_Store"));
        }
        let _ = std::fs::remove_dir(&dir);
    });
}

/// Err while programs use files on the mounted disk ("in use by: …"); Ok when it is idle or not
/// mounted. The same check `upgrade` makes before a kext-mode restart.
pub fn ensure_idle(paths: &DiskPaths) -> Result<()> {
    let Some(mnt) = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok()) else { return Ok(()) };
    if mount_at(&mnt).is_none() {
        return Ok(());
    }
    refuse_if_busy(&mnt, false, "not stopping the disk", "quit those programs and try again")
}

/// Removes the LaunchAgent (or boot LaunchDaemon when run as root) and the binary copies. Config,
/// store and logs stay.
pub fn uninstall(paths: &DiskPaths, label: &str) -> Result<String> {
    if let Some(bl) = boot_daemon_for(paths, label) {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "Kraken Disk is managed by boot LaunchDaemon {bl}; uninstall it with `sudo kraken disk uninstall` or `sudo kraken disk boot-daemon uninstall`"
        );
        let msg = stop(paths, label)?;
        if let Some(m) = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok()) {
            remove_bare_mountpoint(&m);
        }
        let plist = boot_daemon_plist_path(&bl)?;
        match std::fs::remove_file(&plist) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", plist.display())),
        }
        let dir = paths.agent_bin_dir(&bl);
        let removed_bin = dir.exists();
        if removed_bin {
            std::fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
            let _ = std::fs::remove_dir(&paths.bin_dir);
        }
        ensure!(!plist.exists() && system_launchctl_print(&bl).is_none(), "system/{bl} is still installed");
        return Ok(format!(
            "{msg}; uninstalled (plist {}, binaries {}); kept config {} and the store",
            plist.display(),
            if removed_bin { "removed" } else { "not present" },
            paths.config.display()
        ));
    }
    ensure!(unsafe { libc::geteuid() } != 0, "uninstall as your own user, without sudo");
    let msg = stop(paths, label)?;
    if let Some(m) = paths.load_config().ok().and_then(|c| paths.mountpoint_path(&c).ok()) {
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
    let mut cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let old_profile = std::mem::replace(&mut cfg.profile, profile.as_str().into());
    cfg.save(&paths.config)?;
    let sup = SupervisorState::load(&paths.state);
    if !sup.supervisor_alive() {
        return Ok(format!("profile {} -> {} (disk not running; applies at next start)", old_profile, cfg.profile));
    }
    let pid = sup.pid.unwrap();
    ensure!(unsafe { libc::kill(pid as i32, libc::SIGHUP) } == 0, "signal supervisor {pid}: {}", std::io::Error::last_os_error());
    Ok(format!("profile {} -> {} (sent to running disk, supervisor pid {pid}): applied live, no restart", old_profile, cfg.profile))
}

/// Sets the front-end in the config. A running disk served by another front-end than the new
/// setting resolves to is stopped and started again at the same mountpoint (links into it keep
/// working); refused while files on it are open unless `force`.
pub fn set_frontend(paths: &DiskPaths, label: &str, frontend: Frontend, exe: &Path, wait: Duration, force: bool, progress: &dyn Fn(&str)) -> Result<String> {
    let boot_label = boot_daemon_for(paths, label);
    if let Some(ref bl) = boot_label {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "Kraken Disk is managed by boot LaunchDaemon {bl}; change front-end with `sudo kraken disk set-frontend {}`",
            frontend.as_str()
        );
    } else {
        ensure!(unsafe { libc::geteuid() } != 0, "change front-end as your own user, without sudo");
    }
    service::validate_label(label)?;
    let mut cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let old = cfg.frontend.clone();
    let mnt = paths.mountpoint_path(&cfg)?;
    let (want, why) = frontend.resolve();
    let why = why.map(|w| format!("; {w}")).unwrap_or_default();
    let save_cfg = |cfg: &DiskConfig| -> Result<()> {
        cfg.save(&paths.config)?;
        if let Some(ref bl) = boot_label {
            if let Some(r) = boot_daemon_user_record(bl, &paths.config) {
                chown_path(&paths.config, r.uid, r.gid);
            }
        }
        Ok(())
    };
    let serving = serving_frontend(&mnt).filter(|_| SupervisorState::load(&paths.state).supervisor_alive());
    let Some(serving) = serving else {
        cfg.frontend = frontend.as_str().into();
        save_cfg(&cfg)?;
        return Ok(format!("front-end {old} -> {} (disk not running; {} at next start{why})", cfg.frontend, want.as_str()));
    };
    if serving == want {
        cfg.frontend = frontend.as_str().into();
        save_cfg(&cfg)?;
        return Ok(format!("front-end {old} -> {}: already served by {}{why}", cfg.frontend, want.as_str()));
    }
    refuse_if_busy(&mnt, force, &format!("switching from {} to {} remounts the volume", serving.as_str(), want.as_str()), "close them, or pass --force")?;
    cfg.frontend = frontend.as_str().into();
    save_cfg(&cfg)?;
    progress("stopping the disk");
    stop(paths, label)?;
    start(paths, label, exe, wait, progress)?;
    let now = serving_frontend(&mnt).map_or("-", |f| f.as_str());
    Ok(format!("front-end {old} -> {}: remounted at {} (served by {now}{why})", cfg.frontend, mnt.display()))
}

/// Options `kraken disk set-option` knows: (CLI name, disk.toml / control-socket name); also
/// `kext-<feature>` for every `KEXT_FEATURES` entry.
pub const OPTIONS: &[(&str, &str)] = &[("jpeg-xl", "jpeg_xl"), ("fast-unpack", "fast_unpack")];

/// `kraken disk set-option kext-<feature> on|off`: edits disk.toml `kext_features`. The kext takes
/// mount options only at mount time, so a running disk keeps what it has until it is mounted
/// again (`kraken disk stop --if-idle` + `kraken disk start`, a restart, a login).
fn set_kext_feature(paths: &DiskPaths, feature: &str, on: bool) -> Result<String> {
    let mut cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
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
/// control socket (`{"cmd":"set_option","name":"...","value":...}`), which applies it live.
pub fn set_option(paths: &DiskPaths, name: &str, value: &str) -> Result<String> {
    let parse_bool = |v: &str| match v.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        v => Err(anyhow::anyhow!("{name}: expected on or off, got {v}")),
    };
    if let Some(f) = name.strip_prefix("kext-").and_then(|f| KEXT_FEATURES.iter().find(|k| k.0 == f)) {
        return set_kext_feature(paths, f.0, parse_bool(value)?);
    }
    let key = OPTIONS
        .iter()
        .find(|(cli, key)| *cli == name || *key == name)
        .map(|o| o.1)
        .with_context(|| {
            format!(
                "unknown option {name} (known: {})",
                OPTIONS
                    .iter()
                    .map(|o| o.0.to_string())
                    .chain(KEXT_FEATURES.iter().map(|k| format!("kext-{}", k.0)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    let mut cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let store = paths.store_path(&cfg)?;
    let state = |b: bool| if b { "on" } else { "off" };
    match key {
        "jpeg_xl" => {
            let on = parse_bool(value)?;
            let old = cfg.jpeg_xl;
            cfg.jpeg_xl = on;
            cfg.save(&paths.config)?;
            match send_control(&store, &serde_json::json!({"cmd": "set_option", "name": key, "value": on})) {
                Ok(_) => Ok(format!(
                    "{name} {} -> {} (applied live by the running disk{})",
                    state(old),
                    state(on),
                    if on { ": JPEGs are converted in the background while the disk is idle" } else { ": converted JPEGs are restored in the background" }
                )),
                Err(e) if ServerStatus::load(&store).is_some_and(|s| s.server_alive_for(&store)) => {
                    Err(e.context(format!("{name} saved in {}, but the running server did not take it", paths.config.display())))
                }
                Err(_) => Ok(format!("{name} {} -> {} (disk not running; applies at next start)", state(old), state(on))),
            }
        }
        "fast_unpack" => {
            let new_val: Option<bool> = match value.to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" | "1" => Some(true),
                "off" | "false" | "no" | "0" => Some(false),
                "auto" | "default" => None,
                v => bail!("{name}: expected on, off, or auto, got {v}"),
            };
            let opt_str = |v: Option<bool>| match v {
                Some(true) => "on",
                Some(false) => "off",
                None => "auto",
            };
            let old = cfg.fast_unpack;
            cfg.fast_unpack = new_val;
            cfg.save(&paths.config)?;
            let json_val = match new_val {
                Some(b) => serde_json::json!(b),
                None => serde_json::Value::Null,
            };
            match send_control(&store, &serde_json::json!({"cmd": "set_option", "name": key, "value": json_val})) {
                Ok(_) => Ok(format!("{name} {} -> {} (applied live by the running disk)", opt_str(old), opt_str(new_val))),
                Err(e) if ServerStatus::load(&store).is_some_and(|s| s.server_alive_for(&store)) => {
                    Err(e.context(format!("{name} saved in {}, but the running server did not take it", paths.config.display())))
                }
                Err(_) => Ok(format!("{name} {} -> {} (disk not running; applies at next start)", opt_str(old), opt_str(new_val))),
            }
        }
        _ => bail!("unknown option {name}"),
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
    let boot_label = boot_daemon_for(paths, label);
    let is_boot_daemon = boot_label.is_some();
    let (eff_label, installed, agent_loaded) = match &boot_label {
        Some(bl) => (bl.as_str(), true, system_launchctl_print(bl).is_some()),
        None => (
            label,
            plist_path_for_home(&paths.home, label).is_ok_and(|p| p.exists()),
            service::validate_label(label).is_ok()
                && match &paths.target_user {
                    Some(u) => lookup_user_by_name(u).ok().is_some_and(|r| gui_launchctl_print(r.uid, label).is_some()),
                    None => service::launchctl_print(label).is_some(),
                },
        ),
    };
    let mut st = DiskStatus {
        config: paths.config.to_string_lossy().into_owned(),
        label: eff_label.into(),
        installed,
        boot_daemon: is_boot_daemon,
        agent_loaded,
        health: HEALTH_OK.into(),
        source: "none".into(),
        realtime: true,
        ..Default::default()
    };
    if !paths.config.exists() {
        return Ok(st);
    }
    let cfg = match paths.load_config() {
        Ok(c) => c,
        Err(e) => {
            st.error = Some(format!("{e:#}"));
            st.health = HEALTH_ERRORS.into();
            return Ok(st);
        }
    };
    st.configured = true;
    let (store, mnt) = (paths.store_path(&cfg)?, paths.mountpoint_path(&cfg)?);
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
    let is_nfs = match serving {
        Some(f) => f == Frontend::Nfs,
        None => cfg.disk_frontend().resolve().0 == Frontend::Nfs,
    };
    st.fast_unpack = cfg.fast_unpack_enabled(is_nfs);
    let sup = SupervisorState::load(&paths.state);
    let lock_holder = service::RunLock::holder(&paths.lock);
    if sup.supervisor_alive() {
        st.supervisor_pid = sup.pid;
        st.error = sup.last_error.clone();
        st.frontend_fallback = sup.frontend_fallback.clone();
    } else if let Some(ref holder) = lock_holder {
        if let Ok(pid) = holder.parse::<u32>() {
            if pid != 0 && pid != std::process::id() && pid_alive(pid) {
                st.supervisor_pid = Some(pid);
            }
        }
    }
    let server = ServerStatus::load(&store);
    let fill_from_server = |st: &mut DiskStatus, s: &ServerStatus, alive: bool| {
        st.space = s.space.clone();
        st.active_profile = Some(s.active_profile.clone()).filter(|p| !p.is_empty());
        st.status_age_s = Some((s.age_s() * 10.0).round() / 10.0);
        st.sealing = alive && s.sealing;
        st.compacting = alive && s.compacting;
        st.scrubbing = alive && s.scrubbing;
        st.recompressing = alive && s.recompressing;
        st.restart_pending = alive && s.restart_needed;
        // Servers before the real-time engine did not publish a backlog: their pending tier is it.
        (st.ingest_backlog_files, st.ingest_backlog_bytes) = if s.realtime { (s.ingest_backlog_files, s.ingest_backlog_bytes) } else { (s.space.pending_files, s.space.pending_bytes) };
        fill_maintenance(st, &s.maintenance);
        if !s.media.job.is_empty() {
            st.media = s.media.clone();
        }
        if alive {
            if let Some(ref fu) = s.fast_unpack {
                st.fast_unpack = fu.enabled;
                st.fast_unpack_stats = Some(fu.clone());
            }
        }
    };
    match &server {
        Some(s) if s.server_alive_for(&store) => {
            st.server_running = true;
            st.server_pid = Some(s.pid);
            st.source = "server".into();
            fill_from_server(&mut st, s, true);
        }
        _ if st.supervisor_pid.is_some() || lock_holder.is_some() => {
            // The supervisor holds the lock (starting / waiting for kext / restarting the server):
            // never open Store directly and compete with kraken-nfs for kraken.redb.
            if let Some(s) = &server {
                st.source = "stale".into();
                fill_from_server(&mut st, s, false);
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
                    fill_from_server(&mut st, s, false);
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
    let when = if st.boot_daemon {
        ", starts at Mac startup (before login)"
    } else if st.installed {
        ", starts at login"
    } else {
        ""
    };
    println!("  agent:    {} {}{when}", st.label, if st.agent_loaded { "loaded" } else { "not loaded" });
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

const DISK_LOG_ROTATE_BYTES: u64 = 8 << 20;

fn same_fd_file(fd: libc::c_int, file: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = file.metadata() else { return false };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd, &mut st) == 0 && st.st_dev as u64 == md.dev() && st.st_ino == md.ino() }
}

/// Shared, self-rotating log sink for both the supervisor and its piped `kraken-nfs` child.
/// Because `kraken-nfs` writes to pipes drained into `LogSink` instead of inheriting the log file
/// FD directly, rotating `disk.log` -> `disk.log.1` immediately moves both supervisor and server
/// output onto the fresh `disk.log` inode (neither ever writes to a rotated/unlinked inode).
struct LogSink {
    path: PathBuf,
    max_bytes: u64,
    file: Mutex<Option<std::fs::File>>,
    mirror_stderr: bool,
}

impl LogSink {
    fn open(path: PathBuf, max_bytes: u64) -> Self {
        if let Some(d) = path.parent() {
            let _ = create_dirs(d);
        }
        let file = Self::open_append(&path);
        let mirror_stderr = match &file {
            Some(f) => !same_fd_file(libc::STDERR_FILENO, f),
            None => true,
        };
        let sink = Self {
            path,
            max_bytes,
            file: Mutex::new(file),
            mirror_stderr,
        };
        sink.maybe_rotate();
        sink
    }

    fn open_append(path: &Path) -> Option<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()
    }

    fn rotate_locked(&self, guard: &mut Option<std::fs::File>) {
        use std::os::unix::fs::MetadataExt;
        let cur_md = guard.as_ref().and_then(|f| f.metadata().ok());
        let disk_md = std::fs::symlink_metadata(&self.path).ok();
        match (cur_md, disk_md) {
            (Some(fmd), Some(dmd)) if dmd.file_type().is_file() && fmd.dev() == dmd.dev() && fmd.ino() == dmd.ino() => {
                if fmd.len() > self.max_bytes {
                    let mut rotated = self.path.as_os_str().to_owned();
                    rotated.push(".1");
                    if std::fs::rename(&self.path, PathBuf::from(rotated)).is_ok() {
                        *guard = Self::open_append(&self.path);
                        reopen_rotated_stdio(&self.path, fmd.dev(), fmd.ino());
                    }
                }
            }
            (Some(fmd), _) => {
                // External rotation or deletion: reopen the live path and keep stdio synced.
                *guard = Self::open_append(&self.path);
                reopen_rotated_stdio(&self.path, fmd.dev(), fmd.ino());
            }
            (None, Some(dmd)) if dmd.file_type().is_file() && dmd.len() > self.max_bytes => {
                let mut rotated = self.path.as_os_str().to_owned();
                rotated.push(".1");
                if std::fs::rename(&self.path, PathBuf::from(rotated)).is_ok() {
                    *guard = Self::open_append(&self.path);
                    reopen_rotated_stdio(&self.path, dmd.dev(), dmd.ino());
                }
            }
            (None, _) => {
                *guard = Self::open_append(&self.path);
            }
        }
    }

    fn maybe_rotate(&self) {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        self.rotate_locked(&mut guard);
    }

    fn write_all(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        {
            let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
            self.rotate_locked(&mut guard);
            if let Some(f) = guard.as_mut() {
                let _ = f.write_all(bytes);
            }
        }
        if self.mirror_stderr {
            let _ = std::io::stderr().write_all(bytes);
        }
    }

    fn write_line(&self, msg: &str) {
        let line = format!("{} kraken disk[{}]: {msg}\n", iso8601(now_secs()), std::process::id());
        self.write_all(line.as_bytes());
    }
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
    /// Shared rotating log sink (supervisor + piped `kraken-nfs` stdout/stderr).
    log: Arc<LogSink>,
    /// Number of active `kraken-nfs` pipe-relay threads (signaled on exit to flush logs cleanly).
    active_relays: Arc<(Mutex<usize>, Condvar)>,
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
    fn say(&self, msg: impl AsRef<str>) {
        self.log.write_line(msg.as_ref());
    }

    fn spawn_log_relay<R: Read + Send + 'static>(&self, mut reader: R) {
        let sink = self.log.clone();
        let active = self.active_relays.clone();
        {
            let mut n = active.0.lock().unwrap_or_else(|e| e.into_inner());
            *n += 1;
        }
        let spawned = std::thread::Builder::new().name("disk-log-relay".into()).spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => sink.write_all(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let mut n = active.0.lock().unwrap_or_else(|e| e.into_inner());
            *n = n.saturating_sub(1);
            if *n == 0 {
                active.1.notify_all();
            }
        });
        if spawned.is_err() {
            let mut n = self.active_relays.0.lock().unwrap_or_else(|e| e.into_inner());
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.active_relays.1.notify_all();
            }
        }
    }

    fn drain_log_relays(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut n = self.active_relays.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n > 0 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, res) = self.active_relays.1.wait_timeout(n, rem).unwrap_or_else(|e| e.into_inner());
            n = guard;
            if res.timed_out() {
                break;
            }
        }
    }

    fn event(&self, event: &str, fields: serde_json::Value) {
        let _ = log_event(&self.store, event, fields);
    }

    fn save(&mut self) {
        self.state.server_pid = self.server.as_ref().map(|c| c.id());
        self.state.mounted = self.mounted();
        if let Err(e) = self.state.save(&self.paths.state) {
            self.say(format!("cannot write {}: {e:#}", self.paths.state.display()));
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
        self.say(&msg);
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
        self.say(format!("stopping stale kraken-nfs pid {} of {}", s.pid, self.store.display()));
        unsafe { libc::kill(s.pid as i32, libc::SIGTERM) };
        let t0 = Instant::now();
        while pid_alive(s.pid) && t0.elapsed() < Duration::from_secs(110) && !TERM.load(Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if TERM.load(Relaxed) {
            return;
        }
        if is_process_named(s.pid, "kraken-nfs") {
            unsafe { libc::kill(s.pid as i32, libc::SIGKILL) };
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn spawn_server(&mut self) -> Result<()> {
        let profile = self.cfg.disk_profile();
        let mut cmd = Command::new(&self.nfs_bin);
        cmd.arg(&self.store).arg("--auto").arg("--port").arg(self.cfg.port.to_string()).arg("--profile").arg(profile.as_str())
            .arg("--config").arg(&self.paths.config).arg("--export-name").arg(&self.cfg.name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.frontend == Frontend::Kext {
            // It mounts the volume itself (no TCP listener) and unmounts it on SIGTERM.
            cmd.arg("--frontend").arg("kfs").arg("--mountpoint").arg(&self.mnt).arg("--volname").arg(&self.cfg.name);
        }
        if let Ok(extra) = std::env::var("KRAKEN_DISK_SERVER_ARGS") {
            cmd.args(extra.split_whitespace());
        }
        let mut child = cmd.spawn().with_context(|| format!("start {}", self.nfs_bin.display()))?;
        if let Some(out) = child.stdout.take() {
            self.spawn_log_relay(out);
        }
        if let Some(err) = child.stderr.take() {
            self.spawn_log_relay(err);
        }
        match self.frontend {
            Frontend::Kext => self.say(format!("started kraken-nfs pid {} (profile {}, kext front-end at {})", child.id(), profile.as_str(), self.mnt.display())),
            _ => self.say(format!("started kraken-nfs pid {} (profile {}, port {})", child.id(), profile.as_str(), self.cfg.port)),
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
                    self.drain_log_relays(Duration::from_millis(500));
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
            match mount_volume_at(&self.cfg, &self.mnt) {
                Ok(()) => break,
                Err(_) if nfs_mounted_at(&self.mnt) => break, // the timed-out attempt got through
                Err(e) if t0.elapsed() < Duration::from_secs(30) && !TERM.load(Relaxed) && !nfs_mounted_at(&self.mnt) => {
                    self.say(format!("mount failed, retrying: {e:#}"));
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(e) => return Err(e),
            }
        }
        self.say(format!("mounted {} at {}", mount_spec(&self.cfg.name), self.mnt.display()));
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
                    self.drain_log_relays(Duration::from_millis(500));
                    bail!("kraken-nfs exited before mounting {} ({status})", self.mnt.display());
                }
            }
            if let Some(m) = mount_at(&self.mnt).filter(|m| m.fstype == KFS_FSTYPE) {
                self.say(format!("mounted {} at {} (kext front-end, {:.1}s)", m.from, self.mnt.display(), t0.elapsed().as_secs_f64()));
                self.event("mounted", serde_json::json!({"mountpoint": self.mnt, "spec": m.from, "frontend": "kext"}));
                self.state.mount_spec = m.from;
                self.state.last_error = None;
                self.save();
                return Ok(());
            }
            // A kraken-nfs without the kext front-end ignores --frontend and serves NFS (publishes port != 0).
            if ServerStatus::load(&self.store).is_some_and(|s| Some(s.pid) == self.server.as_ref().map(|c| c.id()) && s.port != 0)
                && port_listening(self.cfg.port)
            {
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
            let md = std::fs::symlink_metadata(&dir)?;
            if !md.file_type().is_dir() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "mountpoint is not a real directory"));
            }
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
                self.say(format!("{} item(s) in the bare mountpoint directory {} will be hidden by the mount (written while the disk was not mounted): {}{}",
                    hidden.len(), self.mnt.display(), names.join(", "), if hidden.len() > 5 { ", …" } else { "" }));
                self.event("hidden_under_mountpoint", serde_json::json!({"count": hidden.len(), "examples": names}));
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => self.say(format!("mountpoint {}: could not make it read-only: {e}", self.mnt.display())),
            None => self.say(format!("mountpoint {}: chmod did not return within 5s", self.mnt.display())),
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
            self.say(format!("unmounted a dead krakenfs mount at {}", self.mnt.display()));
            return;
        }
        match unmount_volume(&self.mnt, true) {
            Ok(_) => self.say(format!("unmounted a dead krakenfs mount at {}", self.mnt.display())),
            Err(e) => self.say(format!("dead krakenfs mount at {}: {e:#}", self.mnt.display())),
        }
    }

    /// The kext front-end cannot serve this session: NFS from now on.
    fn fall_back_to_nfs(&mut self, why: String) {
        self.say(format!("kext front-end unavailable ({why}): serving over NFS for this session"));
        self.event("frontend_fallback", serde_json::json!({"from": "kext", "to": "nfs", "reason": why}));
        self.frontend = Frontend::Nfs;
        self.state.frontend = Some(Frontend::Nfs.as_str().into());
        self.state.frontend_fallback = Some(why);
        self.save();
    }

    /// SIGTERM, wait (the server finishes a seal batch and checkpoints), SIGKILL as last resort.
    fn stop_server(&mut self, timeout: Duration) {
        self.stop_server_inner(timeout, false);
    }

    fn stop_server_inner(&mut self, timeout: Duration, log_busy_after_3s: bool) {
        let Some(mut child) = self.server.take() else { return };
        let pid = child.id();
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let t0 = Instant::now();
        let mut logged_busy = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.say(format!("kraken-nfs pid {pid} stopped ({status}) in {:.1}s", t0.elapsed().as_secs_f64()));
                    break;
                }
                Ok(None) if t0.elapsed() < timeout => {
                    if log_busy_after_3s && !logged_busy && t0.elapsed() >= Duration::from_secs(3) {
                        logged_busy = true;
                        if kfs_mounted_at(&self.mnt) {
                            let mnt = self.mnt.clone();
                            let busy = with_deadline(Duration::from_secs(3), move || processes_using(&mnt).unwrap_or_default()).unwrap_or_default();
                            if !busy.is_empty() {
                                self.say(format!("{} is in use by: {}", self.mnt.display(), busy.join(", ")));
                                self.event("busy", serde_json::json!({"processes": busy}));
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => {
                    self.say(format!("kraken-nfs pid {pid} did not stop within {:.0}s: killing it", timeout.as_secs_f64()));
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        self.drain_log_relays(Duration::from_millis(500));
        self.server_started = None;
        self.save();
    }

    /// A rename done in Finder (`VOLNAME_PENDING`, written by the server): into the config — the
    /// name only; the mountpoint stays.
    fn apply_volname_request(&mut self) {
        let p = self.store.join(VOLNAME_PENDING);
        let bytes = match std::fs::read(&p) {
            Ok(b) => b,
            Err(_) => return,
        };
        let Ok(raw) = String::from_utf8(bytes) else {
            let _ = std::fs::remove_file(&p);
            return;
        };
        let name = raw.trim().to_string();
        if validate_name(&name).is_err() || name == self.cfg.name {
            let _ = std::fs::remove_file(&p);
            return;
        }
        match self.paths.load_config() {
            Ok(mut cfg) => {
                let old = std::mem::replace(&mut cfg.name, name.clone());
                if let Err(e) = cfg.save(&self.paths.config) {
                    let _ = std::fs::remove_file(&p);
                    return self.fail(format!("rename to {name:?}: {e:#}"));
                }
                let _ = std::fs::remove_file(&p);
                self.say(format!("renamed {old:?} to {name:?} in Finder; the disk stays at {}", self.mnt.display()));
                self.event("renamed", serde_json::json!({"from": old, "to": name, "by": "finder"}));
                self.cfg.name = name;
                self.save();
            }
            Err(e) => {
                let _ = std::fs::remove_file(&p);
                self.fail(format!("rename to {name:?}: {e:#}"));
            }
        }
    }

    /// SIGHUP: re-read the config and forward the profile to the server, which applies it live
    /// (`Store::set_live_profile`: pool size, write codec, cache budget). Nothing waits for the
    /// volume to become idle; if the server cannot apply it live it exits with `EXIT_RESTART`
    /// and `serve` starts it again at once with the new profile.
    fn reload(&mut self) {
        let cfg = match self.paths.load_config() {
            Ok(c) => c,
            Err(e) => return self.fail(format!("reload config: {e:#}")),
        };
        let new = cfg.disk_profile();
        if self.paths.store_path(&cfg).ok() != Some(self.store.clone()) || self.paths.mountpoint_path(&cfg).ok() != Some(self.mnt.clone()) || cfg.port != self.cfg.port {
            self.say("store, mountpoint or port changed: run `kraken disk setup` to apply them (only the profile and the name are applied live)");
        }
        // `disk rename` renamed the mounted volume itself; the next start mounts with this name.
        self.cfg.name = cfg.name.clone();
        if cfg.frontend != self.cfg.frontend {
            self.say(format!("front-end set to {}: applies at the next start (`kraken disk set-frontend` remounts)", cfg.frontend));
        }
        self.cfg.profile = new.as_str().into();
        if let Some(child) = &self.server {
            unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
        }
        let running = self.state.server_profile.clone();
        self.say(format!("profile set to {} (server ran {}): applied live", new.as_str(), running.as_deref().unwrap_or("-")));
        if self.server.is_some() {
            self.state.server_profile = Some(new.as_str().into());
        }
        self.state.restart_pending = None;
        self.state.restart_deferred_since = None;
        self.event("profile_config", serde_json::json!({"profile": new.as_str(), "from": running, "applied": "live"}));
        self.save();
    }

    fn shutdown(&mut self, reason: &str) {
        self.say(format!("stopping ({reason})"));
        self.event("disk_stop", serde_json::json!({"reason": reason}));
        if self.frontend == Frontend::Kext {
            // Signal kraken-nfs immediately so clean shutdown never stalls on `processes_using` /
            // `canonicalize`; only log open holders if it fails to unmount/exit within 3 s.
            self.stop_server_inner(Duration::from_secs(110), true);
            self.clear_dead_kext_mount();
        } else if nfs_mounted_at(&self.mnt) {
            let t0 = Instant::now();
            match unmount_volume(&self.mnt, true) {
                Ok((n, first)) => {
                    self.say(format!("unmounted {} in {:.1}s ({n} attempt(s){})", self.mnt.display(), t0.elapsed().as_secs_f64(), first.as_ref().map(|f| format!("; first failure: {f}")).unwrap_or_default()));
                    self.event("unmounted", serde_json::json!({"secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0, "attempts": n, "first_failure": first}));
                }
                Err(e) => {
                    self.say(format!("{e:#}"));
                    self.event("unmount_failed", serde_json::json!({"error": format!("{e:#}")}));
                }
            }
        }
        self.stop_server(Duration::from_secs(110));
        if mount_at(&self.mnt).is_none() && std::fs::symlink_metadata(&self.mnt).is_ok_and(|m| m.file_type().is_dir()) {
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

fn reopen_rotated_stdio(log_path: &Path, old_dev: u64, old_ino: u64) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let points_to_old = |fd: libc::c_int| -> bool {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat(fd, &mut st) == 0 && st.st_dev as u64 == old_dev && st.st_ino == old_ino }
    };
    let need_stdout = points_to_old(libc::STDOUT_FILENO);
    let need_stderr = points_to_old(libc::STDERR_FILENO);
    if !need_stdout && !need_stderr {
        return;
    }
    let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log_path)
    else {
        return;
    };
    let raw = f.as_raw_fd();
    if need_stdout {
        unsafe { libc::dup2(raw, libc::STDOUT_FILENO) };
    }
    if need_stderr {
        unsafe { libc::dup2(raw, libc::STDERR_FILENO) };
    }
}

/// `kraken disk serve`: runs until SIGTERM/SIGINT (clean unmount + server stop, exit 0) or until
/// the user ejects the volume (exit 0, so launchd does not restart it).
pub fn serve(paths: &DiskPaths) -> Result<()> {
    TERM.store(false, Relaxed);
    HUP.store(false, Relaxed);
    HANDOFF.store(false, Relaxed);
    let cfg = paths.load_config()?;
    let _lock = service::RunLock::acquire(&paths.lock).map_err(|e| anyhow::anyhow!("another `kraken disk serve` is running for {}: {e:#}", paths.config.display()))?;
    let prev = SupervisorState::load(&paths.state);
    // Write initial supervisor state IMMEDIATELY after acquiring `paths.lock` (before wait_for_kext)
    // so `disk status` / Kraken.app sees the live supervisor and never competes for `kraken.redb`.
    {
        let mut init_state = SupervisorState {
            pid: Some(std::process::id()),
            started_at: Some(now_secs()),
            mounted: false,
            restarts: prev.restarts,
            ..Default::default()
        };
        let _ = init_state.save(&paths.state);
    }
    let log = Arc::new(LogSink::open(paths.log.clone(), DISK_LOG_ROTATE_BYTES));
    unsafe {
        libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_hup as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, on_usr1 as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
    let exe = std::env::current_exe()?;
    let nfs_bin = locate_nfs_bin(&exe)?;
    let (store, mnt) = (paths.store_path(&cfg)?, paths.mountpoint_path(&cfg)?);
    ensure!(store.join("kraken.redb").exists(), "no Kraken store at {} (run `kraken disk setup`)", store.display());
    // A volume still mounted over NFS (handed over by `disk upgrade`) is kept served as it is, so
    // there is nothing to wait for: waiting would leave it unserved (hung) meanwhile.
    if !nfs_mounted_at(&mnt) {
        wait_for_kext(cfg.disk_frontend(), &mut |m| log.write_line(&m));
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
        log,
        active_relays: Arc::new((Mutex::new(0), Condvar::new())),
    };
    sv.say(format!("serving {} at {} ({})", sv.store.display(), sv.mnt.display(), sv.nfs_bin.display()));
    sv.event("disk_start", serde_json::json!({"mountpoint": sv.mnt, "profile": sv.cfg.profile, "port": sv.cfg.port}));
    if let Some(why) = &fallback {
        sv.say(format!("front-end {}: serving over NFS ({why})", sv.cfg.frontend));
        sv.event("frontend_fallback", serde_json::json!({"from": "kext", "to": "nfs", "reason": why}));
    } else if frontend == Frontend::Kext {
        sv.say("front-end: kext");
    }
    sv.save();
    sv.stop_stale_server();
    sv.clear_dead_kext_mount();

    let mut backoff = Duration::from_millis(500);
    let mut was_mounted = false;
    let mut last_save = Instant::now();
    let mut last_log_check = Instant::now();
    loop {
        if TERM.load(Relaxed) {
            sv.shutdown("stopped");
            return Ok(());
        }
        if HUP.swap(false, Relaxed) {
            sv.reload();
        }
        sv.apply_volname_request();
        if last_log_check.elapsed() >= Duration::from_secs(60) {
            last_log_check = Instant::now();
            sv.log.maybe_rotate();
        }
        if HANDOFF.load(Relaxed) {
            // `disk upgrade`: the binaries were replaced in place; stop the server and exit
            // unsuccessfully so launchd starts the job again — the new supervisor keeps the
            // existing mount (`ensure_mounted`) and starts the new server on it. No unmount, so
            // no TCC "Network Volumes" prompt (see `upgrade`); open files survive, as they do a
            // server restart.
            sv.say("update: handing the mounted volume over to the new binaries");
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
                }
                Err(e) => {
                    was_mounted = false;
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
                    was_mounted = false;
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
                    sv.drain_log_relays(Duration::from_millis(500));
                    sv.server_started = None;
                    was_mounted = false;
                    sv.state.restarts += 1;
                    sv.state.last_restart = Some(iso8601(now_secs()));
                    sv.state.last_restart_reason = Some(format!("profile {} could not be applied live", sv.cfg.profile));
                    sv.say(format!("kraken-nfs pid {pid} stopped to apply profile {}: restarting it now", sv.cfg.profile));
                    sv.event("restart", serde_json::json!({"reason": "profile", "profile": sv.cfg.profile, "server_pid": pid}));
                    sv.save();
                    continue;
                }
                Ok(Some(status)) if sv.frontend == Frontend::Kext && status.success() && was_mounted && !kfs_mounted_at(&sv.mnt) => {
                    // The kext server unmounts and exits cleanly when the volume is ejected.
                    sv.server = None;
                    sv.drain_log_relays(Duration::from_millis(500));
                    sv.shutdown("ejected");
                    return Ok(());
                }
                Ok(Some(status)) => {
                    let pid = child.id();
                    let ran = sv.server_started.map(|t| t.elapsed()).unwrap_or_default();
                    sv.server = None;
                    sv.drain_log_relays(Duration::from_millis(500));
                    sv.server_started = None;
                    was_mounted = false;
                    sv.state.restarts += 1;
                    sv.state.last_restart = Some(iso8601(now_secs()));
                    sv.state.last_restart_reason = Some(format!("kraken-nfs pid {pid} exited: {status}"));
                    if status.code() == Some(EXIT_STORE_REOPEN) {
                        sv.fail(format!("kraken-nfs pid {pid}: its metadata database failed on I/O (volume full?): restarting to reopen it in {:.1}s", backoff.as_secs_f64()));
                    } else {
                        sv.fail(format!("kraken-nfs pid {pid} exited unexpectedly ({status}): restarting in {:.1}s", backoff.as_secs_f64()));
                    }
                    sv.event("server_exited", serde_json::json!({"server_pid": pid, "status": status.to_string(), "ran_s": (ran.as_secs_f64() * 10.0).round() / 10.0}));
                    if sv.frontend == Frontend::Kext {
                        sv.clear_dead_kext_mount();
                        if ran < Duration::from_secs(60) {
                            sv.kext_failures += 1;
                            if sv.kext_failures >= KEXT_ATTEMPTS {
                                sv.fall_back_to_nfs(format!("kext front-end crashed {} time(s) shortly after mounting, last: {status}", sv.kext_failures));
                                continue;
                            }
                        }
                    }
                    sv.pause(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
                Ok(None) => {}
                Err(e) => sv.say(format!("wait for kraken-nfs: {e}")),
            }
        }
        if sv.server_started.is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
            backoff = Duration::from_millis(500);
            sv.kext_failures = 0;
        }
        let mounted = sv.mounted();
        if was_mounted && !mounted && sv.server.is_some() {
            // In kext mode, a crashing or restarting server drops its mount before the process
            // finishes exiting (checkpointing / closing redb can take several seconds). Wait up to
            // 60 s (polling every 100 ms, checking TERM) so EXIT_RESTART, EXIT_STORE_REOPEN, or a
            // non-zero exit is restarted instead of misclassified as a user eject. In NFS mode,
            // check immediately whether the server has exited non-zero on the same tick.
            let wait_for_exit = if sv.frontend == Frontend::Kext { Duration::from_secs(60) } else { Duration::ZERO };
            let mut restart = false;
            let t0 = Instant::now();
            loop {
                if TERM.load(Relaxed) {
                    restart = true;
                    break;
                }
                if let Some(child) = sv.server.as_mut() {
                    if let Ok(Some(status)) = child.try_wait() {
                        if status.code() == Some(EXIT_RESTART) {
                            let pid = child.id();
                            sv.server = None;
                            sv.drain_log_relays(Duration::from_millis(500));
                            sv.server_started = None;
                            was_mounted = false;
                            sv.state.restarts += 1;
                            sv.state.last_restart = Some(iso8601(now_secs()));
                            sv.state.last_restart_reason = Some(format!("profile {} could not be applied live", sv.cfg.profile));
                            sv.say(format!("kraken-nfs pid {pid} stopped to apply profile {}: restarting it now", sv.cfg.profile));
                            sv.event("restart", serde_json::json!({"reason": "profile", "profile": sv.cfg.profile, "server_pid": pid}));
                            sv.save();
                            restart = true;
                        } else if !status.success() {
                            let pid = child.id();
                            let ran = sv.server_started.map(|t| t.elapsed()).unwrap_or_default();
                            sv.server = None;
                            sv.drain_log_relays(Duration::from_millis(500));
                            sv.server_started = None;
                            was_mounted = false;
                            sv.state.restarts += 1;
                            sv.state.last_restart = Some(iso8601(now_secs()));
                            sv.state.last_restart_reason = Some(format!("kraken-nfs pid {pid} exited: {status}"));
                            if status.code() == Some(EXIT_STORE_REOPEN) {
                                sv.fail(format!("kraken-nfs pid {pid}: its metadata database failed on I/O (volume full?): restarting to reopen it in {:.1}s", backoff.as_secs_f64()));
                            } else {
                                sv.fail(format!("kraken-nfs pid {pid} exited unexpectedly ({status}): restarting in {:.1}s", backoff.as_secs_f64()));
                            }
                            sv.event("server_exited", serde_json::json!({"server_pid": pid, "status": status.to_string(), "ran_s": (ran.as_secs_f64() * 10.0).round() / 10.0}));
                            let mut fell_back = false;
                            if sv.frontend == Frontend::Kext {
                                sv.clear_dead_kext_mount();
                                if ran < Duration::from_secs(60) {
                                    sv.kext_failures += 1;
                                    if sv.kext_failures >= KEXT_ATTEMPTS {
                                        sv.fall_back_to_nfs(format!("kext front-end crashed {} time(s) shortly after mounting, last: {status}", sv.kext_failures));
                                        fell_back = true;
                                    }
                                }
                            }
                            if !fell_back {
                                sv.pause(backoff);
                                backoff = (backoff * 2).min(Duration::from_secs(30));
                            }
                            restart = true;
                        } else {
                            sv.server = None;
                            sv.drain_log_relays(Duration::from_millis(500));
                        }
                        break;
                    }
                }
                if t0.elapsed() >= wait_for_exit {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if restart {
                continue;
            }
            // Unmounted from outside while the server was healthy (or exited 0): user ejected the volume.
            sv.shutdown("ejected");
            return Ok(());
        }
        if !mounted && sv.frontend == Frontend::Kext {
            // Only the server mounts a kext volume: one that runs without it is restarted.
            sv.say("kext volume not mounted while its server runs: restarting the server");
            sv.stop_server(Duration::from_secs(30));
            was_mounted = false;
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
    let mut buf = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(max as u64).read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

// ---------------------------------------------------------------------------------------------
// Space map ("where does the space go, how well is it compressed")

/// Unix socket on which `kraken-nfs` answers space-map queries: `<store>/kraken.sock`, or a
/// deterministic `TMPDIR`-independent per-user private directory `/tmp/kraken-<uid>/<hash>.sock`
/// when that would exceed the 104-byte `sun_path` limit (so LaunchDaemon and Kraken.app agree).
pub fn control_socket_path(store: &Path) -> PathBuf {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let store = std::fs::canonicalize(store).unwrap_or_else(|_| store.to_path_buf());
    let p = store.join("kraken.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let h = blake3::hash(store.as_os_str().as_bytes()).to_hex();
    let euid = unsafe { libc::geteuid() };
    let store_md = std::fs::metadata(&store).ok();
    let uid = store_md.as_ref().map(|m| m.uid()).unwrap_or(euid);
    let dir = PathBuf::from(format!("/tmp/kraken-{uid}"));
    if std::fs::DirBuilder::new().mode(0o700).create(&dir).is_ok() && euid == 0 && uid != 0 {
        let gid = store_md.as_ref().map(|m| m.gid()).unwrap_or(0);
        chown_path(&dir, uid, gid);
    }
    let dir_ok = std::fs::symlink_metadata(&dir).is_ok_and(|md| {
        !md.file_type().is_symlink()
            && md.is_dir()
            && md.uid() == uid
            && md.permissions().mode() & 0o077 == 0
    });
    if dir_ok {
        return dir.join(format!("{}.sock", &h[..16]));
    }
    // Never fall back to divergent $TMPDIR (differs between LaunchDaemon, sudo, and user GUI).
    p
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
    #[serde(default)]
    pub sort_by: Option<String>,
    #[serde(default)]
    pub refresh: bool,
    #[serde(default)]
    pub progress: bool,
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
    let by_stored = req.sort_by.as_deref() == Some("stored");
    let tree = map.tree_sorted(store, ino, &name, &path, req.depth.min(8), req.limit.clamp(1, 500), by_stored)?;
    let mut v = serde_json::to_value(tree)?;
    v["map_secs"] = serde_json::json!((map.secs * 100.0).round() / 100.0);
    Ok(v)
}

/// `kraken disk usage`: asks the running server (it keeps the map in memory), or, when the
/// disk is stopped, opens the store itself.
pub fn usage(paths: &DiskPaths, path: &str, depth: u32, limit: usize, sort_by: Option<&str>, refresh: bool) -> Result<serde_json::Value> {
    usage_with_progress(paths, path, depth, limit, sort_by, refresh, None)
}

/// Like [`usage`], streaming `(stage, percent)` updates to `on_progress` while the map builds.
pub fn usage_with_progress(
    paths: &DiskPaths,
    path: &str,
    depth: u32,
    limit: usize,
    sort_by: Option<&str>,
    refresh: bool,
    on_progress: Option<&dyn Fn(&str, u8)>,
) -> Result<serde_json::Value> {
    use std::io::{BufRead, BufReader};
    let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let store = paths.store_path(&cfg)?;
    let req = UsageRequest {
        cmd: "usage".into(),
        path: path.to_string(),
        depth,
        limit,
        sort_by: sort_by.map(str::to_owned),
        refresh,
        progress: on_progress.is_some(),
    };
    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(control_socket_path(&store)) {
        s.set_read_timeout(Some(Duration::from_secs(180)))?;
        s.write_all(format!("{}\n", serde_json::to_string(&req)?).as_bytes())?;
        let mut reader = BufReader::new(s);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                bail!("kraken-nfs closed the connection before answering");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let v: serde_json::Value = serde_json::from_str(trimmed).context("reply from kraken-nfs")?;
            if let Some(pct) = v.get("progress").and_then(|p| p.as_u64()) {
                if let Some(cb) = on_progress {
                    let stage = v.get("stage").and_then(|s| s.as_str()).unwrap_or("Reading the disk map…");
                    cb(stage, pct.min(100) as u8);
                }
                continue;
            }
            if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
                bail!("{e}");
            }
            return Ok(v);
        }
    }
    ensure!(!ServerStatus::load(&store).is_some_and(|s| s.server_alive_for(&store)), "the server runs but does not answer on {}", control_socket_path(&store).display());
    let st = Store::open(&store, light_settings())?;
    let map = match on_progress {
        Some(cb) => st.usage_map_progress(|stage, pct| cb(stage, pct))?,
        None => st.usage_map()?,
    };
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
    let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let store = paths.store_path(&cfg)?;
    let v = control_request(&store, &serde_json::json!({"cmd": JXL_ESTIMATE_CMD}), Duration::from_secs(600))?
        .context("Kraken Disk is not running (start it to estimate)")?;
    serde_json::from_value(v).context("estimate reply")
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CleanBackupsReport {
    pub files: Vec<(PathBuf, u64)>,
    pub total_bytes: u64,
    pub removed: u64,
    pub applied: bool,
}

/// Finds (and with `apply`, deletes) obsolete format-upgrade and snapshot backup files in `store`:
/// `kraken.redb.format-*`, `kraken.log.format-*`, `kraken.redb.snap-*`.
pub fn clean_backups(store: &Path, apply: bool) -> Result<CleanBackupsReport> {
    ensure!(store.is_dir(), "store directory {} does not exist", store.display());
    let mut rep = CleanBackupsReport { applied: apply, ..Default::default() };
    for e in std::fs::read_dir(store).with_context(|| format!("read {}", store.display()))? {
        let e = e?;
        let name = e.file_name();
        let s = name.to_string_lossy();
        let is_backup = s.starts_with("kraken.redb.format-")
            || s.starts_with("kraken.log.format-")
            || s.starts_with("kraken.redb.snap-");
        if !is_backup {
            continue;
        }
        let p = e.path();
        let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
        if !md.file_type().is_file() {
            continue;
        }
        let sz = md.len();
        rep.files.push((p, sz));
        rep.total_bytes = rep.total_bytes.saturating_add(sz);
    }
    rep.files.sort_by(|a, b| a.0.cmp(&b.0));
    if apply {
        for (p, _) in &rep.files {
            std::fs::remove_file(p).with_context(|| format!("remove {}", p.display()))?;
            rep.removed += 1;
        }
    }
    Ok(rep)
}

/// Offline redb compaction for a stopped store: opens the store (replaying/checkpointing any
/// pending intent log), compacts `kraken.redb` in place via `Store::compact_db`, and shuts down cleanly.
pub fn compact_db(store: &Path) -> Result<crate::store::CompactDbReport> {
    let db_path = store.join("kraken.redb");
    ensure!(db_path.is_file(), "no Kraken store at {}", store.display());
    ensure!(
        !ServerStatus::load(store).is_some_and(|s| s.server_alive_for(store)),
        "store {} is currently served by kraken-nfs; stop the disk first before compacting kraken.redb",
        store.display()
    );
    let st = Store::open(store, light_settings()).with_context(|| format!("open store {}", store.display()))?;
    let rep = st.compact_db()?;
    st.shutdown()?;
    Ok(rep)
}

/// `kraken disk compact-db`: refuses while the disk is running or mounted, then compacts `kraken.redb`.
pub fn disk_compact_db(paths: &DiskPaths) -> Result<crate::store::CompactDbReport> {
    let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
    let (store, mnt) = (paths.store_path(&cfg)?, paths.mountpoint_path(&cfg)?);
    if unsafe { libc::geteuid() } == 0 {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(&store).is_ok_and(|md| md.uid() != 0) {
            bail!("store {} is owned by a non-root user; run kraken disk compact-db as your own user, without sudo", store.display());
        }
    }
    ensure!(!disk_mounted_at(&mnt), "Kraken Disk is mounted at {}; run `kraken disk stop` before compacting its database", mnt.display());
    ensure!(
        !SupervisorState::load(&paths.state).supervisor_alive() && service::RunLock::holder(&paths.lock).is_none(),
        "Kraken Disk supervisor is running; run `kraken disk stop` before compacting its database"
    );
    compact_db(&store)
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

// ---------------------------------------------------------------------------------------------
// Boot-time LaunchDaemon (mounts Kraken Disk before user login)

pub fn boot_daemon_label(user: &str) -> Result<String> {
    ensure!(!user.is_empty() && user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')), "invalid user name {user:?}");
    let label = format!("{DEFAULT_LABEL}.{user}");
    service::validate_label(&label)?;
    Ok(label)
}

pub fn boot_daemon_plist_path(label: &str) -> Result<PathBuf> {
    service::validate_label(label)?;
    Ok(PathBuf::from("/Library/LaunchDaemons").join(format!("{label}.plist")))
}

/// Returns the active boot LaunchDaemon label (`com.kraken.disk.<user>`) if its plist exists
/// in `/Library/LaunchDaemons/` for the current user (or `SUDO_USER` under `sudo`, never `root`).
pub fn active_boot_daemon_label() -> Option<String> {
    let rec = lookup_user(None).ok()?;
    if rec.uid == 0 {
        return None;
    }
    let label = boot_daemon_label(&rec.name).ok()?;
    let plist = boot_daemon_plist_path(&label).ok()?;
    plist.exists().then_some(label)
}

/// Returns the active boot LaunchDaemon label corresponding to `label` (`DEFAULT_LABEL` resolves
/// the target user's boot daemon using `paths.target_user` / `paths.config` / `paths.home` /
/// `SUDO_USER` / current user, never `root`; an explicit label checks `/Library/LaunchDaemons/<label>.plist`).
fn boot_daemon_for(paths: &DiskPaths, label: &str) -> Option<String> {
    if label == DEFAULT_LABEL {
        let rec = resolve_target_user(paths.target_user.as_deref(), label, Some(&paths.config))
            .ok()
            .filter(|r| r.uid != 0)
            .or_else(|| {
                use std::os::unix::fs::MetadataExt;
                if let Ok(md) = std::fs::metadata(&paths.home) {
                    if md.uid() != 0 {
                        if let Ok(r) = lookup_user_by_uid(md.uid()) {
                            return Some(r);
                        }
                    }
                }
                paths
                    .home
                    .strip_prefix("/Users")
                    .ok()
                    .and_then(|rest| rest.components().next())
                    .and_then(|c| lookup_user_by_name(&c.as_os_str().to_string_lossy()).ok())
                    .filter(|r| r.uid != 0)
            })?;
        let bl = boot_daemon_label(&rec.name).ok()?;
        let plist = boot_daemon_plist_path(&bl).ok()?;
        plist.exists().then_some(bl)
    } else {
        boot_daemon_plist_path(label).ok().filter(|p| p.exists()).map(|_| label.to_string())
    }
}

/// Resolves the target user for a `disk` command when `--user`, `--label com.kraken.disk.<user>`,
/// or `--config` (owned by a non-root user or inside `/Users/<user>/...`) is supplied — critical
/// when running as `root` (e.g. `.pkg` postinstall) without `SUDO_USER`.
pub fn resolve_target_user(user: Option<&str>, label: &str, config: Option<&Path>) -> Result<UserRecord> {
    if let Some(u) = user {
        return lookup_user_by_name(u);
    }
    let prefix = format!("{DEFAULT_LABEL}.");
    if let Some(u) = label.strip_prefix(&prefix) {
        if let Ok(rec) = lookup_user_by_name(u) {
            if rec.uid != 0 {
                return Ok(rec);
            }
        }
    }
    if unsafe { libc::geteuid() } == 0 {
        if let Some(cfg_path) = config {
            use std::os::unix::fs::MetadataExt;
            if let Ok(md) = std::fs::metadata(cfg_path) {
                if md.uid() != 0 {
                    if let Ok(rec) = lookup_user_by_uid(md.uid()) {
                        return Ok(rec);
                    }
                }
            }
            if let Some(parent) = cfg_path.parent() {
                if let Ok(md) = std::fs::metadata(parent) {
                    if md.uid() != 0 {
                        if let Ok(rec) = lookup_user_by_uid(md.uid()) {
                            return Ok(rec);
                        }
                    }
                }
            }
            if let Ok(rest) = cfg_path.strip_prefix("/Users") {
                if let Some(first) = rest.components().next() {
                    let uname = first.as_os_str().to_string_lossy();
                    if let Ok(rec) = lookup_user_by_name(&uname) {
                        if rec.uid != 0 {
                            return Ok(rec);
                        }
                    }
                }
            }
        }
        if let Ok(u) = std::env::var("SUDO_USER") {
            if !u.is_empty() {
                return lookup_user_by_name(&u);
            }
        }
    }
    lookup_user(None)
}

fn boot_daemon_user_record(boot_label: &str, config: &Path) -> Option<UserRecord> {
    let prefix = format!("{DEFAULT_LABEL}.");
    if let Some(u) = boot_label.strip_prefix(&prefix) {
        if let Ok(rec) = lookup_user_by_name(u) {
            return Some(rec);
        }
    }
    if let Ok(rec) = lookup_user(None) {
        if rec.uid != 0 {
            return Some(rec);
        }
    }
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata(config).ok()?.uid();
    lookup_user_by_uid(uid).ok()
}

pub struct UserRecord {
    pub name: String,
    pub group: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

fn lookup_group_name(gid: u32) -> String {
    let mut size = 4096usize;
    loop {
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; size];
        let mut res: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe { libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
        if rc == libc::ERANGE && size < 262144 {
            size *= 2;
            continue;
        }
        if rc == 0 && !res.is_null() && !grp.gr_name.is_null() {
            return unsafe { std::ffi::CStr::from_ptr(grp.gr_name) }.to_string_lossy().into_owned();
        }
        return "staff".to_string();
    }
}

/// Validates that `group` exists on this system via `getgrnam_r` and returns its gid.
pub fn validate_group(group: &str) -> Result<u32> {
    ensure!(!group.is_empty(), "group name is empty");
    let cname = std::ffi::CString::new(group).context("invalid group name")?;
    let mut size = 4096usize;
    loop {
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; size];
        let mut res: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe { libc::getgrnam_r(cname.as_ptr(), &mut grp, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
        if rc == libc::ERANGE && size < 262144 {
            size *= 2;
            continue;
        }
        ensure!(rc == 0 && !res.is_null(), "group {group:?} not found");
        return Ok(grp.gr_gid);
    }
}

fn lookup_user_by_name(user: &str) -> Result<UserRecord> {
    let cname = std::ffi::CString::new(user).context("invalid user name")?;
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
        ensure!(rc == 0 && !res.is_null() && !pwd.pw_name.is_null() && !pwd.pw_dir.is_null(), "user {user:?} not found");
        let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_string_lossy().into_owned();
        let home = PathBuf::from(std::ffi::OsStr::from_bytes(unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) }.to_bytes()));
        let group = lookup_group_name(pwd.pw_gid);
        return Ok(UserRecord { name, group, uid: pwd.pw_uid, gid: pwd.pw_gid, home });
    }
}

fn lookup_user_by_uid(uid: u32) -> Result<UserRecord> {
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
        ensure!(rc == 0 && !res.is_null() && !pwd.pw_name.is_null() && !pwd.pw_dir.is_null(), "user for uid {uid} not found");
        let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_string_lossy().into_owned();
        let home = PathBuf::from(std::ffi::OsStr::from_bytes(unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) }.to_bytes()));
        let group = lookup_group_name(pwd.pw_gid);
        return Ok(UserRecord { name, group, uid: pwd.pw_uid, gid: pwd.pw_gid, home });
    }
}

/// Resolves the target user (`Some(name)`, else `SUDO_USER` when running as root, else current uid).
pub fn lookup_user(user: Option<&str>) -> Result<UserRecord> {
    if let Some(u) = user {
        return lookup_user_by_name(u);
    }
    if unsafe { libc::geteuid() } == 0 {
        if let Ok(u) = std::env::var("SUDO_USER") {
            if !u.is_empty() {
                return lookup_user_by_name(&u);
            }
        }
    }
    lookup_user_by_uid(unsafe { libc::getuid() })
}

/// Invoking user's `(user, group)` (under `sudo`, resolves `SUDO_USER`).
pub fn current_user_and_group() -> Result<(String, String)> {
    let rec = lookup_user(None)?;
    Ok((rec.name, rec.group))
}

/// Renders a `/Library/LaunchDaemons/com.kraken.disk.<user>.plist` running
/// `kraken --config <config> disk serve` at system boot as `<user>:<group>` so the volume mounts
/// before user login.
pub fn render_boot_daemon_plist(label: &str, user: &str, group: &str, home: &Path, program: &Path, config: &Path, log: &Path) -> String {
    let x = |s: &str| service::xml_escape(s);
    let args = [program.to_string_lossy().into_owned(), "--config".into(), config.to_string_lossy().into_owned(), "disk".into(), "serve".into()];
    let args: String = args.iter().map(|a| format!("\t\t<string>{}</string>\n", x(a))).collect();
    let home = x(&home.to_string_lossy());
    let log = x(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>UserName</key>
	<string>{user}</string>
	<key>GroupName</key>
	<string>{group}</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>HOME</key>
		<string>{home}</string>
	</dict>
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
        label = x(label),
        user = x(user),
        group = x(group),
    )
}

fn system_launchctl_print(label: &str) -> Option<String> {
    let out = Command::new("/bin/launchctl").arg("print").arg(format!("system/{label}")).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn system_bootout_and_wait(label: &str) -> Result<bool> {
    if system_launchctl_print(label).is_none() {
        return Ok(false);
    }
    let _ = service::launchctl(&["bootout", &format!("system/{label}")]);
    let t0 = Instant::now();
    while system_launchctl_print(label).is_some() {
        ensure!(t0.elapsed() < Duration::from_secs(150), "launchd daemon system/{label} did not unload");
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(true)
}

fn gui_launchctl_print(uid: u32, label: &str) -> Option<String> {
    let out = Command::new("/bin/launchctl").arg("print").arg(format!("gui/{uid}/{label}")).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn chown_path(p: &Path, uid: u32, gid: u32) {
    if let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) {
        unsafe { libc::lchown(c.as_ptr(), uid, gid) };
    }
}

fn is_strictly_under(p: &Path, root: &Path) -> bool {
    if p.starts_with(root) && p != root {
        return true;
    }
    if let (Ok(cr), Ok(cp)) = (std::fs::canonicalize(root), std::fs::canonicalize(p)) {
        return cp.starts_with(&cr) && cp != cr;
    }
    false
}

fn create_dirs_owned_under(dir: &Path, home: &Path, uid: u32, gid: u32) -> Result<()> {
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
    let canon_home = std::fs::canonicalize(home).ok();
    for m in missing {
        let under_home = m.starts_with(home)
            || canon_home.as_ref().is_some_and(|ch| std::fs::canonicalize(&m).is_ok_and(|cm| cm.starts_with(ch)));
        if under_home {
            chown_path(&m, uid, gid);
        }
    }
    Ok(())
}

fn expand_tilde_for(p: &str, home: &Path) -> Result<PathBuf> {
    if p == "~" {
        return Ok(home.to_path_buf());
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return Ok(home.join(rest));
    }
    ensure!(!p.starts_with('~'), "{p:?}: only ~/ is supported, not ~user");
    Ok(PathBuf::from(p))
}

/// Human-readable status of the boot-time LaunchDaemon for `user`.
pub fn boot_daemon_status(paths: &DiskPaths, user: &str, agent_label: &str) -> Result<String> {
    let label = boot_daemon_label(user)?;
    let plist = boot_daemon_plist_path(&label)?;
    let print = system_launchctl_print(&label);
    let daemon = match (&print, plist.exists()) {
        (Some(p), _) => {
            let field = |k: &str| {
                let prefix = format!("{k} = ");
                p.lines().map(str::trim).find_map(|l| l.strip_prefix(&prefix).map(|v| v.trim().to_string()))
            };
            let mut parts = vec![];
            for k in ["state", "pid", "runs", "last exit code"] {
                if let Some(v) = field(k) {
                    parts.push(format!("{k} = {v}"));
                }
            }
            format!("loaded ({})", parts.join(", "))
        }
        (None, true) => format!("installed at {} but NOT loaded", plist.display()),
        (None, false) => "not installed".into(),
    };
    let mut out = String::new();
    out += &format!("boot daemon: {label}: {daemon}\n");
    out += &format!("plist:       {}\n", plist.display());
    out += &format!("config:      {}\n", paths.config.display());
    if let Ok(rec) = lookup_user_by_name(user) {
        let agent_plist = rec.home.join("Library/LaunchAgents").join(format!("{agent_label}.plist"));
        let agent_loaded = gui_launchctl_print(rec.uid, agent_label).is_some();
        out += &format!("user agent:  {agent_label}: {}{}\n",
            if agent_loaded { "loaded" } else { "not loaded" },
            if agent_plist.exists() { format!(" (plist present at {})", agent_plist.display()) } else { String::new() });
        if plist.exists() && (agent_loaded || agent_plist.exists()) {
            out += "warning:     both the boot LaunchDaemon and per-user LaunchAgent are present; disable the user LaunchAgent so they do not conflict\n";
        }
    }
    Ok(out)
}

/// Installs `/Library/LaunchDaemons/com.kraken.disk.<user>.plist` (requires root) and disables
/// the per-user LaunchAgent so both never run at once.
pub fn boot_daemon_install(paths: &DiskPaths, user: &str, group: &str, agent_label: &str, exe: &Path, wait: Duration, force: bool) -> Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    ensure!(unsafe { libc::geteuid() } == 0, "installing a boot LaunchDaemon requires root (run with sudo)");
    service::validate_label(agent_label)?;
    let rec = lookup_user_by_name(user)?;
    ensure!(rec.uid != 0, "refusing to run boot LaunchDaemon as root (pass --user <username>)");
    let gid = validate_group(group)?;
    let cfg = paths.load_config().context("not set up (run `kraken disk setup` first)")?;
    let mnt = expand_tilde_for(&cfg.mountpoint, &rec.home)?;
    let label = boot_daemon_label(&rec.name)?;
    let plist = boot_daemon_plist_path(&label)?;

    // If a live kext volume is mounted, refuse to disrupt open files unless `--force`.
    if kfs_mounted_at(&mnt) {
        refuse_if_busy(
            &mnt,
            force,
            "installing the boot LaunchDaemon restarts the kext volume",
            "close those programs, or pass --force",
        )?;
    }
    // Pre-unmount active NFS volume from this process before launchctl bootout so the LaunchAgent
    // does not hang waiting on a TCC Network Volumes prompt.
    if nfs_mounted_at(&mnt) {
        let _ = sys_unmount(&mnt, 0, Duration::from_secs(10));
    }

    // Disable the per-user LaunchAgent cleanly so the agent and daemon never fight.
    let agent_plist = rec.home.join("Library/LaunchAgents").join(format!("{agent_label}.plist"));
    let mut disabled_agent = false;
    if gui_launchctl_print(rec.uid, agent_label).is_some() {
        let _ = service::launchctl(&["bootout", &format!("gui/{}/{agent_label}", rec.uid)]);
        let t0 = Instant::now();
        while gui_launchctl_print(rec.uid, agent_label).is_some() {
            ensure!(
                t0.elapsed() < Duration::from_secs(150),
                "per-user LaunchAgent gui/{}/{agent_label} did not unload within 150s",
                rec.uid
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        disabled_agent = true;
    }
    ensure!(
        gui_launchctl_print(rec.uid, agent_label).is_none(),
        "per-user LaunchAgent gui/{}/{agent_label} is still loaded",
        rec.uid
    );
    if agent_plist.exists() {
        std::fs::remove_file(&agent_plist).with_context(|| format!("remove {}", agent_plist.display()))?;
        disabled_agent = true;
    }

    let replaced = system_bootout_and_wait(&label)?;
    let bin_dir = paths.agent_bin_dir(&label);
    let created_bin_parent = !paths.bin_dir.exists();
    let created_bin_dir = !bin_dir.exists();
    create_dirs_owned_under(&bin_dir, &rec.home, rec.uid, gid)?;
    let program = install_binaries(paths, &label, exe)?;
    if created_bin_parent || is_strictly_under(&paths.bin_dir, &rec.home) {
        chown_path(&paths.bin_dir, rec.uid, gid);
    }
    if created_bin_dir || is_strictly_under(&bin_dir, &rec.home) {
        chown_path(&bin_dir, rec.uid, gid);
    }
    chown_path(&program, rec.uid, gid);
    chown_path(&bin_dir.join("kraken-nfs"), rec.uid, gid);
    if let Some(d) = paths.log.parent() {
        create_dirs_owned_under(d, &rec.home, rec.uid, gid)?;
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&paths.log)
        .with_context(|| format!("create log {}", paths.log.display()))?;
    chown_path(&paths.log, rec.uid, gid);
    let config = std::fs::canonicalize(&paths.config).with_context(|| format!("config {}", paths.config.display()))?;
    let body = render_boot_daemon_plist(&label, &rec.name, group, &rec.home, &program, &config, &paths.log);

    let tmp = plist.with_extension(format!("plist.tmp-{}", std::process::id()));
    std::fs::write(&tmp, &body).with_context(|| format!("write {}", tmp.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    }
    chown_path(&tmp, 0, 0);
    if let Ok(o) = Command::new("/usr/bin/plutil").arg("-lint").arg(&tmp).output() {
        if !o.status.success() {
            let _ = std::fs::remove_file(&tmp);
            bail!("generated plist is invalid: {}", String::from_utf8_lossy(&o.stdout));
        }
    }
    std::fs::rename(&tmp, &plist).with_context(|| format!("install {}", plist.display()))?;
    let _ = service::launchctl(&["enable", &format!("system/{label}")]);
    service::launchctl(&["bootstrap", "system", &plist.to_string_lossy()])?;
    ensure!(system_launchctl_print(&label).is_some(), "launchctl bootstrap succeeded but system/{label} is not loaded");
    wait_mounted_at(paths, &mnt, wait)?;
    Ok(format!(
        "{} {} -> {} (runs at boot as {}:{}; mounted at {}{})",
        if replaced { "replaced" } else { "installed" },
        label,
        plist.display(),
        rec.name,
        group,
        mnt.display(),
        if disabled_agent { format!("; disabled user LaunchAgent {agent_label}") } else { String::new() }
    ))
}

/// Unloads and removes `/Library/LaunchDaemons/com.kraken.disk.<user>.plist` (requires root).
pub fn boot_daemon_uninstall(paths: &DiskPaths, user: &str) -> Result<String> {
    ensure!(unsafe { libc::geteuid() } == 0, "uninstalling a boot LaunchDaemon requires root (run with sudo)");
    let label = boot_daemon_label(user)?;
    let plist = boot_daemon_plist_path(&label)?;
    let target_home = lookup_user_by_name(user).map(|r| r.home).unwrap_or_else(|_| paths.home.clone());
    let mnt = paths.load_config().ok().and_then(|c| c.mountpoint_path_for(&target_home).ok());
    if let Some(ref m) = mnt {
        if nfs_mounted_at(m) {
            let _ = sys_unmount(m, 0, Duration::from_secs(10));
        }
    }
    let was_loaded = system_bootout_and_wait(&label)?;
    if let Some(ref m) = mnt {
        remove_bare_mountpoint(m);
    }
    let removed_plist = match std::fs::remove_file(&plist) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("remove {}", plist.display())),
    };
    let dir = paths.agent_bin_dir(&label);
    let removed_bin = dir.exists();
    if removed_bin {
        std::fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
        let _ = std::fs::remove_dir(&paths.bin_dir);
    }
    ensure!(system_launchctl_print(&label).is_none(), "system/{label} is still loaded");
    Ok(format!(
        "{label}: {}, plist {}, binaries {} (run `kraken disk start` without sudo to re-enable the per-user LaunchAgent)",
        if was_loaded { "unloaded" } else { "was not loaded" },
        if removed_plist { "removed" } else { "not present" },
        if removed_bin { "removed" } else { "not present" }
    ))
}
