//! Moving a folder, a program or a file onto Kraken Disk and leaving a symbolic link at the old
//! place, so that programs, the Finder and scripts keep finding it where it was.
//!
//! A directory moves one child at a time: `ditto` (keeps permissions, ACLs, extended attributes,
//! hard links and symlinks), then every file is compared byte by byte, every symlink by target,
//! every directory by existence; only then is the original child deleted and replaced by a link
//! to its copy. An interruption therefore never leaves the folder broken — some children are
//! links, the others are still the originals — and running the move again resumes it. At the end
//! the folder itself becomes one link. The only content that cannot be kept byte-identical is a
//! real file named "._X" holding AppleDouble metadata (an archive leftover): on the NFS disk that
//! name is where the macOS client stores X's extended attributes; such files are accepted when
//! they are AppleDouble data and X itself matches, and reported.
//!
//! Space: a child is copied only when the SSD has room for all of it uncompressed plus
//! `RESERVE`; a larger folder is moved its own children at a time (recursively), so the extra
//! space a move needs is bounded by its largest file. `STOP` (set by SIGINT) ends a move between
//! two files' copies: a partly copied child is removed from the disk, the original is untouched.
//!
//! Removal (checked before anything is copied, `plan`): read-only folders of the user's own are
//! made writable just before their copied contents are removed (the copy keeps every mode, and a
//! folder that stays is given its mode back). What the user cannot remove — a non-empty folder
//! of another user (e.g. made by a tool run with sudo), a system-locked item (schg) — and items
//! locked in the Finder (uchg) refuse the move with a `Forceable` error; `force` ("Move Anyway")
//! then unlocks the user's locked items and moves everything else, leaving the rest in place: its
//! folders stay real folders holding links to the moved parts.

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use std::collections::HashSet;
use std::io::Read;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A refusal that `force` (`kraken move --force`, the app's "Move Anyway") overcomes: programs
/// have files open, items of another user or locked items inside. `.1`: the folders of another
/// user inside (e.g. made by a tool run with sudo) — once an administrator made them the user's
/// (the app asks macOS for the authorization), they move too; without that a forced move
/// leaves them in place.
#[derive(Debug)]
pub struct Forceable(pub String, pub Vec<PathBuf>);

impl std::fmt::Display for Forceable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Forceable {}

/// The error (or one it wraps) is a `Forceable` refusal.
pub fn is_forceable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<Forceable>().is_some())
}

/// The folders of another user a `Forceable` refusal names (see `Forceable`).
pub fn needs_admin(e: &anyhow::Error) -> Vec<PathBuf> {
    e.chain().find_map(|c| c.downcast_ref::<Forceable>()).map(|f| f.1.clone()).unwrap_or_default()
}

fn tilde(p: &Path) -> String {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    match p.strip_prefix(&home) {
        Ok(r) if !home.as_os_str().is_empty() => format!("~/{}", r.display()),
        _ => p.display().to_string(),
    }
}

fn user_name(uid: u32) -> String {
    let pw = unsafe { libc::getpwuid(uid) };
    if pw.is_null() {
        return format!("user {uid}");
    }
    unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) }.to_string_lossy().into_owned()
}

fn access(p: &Path, mode: libc::c_int) -> bool {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap_or_default();
    unsafe { libc::access(c.as_ptr(), mode) == 0 }
}

/// Tests only: paths treated as another user's (colon-separated).
fn test_foreign(p: &Path) -> bool {
    std::env::var_os("KRAKEN_RELOCATE_TEST_FOREIGN").is_some_and(|v| std::env::split_paths(&v).any(|f| f == p))
}

fn ours(p: &Path, md: &std::fs::Metadata) -> bool {
    md.uid() == unsafe { libc::geteuid() } && !test_foreign(p)
}

const SYS_LOCK: u32 = libc::SF_IMMUTABLE | libc::SF_APPEND;
const USER_LOCK: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND;

/// Entries of folder `d` can be added and removed: it is writable and searchable now, or it is
/// ours (made writable for the move). Not with a system lock.
fn dir_fixable(d: &Path, md: &std::fs::Metadata) -> bool {
    md.st_flags() & SYS_LOCK == 0 && (ours(d, md) || (!test_foreign(d) && access(d, libc::W_OK | libc::X_OK)))
}

/// What removing a tree after its copy takes (see the module doc).
#[derive(Default)]
struct Removal {
    /// Every path that cannot be removed (with its folders up to the item).
    kept: HashSet<PathBuf>,
    /// The outermost of them: another user's non-empty folder, a system-locked or unreadable item.
    blocked: Vec<(PathBuf, String)>,
    /// Finder-locked items of ours (a forced move unlocks them).
    locked: Vec<PathBuf>,
}

/// Whether `p` can be removed once copied (`parent_ok`: its folder can be written).
fn plan(p: &Path, parent_ok: bool, r: &mut Removal) -> Result<bool> {
    let md = std::fs::symlink_metadata(p).with_context(|| tilde(p))?;
    let flags = md.st_flags();
    let mine = ours(p, &md);
    if flags & SYS_LOCK != 0 || (flags & USER_LOCK != 0 && !mine) {
        r.blocked.push((p.to_path_buf(), "locked by the system".into()));
        r.kept.insert(p.to_path_buf());
        return Ok(false);
    }
    if flags & USER_LOCK != 0 {
        r.locked.push(p.to_path_buf());
    }
    let mut ok = parent_ok;
    if md.is_dir() && !md.file_type().is_symlink() {
        let self_ok = dir_fixable(p, &md);
        match std::fs::read_dir(p) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && !mine => {
                r.blocked.push((p.to_path_buf(), format!("belongs to {}", user_name(md.uid()))));
                ok = false;
            }
            Err(e) => return Err(e).with_context(|| format!("read {}", tilde(p))),
            Ok(rd) if !self_ok => {
                // Another user's folder: removable only if empty; its contents are not visited.
                if rd.into_iter().next().is_some() {
                    r.blocked.push((p.to_path_buf(), format!("belongs to {}", user_name(md.uid()))));
                    ok = false;
                }
            }
            Ok(rd) => {
                for e in rd {
                    if !plan(&e?.path(), true, r)? {
                        ok = false;
                    }
                }
            }
        }
    }
    if !ok {
        r.kept.insert(p.to_path_buf());
    }
    Ok(ok)
}

/// A folder made writable for the move gets its mode back when it is still there (a folder that
/// became a link, or was removed, is left alone).
struct WritableDir {
    path: PathBuf,
    ino: u64,
    mode: Option<u32>,
}

impl WritableDir {
    fn new(d: &Path) -> Result<WritableDir> {
        let md = std::fs::symlink_metadata(d)?;
        let mut w = WritableDir { path: d.to_path_buf(), ino: md.ino(), mode: None };
        if md.is_dir() && !access(d, libc::W_OK | libc::X_OK) && ours(d, &md) {
            let mode = md.permissions().mode() & 0o7777;
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(mode | 0o700)).with_context(|| format!("make {} writable", tilde(d)))?;
            w.mode = Some(mode);
        }
        Ok(w)
    }
}

impl Drop for WritableDir {
    fn drop(&mut self) {
        if let Some(mode) = self.mode {
            if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink() && m.ino() == self.ino) {
                let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(mode));
            }
        }
    }
}

/// Before a copied tree of ours is removed: read-only folders made writable, Finder locks lifted
/// (only a forced move gets here with locked items).
fn prepare_removal(p: &Path) -> Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.file_type().is_symlink() {
        return Ok(());
    }
    if md.st_flags() & USER_LOCK != 0 && ours(p, &md) {
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
        if unsafe { libc::chflags(c.as_ptr(), md.st_flags() & !USER_LOCK) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("unlock {}", tilde(p)));
        }
    }
    if md.is_dir() {
        if ours(p, &md) && !access(p, libc::W_OK | libc::X_OK | libc::R_OK) {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode((md.permissions().mode() & 0o7777) | 0o700)).with_context(|| format!("make {} writable", tilde(p)))?;
        }
        for e in std::fs::read_dir(p)? {
            prepare_removal(&e?.path())?;
        }
    }
    Ok(())
}

/// Set to stop a move at the next safe point (see the module doc).
pub static STOP: AtomicBool = AtomicBool::new(false);

/// Free space always left on the SSD.
pub const RESERVE: u64 = 5 << 30;

/// Bytes available to the user on the volume holding `p`.
pub fn free_space(p: &Path) -> u64 {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else { return 0 };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    st.f_bavail * st.f_bsize as u64
}

fn stopped() -> Result<()> {
    ensure!(!STOP.load(Ordering::Relaxed), "stopped — the moved part stays linked; move it again to continue");
    Ok(())
}

/// Where `src` goes on the disk: its path relative to the home folder (or to "/"), mirrored.
pub fn destination(src: &Path, disk_root: &Path) -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let rel = src.strip_prefix(&home).or_else(|_| src.strip_prefix("/")).unwrap_or(src);
    disk_root.join(rel)
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else { return false };
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = match fa.read(&mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if n == 0 {
            return true;
        }
        if fb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}

fn appledouble_leftover(src: &Path, dst: &Path) -> bool {
    let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else { return false };
    let Some(companion) = name.strip_prefix("._") else { return false };
    let mut magic = [0u8; 4];
    let is_ad = std::fs::File::open(src).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && magic == [0, 5, 0x16, 7];
    is_ad && same_file(&src.with_file_name(companion), &dst.with_file_name(companion))
}

/// Compares `src` with its copy `dst`; returns (files checked, AppleDouble leftovers accepted).
fn verify(src: &Path, dst: &Path) -> Result<(u64, u64)> {
    let mut files = vec![];
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((s, d)) = stack.pop() {
        let md = std::fs::symlink_metadata(&s)?;
        if md.file_type().is_symlink() {
            ensure!(std::fs::read_link(&d).ok() == std::fs::read_link(&s).ok(), "link {} differs in the copy", s.display());
        } else if md.is_dir() {
            ensure!(d.is_dir(), "folder {} is missing in the copy", s.display());
            for e in std::fs::read_dir(&s)? {
                let e = e?;
                stack.push((e.path(), d.join(e.file_name())));
            }
        } else if md.is_file() {
            files.push((s, d));
        }
    }
    let results: Vec<(PathBuf, bool, bool)> = files
        .par_iter()
        .map(|(s, d)| {
            let ok = same_file(s, d);
            (s.clone(), ok, !ok && appledouble_leftover(s, d))
        })
        .collect();
    let bad: Vec<&PathBuf> = results.iter().filter(|r| !r.1 && !r.2).map(|r| &r.0).collect();
    ensure!(bad.is_empty(), "{} file(s) differ in the copy, e.g. {}", bad.len(), bad[0].display());
    Ok((files.len() as u64, results.iter().filter(|r| r.2).count() as u64))
}

/// Copies `src` to `dst`; `on_tick` about every second while `ditto` runs. A copy interrupted by
/// `STOP` is removed again (unless `dst` existed before: an earlier run may have left the only
/// complete copy there).
fn copy(src: &Path, dst: &Path, on_tick: &dyn Fn()) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    // A symbolic link is recreated as a link (`ditto` would copy what it points to).
    if std::fs::symlink_metadata(src)?.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        if std::fs::symlink_metadata(dst).is_ok() {
            remove(dst)?;
        }
        return std::os::unix::fs::symlink(&target, dst).with_context(|| format!("link {}", dst.display()));
    }
    let existed = std::fs::symlink_metadata(dst).is_ok();
    let mut child = std::process::Command::new("/usr/bin/ditto")
        .arg(src)
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("run ditto")?;
    let mut last = std::time::Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if STOP.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            if !existed && std::fs::symlink_metadata(dst).is_ok() {
                remove(dst)?;
            }
            stopped()?;
        }
        if last.elapsed() >= std::time::Duration::from_secs(1) {
            on_tick();
            last = std::time::Instant::now();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        if !existed && std::fs::symlink_metadata(dst).is_ok() {
            let _ = remove(dst);
        }
        bail!("ditto {}: {}", src.display(), err.trim());
    }
    Ok(())
}

/// fsync()s every regular file of `p` (in parallel); the first error aborts.
fn sync_tree(p: &Path) -> Result<()> {
    let mut files = vec![];
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let md = std::fs::symlink_metadata(&d)?;
        if md.is_file() {
            files.push(d);
        } else if md.is_dir() {
            for e in std::fs::read_dir(&d)? {
                stack.push(e?.path());
            }
        }
    }
    files.par_iter().try_for_each(|f| -> Result<()> {
        std::fs::File::open(f).and_then(|h| h.sync_all()).with_context(|| format!("write {} to the disk", f.display()))
    })
}

fn remove(p: &Path) -> Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() && !md.file_type().is_symlink() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }.with_context(|| format!("remove {}", p.display()))
}

/// Context of one `relocate` call.
struct Mover<'a> {
    /// The item being moved (event paths refer to it).
    item: &'a Path,
    /// Move without leaving links (items of another drive: the drive may be used on another
    /// Mac, where a link into this Mac's Kraken Disk would lead nowhere).
    no_link: bool,
    /// Free bytes on the SSD now.
    free: &'a dyn Fn() -> u64,
    /// What cannot be removed (left in place; `plan`).
    removal: Removal,
    /// Items left in place so far (another user's, system-locked).
    left: std::cell::RefCell<Vec<PathBuf>>,
    progress: &'a dyn Fn(serde_json::Value),
    moved: std::cell::Cell<u64>,
    files: std::cell::Cell<u64>,
    leftovers: std::cell::Cell<u64>,
}

impl Mover<'_> {
    /// Moves `u` to `target` in one piece: copy, verify, delete the original, link.
    fn unit(&self, u: &Path, target: &Path, bytes: u64) -> Result<()> {
        stopped()?;
        let rel = u.strip_prefix(self.item).unwrap_or(u).to_string_lossy().into_owned();
        (self.progress)(serde_json::json!({"event": "copying", "path": self.item, "unit": rel, "bytes": bytes, "moved": self.moved.get()}));
        let is_file = std::fs::symlink_metadata(u)?.is_file();
        copy(u, target, &|| {
            if is_file {
                let done = std::fs::metadata(target).map(|m| m.len()).unwrap_or(0);
                (self.progress)(serde_json::json!({"event": "copying", "path": self.item, "unit": rel, "bytes": bytes, "moved": self.moved.get() + done.min(bytes)}));
            }
        })?;
        // Durable before the original goes: on Kraken Disk (write-back page cache) a copy can
        // still be in memory, and a failed write-back (e.g. the SSD full) only surfaces at
        // fsync — the byte comparison below would read the page cache and pass.
        sync_tree(target)?;
        let (f, l) = verify(u, target)?;
        prepare_removal(u)?;
        remove(u)?;
        if !self.no_link {
            std::os::unix::fs::symlink(target, u).with_context(|| format!("link {}", u.display()))?;
        }
        self.moved.set(self.moved.get() + bytes);
        self.files.set(self.files.get() + f);
        self.leftovers.set(self.leftovers.get() + l);
        (self.progress)(serde_json::json!({"event": "unit", "path": self.item, "unit": rel, "bytes": bytes, "files": f, "moved": self.moved.get()}));
        Ok(())
    }

    /// Moves the directory `src` to `dst` child by child, splitting children that do not fit in
    /// the free space, then turns `src` into a link.
    fn tree(&self, src: &Path, dst: &Path) -> Result<()> {
        let md = std::fs::symlink_metadata(src)?;
        // A read-only folder of ours takes links in place of its children (mode given back if
        // it stays a folder).
        let _writable = WritableDir::new(src)?;
        std::fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
        // (A resumed move: the copy's folder may have the original's read-only mode already.)
        let _dst_writable = WritableDir::new(dst)?;
        let mut units: Vec<PathBuf> = std::fs::read_dir(src)?.map(|e| e.map(|e| e.path())).collect::<std::io::Result<_>>()?;
        units.sort();
        let left_before = self.left.borrow().len();
        for u in &units {
            let target = dst.join(u.file_name().context("child without a name")?);
            let umd = std::fs::symlink_metadata(u)?;
            // Resumed run: already moved and linked.
            if umd.file_type().is_symlink() && std::fs::read_link(u).ok().as_deref() == Some(target.as_path()) {
                continue;
            }
            // Cannot be removed as a whole (forced move): its removable parts move, the rest stays.
            if self.removal.kept.contains(u) {
                if umd.is_dir() && !umd.file_type().is_symlink() && dir_fixable(u, &umd) {
                    self.tree(u, &target)?;
                } else {
                    self.left.borrow_mut().push(u.clone());
                }
                continue;
            }
            let (bytes, on_ssd, _) = crate::scan::measure(u);
            let free = (self.free)();
            if on_ssd + RESERVE > free {
                if umd.is_dir() && !umd.file_type().is_symlink() {
                    self.tree(u, &target)?;
                    continue;
                }
                bail!(
                    "not enough free space for {}: it needs up to {:.1} GB, {:.1} GB is free (keeping {} GB)",
                    u.display(),
                    (on_ssd + RESERVE) as f64 / 1e9,
                    free as f64 / 1e9,
                    RESERVE >> 30
                );
            }
            self.unit(u, &target, bytes)?;
        }
        // The copy's folder gets the original's mode once its contents are in.
        let _ = std::fs::set_permissions(dst, md.permissions());
        if self.left.borrow().len() > left_before {
            // Something stays: the folder stays a real folder, holding links to what moved.
            return Ok(());
        }
        if self.no_link {
            // Every child went (moved children are gone, so a resumed run only sees the rest).
            if let Some(p) = std::fs::read_dir(src)?.flatten().map(|e| e.path()).find(|p| p.file_name().is_none_or(|n| n != ".DS_Store")) {
                bail!("{} appeared during the move — left in {}", p.display(), src.display());
            }
            return remove(src);
        }
        finish(src, dst)
    }
}

/// The folder whose children are all links becomes one link (swapped in two renames' time).
fn finish(src: &Path, dst: &Path) -> Result<()> {
    let old = moving_name(src)?;
    if std::fs::symlink_metadata(src).is_ok() {
        std::fs::rename(src, &old).with_context(|| format!("rename {}", src.display()))?;
    }
    std::os::unix::fs::symlink(dst, src).with_context(|| format!("link {}", src.display()))?;
    for e in std::fs::read_dir(&old)? {
        let p = e?.path();
        let pm = std::fs::symlink_metadata(&p)?;
        ensure!(pm.file_type().is_symlink() || p.file_name().is_some_and(|n| n == ".DS_Store"), "{} appeared during the move — left in {}", p.display(), old.display());
    }
    std::fs::remove_dir_all(&old)?;
    Ok(())
}

fn moving_name(src: &Path) -> Result<PathBuf> {
    Ok(src.with_file_name(format!(".{}.kraken-moving", src.file_name().context("no name")?.to_string_lossy())))
}

/// Moves `src` to `destination(src, disk_root)` and links it back (see the module doc). `ssd` is
/// a path on the volume the data leaves and the disk's store lives on (for the space check).
/// `progress(event)` gets JSON objects: `copying` when a part starts (and every second while a
/// large file copies: `moved` counts its bytes so far), `unit` after each moved part, `done` at
/// the end; `moved` is the item's logical bytes moved so far.
pub fn relocate(src: &Path, disk_root: &Path, ssd: &Path, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    relocate_with(src, disk_root, &|| free_space(ssd), progress)
}

/// `relocate` that moves even while programs have files in it open (`kraken move --force`, the
/// app's "Move Anyway"): they keep reading their open copy, which is removed from the SSD once
/// they close it; what one of them writes into it after it was copied does not reach the disk.
/// Locked items of the user's are unlocked; what cannot be removed (another user's folders,
/// system-locked items) stays in place, its folders holding links to everything that moved.
pub fn relocate_force(src: &Path, disk_root: &Path, ssd: &Path, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    relocate_opts(src, disk_root, &|| free_space(ssd), true, false, progress)
}

/// `relocate` with both options: `ignore_busy` (see `relocate_force`), `no_link` (see
/// `Mover::no_link`: the item is copied, verified and deleted; nothing is left in its place).
pub fn relocate_flags(src: &Path, disk_root: &Path, ssd: &Path, ignore_busy: bool, no_link: bool, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    relocate_opts(src, disk_root, &|| free_space(ssd), ignore_busy, no_link, progress)
}

/// `relocate` with a custom free-space probe.
pub fn relocate_with(src: &Path, disk_root: &Path, free: &dyn Fn() -> u64, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    relocate_opts(src, disk_root, free, false, false, progress)
}

/// `relocate_with`, optionally moving trees that programs have files in open (see `relocate_force`).
pub fn relocate_opts(src: &Path, disk_root: &Path, free: &dyn Fn() -> u64, ignore_busy: bool, no_link: bool, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    let t0 = std::time::Instant::now();
    let dst = destination(src, disk_root);
    // Interrupted between the last two steps: the folder was renamed but not yet linked.
    let old = moving_name(src)?;
    if std::fs::symlink_metadata(src).is_err() && std::fs::symlink_metadata(&old).is_ok_and(|m| m.is_dir()) && dst.is_dir() {
        finish(src, &dst)?;
        progress(serde_json::json!({"event": "done", "path": src, "dst": dst, "bytes": 0, "files": 0, "appledouble_leftovers": 0, "secs": 0.0}));
        return Ok(dst);
    }
    let md = std::fs::symlink_metadata(src).with_context(|| format!("{}", src.display()))?;
    ensure!(!md.file_type().is_symlink(), "{} is already a link", src.display());
    ensure!(!src.starts_with(disk_root), "{} is on the disk already", src.display());
    ensure!(src != Path::new("/") && src.parent().is_some(), "refusing to move {}", src.display());
    let busy = crate::disk::processes_using(src)?;
    if !busy.is_empty() {
        if !ignore_busy {
            return Err(Forceable(format!("in use — quit these first: {}", busy.iter().take(4).cloned().collect::<Vec<_>>().join("; ")), vec![]).into());
        }
        progress(serde_json::json!({"event": "busy_ignored", "path": src, "processes": busy.iter().take(8).collect::<Vec<_>>()}));
    }
    // Everything is checked before anything is copied.
    let parent = src.parent().context("no parent folder")?;
    let pmd = std::fs::symlink_metadata(parent)?;
    ensure!(dir_fixable(parent, &pmd), "its folder {} belongs to {}: moving it needs an administrator", tilde(parent), user_name(pmd.uid()));
    let mut removal = Removal::default();
    let whole = plan(src, true, &mut removal)?;
    if !whole && removal.blocked.iter().any(|b| b.0 == src) {
        let why = &removal.blocked.iter().find(|b| b.0 == src).unwrap().1;
        bail!("it {why}: moving it needs an administrator");
    }
    if !removal.blocked.is_empty() || !removal.locked.is_empty() {
        let mut why = vec![];
        if let Some((p, reason)) = removal.blocked.first() {
            let n = removal.blocked.len();
            why.push(format!("{} inside {} ({}{}) — Move Anyway asks for an administrator to take {} over and moves everything (or leaves {} in place)",
                if n == 1 { "1 item".to_string() } else { format!("{n} items") }, if n == 1 { reason.clone() } else { format!("e.g. one {reason}") },
                tilde(p), if n > 1 { ", …" } else { "" }, if n == 1 { "it" } else { "them" }, if n == 1 { "it" } else { "them" }));
        }
        if let Some(p) = removal.locked.first() {
            let n = removal.locked.len();
            why.push(format!("{n} locked item(s) inside (Finder ▸ Get Info ▸ Locked, e.g. {}) — Move Anyway unlocks them", tilde(p)));
        }
        if !ignore_busy {
            // Another user's folders an administrator can hand over (not system-locked items).
            let admin = removal.blocked.iter().filter(|b| b.1.starts_with("belongs to")).map(|b| b.0.clone()).collect();
            return Err(Forceable(why.join("; "), admin).into());
        }
        progress(serde_json::json!({"event": "blocked_ignored", "path": src, "blocked": removal.blocked.iter().map(|b| &b.0).collect::<Vec<_>>(), "locked": removal.locked.len()}));
    }
    // (A read-only folder of ours holding the item takes the link, then gets its mode back.)
    let _writable = WritableDir::new(parent)?;
    let m = Mover { item: src, no_link, free, removal, left: Default::default(), progress, moved: 0.into(), files: 0.into(), leftovers: 0.into() };
    if md.is_dir() {
        m.tree(src, &dst)?;
    } else {
        let (bytes, on_ssd, _) = crate::scan::measure(src);
        let free = free();
        ensure!(on_ssd + RESERVE <= free, "not enough free space: it needs up to {:.1} GB, {:.1} GB is free (keeping {} GB)", (on_ssd + RESERVE) as f64 / 1e9, free as f64 / 1e9, RESERVE >> 30);
        m.unit(src, &dst, bytes)?;
    }
    let left: Vec<String> = m.left.borrow().iter().map(|p| tilde(p)).collect();
    progress(serde_json::json!({"event": "done", "path": src, "dst": dst, "bytes": m.moved.get(), "files": m.files.get(), "appledouble_leftovers": m.leftovers.get(), "linked": !no_link, "left": left, "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0}));
    Ok(dst)
}
