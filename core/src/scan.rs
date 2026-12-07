//! "What on this Mac would shrink on Kraken Disk?" — finds the large folders and programs a user
//! can reach, estimates how well each compresses and says whether moving it is safe.
//!
//! Candidates: every item of /Applications, ~/Applications, /Users/Shared, /opt, /usr/local, the
//! home folder (its standard folders one level deeper) and the big app-data folders of
//! ~/Library — not ~/Library/Containers and Group Containers: sandboxed data cannot move, and
//! reading it would make macOS ask "access data from other apps" for each app. Sizes come from one parallel walk per item (logical bytes); items of at least
//! `min_bytes` are then sampled by bytes — points spread evenly over the concatenated file sizes,
//! 1 MiB read at each (a smaller file whole) — and the samples go through the ingest pipeline
//! (FastCDC, dedup within the sample, `compress_smart` zstd-3). Calibration: VS Code estimated
//! 2.66×, stored 2.89× (cross-file duplicates are only partly visible in a sample).

use crate::codec::{self, Codec, Hint};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct ScanItem {
    pub path: String,
    /// "app", "folder" or "file".
    pub kind: &'static str,
    pub bytes: u64,
    /// Bytes it occupies on the SSD now (can be far below `bytes`: sparse disk images, clones).
    pub on_ssd: u64,
    pub files: u64,
    /// Estimated logical / stored.
    pub ratio: f64,
    /// Estimated SSD bytes freed by moving it onto the disk: `on_ssd` minus what the disk would
    /// store (`bytes / ratio`).
    pub saving: u64,
    /// Share of the sample that does not compress at all.
    pub raw_share: f64,
    /// "recommended" | "caution" | "cache" | "no-gain" | "not-movable"
    pub verdict: &'static str,
    pub reason: String,
}

fn home() -> PathBuf {
    crate::service::home_dir().unwrap_or_default()
}

fn kids(p: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

/// What macOS / Windows keep at a volume's root: never a candidate.
const VOLUME_SYSTEM: &[&str] = &[".Spotlight-V100", ".fseventsd", ".Trashes", ".Trash", ".DocumentRevisions-V100", ".TemporaryItems", ".PKInstallSandboxManager", ".PKInstallSandboxManager-SystemSoftware", ".HFS+ Private Directory Data\r", ".vol", ".file", "System Volume Information", "$RECYCLE.BIN", ".apdisk", ".VolumeIcon.icns", ".com.apple.timemachine.donotpresent", "Backups.backupdb"];

/// Items to measure (none of them inside another), and the folders that could not be listed
/// (macOS privacy: Desktop, Documents, Downloads need the user's permission).
/// `roots` (Free Up Space on another drive: its root) or `KRAKEN_SCAN_ROOTS` (colon-separated
/// folders, tests) replace the whole list with their items.
pub fn candidates(disk_mountpoint: Option<&Path>, roots: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let h = home();
    let mut out = vec![];
    let mut denied = vec![];
    let mut add = |p: &Path, out: &mut Vec<PathBuf>| match std::fs::read_dir(p) {
        Ok(rd) => out.extend(rd.flatten().map(|e| e.path())),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied.push(p.to_path_buf()),
        Err(_) => {}
    };
    if !roots.is_empty() {
        for r in roots {
            add(r, &mut out);
        }
    } else if let Some(roots) = std::env::var_os("KRAKEN_SCAN_ROOTS") {
        for r in std::env::split_paths(&roots) {
            add(&r, &mut out);
        }
    } else {
        for root in ["/Applications", "/Users/Shared", "/opt", "/usr/local"] {
            add(Path::new(root), &mut out);
        }
        add(&h.join("Applications"), &mut out);
        let expanded = ["Desktop", "Documents", "Downloads", "Movies", "Music", "Pictures", "Projects", "Library", "Applications"];
        for p in kids(&h) {
            let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !expanded.contains(&n.as_str()) {
                out.push(p);
            }
        }
        for sub in ["Desktop", "Documents", "Downloads", "Movies", "Music", "Pictures", "Projects"] {
            add(&h.join(sub), &mut out);
        }
        for sub in ["Library/Application Support", "Library/Developer", "Library/Caches", "Library/Android", "Library/Unity"] {
            add(&h.join(sub), &mut out);
        }
    }
    let skip: Vec<PathBuf> = [
        disk_mountpoint.map(Path::to_path_buf),
        Some(h.join("Library/Kraken")),
        Some(h.join("Library/Application Support/Kraken")),
        Some(h.join(".Trash")),
    ].into_iter().flatten().collect();
    out.retain(|p| {
        let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        n != ".DS_Store" && n != ".localized" && !VOLUME_SYSTEM.contains(&n.as_str()) && !n.starts_with("._") && !skip.iter().any(|s| p.starts_with(s)) && std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink()) && local(p)
    });
    out.sort();
    out.dedup();
    (out, denied)
}

/// Size of a tree: logical bytes, bytes allocated on the SSD now (less for sparse images like
/// Docker.raw, clones, files kept only in iCloud), file count. Symlinks are not followed, other
/// volumes mounted inside are not entered, hard links are deduplicated by `(dev, ino)`,
/// unreadable parts are skipped.
pub fn measure(p: &Path) -> (u64, u64, u64) {
    let (bytes, on_ssd, files, _) = walk_measure(p, false);
    (bytes, on_ssd, files)
}

fn walk_measure(p: &Path, collect_files: bool) -> (u64, u64, u64, Vec<(PathBuf, u64)>) {
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = std::fs::symlink_metadata(p) else { return (0, 0, 0, vec![]) };
    let seen = std::sync::Mutex::new(HashSet::<(u64, u64)>::new());
    let (bytes, on_ssd, files, mut entries) = tree_size(p, md.dev(), &seen, collect_files);
    if collect_files {
        entries.sort_by(|a, b| a.0.cmp(&b.0));
    }
    (bytes, on_ssd, files, entries)
}

fn tree_size(
    p: &Path,
    dev: u64,
    seen: &std::sync::Mutex<HashSet<(u64, u64)>>,
    collect_files: bool,
) -> (u64, u64, u64, Vec<(PathBuf, u64)>) {
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = std::fs::symlink_metadata(p) else { return (0, 0, 0, vec![]) };
    if md.dev() != dev {
        return (0, 0, 0, vec![]);
    }
    if md.is_file() {
        if md.nlink() > 1 && !seen.lock().unwrap().insert((md.dev(), md.ino())) {
            return (0, 0, 0, vec![]);
        }
        let on_ssd = md.blocks() * 512;
        let is_dataless = dataless(&md);
        if is_dataless && on_ssd == 0 {
            return (0, 0, 1, vec![]);
        }
        let entries = if collect_files && md.len() > 0 && !is_dataless {
            vec![(p.to_path_buf(), md.len())]
        } else {
            vec![]
        };
        return (md.len(), on_ssd, 1, entries);
    }
    if !md.is_dir() {
        return (0, 0, 0, vec![]);
    }
    kids(p)
        .par_iter()
        .map(|c| tree_size(c, dev, seen, collect_files))
        .reduce(
            || (0, 0, 0, vec![]),
            |mut a, mut b| {
                a.0 += b.0;
                a.1 += b.1;
                a.2 += b.2;
                if collect_files {
                    if a.3.len() < b.3.len() {
                        std::mem::swap(&mut a.3, &mut b.3);
                    }
                    a.3.append(&mut b.3);
                }
                a
            },
        )
}

/// On a local volume (not NFS, SMB, or krakenfs — never scan a Kraken Disk itself).
fn local(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else { return false };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    if st.f_flags & libc::MNT_LOCAL as u32 == 0 {
        return false;
    }
    let fstype = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) }.to_string_lossy();
    fstype != crate::disk::KFS_FSTYPE
}

/// A file whose data is only in the cloud (iCloud Drive "optimised storage"): reading it would
/// download it.
fn dataless(md: &std::fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    md.st_flags() & 0x4000_0000 != 0
}

/// Estimated compression ratio and incompressible share of a tree (see the module doc).
pub fn estimate(p: &Path, points: usize) -> (f64, f64) {
    let (_, _, _, files) = walk_measure(p, true);
    estimate_entries(&files, points)
}

fn estimate_entries(files: &[(PathBuf, u64)], points: usize) -> (f64, f64) {
    let total: u64 = files.iter().map(|f| f.1).sum();
    if total == 0 {
        return (1.0, 0.0);
    }
    let mut picks: Vec<(usize, u64)> = vec![];
    let (mut fi, mut base) = (0usize, 0u64);
    for k in 0..points {
        let at = ((k as f64 + 0.5) * total as f64 / points as f64) as u64;
        while fi < files.len() && base + files[fi].1 <= at {
            base += files[fi].1;
            fi += 1;
        }
        if fi < files.len() && picks.last().is_none_or(|l| l.0 != fi || at - base >= l.1 + (1 << 20)) {
            picks.push((fi, at - base));
        }
    }
    const BLOCK: u64 = 1 << 20;
    let samples: Vec<Vec<u8>> = picks
        .par_iter()
        .filter_map(|&(fi, off)| {
            let (path, size) = &files[fi];
            let (start, len) = if *size <= BLOCK { (0, *size) } else { ((off / 4096 * 4096).min(size - BLOCK), BLOCK) };
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).ok()?;
            f.seek(SeekFrom::Start(start)).ok()?;
            let mut buf = vec![0u8; len as usize];
            f.read_exact(&mut buf).ok()?;
            Some(buf)
        })
        .collect();
    let sampled: u64 = samples.iter().map(|s| s.len() as u64).sum();
    if sampled == 0 {
        return (1.0, 0.0);
    }
    let hashed_chunks: Vec<([u8; 32], &[u8])> = samples
        .par_iter()
        .flat_map_iter(|s| {
            let parts: Vec<&[u8]> = if s.len() <= 4096 {
                vec![&s[..]]
            } else {
                fastcdc::v2020::FastCDC::new(s, 16 << 10, 64 << 10, 256 << 10)
                    .map(|c| &s[c.offset..c.offset + c.length])
                    .collect()
            };
            parts.into_iter().map(|c| (*blake3::hash(c).as_bytes(), c))
        })
        .collect();
    let mut seen = HashSet::with_capacity(hashed_chunks.len());
    let unique: Vec<&[u8]> = hashed_chunks.into_iter().filter(|(h, _)| seen.insert(*h)).map(|(_, c)| c).collect();
    let (stored, raw): (u64, u64) = unique
        .par_iter()
        .map(|c| {
            let (codec, enc) = codec::compress_smart(Codec::Zstd(3), c, None, Hint::Auto);
            ((enc.len() + 64) as u64, if codec == Codec::Raw { c.len() as u64 } else { 0 })
        })
        .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    (sampled as f64 / stored.max(1) as f64, raw as f64 / sampled as f64)
}

fn writable(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else { return false };
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

fn writable_or_owned(p: &Path) -> bool {
    if writable(p) {
        return true;
    }
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p).is_ok_and(|md| md.uid() == unsafe { libc::geteuid() })
}

/// Whether moving `p` onto the disk (and linking it back) is safe, and why.
pub fn verdict(p: &Path, ratio: f64) -> (&'static str, String) {
    let h = home();
    let s = p.to_string_lossy();
    let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = s.to_lowercase();
    let under = |d: &str| p.starts_with(h.join(d));
    if under("Library/Caches") || [".cache", ".npm", ".gradle", ".m2", "DerivedData"].contains(&n.as_str()) && !p.join("huggingface").exists() {
        return ("cache", "cache: rebuilt on demand — clearing it frees the full size".into());
    }
    if under("Library/Containers") || under("Library/Group Containers") {
        return ("not-movable", "sandboxed app data: macOS manages this location".into());
    }
    if lower.ends_with(".photoslibrary") || lower.ends_with(".musiclibrary") || lower.ends_with(".tvlibrary") {
        return ("not-movable", "Photos / Music library: must stay on a local APFS volume".into());
    }
    if p.parent().is_some_and(|d| !writable_or_owned(d)) || !writable_or_owned(p) {
        return ("not-movable", "installed by an administrator: moving it needs admin rights".into());
    }
    let item_flags = std::fs::symlink_metadata(p).ok().map(|md| {
        use std::os::macos::fs::MetadataExt;
        md.st_flags()
    }).unwrap_or(0);
    if item_flags & (libc::SF_IMMUTABLE | libc::SF_APPEND) != 0 {
        return ("not-movable", "locked by the system (immutable flag)".into());
    }
    if ratio < 1.12 {
        return ("no-gain", "already compressed (video, audio, archives, game packs): nothing to gain".into());
    }
    if item_flags & (libc::UF_IMMUTABLE | libc::UF_APPEND) != 0 {
        return ("caution", "locked in Finder (Get Info ▸ Locked)".into());
    }
    let is_app = lower.ends_with(".app");
    if p.starts_with("/Applications") || under("Applications") {
        if p.join("Contents/_MASReceipt").exists() {
            return ("caution", "App Store app: updates expect it in /Applications".into());
        }
        for sub in ["Contents/Library/SystemExtensions", "Contents/Library/LaunchServices", "Contents/Library/Extensions", "Contents/Library/LoginItems"] {
            if p.join(sub).is_dir() {
                return ("caution", "has a system extension or helper: may need re-approval after moving".into());
            }
        }
        return ("recommended", if is_app { "program: runs from the disk through a link".into() } else { "program folder: runs from the disk through a link".into() });
    }
    if under("Library/Application Support") || under("Library/Developer") {
        return ("caution", "app data: quit that app before moving".into());
    }
    if lower.ends_with(".pvm") || lower.ends_with(".utm") || lower.ends_with(".vmwarevm") || lower.contains("virtual machines") || n == ".lima" {
        return ("caution", "virtual machine: fine as an archive, slow when run from the disk".into());
    }
    if p.starts_with("/opt") || p.starts_with("/usr/local") || [".rustup", ".cargo", ".pyenv", ".nvm", "miniconda3", "anaconda3", ".conda"].contains(&n.as_str()) {
        return ("caution", "toolchain / package manager: may hard-code its own path".into());
    }
    if n.starts_with('.') {
        return ("caution", "hidden tool data: quit the tool before moving".into());
    }
    ("recommended", "your files".into())
}

/// Scans the Mac. `on_progress(done, total, path)` after each finished item; `on_item` for every
/// item occupying at least `min_bytes` on the SSD (as they complete). Returns the items and the
/// folders macOS did not let it list.
pub fn scan(min_bytes: u64, disk_mountpoint: Option<&Path>, on_progress: &(dyn Fn(usize, usize, &Path) + Sync), on_item: &(dyn Fn(ScanItem) + Sync)) -> (Vec<ScanItem>, Vec<PathBuf>) {
    scan_roots(min_bytes, disk_mountpoint, &[], on_progress, on_item)
}

/// `scan` of the items of `roots` (another drive's root) instead of this Mac's usual places.
pub fn scan_roots(min_bytes: u64, disk_mountpoint: Option<&Path>, roots: &[PathBuf], on_progress: &(dyn Fn(usize, usize, &Path) + Sync), on_item: &(dyn Fn(ScanItem) + Sync)) -> (Vec<ScanItem>, Vec<PathBuf>) {
    let (cands, denied) = candidates(disk_mountpoint, roots);
    let total = cands.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let items: Vec<ScanItem> = cands
        .par_iter()
        .filter_map(|p| {
            let (bytes, on_ssd, files, entries) = walk_measure(p, true);
            let tick = || on_progress(done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1, total, p);
            if on_ssd < min_bytes {
                tick();
                return None;
            }
            let points = ((on_ssd / 200_000_000) as usize).clamp(96, 320);
            let (ratio, raw_share) = estimate_entries(&entries, points);
            let (verdict, reason) = verdict(p, ratio);
            let md = std::fs::symlink_metadata(p).ok();
            let kind = if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("app")) { "app" } else if md.is_some_and(|m| m.is_file()) { "file" } else { "folder" };
            let item = ScanItem {
                path: p.to_string_lossy().into_owned(),
                kind,
                bytes,
                on_ssd,
                files,
                ratio: (ratio * 100.0).round() / 100.0,
                saving: (on_ssd as f64 - bytes as f64 / ratio.max(1.0)).max(0.0) as u64,
                raw_share: (raw_share * 1000.0).round() / 1000.0,
                verdict,
                reason,
            };
            on_item(item.clone());
            tick();
            Some(item)
        })
        .collect();
    (items, denied)
}
