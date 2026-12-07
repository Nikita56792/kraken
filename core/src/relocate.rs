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
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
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
    let home = crate::service::home_dir().unwrap_or_default();
    match p.strip_prefix(&home) {
        Ok(r) if !home.as_os_str().is_empty() => format!("~/{}", r.display()),
        _ => p.display().to_string(),
    }
}

fn user_name(uid: u32) -> String {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 4096];
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() || pwd.pw_name.is_null() {
        return format!("user {uid}");
    }
    unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_string_lossy().into_owned()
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
const SF_DATALESS: u32 = 0x4000_0000;
const NOLINK_RESUME_MARKER: &str = ".kraken-nolink-resume";

/// Entries of folder `d` can be added and removed: it is writable and searchable now, or it is
/// ours (made writable for the move). Not with a system lock or dataless flag.
fn dir_fixable(d: &Path, md: &std::fs::Metadata) -> bool {
    md.st_flags() & (SYS_LOCK | SF_DATALESS) == 0 && (ours(d, md) || (!test_foreign(d) && access(d, libc::W_OK | libc::X_OK)))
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

/// Whether `p` can be removed once copied (`parent_ok`: its folder can be written; `root_dev`:
/// device ID of the top-level item — mount boundaries are never crossed).
fn plan(p: &Path, root_dev: u64, parent_ok: bool, r: &mut Removal) -> Result<bool> {
    let md = std::fs::symlink_metadata(p).with_context(|| tilde(p))?;
    if md.dev() != root_dev {
        r.blocked.push((p.to_path_buf(), "is a mount point on another volume".into()));
        r.kept.insert(p.to_path_buf());
        return Ok(false);
    }
    let flags = md.st_flags();
    let mine = ours(p, &md);
    let ft = md.file_type();
    if !ft.is_file() && !ft.is_dir() && !ft.is_symlink() {
        r.blocked.push((p.to_path_buf(), "special file (FIFO, socket or device)".into()));
        r.kept.insert(p.to_path_buf());
        return Ok(false);
    }
    if flags & SF_DATALESS != 0 {
        r.blocked.push((p.to_path_buf(), "stored only in iCloud (dataless)".into()));
        r.kept.insert(p.to_path_buf());
        return Ok(false);
    }
    if flags & SYS_LOCK != 0 || (flags & USER_LOCK != 0 && !mine) {
        r.blocked.push((p.to_path_buf(), "locked by the system".into()));
        r.kept.insert(p.to_path_buf());
        return Ok(false);
    }
    if flags & USER_LOCK != 0 {
        r.locked.push(p.to_path_buf());
    }
    let mut ok = parent_ok;
    if md.is_dir() && !ft.is_symlink() {
        let self_ok = dir_fixable(p, &md);
        // Allow inspecting user-owned 0000/0300 directories (temporarily made readable/searchable
        // and restored on drop; never unlock UF_IMMUTABLE during planning).
        let _temp_writable = if mine && self_ok && flags & USER_LOCK == 0 && !access(p, libc::R_OK | libc::X_OK) {
            WritableDir::new(p).ok()
        } else {
            None
        };
        match std::fs::read_dir(p) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && !mine => {
                r.blocked.push((p.to_path_buf(), format!("belongs to {}", user_name(md.uid()))));
                ok = false;
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && mine && flags & USER_LOCK != 0 => {
                // Already recorded in r.locked; do not fail planning so Move Anyway is offered.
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
                    if !plan(&e?.path(), root_dev, true, r)? {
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

/// A folder made writable/readable for the move gets its mode back when it is still there (a folder
/// that became a link, or was removed, is left alone).
struct WritableDir {
    path: PathBuf,
    ino: u64,
    mode: Option<u32>,
}

impl WritableDir {
    fn new(d: &Path) -> Result<WritableDir> {
        let md = std::fs::symlink_metadata(d)?;
        let mut w = WritableDir { path: d.to_path_buf(), ino: md.ino(), mode: None };
        if md.is_dir() && !md.file_type().is_symlink() && !access(d, libc::R_OK | libc::W_OK | libc::X_OK) && ours(d, &md) {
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

fn unlock_user_flags(p: &Path, md: &std::fs::Metadata) -> Result<()> {
    if md.st_flags() & USER_LOCK != 0 && ours(p, md) {
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
        if unsafe { libc::chflags(c.as_ptr(), md.st_flags() & !USER_LOCK) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("unlock {}", tilde(p)));
        }
    }
    Ok(())
}

/// Temporarily makes user-owned unreadable (`0000`/etc.) directories and files readable for
/// `ditto` + `verify` (unlocking `UF_IMMUTABLE` if `allow_unlock`), preserving original modes
/// and flags so they can be restored on `dst` after verification and on `src` if anything fails.
struct ReadableTree {
    root: PathBuf,
    saved: Vec<(PathBuf, PathBuf, u64, u32, u32)>, // (rel, full, ino, old_mode, old_flags)
}

impl ReadableTree {
    fn prepare(root: &Path, root_dev: u64, allow_unlock: bool) -> Result<Self> {
        let mut rt = Self { root: root.to_path_buf(), saved: vec![] };
        Self::walk(root, root, root_dev, allow_unlock, &mut rt.saved)?;
        Ok(rt)
    }

    fn walk(
        base: &Path,
        p: &Path,
        root_dev: u64,
        allow_unlock: bool,
        saved: &mut Vec<(PathBuf, PathBuf, u64, u32, u32)>,
    ) -> Result<()> {
        let md = std::fs::symlink_metadata(p)?;
        if md.dev() != root_dev || md.file_type().is_symlink() {
            return Ok(());
        }
        let flags = md.st_flags();
        let mode = md.permissions().mode() & 0o7777;
        let mine = ours(p, &md);
        let need_perm = if md.is_dir() { !access(p, libc::R_OK | libc::X_OK) } else { md.is_file() && !access(p, libc::R_OK) };
        let need_unlock = allow_unlock && (flags & USER_LOCK != 0) && need_perm;
        if mine && flags & SYS_LOCK == 0 && (need_perm || need_unlock) && (flags & USER_LOCK == 0 || allow_unlock) {
            if flags & USER_LOCK != 0 {
                unlock_user_flags(p, &md)?;
            }
            let rel = p.strip_prefix(base).unwrap_or(Path::new("")).to_path_buf();
            saved.push((rel, p.to_path_buf(), md.ino(), mode, flags));
            let add = if md.is_dir() { 0o700 } else { 0o400 };
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode | add))
                .with_context(|| format!("make {} readable", tilde(p)))?;
        }
        if md.is_dir() && access(p, libc::R_OK | libc::X_OK) {
            for e in std::fs::read_dir(p)? {
                Self::walk(base, &e?.path(), root_dev, allow_unlock, saved)?;
            }
        }
        Ok(())
    }

    /// Re-applies the original modes and user flags to the copy at `dst` (bottom-up so parent dirs
    /// are restricted only after their children are updated).
    fn restore_on_dst(&self, dst: &Path) {
        for (rel, _, _, mode, flags) in self.saved.iter().rev() {
            let target = if rel.as_os_str().is_empty() { dst.to_path_buf() } else { dst.join(rel) };
            let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(*mode));
            if flags & USER_LOCK != 0 {
                if let Ok(c) = std::ffi::CString::new(target.as_os_str().as_encoded_bytes()) {
                    unsafe { libc::chflags(c.as_ptr(), flags & 0x0000_ffff) };
                }
            }
        }
        let _ = &self.root;
    }
}

impl Drop for ReadableTree {
    fn drop(&mut self) {
        for (_, full, ino, mode, flags) in self.saved.iter().rev() {
            if std::fs::symlink_metadata(full).is_ok_and(|m| !m.file_type().is_symlink() && m.ino() == *ino) {
                let _ = std::fs::set_permissions(full, std::fs::Permissions::from_mode(*mode));
                if flags & USER_LOCK != 0 {
                    if let Ok(c) = std::ffi::CString::new(full.as_os_str().as_encoded_bytes()) {
                        unsafe { libc::chflags(c.as_ptr(), flags & 0x0000_ffff) };
                    }
                }
            }
        }
    }
}

/// Before a copied tree of ours is removed: read-only folders made writable, Finder locks lifted
/// (only a forced move gets here with locked items). Never crosses a mount boundary.
fn prepare_removal(p: &Path, root_dev: u64) -> Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.file_type().is_symlink() {
        return Ok(());
    }
    ensure!(md.dev() == root_dev, "refusing to modify {} across a mount boundary", p.display());
    unlock_user_flags(p, &md)?;
    if md.is_dir() {
        if ours(p, &md) && !access(p, libc::W_OK | libc::X_OK | libc::R_OK) {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode((md.permissions().mode() & 0o7777) | 0o700)).with_context(|| format!("make {} writable", tilde(p)))?;
        }
        for e in std::fs::read_dir(p)? {
            prepare_removal(&e?.path(), root_dev)?;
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

/// Where `src` goes on the disk: its path relative to the home folder, or under `_root/` for
/// paths outside `$HOME` so `/Applications/Foo.app` and `~/Applications/Foo.app` never collide.
pub fn destination(src: &Path, disk_root: &Path) -> PathBuf {
    let home = crate::service::home_dir().unwrap_or_default();
    if !home.as_os_str().is_empty() {
        if let Ok(rel) = src.strip_prefix(&home) {
            return disk_root.join(rel);
        }
        if let Ok(canon_home) = std::fs::canonicalize(&home) {
            if let Ok(rel) = src.strip_prefix(&canon_home) {
                return disk_root.join(rel);
            }
        }
    }
    match src.strip_prefix("/") {
        Ok(rel) => disk_root.join("_root").join(rel),
        Err(_) => disk_root.join(src),
    }
}

fn resolve_parent(p: &Path) -> PathBuf {
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent).map(|c| c.join(name)).unwrap_or_else(|_| p.to_path_buf()),
        _ => std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()),
    }
}

fn has_link_into(dir: &Path, dst: &Path) -> bool {
    let Ok(root_dev) = std::fs::symlink_metadata(dir).map(|m| m.dev()) else { return false };
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
            if m.dev() != root_dev {
                continue;
            }
            if m.file_type().is_symlink() {
                if let Ok(rel) = p.strip_prefix(dir) {
                    if symlink_matches_dst(&p, &dst.join(rel)) {
                        return true;
                    }
                }
            } else if m.file_type().is_dir() {
                stack.push(p);
            }
        }
    }
    false
}

/// Inspects child symlinks inside `dir` (either `src` during a resumed move or `.kraken-moving`
/// during final-step recovery) to recover the actual destination directory on `disk_root`
/// (including disambiguated `-2` paths and legacy non-`_root/` paths from older versions).
fn infer_dst_from_links(dir: &Path, disk_root: &Path) -> Option<PathBuf> {
    let root_dev = std::fs::symlink_metadata(dir).ok()?.dev();
    let canon_disk = std::fs::canonicalize(disk_root).unwrap_or_else(|_| resolve_parent(disk_root));
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let _w = if !access(&d, libc::R_OK | libc::X_OK) { WritableDir::new(&d).ok() } else { None };
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
            if m.dev() != root_dev {
                continue;
            }
            if m.file_type().is_symlink() {
                let Ok(rel) = p.strip_prefix(dir) else { continue };
                let Ok(target) = std::fs::read_link(&p) else { continue };
                if !target.is_absolute() {
                    continue;
                }
                let in_disk = target.starts_with(disk_root)
                    || std::fs::canonicalize(&target).is_ok_and(|ct| ct.starts_with(&canon_disk));
                if !in_disk {
                    continue;
                }
                let rel_parts: Vec<_> = rel.components().collect();
                let target_parts: Vec<_> = target.components().collect();
                if rel_parts.is_empty() || target_parts.len() <= rel_parts.len() {
                    continue;
                }
                if target_parts[target_parts.len() - rel_parts.len()..] != rel_parts[..] {
                    continue;
                }
                let mut cand = PathBuf::new();
                for c in &target_parts[..target_parts.len() - rel_parts.len()] {
                    cand.push(c.as_os_str());
                }
                let cand_canon = std::fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
                if cand == disk_root || cand_canon == canon_disk {
                    continue;
                }
                if !(cand.starts_with(disk_root) || cand_canon.starts_with(&canon_disk)) {
                    continue;
                }
                if std::fs::symlink_metadata(&cand).is_ok_and(|cm| cm.file_type().is_dir()) {
                    return Some(cand);
                }
            } else if m.file_type().is_dir() {
                stack.push(p);
            }
        }
    }
    None
}

/// Recovers the original child directory name for a hash-named `.kraken-mv-<hex>` leftover by
/// inspecting its child symlinks (which point into `<dst_parent>/<orig_name>/<child>`) and
/// verifying `moving_name(src_parent/<orig_name>)` matches `old`.
fn recover_hashed_leftover_name(src_parent: &Path, old: &Path, dst_parent: &Path) -> Option<String> {
    let old_name = old.file_name()?;
    let canon_dst_parent = std::fs::canonicalize(dst_parent).unwrap_or_else(|_| dst_parent.to_path_buf());
    let _w = if !access(old, libc::R_OK | libc::X_OK) { WritableDir::new(old).ok() } else { None };
    let rd = std::fs::read_dir(old).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        let cname = e.file_name();
        if cname == ".DS_Store" {
            continue;
        }
        if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        let Ok(target) = std::fs::read_link(&p) else { continue };
        let rel = target
            .strip_prefix(dst_parent)
            .ok()
            .map(Path::to_path_buf)
            .or_else(|| std::fs::canonicalize(&target).ok().and_then(|ct| ct.strip_prefix(&canon_dst_parent).ok().map(Path::to_path_buf)));
        let Some(rel) = rel else { continue };
        let parts: Vec<_> = rel.components().collect();
        if parts.len() == 2 && parts[1].as_os_str() == cname {
            let orig_name = parts[0].as_os_str().to_string_lossy().into_owned();
            if moving_name(&src_parent.join(&orig_name)).ok().and_then(|m| m.file_name().map(|n| n.to_os_string())).as_deref() == Some(old_name) {
                return Some(orig_name);
            }
        }
    }
    None
}

fn has_nolink_resume_marker(src: &Path, dst: &Path) -> bool {
    let marker = dst.join(NOLINK_RESUME_MARKER);
    if let Ok(recorded) = std::fs::read_to_string(&marker) {
        let rec_path = Path::new(recorded.trim());
        let canon_src = resolve_parent(src);
        if rec_path == src || rec_path == canon_src {
            return true;
        }
    }
    false
}

/// Scans `dst`, `dst-2`, ..., `dst-64` for an existing `.kraken-nolink-resume` marker matching
/// `src`, so an interrupted disambiguated `--no-link` move resumes into the same destination
/// instead of creating a fresh `-3` copy.
fn find_nolink_resume(src: &Path, dst: &Path) -> Option<PathBuf> {
    if std::fs::symlink_metadata(dst).is_ok_and(|m| m.file_type().is_dir()) && has_nolink_resume_marker(src, dst) {
        return Some(dst.to_path_buf());
    }
    for n in 2..=64u32 {
        let Ok(cand) = numbered_destination(dst, n) else { break };
        if std::fs::symlink_metadata(&cand).is_ok_and(|m| m.file_type().is_dir()) && has_nolink_resume_marker(src, &cand) {
            return Some(cand);
        }
    }
    None
}

/// True if an already-existing `dst` is a valid resume destination for `src` (not an unrelated
/// collision on Kraken Disk).
fn is_resume_of(src: &Path, src_md: &std::fs::Metadata, dst: &Path, no_link: bool) -> bool {
    let Ok(dmd) = std::fs::symlink_metadata(dst) else { return false };
    if !src_md.is_dir() || !dmd.file_type().is_dir() {
        return false;
    }
    if std::fs::read_dir(dst).is_ok_and(|mut rd| rd.next().is_none()) {
        return true;
    }
    if no_link {
        return has_nolink_resume_marker(src, dst);
    }
    has_link_into(src, dst)
}

fn numbered_destination(dst: &Path, n: u32) -> Result<PathBuf> {
    const NAME_MAX: usize = 255;
    let name = dst.file_name().context("destination has no name")?.to_string_lossy();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name.as_ref(), ""),
    };
    let tail = format!("-{n}{ext}");
    let cand_name = if stem.len() + tail.len() <= NAME_MAX {
        format!("{stem}{tail}")
    } else if tail.len() < NAME_MAX {
        let mut cut = NAME_MAX - tail.len();
        while cut > 0 && !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}{tail}", &stem[..cut])
    } else {
        let suffix = format!("-{n}");
        let mut cut = NAME_MAX.saturating_sub(suffix.len());
        while cut > 0 && !name.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}{suffix}", &name[..cut])
    };
    Ok(dst.with_file_name(cand_name))
}

fn disambiguate_destination(dst: &Path) -> Result<PathBuf> {
    for n in 2..=999u32 {
        let cand = numbered_destination(dst, n)?;
        match std::fs::symlink_metadata(&cand) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cand),
            Err(e) => return Err(e).with_context(|| format!("stat {}", cand.display())),
        }
    }
    bail!("destination {} already exists and no free suffix was found", dst.display())
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else { return false };
    if !ma.file_type().is_file() || !mb.file_type().is_file() || ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(a),
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(b),
    ) else { return false };
    // Bypass UBC on the destination so verification catches storage corruption instead of reading
    // back dirty page-cache buffers.
    unsafe { libc::fcntl(fb.as_raw_fd(), libc::F_NOCACHE, 1) };
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        if STOP.load(Ordering::Relaxed) {
            return false;
        }
        let n = match fa.read(&mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if n == 0 {
            return fb.read(&mut bb[..1]).is_ok_and(|m| m == 0);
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
    if !is_ad {
        return false;
    }
    let sc = src.with_file_name(companion);
    let dc = dst.with_file_name(companion);
    match (std::fs::symlink_metadata(&sc), std::fs::symlink_metadata(&dc)) {
        (Ok(ms), Ok(md)) if ms.file_type().is_dir() && md.file_type().is_dir() => true,
        (Ok(ms), Ok(md)) if ms.file_type().is_symlink() && md.file_type().is_symlink() => {
            matches!((std::fs::read_link(&sc), std::fs::read_link(&dc)), (Ok(a), Ok(b)) if a == b)
        }
        _ => same_file(&sc, &dc),
    }
}

/// Compares `src` with its copy `dst`; returns (files checked, AppleDouble leftovers accepted).
fn verify(src: &Path, dst: &Path, root_dev: u64) -> Result<(u64, u64)> {
    let mut files = vec![];
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((s, d)) = stack.pop() {
        stopped()?;
        let md = std::fs::symlink_metadata(&s)?;
        ensure!(md.dev() == root_dev, "refusing to verify {} across a mount boundary", s.display());
        if md.file_type().is_symlink() {
            let st = std::fs::read_link(&s).with_context(|| format!("read link {}", s.display()))?;
            let dt = std::fs::read_link(&d).with_context(|| format!("read link {}", d.display()))?;
            ensure!(st == dt, "link {} differs in the copy", s.display());
        } else if md.file_type().is_dir() {
            ensure!(std::fs::symlink_metadata(&d).is_ok_and(|dm| dm.file_type().is_dir()), "folder {} is missing in the copy", s.display());
            for e in std::fs::read_dir(&s)? {
                let e = e?;
                stack.push((e.path(), d.join(e.file_name())));
            }
        } else if md.file_type().is_file() {
            files.push((s, d));
        } else {
            bail!("cannot move special file {} (FIFO, socket or device)", s.display());
        }
    }
    let results: Vec<(PathBuf, bool, bool)> = files
        .par_iter()
        .map(|(s, d)| {
            if STOP.load(Ordering::Relaxed) {
                return (s.clone(), false, false);
            }
            let ok = same_file(s, d);
            (s.clone(), ok, !ok && appledouble_leftover(s, d))
        })
        .collect();
    stopped()?;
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
        if let Ok(dmd) = std::fs::symlink_metadata(dst) {
            let _ = prepare_removal(dst, dmd.dev());
            remove_same_dev(dst, dmd.dev())?;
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
    // Drain stderr concurrently (bounded to the last 64 KiB) so ditto can never block on a full pipe.
    let mut stderr_handle = child.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            const CAP: usize = 64 * 1024;
            let mut ring = std::collections::VecDeque::with_capacity(CAP);
            let mut buf = [0u8; 8192];
            while let Ok(n) = e.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let slice = &buf[..n];
                if slice.len() >= CAP {
                    ring.clear();
                    ring.extend(&slice[slice.len() - CAP..]);
                } else {
                    let overflow = (ring.len() + slice.len()).saturating_sub(CAP);
                    if overflow > 0 {
                        ring.drain(..overflow);
                    }
                    ring.extend(slice);
                }
            }
            let bytes: Vec<u8> = ring.into_iter().collect();
            String::from_utf8_lossy(&bytes).into_owned()
        })
    });
    let mut last = std::time::Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if STOP.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stderr_handle.take() {
                let _ = h.join();
            }
            if !existed {
                if let Ok(dmd) = std::fs::symlink_metadata(dst) {
                    let _ = prepare_removal(dst, dmd.dev());
                    remove_same_dev(dst, dmd.dev())?;
                }
            }
            stopped()?;
        }
        if last.elapsed() >= std::time::Duration::from_secs(1) {
            on_tick();
            last = std::time::Instant::now();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let err = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        if !existed {
            if let Ok(dmd) = std::fs::symlink_metadata(dst) {
                let _ = prepare_removal(dst, dmd.dev());
                let _ = remove_same_dev(dst, dmd.dev());
            }
        }
        bail!("ditto {}: {}", src.display(), err.trim());
    }
    Ok(())
}

/// fsync()s every regular file of `p` (in parallel) and every directory bottom-up (plus parent);
/// the first file fsync error aborts.
fn sync_tree(p: &Path) -> Result<()> {
    let mut files = vec![];
    let mut dirs = vec![];
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let md = std::fs::symlink_metadata(&d)?;
        if md.is_file() {
            files.push(d);
        } else if md.is_dir() {
            dirs.push(d.clone());
            for e in std::fs::read_dir(&d)? {
                stack.push(e?.path());
            }
        }
    }
    files.par_iter().try_for_each(|f| -> Result<()> {
        std::fs::File::open(f).and_then(|h| h.sync_all()).with_context(|| format!("write {} to the disk", f.display()))
    })?;
    for d in dirs.iter().rev() {
        if let Ok(h) = std::fs::File::open(d) {
            let _ = h.sync_all();
        }
    }
    if let Some(parent) = p.parent() {
        if let Ok(h) = std::fs::File::open(parent) {
            let _ = h.sync_all();
        }
    }
    Ok(())
}

/// Removes `p` (recursively for directories) while strictly refusing to cross a mount boundary
/// (`md.dev() != root_dev`), so a mounted volume or store inside `p` can never be deleted.
fn remove_same_dev(p: &Path, root_dev: u64) -> Result<()> {
    let md = std::fs::symlink_metadata(p).with_context(|| format!("stat {}", p.display()))?;
    if md.is_dir() && !md.file_type().is_symlink() {
        ensure!(md.dev() == root_dev, "refusing to remove {} across a mount boundary", p.display());
        for e in std::fs::read_dir(p).with_context(|| format!("read {}", p.display()))? {
            let e = e?;
            remove_same_dev(&e.path(), root_dev)?;
        }
        std::fs::remove_dir(p).with_context(|| format!("remove {}", p.display()))
    } else {
        std::fs::remove_file(p).with_context(|| format!("remove {}", p.display()))
    }
}

/// Context of one `relocate` call.
struct Mover<'a> {
    /// The item being moved (event paths refer to it).
    item: &'a Path,
    /// Device ID of `item`; walks and removals never cross onto another volume.
    root_dev: u64,
    /// Whether `--force` was set (allows temporarily unlocking user-locked 0000 items for copy).
    ignore_busy: bool,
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
        let umd = std::fs::symlink_metadata(u)?;
        ensure!(umd.dev() == self.root_dev, "refusing to move {} across a mount boundary", u.display());
        let is_file = umd.is_file();
        let readable = ReadableTree::prepare(u, self.root_dev, self.ignore_busy)?;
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
        let (f, l) = verify(u, target, self.root_dev)?;
        readable.restore_on_dst(target);
        prepare_removal(u, self.root_dev)?;
        remove_same_dev(u, self.root_dev)?;
        drop(readable);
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
        ensure!(md.dev() == self.root_dev, "refusing to descend into {} across a mount boundary", src.display());
        // Under --force, a Finder-locked directory of ours must be unlocked before modifying/removing it.
        unlock_user_flags(src, &md)?;
        // A read-only folder of ours takes links in place of its children (mode given back if
        // it stays a folder).
        let _writable = WritableDir::new(src)?;
        std::fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
        // (A resumed move: the copy's folder may have the original's read-only mode or user lock already.)
        if let Ok(dmd) = std::fs::symlink_metadata(dst) {
            let _ = unlock_user_flags(dst, &dmd);
        }
        let _dst_writable = WritableDir::new(dst)?;
        let resume_marker = if self.no_link && src == self.item {
            let m = dst.join(NOLINK_RESUME_MARKER);
            let _ = std::fs::write(&m, resolve_parent(src).as_os_str().as_bytes());
            Some(m)
        } else {
            None
        };
        let mut units: Vec<PathBuf> = std::fs::read_dir(src)?.map(|e| e.map(|e| e.path())).collect::<std::io::Result<_>>()?;
        units.sort();
        let left_before = self.left.borrow().len();
        for u in &units {
            let fname = u.file_name().context("child without a name")?;
            let umd = match std::fs::symlink_metadata(u) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            // Never cross into a mounted volume inside `src`.
            if umd.dev() != self.root_dev {
                self.left.borrow_mut().push(u.clone());
                continue;
            }
            // Recover nested `.kraken-moving` / `.kraken-mv-*` leftovers from an interrupted prior
            // run instead of moving them onto Kraken Disk; bail upfront if unrecoverable.
            if umd.file_type().is_dir() && is_moving_leftover(fname) {
                let recovered = moving_original_name(fname).or_else(|| recover_hashed_leftover_name(src, u, dst));
                if let Some(orig_name) = recovered {
                    let orig_path = src.join(&orig_name);
                    let orig_dst = dst.join(&orig_name);
                    match std::fs::symlink_metadata(&orig_path) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound
                            && std::fs::symlink_metadata(&orig_dst).is_ok_and(|m| m.file_type().is_dir()) =>
                        {
                            finish(&orig_path, &orig_dst, self.root_dev)?;
                            continue;
                        }
                        Ok(omd) if omd.file_type().is_symlink()
                            && symlink_matches_dst(&orig_path, &orig_dst)
                            && old_entries_all_valid(u, &orig_dst)? =>
                        {
                            let _ = prepare_removal(u, self.root_dev);
                            remove_same_dev(u, self.root_dev)?;
                            continue;
                        }
                        Ok(omd) if omd.file_type().is_dir()
                            && (dir_is_effectively_empty(u)? || old_entries_all_valid(u, &orig_dst)?) =>
                        {
                            let _ = prepare_removal(u, self.root_dev);
                            remove_same_dev(u, self.root_dev)?;
                            continue;
                        }
                        _ => {}
                    }
                } else if dir_is_effectively_empty(u)? {
                    let _ = prepare_removal(u, self.root_dev);
                    remove_same_dev(u, self.root_dev)?;
                    continue;
                }
                bail!(
                    "leftover directory {} from an interrupted move could not be recovered — inspect or remove it before retrying",
                    u.display()
                );
            }
            let target = dst.join(fname);
            // Resumed run: already moved and linked.
            if umd.file_type().is_symlink() && symlink_matches_dst(u, &target) {
                continue;
            }
            // Cannot be removed as a whole (forced move): its removable parts move, the rest stays.
            if self.removal.kept.contains(u) {
                if umd.is_dir() && !umd.file_type().is_symlink() && umd.dev() == self.root_dev && dir_fixable(u, &umd) {
                    self.tree(u, &target)?;
                } else {
                    self.left.borrow_mut().push(u.clone());
                }
                continue;
            }
            let (bytes, on_ssd, _) = crate::scan::measure(u);
            let free = (self.free)();
            let need = bytes.max(on_ssd).saturating_add(RESERVE);
            if need > free {
                if umd.is_dir() && !umd.file_type().is_symlink() {
                    self.tree(u, &target)?;
                    continue;
                }
                bail!(
                    "not enough free space for {}: it needs up to {:.1} GB, {:.1} GB is free (keeping {} GB)",
                    u.display(),
                    need as f64 / 1e9,
                    free as f64 / 1e9,
                    RESERVE >> 30
                );
            }
            self.unit(u, &target, bytes)?;
        }
        let all_moved = self.left.borrow().len() == left_before;
        // Preserve directory xattrs while `dst` is writable and `src` still exists.
        copy_dir_xattrs(src, dst);
        let apply_dst_metadata = |_dst_writable: WritableDir| {
            drop(_dst_writable);
            copy_dir_times(&md, dst);
            let _ = std::fs::set_permissions(dst, md.permissions());
            if md.st_flags() & USER_LOCK != 0 {
                if let Ok(c) = std::ffi::CString::new(dst.as_os_str().as_encoded_bytes()) {
                    unsafe { libc::chflags(c.as_ptr(), md.st_flags() & 0x0000_ffff) };
                }
            }
        };
        if !all_moved {
            apply_dst_metadata(_dst_writable);
            // Something stays: the folder stays a real folder, holding links to what moved.
            return Ok(());
        }
        if self.no_link {
            // Every child went (moved children are gone, so a resumed run only sees the rest).
            // Remove `.kraken-nolink-resume` ONLY after verifying no new files appeared AND
            // `src` is removed, so any error here leaves the marker intact for a clean resume.
            if let Some(p) = std::fs::read_dir(src)?.flatten().map(|e| e.path()).find(|p| p.file_name().is_none_or(|n| n != ".DS_Store")) {
                bail!("{} appeared during the move — left in {}", p.display(), src.display());
            }
            prepare_removal(src, self.root_dev)?;
            remove_same_dev(src, self.root_dev)?;
            if let Some(ref m) = resume_marker {
                let _ = std::fs::remove_file(m);
            }
            apply_dst_metadata(_dst_writable);
            return Ok(());
        }
        apply_dst_metadata(_dst_writable);
        finish(src, dst, self.root_dev)
    }
}

fn copy_dir_xattrs(src: &Path, dst: &Path) {
    let (Ok(cs), Ok(cd)) = (
        std::ffi::CString::new(src.as_os_str().as_encoded_bytes()),
        std::ffi::CString::new(dst.as_os_str().as_encoded_bytes()),
    ) else {
        return;
    };
    unsafe {
        let n = libc::listxattr(cs.as_ptr(), std::ptr::null_mut(), 0, libc::XATTR_NOFOLLOW);
        if n <= 0 {
            return;
        }
        let mut names = vec![0u8; n as usize];
        let n = libc::listxattr(cs.as_ptr(), names.as_mut_ptr().cast(), names.len(), libc::XATTR_NOFOLLOW);
        if n <= 0 {
            return;
        }
        for name in names[..n as usize].split(|&b| b == 0).filter(|s| !s.is_empty()) {
            if name == b"com.apple.decmpfs" || name == b"com.apple.ResourceFork" {
                continue;
            }
            let Ok(cname) = std::ffi::CString::new(name) else { continue };
            let sz = libc::getxattr(cs.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0, 0, libc::XATTR_NOFOLLOW);
            if sz < 0 {
                continue;
            }
            let mut val = vec![0u8; sz as usize];
            let got = libc::getxattr(cs.as_ptr(), cname.as_ptr(), val.as_mut_ptr().cast(), val.len(), 0, libc::XATTR_NOFOLLOW);
            if got >= 0 {
                val.truncate(got as usize);
                let _ = libc::setxattr(cd.as_ptr(), cname.as_ptr(), val.as_ptr().cast(), val.len(), 0, libc::XATTR_NOFOLLOW);
            }
        }
    }
}

fn copy_dir_times(src_md: &std::fs::Metadata, dst: &Path) {
    if let Ok(c) = std::ffi::CString::new(dst.as_os_str().as_encoded_bytes()) {
        unsafe {
            let mut al: libc::attrlist = std::mem::zeroed();
            al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
            al.commonattr = libc::ATTR_CMN_CRTIME;
            let mut bt = libc::timespec { tv_sec: src_md.st_birthtime(), tv_nsec: src_md.st_birthtime_nsec() };
            let _ = libc::setattrlist(
                c.as_ptr(),
                &mut al as *mut _ as *mut _,
                &mut bt as *mut _ as *mut _,
                std::mem::size_of::<libc::timespec>(),
                libc::FSOPT_NOFOLLOW,
            );
            let times = [
                libc::timespec { tv_sec: src_md.st_atime(), tv_nsec: src_md.st_atime_nsec() },
                libc::timespec { tv_sec: src_md.st_mtime(), tv_nsec: src_md.st_mtime_nsec() },
            ];
            libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
        }
    }
}

fn dir_is_effectively_empty(dir: &Path) -> Result<bool> {
    let _w = WritableDir::new(dir).ok();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if e.file_name() != ".DS_Store" {
            return Ok(false);
        }
    }
    Ok(true)
}

fn is_moving_leftover(name: &std::ffi::OsStr) -> bool {
    let s = name.to_string_lossy();
    (s.starts_with('.') && s.ends_with(".kraken-moving") && s.len() > ".kraken-moving".len() + 1)
        || (s.starts_with(".kraken-mv-") && s.len() == ".kraken-mv-".len() + 16 && s[".kraken-mv-".len()..].chars().all(|c| c.is_ascii_hexdigit()))
}

fn moving_original_name(name: &std::ffi::OsStr) -> Option<String> {
    let s = name.to_string_lossy();
    s.strip_prefix('.').and_then(|r| r.strip_suffix(".kraken-moving")).filter(|r| !r.is_empty()).map(str::to_owned)
}

fn symlink_matches_dst(link: &Path, expected_dst: &Path) -> bool {
    let Ok(target) = std::fs::read_link(link) else { return false };
    // Kraken move links always have absolute targets into Kraken Disk; reject relative targets.
    if !target.is_absolute() {
        return false;
    }
    if target == expected_dst {
        return true;
    }
    // Compare parent-resolved paths without following a symlink leaf at `target` or `expected_dst`.
    resolve_parent(&target) == resolve_parent(expected_dst)
}

fn first_unexpected_in_old(old: &Path, dst: &Path) -> Result<Option<PathBuf>> {
    for e in std::fs::read_dir(old)? {
        let e = e?;
        let p = e.path();
        let name = e.file_name();
        if name == ".DS_Store" {
            continue;
        }
        let pm = std::fs::symlink_metadata(&p)?;
        if pm.file_type().is_symlink() && symlink_matches_dst(&p, &dst.join(&name)) {
            continue;
        }
        return Ok(Some(p));
    }
    Ok(None)
}

fn old_entries_all_valid(old: &Path, dst: &Path) -> Result<bool> {
    let _w = WritableDir::new(old).ok();
    Ok(first_unexpected_in_old(old, dst)?.is_none())
}

/// The folder whose children are all links becomes one link (swapped in two renames' time).
fn finish(src: &Path, dst: &Path, root_dev: u64) -> Result<()> {
    let old = moving_name(src)?;
    let renamed = if let Ok(md) = std::fs::symlink_metadata(src) {
        let _ = unlock_user_flags(src, &md);
        std::fs::rename(src, &old).with_context(|| format!("rename {}", src.display()))?;
        true
    } else {
        false
    };
    let _old_w = WritableDir::new(&old).ok();
    if let Some(p) = first_unexpected_in_old(&old, dst)? {
        drop(_old_w);
        if renamed {
            let _ = std::fs::rename(&old, src);
        }
        bail!("{} appeared during the move — left in {}", p.display(), if renamed { src.display() } else { old.display() });
    }
    if let Err(e) = std::os::unix::fs::symlink(dst, src) {
        drop(_old_w);
        if renamed {
            let _ = std::fs::rename(&old, src);
        }
        return Err(e).with_context(|| format!("link {}", src.display()));
    }
    drop(_old_w);
    let _ = prepare_removal(&old, root_dev);
    remove_same_dev(&old, root_dev)?;
    Ok(())
}

fn moving_name(src: &Path) -> Result<PathBuf> {
    let name = src.file_name().context("no name")?.to_string_lossy();
    let cand = format!(".{name}.kraken-moving");
    if cand.len() <= 255 {
        return Ok(src.with_file_name(cand));
    }
    let h = blake3::hash(src.as_os_str().as_encoded_bytes()).to_hex();
    Ok(src.with_file_name(format!(".kraken-mv-{}", &h[..16])))
}

/// Rejects moving a directory that contains `store` (or moving inside a Kraken store itself).
fn ensure_not_store(src: &Path, ssd: &Path) -> Result<()> {
    if ssd == Path::new("/") {
        return Ok(());
    }
    let canon_src = std::fs::canonicalize(src).unwrap_or_else(|_| resolve_parent(src));
    let canon_ssd = std::fs::canonicalize(ssd).unwrap_or_else(|_| resolve_parent(ssd));
    ensure!(
        !ssd.starts_with(src) && !canon_ssd.starts_with(&canon_src),
        "{} contains the Kraken store ({}) — refusing to move it",
        src.display(),
        ssd.display()
    );
    if ssd.join("kraken.redb").exists() {
        ensure!(
            !src.starts_with(ssd) && !canon_src.starts_with(&canon_ssd),
            "{} is inside the Kraken store ({}) — refusing to move it",
            src.display(),
            ssd.display()
        );
    }
    Ok(())
}

/// Moves `src` to `destination(src, disk_root)` and links it back (see the module doc). `ssd` is
/// a path on the volume the data leaves and the disk's store lives on (for the space check).
/// `progress(event)` gets JSON objects: `copying` when a part starts (and every second while a
/// large file copies: `moved` counts its bytes so far), `unit` after each moved part, `done` at
/// the end; `moved` is the item's logical bytes moved so far.
pub fn relocate(src: &Path, disk_root: &Path, ssd: &Path, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    ensure_not_store(src, ssd)?;
    relocate_with(src, disk_root, &|| free_space(ssd), progress)
}

/// `relocate` that moves even while programs have files in it open (`kraken move --force`, the
/// app's "Move Anyway"): they keep reading their open copy, which is removed from the SSD once
/// they close it; what one of them writes into it after it was copied does not reach the disk.
/// Locked items of the user's are unlocked; what cannot be removed (another user's folders,
/// system-locked items) stays in place, its folders holding links to everything that moved.
pub fn relocate_force(src: &Path, disk_root: &Path, ssd: &Path, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    ensure_not_store(src, ssd)?;
    relocate_opts(src, disk_root, &|| free_space(ssd), true, false, progress)
}

/// `relocate` with both options: `ignore_busy` (see `relocate_force`), `no_link` (see
/// `Mover::no_link`: the item is copied, verified and deleted; nothing is left in its place).
pub fn relocate_flags(src: &Path, disk_root: &Path, ssd: &Path, ignore_busy: bool, no_link: bool, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    ensure_not_store(src, ssd)?;
    relocate_opts(src, disk_root, &|| free_space(ssd), ignore_busy, no_link, progress)
}

/// `relocate` with a custom free-space probe.
pub fn relocate_with(src: &Path, disk_root: &Path, free: &dyn Fn() -> u64, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    relocate_opts(src, disk_root, free, false, false, progress)
}

/// `relocate_with`, optionally moving trees that programs have files in open (see `relocate_force`).
pub fn relocate_opts(src: &Path, disk_root: &Path, free: &dyn Fn() -> u64, ignore_busy: bool, no_link: bool, progress: &dyn Fn(serde_json::Value)) -> Result<PathBuf> {
    let t0 = std::time::Instant::now();
    let mut dst = destination(src, disk_root);
    // Interrupted between the last steps: handle `.kraken-moving` leftover whether `src` is
    // missing, already linked, or a real directory alongside an empty/valid `old`.
    let old = moving_name(src)?;
    if let Ok(old_md) = std::fs::symlink_metadata(&old) {
        if old_md.is_dir() && !old_md.file_type().is_symlink() {
            let old_dev = old_md.dev();
            match std::fs::symlink_metadata(src) {
                Err(_) => {
                    if let Some(inferred) = infer_dst_from_links(&old, disk_root) {
                        dst = inferred;
                    }
                    if dst.is_dir() {
                        let parent = src.parent().context("no parent folder")?;
                        let pmd = std::fs::symlink_metadata(parent)?;
                        ensure!(dir_fixable(parent, &pmd), "its folder {} belongs to {}: moving it needs an administrator", tilde(parent), user_name(pmd.uid()));
                        ensure!(pmd.st_flags() & USER_LOCK == 0, "its folder {} is locked (Finder ▸ Get Info ▸ Locked) — unlock it before moving", tilde(parent));
                        let _writable = WritableDir::new(parent)?;
                        finish(src, &dst, old_dev)?;
                        progress(serde_json::json!({"event": "done", "path": src, "dst": dst, "bytes": 0, "files": 0, "appledouble_leftovers": 0, "secs": 0.0}));
                        return Ok(dst);
                    }
                }
                Ok(smd) if smd.file_type().is_symlink() => {
                    let linked_dst = std::fs::read_link(src).ok().filter(|p| p.is_absolute());
                    let actual_dst = linked_dst.or_else(|| infer_dst_from_links(&old, disk_root)).unwrap_or_else(|| dst.clone());
                    if symlink_matches_dst(src, &actual_dst) && (dir_is_effectively_empty(&old)? || old_entries_all_valid(&old, &actual_dst)?) {
                        let parent = src.parent().context("no parent folder")?;
                        let _writable = WritableDir::new(parent)?;
                        let _ = prepare_removal(&old, old_dev);
                        remove_same_dev(&old, old_dev)?;
                        progress(serde_json::json!({"event": "done", "path": src, "dst": actual_dst, "bytes": 0, "files": 0, "appledouble_leftovers": 0, "secs": 0.0}));
                        return Ok(actual_dst);
                    }
                }
                Ok(smd) if smd.is_dir() => {
                    let check_dst = infer_dst_from_links(&old, disk_root).unwrap_or_else(|| dst.clone());
                    if dir_is_effectively_empty(&old)? || old_entries_all_valid(&old, &check_dst)? {
                        let parent = src.parent().context("no parent folder")?;
                        let _writable = WritableDir::new(parent)?;
                        let _ = prepare_removal(&old, old_dev);
                        remove_same_dev(&old, old_dev)?;
                    } else {
                        bail!("leftover directory {} from an interrupted move exists alongside {} — inspect or remove it before retrying", old.display(), src.display());
                    }
                }
                _ => {}
            }
        }
    }
    let md = std::fs::symlink_metadata(src).with_context(|| format!("{}", src.display()))?;
    ensure!(!md.file_type().is_symlink(), "{} is already a link", src.display());
    let canon_src = std::fs::canonicalize(src).unwrap_or_else(|_| resolve_parent(src));
    let canon_disk = std::fs::canonicalize(disk_root).unwrap_or_else(|_| resolve_parent(disk_root));
    ensure!(!src.starts_with(disk_root) && !canon_src.starts_with(&canon_disk), "{} is on the disk already", src.display());
    ensure!(!disk_root.starts_with(src) && !canon_disk.starts_with(&canon_src), "{} contains Kraken Disk ({}) — refusing to move it", src.display(), disk_root.display());
    ensure!(src != Path::new("/") && src.parent().is_some(), "refusing to move {}", src.display());
    if let Ok(cfg_path) = crate::disk::DiskPaths::default_config() {
        if let Ok(cfg) = crate::disk::DiskConfig::load(&cfg_path) {
            if let Ok(cfg_store) = cfg.store_path() {
                ensure_not_store(src, &cfg_store)?;
            }
        }
    }
    if md.is_dir() {
        if no_link {
            if let Some(resumed) = find_nolink_resume(src, &dst) {
                dst = resumed;
            }
        } else if let Some(inferred) = infer_dst_from_links(src, disk_root) {
            dst = inferred;
        }
    }
    if std::fs::symlink_metadata(&dst).is_ok() && !is_resume_of(src, &md, &dst, no_link) {
        dst = disambiguate_destination(&dst)?;
    }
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
    ensure!(pmd.st_flags() & USER_LOCK == 0, "its folder {} is locked (Finder ▸ Get Info ▸ Locked) — unlock it before moving", tilde(parent));
    let root_dev = md.dev();
    let mut removal = Removal::default();
    let whole = plan(src, root_dev, true, &mut removal)?;
    if !whole && removal.blocked.iter().any(|b| b.0 == src) {
        let why = &removal.blocked.iter().find(|b| b.0 == src).unwrap().1;
        if why.contains("dataless") {
            bail!("it is stored only in iCloud (dataless); download it first before moving");
        }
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
    let m = Mover { item: src, root_dev, ignore_busy, no_link, free, removal, left: Default::default(), progress, moved: 0.into(), files: 0.into(), leftovers: 0.into() };
    if md.is_dir() {
        m.tree(src, &dst)?;
    } else {
        let (bytes, on_ssd, _) = crate::scan::measure(src);
        let free = free();
        let need = bytes.max(on_ssd).saturating_add(RESERVE);
        ensure!(need <= free, "not enough free space: it needs up to {:.1} GB, {:.1} GB is free (keeping {} GB)", need as f64 / 1e9, free as f64 / 1e9, RESERVE >> 30);
        m.unit(src, &dst, bytes)?;
    }
    let left: Vec<String> = m.left.borrow().iter().map(|p| tilde(p)).collect();
    progress(serde_json::json!({"event": "done", "path": src, "dst": dst, "bytes": m.moved.get(), "files": m.files.get(), "appledouble_leftovers": m.leftovers.get(), "linked": !no_link, "left": left, "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0}));
    Ok(dst)
}
