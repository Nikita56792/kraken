//! Tier 1: in-place optimizer for native APFS volumes.
//!
//! * Whole-file dedup: identical files become APFS clones (`clonefile`, copy-on-write).
//! * Transparent compression: files are rewritten in decmpfs format (the one Apple uses for
//!   the system), so the *kernel* decompresses them — every app, executable, dylib and mmap
//!   keeps working with no extension or daemon in the data path.
//!
//! Safety model (every replaced file):
//!   1. the new version is built in a temp file in the same directory (same volume);
//!   2. its content is read back *through the kernel* and its BLAKE3 must equal the original;
//!   3. mode, owner, flags, user xattrs, access/modify/birth times are carried over;
//!   4. the original is re-checked (inode, size, mtime, ctime) to detect concurrent writes;
//!   5. only then `rename(2)` atomically replaces it. Any failure leaves the original intact.
//! Files with hard links, ACLs, immutable/append/restricted flags or other owners are skipped.
//!
//! Background/periodic use: `Options::min_age` leaves files whose mtime/ctime is recent alone
//! (a file still being written), `Options::exclude` prunes globs (databases, caches), and
//! `Options::skip_open` leaves files that another process currently has open (enumerated once
//! per run through libproc, no `lsof`; processes of other users are invisible without root).
//! The walk never crosses into another volume (st_dev change) and removes temp files left by a
//! killed run. `optimize_with` adds `Hooks` for incremental runs (see `service`): files an
//! earlier run already handled are skipped, and duplicates that already share all their blocks
//! with the chosen clone source (APFS `EF_SHARES_ALL_BLOCKS` + same clone id) are not re-cloned.

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};
use std::fs::Metadata;
use std::io::Read;
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const UF_COMPRESSED: u32 = 0x20;
const BLOCKED_FLAGS: u32 = 0x0000_0002 /*UF_IMMUTABLE*/ | 0x0000_0004 /*UF_APPEND*/ | 0x0002_0000 /*SF_IMMUTABLE*/
    | 0x0004_0000 /*SF_APPEND*/ | 0x0008_0000 /*SF_RESTRICTED*/ | 0x0010_0000 /*SF_NOUNLINK*/ | 0x0040_0000 /*SF_DATALESS*/;
const CHUNK: usize = 65536;
const INLINE_MAX: usize = 3800; // decmpfs xattr stays in the inode record (0 data blocks)
const MAX_FILE: u64 = 3 << 30; // resource-fork offsets are u32
const XATTR_DECMPFS: &str = "com.apple.decmpfs";
const XATTR_RSRC: &str = "com.apple.ResourceFork";

#[link(name = "compression")]
unsafe extern "C" {
    fn compression_encode_buffer(dst: *mut u8, dst_size: usize, src: *const u8, src_size: usize, scratch: *mut libc::c_void, alg: i32) -> usize;
    fn compression_encode_scratch_buffer_size(alg: i32) -> usize;
}

unsafe extern "C" {
    fn lchflags(path: *const libc::c_char, flags: libc::c_uint) -> libc::c_int;
    fn acl_get_link_np(path: *const libc::c_char, ty: libc::c_int) -> *mut libc::c_void;
    fn acl_free(obj: *mut libc::c_void) -> libc::c_int;
}
const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
const CLONE_NOFOLLOW: u32 = 0x0001;

/// Files at least this large get LZBITMAP under `DcCodec::Auto` (decode speed matters there);
/// smaller ones get LZFSE (Apple's own default, best ratio, inline for tiny files).
pub const AUTO_LZBITMAP_MIN: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DcCodec {
    /// Per-file policy: LZBITMAP for files >= `AUTO_LZBITMAP_MIN`, LZFSE below.
    Auto,
    /// Apple's default for transparent compression (decmpfs types 11/12). Safest choice.
    Lzfse,
    /// ~2× faster kernel decode, slightly lower ratio (types 13/14). Reads correctly on
    /// macOS 26 but is not declared in the kext's plist — treat as opt-in.
    Lzbitmap,
}

impl DcCodec {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "auto" => DcCodec::Auto,
            "lzfse" => DcCodec::Lzfse,
            "lzbitmap" => DcCodec::Lzbitmap,
            _ => bail!("unknown codec {s} (auto | lzfse | lzbitmap)"),
        })
    }
    /// The concrete codec used for a file of `size` bytes (never `Auto`).
    pub fn for_size(self, size: u64) -> DcCodec {
        match self {
            DcCodec::Auto => if size >= AUTO_LZBITMAP_MIN { DcCodec::Lzbitmap } else { DcCodec::Lzfse },
            c => c,
        }
    }
    pub fn name(self) -> &'static str {
        match self { DcCodec::Auto => "auto", DcCodec::Lzfse => "lzfse", DcCodec::Lzbitmap => "lzbitmap" }
    }
    fn alg(self) -> i32 {
        match self { DcCodec::Lzfse => 0x801, DcCodec::Lzbitmap => 0x702, DcCodec::Auto => unreachable!("resolve with for_size") }
    }
    fn decmpfs_type(self, inline: bool) -> u32 {
        match (self, inline) {
            (DcCodec::Lzfse, true) => 11, (DcCodec::Lzfse, false) => 12,
            (DcCodec::Lzbitmap, true) => 13, (DcCodec::Lzbitmap, false) => 14,
            (DcCodec::Auto, _) => unreachable!("resolve with for_size"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub codec: DcCodec,
    pub apply: bool,
    pub dedup: bool,
    pub compress: bool,
    /// Minimum fraction of allocated space a file must save to be rewritten.
    pub min_gain: f64,
    /// Leave files whose mtime or ctime is younger than this alone (may still be being written).
    pub min_age: Duration,
    /// fnmatch(3) globs (`*` also matches `/`), tested against the full path and the entry name.
    /// A matching file is skipped; a matching directory is pruned with its subtree.
    pub exclude: Vec<String>,
    /// Skip files that another process currently has open (read or write).
    pub skip_open: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { codec: DcCodec::Auto, apply: false, dedup: true, compress: true, min_gain: 0.10, min_age: Duration::from_secs(600), exclude: vec![], skip_open: true }
    }
}

#[derive(Default, Debug)]
pub struct Report {
    pub files: u64,
    pub bytes: u64,
    pub alloc_before: u64,
    pub dup_files: u64,
    pub dup_saved: u64,
    pub compressed_files: u64,
    pub compress_saved: u64,
    /// Files rewritten per concrete codec ("lzfse" / "lzbitmap").
    pub codec_files: BTreeMap<&'static str, u64>,
    pub skipped: BTreeMap<&'static str, u64>,
    pub errors: Vec<String>,
    pub volume_free_delta: Option<i64>,
    /// Files `Hooks::known` reported as handled by an earlier run (not touched again).
    pub unchanged: u64,
    /// Duplicates left alone because they already share all blocks with the clone source.
    pub already_shared: u64,
    /// Temp files of a killed earlier run that were removed.
    pub stale_temps_removed: u64,
    /// `Hooks::gate` asked to stop; the file in progress was finished, the rest left for later.
    pub stopped: bool,
}

pub const SKIP_YOUNG: &str = "modified less than --min-age ago";
pub const SKIP_EXCLUDED: &str = "excluded by --exclude (files + pruned dirs)";
pub const SKIP_UNCHANGED: &str = "unchanged since last run";
pub const SKIP_SHARED: &str = "duplicate already a clone of its source";
pub const SKIP_OTHER_VOLUME: &str = "on another volume (not crossed)";
pub const SKIP_OTHER_OWNER: &str = "other owner (needs sudo)";

/// Final per-file result of a run, reported through `Hooks::done`. Every verdict is stable
/// while the file's (dev, ino, size, mtime, ctime) stay the same, so an incremental run can
/// skip the file until it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Rewritten with transparent compression (or would be, in a dry run).
    Compressed,
    /// Replaced by a clone of an identical file (or would be).
    Cloned,
    /// Was already decmpfs-compressed.
    AlreadyCompressed,
    /// Incompressible, empty or below the gain threshold.
    NoGain,
    /// Hard link, ACL, flags, other owner or too large.
    Ineligible,
    /// Compression disabled for this tree and the file has no duplicate.
    Unique,
}

impl Verdict {
    pub fn code(self) -> u8 {
        match self { Verdict::Compressed => b'c', Verdict::Cloned => b'k', Verdict::AlreadyCompressed => b'a', Verdict::NoGain => b'n', Verdict::Ineligible => b'i', Verdict::Unique => b'u' }
    }
    /// `None`: no durable verdict (the same file may be handled by a run as another user).
    fn for_skip(why: &str) -> Option<Verdict> {
        Some(match why {
            "already compressed" => Verdict::AlreadyCompressed,
            "incompressible" | "gain below threshold" | "no allocated blocks" | "empty" => Verdict::NoGain,
            SKIP_OTHER_OWNER => return None,
            _ => Verdict::Ineligible,
        })
    }
}

/// Callbacks for incremental background runs. All are optional.
#[derive(Default, Clone, Copy)]
pub struct Hooks<'a> {
    /// True if an earlier run already gave this file (path + current metadata) a verdict.
    /// Such files are not compressed again; they only take part in dedup when a new file of
    /// the same size appears.
    pub known: Option<&'a (dyn Fn(&Path, &Metadata) -> bool + Sync)>,
    /// Called once per file that received a final verdict, with its metadata *after* any rewrite.
    pub done: Option<&'a (dyn Fn(&Path, &Metadata, Verdict) + Sync)>,
    /// Called before every file (from worker threads; may block to pause). `true` stops the run:
    /// files in progress finish normally (temp files are cleaned up), nothing new starts.
    pub gate: Option<&'a (dyn Fn() -> bool + Sync)>,
}

struct FileInfo {
    path: PathBuf,
    md: std::fs::Metadata,
}

/// APFS sharing state of a file (getattrlist extended common attributes).
#[derive(Clone, Copy, Debug, Default)]
pub struct CloneInfo {
    /// ATTR_CMNEXT_PRIVATESIZE: allocated bytes of the data fork not shared with any other file.
    /// Always 0 for decmpfs files (their payload is in the resource fork), so on its own it
    /// cannot tell a compressed clone from an unshared compressed file.
    pub private_size: u64,
    /// ATTR_CMNEXT_CLONEID: identical for files cloned from the same origin.
    pub clone_id: u64,
    /// ATTR_CMNEXT_EXT_FLAGS (EF_MAY_SHARE_BLOCKS = 0x1, EF_SHARES_ALL_BLOCKS = 0x40).
    pub ext_flags: u64,
}
const EF_SHARES_ALL_BLOCKS: u64 = 0x40;

impl CloneInfo {
    /// Every block of the file (both forks) is shared with another file: a clone that frees
    /// nothing if re-cloned.
    pub fn fully_shared(&self) -> bool {
        self.ext_flags & EF_SHARES_ALL_BLOCKS != 0
    }
}

pub fn clone_info(p: &Path) -> Option<CloneInfo> {
    let c = cpath(p).ok()?;
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    al.forkattr = libc::ATTR_CMNEXT_PRIVATESIZE | libc::ATTR_CMNEXT_CLONEID | libc::ATTR_CMNEXT_EXT_FLAGS;
    let mut buf = [0u8; 64];
    let rc = unsafe {
        libc::getattrlist(c.as_ptr(), &mut al as *mut _ as *mut _, buf.as_mut_ptr() as *mut _, buf.len(), libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW)
    };
    let len = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
    if rc != 0 || len < 28 {
        return None;
    }
    let at = |o: usize| u64::from_ne_bytes(buf[o..o + 8].try_into().unwrap());
    Some(CloneInfo { private_size: at(4), clone_id: at(12), ext_flags: at(20) })
}

fn fs_type(p: &Path) -> Result<String> {
    let c = cpath(p)?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    ensure!(unsafe { libc::statfs(c.as_ptr(), &mut s) } == 0, "statfs {}: {}", p.display(), std::io::Error::last_os_error());
    Ok(unsafe { CStr::from_ptr(s.f_fstypename.as_ptr()) }.to_string_lossy().into_owned())
}

fn cpath(p: &Path) -> Result<CString> {
    Ok(CString::new(p.as_os_str().as_bytes())?)
}

fn has_acl(p: &Path) -> bool {
    let Ok(c) = cpath(p) else { return true };
    unsafe {
        let acl = acl_get_link_np(c.as_ptr(), ACL_TYPE_EXTENDED);
        if acl.is_null() {
            return false;
        }
        acl_free(acl);
        true
    }
}

fn volume_free(p: &Path) -> Option<i64> {
    let c = cpath(p).ok()?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as i64 * s.f_bsize as i64)
}

fn list_xattrs(p: &Path) -> Result<Vec<(CString, Vec<u8>)>> {
    let c = cpath(p)?;
    let mut out = vec![];
    unsafe {
        let n = libc::listxattr(c.as_ptr(), std::ptr::null_mut(), 0, libc::XATTR_NOFOLLOW);
        ensure!(n >= 0, "listxattr: {}", std::io::Error::last_os_error());
        if n == 0 {
            return Ok(out);
        }
        let mut names = vec![0u8; n as usize];
        let n = libc::listxattr(c.as_ptr(), names.as_mut_ptr() as *mut _, names.len(), libc::XATTR_NOFOLLOW);
        ensure!(n >= 0, "listxattr: {}", std::io::Error::last_os_error());
        for name in names[..n as usize].split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let cname = CString::new(name)?;
            if name == XATTR_DECMPFS.as_bytes() || name == XATTR_RSRC.as_bytes() {
                bail!("file has a visible {} xattr", String::from_utf8_lossy(name));
            }
            let sz = libc::getxattr(c.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0, 0, libc::XATTR_NOFOLLOW);
            ensure!(sz >= 0, "getxattr: {}", std::io::Error::last_os_error());
            let mut val = vec![0u8; sz as usize];
            let sz = libc::getxattr(c.as_ptr(), cname.as_ptr(), val.as_mut_ptr() as *mut _, val.len(), 0, libc::XATTR_NOFOLLOW);
            ensure!(sz >= 0, "getxattr: {}", std::io::Error::last_os_error());
            val.truncate(sz as usize);
            out.push((cname, val));
        }
    }
    Ok(out)
}

fn set_xattr(p: &CStr, name: &str, val: &[u8], position: u32) -> Result<()> {
    let n = CString::new(name)?;
    let rc = unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), val.as_ptr() as *const _, val.len(), position, libc::XATTR_NOFOLLOW) };
    ensure!(rc == 0, "setxattr {name}: {}", std::io::Error::last_os_error());
    Ok(())
}

/// Open-file census (no `lsof`): (dev, ino) -> union of open flags (FREAD|FWRITE) over every
/// vnode any *other* process has open. Costs ~5-10 ms for ~700 processes. Processes owned by
/// other users are invisible without root (proc_pidinfo returns EPERM) — a known blind spot.
fn open_files() -> HashMap<(u32, u64), u32> {
    #[repr(C)]
    struct ProcFileInfo { fi_openflags: u32, fi_status: u32, fi_offset: i64, fi_type: i32, fi_guardflags: u32 }
    #[repr(C)]
    struct VnodeFdInfo { pfi: ProcFileInfo, pvi: libc::vnode_info }
    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PIDFDVNODEINFO: libc::c_int = 1;
    let me = std::process::id() as libc::pid_t;
    let mut out = HashMap::new();
    unsafe {
        let need = libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0);
        if need <= 0 {
            return out;
        }
        let mut pids = vec![0 as libc::pid_t; need as usize / 4 + 256];
        let got = libc::proc_listpids(PROC_ALL_PIDS, 0, pids.as_mut_ptr() as *mut _, (pids.len() * 4) as libc::c_int);
        if got <= 0 {
            return out;
        }
        pids.truncate(got as usize / 4);
        let fd_sz = std::mem::size_of::<libc::proc_fdinfo>();
        let mut fds: Vec<libc::proc_fdinfo> = vec![std::mem::zeroed(); 1024];
        for pid in pids {
            if pid == 0 || pid == me {
                continue;
            }
            let cnt = loop {
                let sz = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr() as *mut _, (fds.len() * fd_sz) as libc::c_int);
                if sz <= 0 {
                    break 0;
                }
                let cnt = sz as usize / fd_sz;
                if cnt < fds.len() {
                    break cnt;
                }
                fds.resize(fds.len() * 2, std::mem::zeroed());
            };
            for fd in &fds[..cnt] {
                if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                    continue;
                }
                let mut vi: VnodeFdInfo = std::mem::zeroed();
                let n = libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEINFO, &mut vi as *mut _ as *mut _, std::mem::size_of::<VnodeFdInfo>() as libc::c_int);
                if n as usize == std::mem::size_of::<VnodeFdInfo>() {
                    *out.entry((vi.pvi.vi_stat.vst_dev, vi.pvi.vi_stat.vst_ino)).or_default() |= vi.pfi.fi_openflags;
                }
            }
        }
    }
    out
}
const FWRITE: u32 = 0x2;

/// `--exclude` globs, matched with fnmatch(3) (flags 0: `*` crosses `/`) against the full path
/// and against the entry name, so both "*/Caches/*" and "*.sqlite*" and plain "Caches" work.
/// The common shapes (literal, `*suffix`, `*infix*`) are matched with plain byte comparisons;
/// with ~60 built-in patterns per entry that is what keeps a 100k-file rescan in the sub-second
/// range. Anything else goes through fnmatch.
struct Excluder {
    literal: Vec<Vec<u8>>,
    suffix: Vec<Vec<u8>>,
    infix: Vec<Vec<u8>>,
    pats: Vec<CString>,
}

/// True if `path` matches any of `globs` with the same rules as `Options::exclude`.
pub fn glob_excluded(globs: &[String], path: &Path) -> Result<bool> {
    Ok(Excluder::new(globs)?.matches(path))
}

impl Excluder {
    fn new(globs: &[String]) -> Result<Self> {
        let mut ex = Excluder { literal: vec![], suffix: vec![], infix: vec![], pats: vec![] };
        let plain = |b: &[u8]| !b.is_empty() && !b.iter().any(|c| matches!(c, b'*' | b'?' | b'[' | b'\\'));
        for g in globs {
            let b = g.as_bytes();
            ensure!(!b.is_empty() && !b.contains(&0), "invalid exclude {g:?}");
            if plain(b) {
                ex.literal.push(b.to_vec());
            } else if let Some(rest) = b.strip_prefix(b"*").filter(|r| plain(r)) {
                ex.suffix.push(rest.to_vec());
            } else if let Some(mid) = b.strip_prefix(b"*").and_then(|r| r.strip_suffix(b"*")).filter(|m| plain(m)) {
                ex.infix.push(mid.to_vec());
            } else {
                ex.pats.push(CString::new(b)?);
            }
        }
        Ok(ex)
    }
    fn is_empty(&self) -> bool {
        self.literal.is_empty() && self.suffix.is_empty() && self.infix.is_empty() && self.pats.is_empty()
    }
    fn matches(&self, path: &Path) -> bool {
        if self.is_empty() {
            return false;
        }
        let full = path.as_os_str().as_bytes();
        let name = path.file_name().map(|n| n.as_bytes()).unwrap_or(full);
        // `*` crosses `/`, so a suffix/infix match on the name is implied by one on the path.
        if self.literal.iter().any(|l| l == full || l == name) || self.suffix.iter().any(|s| full.ends_with(s))
            || self.infix.iter().any(|m| full.windows(m.len()).any(|w| w == m.as_slice()))
        {
            return true;
        }
        if self.pats.is_empty() {
            return false;
        }
        let Ok(full) = cpath(path) else { return true };
        let name = path.file_name().and_then(|n| CString::new(n.as_bytes()).ok());
        self.pats.iter().any(|p| unsafe {
            libc::fnmatch(p.as_ptr(), full.as_ptr(), 0) == 0 || name.as_ref().is_some_and(|n| libc::fnmatch(p.as_ptr(), n.as_ptr(), 0) == 0)
        })
    }
}

fn too_young(md: &std::fs::Metadata, min_age: Duration, now: i64) -> bool {
    !min_age.is_zero() && now - md.st_mtime().max(md.st_ctime()) < min_age.as_secs() as i64
}

fn hash_file(p: &Path) -> Result<(blake3::Hash, u64)> {
    let mut f = std::fs::File::open(p)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let r = f.read(&mut buf)?;
        if r == 0 {
            break;
        }
        h.update(&buf[..r]);
        n += r as u64;
    }
    Ok((h.finalize(), n))
}

/// Temp file next to `target`; removed on drop while still armed.
struct Temp {
    path: PathBuf,
    armed: bool,
}
impl Temp {
    fn path_for(target: &Path) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let short: String = name.chars().take(80).collect();
        target.with_file_name(format!(".{short}.kraken-{}-{}", std::process::id(), SEQ.fetch_add(1, Relaxed)))
    }
}

/// `Some(pid)` if `name` has the exact shape of a `Temp` name: ".<name>.kraken-<pid>-<seq>".
fn temp_owner_pid(name: &[u8]) -> Option<i32> {
    if !name.starts_with(b".") {
        return None;
    }
    let tail = &name[name.windows(8).rposition(|w| w == b".kraken-")? + 8..];
    let dash = tail.iter().position(|b| *b == b'-')?;
    let (pid, seq) = (&tail[..dash], &tail[dash + 1..]);
    if pid.is_empty() || seq.is_empty() || !pid.iter().chain(seq).all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(pid).ok()?.parse().ok()
}

fn pid_alive(pid: i32) -> bool {
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}
impl Drop for Temp {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(c) = cpath(&self.path) {
                unsafe { lchflags(c.as_ptr(), 0) };
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn same_file_state(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.st_ino() == b.st_ino() && a.st_size() == b.st_size() && a.st_mtime() == b.st_mtime() && a.st_mtime_nsec() == b.st_mtime_nsec()
        && a.st_ctime() == b.st_ctime() && a.st_ctime_nsec() == b.st_ctime_nsec()
}

/// Carries metadata from `orig` onto `tmp`, verifies content, and atomically replaces `orig`.
/// Returns the replacement's metadata as seen right after the rename.
fn finish_replace(tmp: &mut Temp, orig: &FileInfo, xattrs: &[(CString, Vec<u8>)], expect: blake3::Hash, keep_compressed_flag: bool) -> Result<Option<Metadata>> {
    let ct = cpath(&tmp.path)?;
    for (name, val) in xattrs {
        let rc = unsafe { libc::setxattr(ct.as_ptr(), name.as_ptr(), val.as_ptr() as *const _, val.len(), 0, libc::XATTR_NOFOLLOW) };
        ensure!(rc == 0, "copy xattr {:?}: {}", name, std::io::Error::last_os_error());
    }
    let md = &orig.md;
    unsafe {
        let cur = std::fs::symlink_metadata(&tmp.path)?;
        if cur.st_uid() != md.st_uid() || cur.st_gid() != md.st_gid() {
            ensure!(libc::lchown(ct.as_ptr(), md.st_uid(), md.st_gid()) == 0, "chown: {}", std::io::Error::last_os_error());
        }
        ensure!(libc::chmod(ct.as_ptr(), (md.st_mode() & 0o7777) as libc::mode_t) == 0, "chmod: {}", std::io::Error::last_os_error());
        let tmp_flags = std::fs::symlink_metadata(&tmp.path)?.st_flags();
        let flags = (md.st_flags() & !UF_COMPRESSED) | if keep_compressed_flag { tmp_flags & UF_COMPRESSED } else { 0 };
        ensure!(lchflags(ct.as_ptr(), flags) == 0, "chflags: {}", std::io::Error::last_os_error());
    }
    // Verify what the kernel will serve from now on.
    let (h, n) = hash_file(&tmp.path)?;
    ensure!(n == md.st_size() as u64 && h == expect, "verification failed: rewritten content differs from original");
    unsafe {
        let times = [
            libc::timespec { tv_sec: md.st_atime(), tv_nsec: md.st_atime_nsec() },
            libc::timespec { tv_sec: md.st_mtime(), tv_nsec: md.st_mtime_nsec() },
        ];
        ensure!(libc::utimensat(libc::AT_FDCWD, ct.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) == 0, "utimensat: {}", std::io::Error::last_os_error());
        let mut al: libc::attrlist = std::mem::zeroed();
        al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        al.commonattr = libc::ATTR_CMN_CRTIME;
        let mut bt = libc::timespec { tv_sec: md.st_birthtime(), tv_nsec: md.st_birthtime_nsec() };
        let rc = libc::setattrlist(ct.as_ptr(), &mut al as *mut _ as *mut _, &mut bt as *mut _ as *mut _, std::mem::size_of::<libc::timespec>(), libc::FSOPT_NOFOLLOW);
        ensure!(rc == 0, "setattrlist crtime: {}", std::io::Error::last_os_error());
    }
    let now = std::fs::symlink_metadata(&orig.path)?;
    ensure!(same_file_state(md, &now), "original changed while being optimized; left untouched");
    std::fs::rename(&tmp.path, &orig.path)?;
    tmp.armed = false;
    Ok(std::fs::symlink_metadata(&orig.path).ok())
}

enum Outcome {
    /// Bytes saved, codec (compression only), metadata after the rewrite (applied runs only).
    Saved(u64, Option<DcCodec>, Option<Metadata>),
    Skipped(&'static str),
}

fn precheck(fi: &FileInfo) -> Option<&'static str> {
    let md = &fi.md;
    let euid = unsafe { libc::geteuid() };
    if md.st_size() == 0 {
        Some("empty")
    } else if md.st_nlink() > 1 {
        Some("hard link")
    } else if md.st_flags() & BLOCKED_FLAGS != 0 {
        Some("immutable/restricted/dataless")
    } else if euid != 0 && md.st_uid() != euid {
        Some(SKIP_OTHER_OWNER)
    } else if md.st_size() > MAX_FILE {
        Some("larger than 3 GB")
    } else if has_acl(&fi.path) {
        Some("has ACL")
    } else {
        None
    }
}

fn compress_one(fi: &FileInfo, opt: &Options) -> Result<Outcome> {
    if fi.md.st_flags() & UF_COMPRESSED != 0 {
        return Ok(Outcome::Skipped("already compressed"));
    }
    if let Some(r) = precheck(fi) {
        return Ok(Outcome::Skipped(r));
    }
    let alloc_before = fi.md.st_blocks() * 512;
    if alloc_before == 0 {
        return Ok(Outcome::Skipped("no allocated blocks"));
    }
    let codec = opt.codec.for_size(fi.md.st_size() as u64);
    let alg = codec.alg();
    let mut scratch = vec![0u8; unsafe { compression_encode_scratch_buffer_size(alg) }];
    let mut f = std::fs::File::open(&fi.path)?;
    let mut hasher = blake3::Hasher::new();
    let mut chunks: Vec<Vec<u8>> = vec![];
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    let mut comp_total = 0usize;
    loop {
        let mut got = 0;
        while got < CHUNK {
            let r = f.read(&mut buf[got..])?;
            if r == 0 {
                break;
            }
            got += r;
        }
        if got == 0 {
            break;
        }
        hasher.update(&buf[..got]);
        total += got as u64;
        let mut out = vec![0u8; got + 1024];
        let n = unsafe { compression_encode_buffer(out.as_mut_ptr(), out.len(), buf.as_ptr(), got, scratch.as_mut_ptr() as *mut _, alg) };
        if n == 0 {
            return Ok(Outcome::Skipped("incompressible"));
        }
        out.truncate(n);
        comp_total += n;
        chunks.push(out);
        // Early bail-out on media/archives: first 1 MB saved < 3%.
        if total == 16 * CHUNK as u64 && comp_total as f64 > total as f64 * 0.97 {
            return Ok(Outcome::Skipped("incompressible"));
        }
        if got < CHUNK {
            break;
        }
    }
    ensure!(total == fi.md.st_size() as u64, "file changed while reading");
    let inline = chunks.len() == 1 && 16 + chunks[0].len() <= INLINE_MAX;
    let rsrc_len = 4 * (chunks.len() + 1) + comp_total;
    let alloc_after = if inline { 0 } else { (rsrc_len as u64).div_ceil(4096) * 4096 };
    if alloc_after as f64 > alloc_before as f64 * (1.0 - opt.min_gain) || alloc_before - alloc_after < 4096 {
        return Ok(Outcome::Skipped("gain below threshold"));
    }
    if !opt.apply {
        return Ok(Outcome::Saved(alloc_before - alloc_after, Some(codec), None));
    }
    let expect = hasher.finalize();
    let xattrs = list_xattrs(&fi.path)?;
    let mut tmp = Temp { path: Temp::path_for(&fi.path), armed: true };
    let ct = cpath(&tmp.path)?;
    let fd = unsafe { libc::open(ct.as_ptr(), libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW, 0o600) };
    ensure!(fd >= 0, "create temp: {}", std::io::Error::last_os_error());
    unsafe { libc::close(fd) };
    let mut header = Vec::with_capacity(16);
    header.extend_from_slice(b"fpmc");
    header.extend_from_slice(&codec.decmpfs_type(inline).to_le_bytes());
    header.extend_from_slice(&total.to_le_bytes());
    if inline {
        header.extend_from_slice(&chunks[0]);
        set_xattr(&ct, XATTR_DECMPFS, &header, 0)?;
    } else {
        // Resource fork: (n+1) little-endian u32 offsets, then the compressed chunks.
        let mut rsrc = Vec::with_capacity(rsrc_len);
        let mut off = (4 * (chunks.len() + 1)) as u32;
        for c in &chunks {
            rsrc.extend_from_slice(&off.to_le_bytes());
            off += c.len() as u32;
        }
        rsrc.extend_from_slice(&off.to_le_bytes());
        for c in &chunks {
            rsrc.extend_from_slice(c);
        }
        drop(chunks);
        for (i, piece) in rsrc.chunks(64 << 20).enumerate() {
            set_xattr(&ct, XATTR_RSRC, piece, (i * (64 << 20)) as u32)?;
        }
        set_xattr(&ct, XATTR_DECMPFS, &header, 0)?;
    }
    ensure!(unsafe { lchflags(ct.as_ptr(), UF_COMPRESSED) } == 0, "set UF_COMPRESSED: {}", std::io::Error::last_os_error());
    let md = finish_replace(&mut tmp, fi, &xattrs, expect, true)?;
    Ok(Outcome::Saved(alloc_before - alloc_after, Some(codec), md))
}

fn clone_one(src: &Path, dup: &FileInfo, dup_info: Option<CloneInfo>, expect: blake3::Hash, opt: &Options) -> Result<Outcome> {
    if let Some(r) = precheck(dup) {
        return Ok(Outcome::Skipped(r));
    }
    // Freed space: for plain files only the blocks not already shared with another clone;
    // for decmpfs files the private size is not reported, so the whole allocation.
    let alloc = dup.md.st_blocks() * 512;
    let saved = match dup_info {
        Some(ci) if dup.md.st_flags() & UF_COMPRESSED == 0 => ci.private_size.min(alloc),
        _ => alloc,
    };
    if !opt.apply {
        return Ok(Outcome::Saved(saved, None, None));
    }
    let xattrs = list_xattrs(&dup.path)?;
    let mut tmp = Temp { path: Temp::path_for(&dup.path), armed: false };
    let (cs, ct) = (cpath(src)?, cpath(&tmp.path)?);
    ensure!(unsafe { libc::clonefile(cs.as_ptr(), ct.as_ptr(), CLONE_NOFOLLOW) } == 0, "clonefile: {}", std::io::Error::last_os_error());
    tmp.armed = true;
    // The clone carries the source's user xattrs; replace them with the duplicate's own.
    for (name, _) in list_xattrs(&tmp.path)? {
        unsafe { libc::removexattr(ct.as_ptr(), name.as_ptr(), libc::XATTR_NOFOLLOW) };
    }
    let md = finish_replace(&mut tmp, dup, &xattrs, expect, true)?;
    Ok(Outcome::Saved(saved, None, md))
}

#[derive(Default)]
struct Scan {
    files: Vec<FileInfo>,
    excluded: u64,
    other_volume: u64,
    stale_temps: Vec<PathBuf>,
    errors: Vec<String>,
}

/// Collects regular files under `root` without leaving its volume. Entries matching `ex` are
/// skipped (directories with their whole subtree) and counted; the root itself is never
/// excluded. An unreadable subdirectory is reported and skipped; an unreadable root is an error.
fn scan(root: &Path, ex: &Excluder) -> Result<Scan> {
    let md = std::fs::symlink_metadata(root).with_context(|| format!("scan {}", root.display()))?;
    let mut s = Scan::default();
    if md.is_dir() {
        std::fs::read_dir(root).with_context(|| format!("scan {}", root.display()))?;
    }
    let dev = md_dev(&md);
    walk(root, md, dev, ex, &mut s);
    Ok(s)
}

fn md_dev(md: &Metadata) -> u64 {
    md.st_dev() as u32 as u64
}

fn walk(path: &Path, md: Metadata, dev: u64, ex: &Excluder, s: &mut Scan) {
    if md_dev(&md) != dev {
        s.other_volume += 1; // mount point: never cross into another volume
        return;
    }
    if md.is_dir() {
        let rd = match std::fs::read_dir(path) {
            Ok(rd) => rd,
            Err(e) => return s.errors.push(format!("{}: read dir: {e}", path.display())),
        };
        let me = std::process::id() as i32;
        for e in rd {
            let e = match e {
                Ok(e) => e,
                Err(err) => { s.errors.push(format!("{}: read dir: {err}", path.display())); continue; }
            };
            let name = e.file_name();
            let p = e.path();
            if let Some(pid) = temp_owner_pid(name.as_bytes()) {
                if pid != me && !pid_alive(pid) {
                    s.stale_temps.push(p); // temp file of a killed run
                }
                continue;
            }
            if ex.matches(&p) {
                s.excluded += 1;
                continue;
            }
            match std::fs::symlink_metadata(&p) {
                Ok(cmd) => walk(&p, cmd, dev, ex, s),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => s.errors.push(format!("{}: {err}", p.display())),
            }
        }
    } else if md.is_file() {
        s.files.push(FileInfo { path: path.to_path_buf(), md });
    }
}

pub fn optimize(root: &Path, opt: &Options, pool: &rayon::ThreadPool, progress: &(dyn Fn(&str) + Sync)) -> Result<Report> {
    optimize_with(root, opt, pool, progress, &Hooks::default())
}

pub fn optimize_with(root: &Path, opt: &Options, pool: &rayon::ThreadPool, progress: &(dyn Fn(&str) + Sync), hooks: &Hooks) -> Result<Report> {
    let fstype = fs_type(root)?;
    ensure!(fstype == "apfs", "{} is on a {fstype} volume; Tier 1 only works on APFS", root.display());
    let free_before = volume_free(root);
    let ex = Excluder::new(&opt.exclude)?;
    let Scan { files, excluded, other_volume, stale_temps, errors: scan_errors } = scan(root, &ex)?;
    let mut rep = Report { files: files.len() as u64, ..Default::default() };
    for f in &files {
        rep.bytes += f.md.st_size() as u64;
        rep.alloc_before += f.md.st_blocks() * 512;
    }
    let skipped: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());
    if excluded > 0 {
        skipped.lock().unwrap().insert(SKIP_EXCLUDED, excluded);
    }
    if other_volume > 0 {
        skipped.lock().unwrap().insert(SKIP_OTHER_VOLUME, other_volume);
    }
    if opt.apply {
        for t in &stale_temps {
            if let Ok(c) = cpath(t) {
                unsafe { lchflags(c.as_ptr(), 0) };
            }
            if std::fs::remove_file(t).is_ok() {
                rep.stale_temps_removed += 1;
            }
        }
    }
    let errors: Mutex<Vec<String>> = Mutex::new(scan_errors);
    let codec_files: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());
    let record = |r: &Result<Outcome>, path: &Path, saved: &AtomicU64, count: &AtomicU64| match r {
        Ok(Outcome::Saved(b, codec, _)) => {
            saved.fetch_add(*b, Relaxed);
            count.fetch_add(1, Relaxed);
            if let Some(c) = codec {
                *codec_files.lock().unwrap().entry(c.name()).or_default() += 1;
            }
        }
        Ok(Outcome::Skipped(why)) => *skipped.lock().unwrap().entry(why).or_default() += 1,
        Err(e) => errors.lock().unwrap().push(format!("{}: {e:#}", path.display())),
    };
    let done = |r: &Result<Outcome>, f: &FileInfo, saved_as: Verdict| {
        if let (Some(cb), Ok(o)) = (hooks.done, r) {
            match o {
                Outcome::Saved(_, _, md) => cb(&f.path, md.as_ref().unwrap_or(&f.md), saved_as),
                Outcome::Skipped(why) => {
                    if let Some(v) = Verdict::for_skip(why) {
                        cb(&f.path, &f.md, v);
                    }
                }
            }
        }
    };
    let stopped = AtomicBool::new(false);
    let gate = || {
        if stopped.load(Relaxed) {
            return true;
        }
        let stop = hooks.gate.is_some_and(|g| g());
        if stop {
            stopped.store(true, Relaxed);
        }
        stop
    };

    // Phase 0: background-safety filters. A file that is still being written (young
    // mtime/ctime) or that another process holds open is left for a later run. Files that
    // are already decmpfs-compressed cannot have pending writes (a write decompresses them),
    // so only the open check applies to them. Files an earlier run already handled (`known`)
    // are not compressed again.
    let open = if opt.skip_open { open_files() } else { HashMap::new() };
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let known: Vec<bool> = files.iter().map(|f| hooks.known.is_some_and(|k| k(&f.path, &f.md))).collect();
    rep.unchanged = known.iter().filter(|k| **k).count() as u64;
    let eligible: Vec<bool> = files.iter().enumerate().map(|(i, f)| {
        let why = if f.md.st_flags() & UF_COMPRESSED == 0 && too_young(&f.md, opt.min_age, now) {
            Some(SKIP_YOUNG)
        } else {
            match open.get(&(f.md.st_dev() as u32, f.md.st_ino())) {
                Some(fl) if fl & FWRITE != 0 => Some("open for writing by another process"),
                Some(_) => Some("open by another process"),
                None => None,
            }
        };
        let counted = if known[i] { Some(SKIP_UNCHANGED) } else { why };
        if let Some(w) = counted {
            *skipped.lock().unwrap().entry(w).or_default() += 1;
        }
        why.is_none()
    }).collect();

    // Phase 1: find identical files (size, then BLAKE3 of full content). Size classes made only
    // of known files were settled by an earlier run and are not hashed again.
    let mut groups: Vec<(blake3::Hash, usize, Vec<(usize, Option<CloneInfo>)>)> = vec![];
    let mut already_shared = 0u64;
    if opt.dedup {
        progress("hashing duplicate candidates");
        let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            if eligible[i] && f.md.st_size() as u64 > 4096 && f.md.st_nlink() == 1 {
                by_size.entry(f.md.st_size() as u64).or_default().push(i);
            }
        }
        let cands: Vec<usize> = by_size.into_values().filter(|v| v.len() > 1 && v.iter().any(|&i| !known[i])).flatten().collect();
        let hashes: Vec<(usize, Option<blake3::Hash>)> = pool.install(|| {
            cands.par_iter().map(|&i| (i, if gate() { None } else { hash_file(&files[i].path).ok().map(|h| h.0) })).collect()
        });
        let mut by_hash: HashMap<(u64, [u8; 32]), Vec<usize>> = HashMap::new();
        for (i, h) in hashes {
            if let Some(h) = h {
                by_hash.entry((files[i].md.st_size() as u64, *h.as_bytes())).or_default().push(i);
            }
        }
        for ((_, h), v) in by_hash {
            if v.len() < 2 {
                continue;
            }
            let mut members: Vec<(usize, Option<CloneInfo>)> = v.into_iter().map(|i| (i, clone_info(&files[i].path))).collect();
            // Source preference: already shared (join the existing clone family), already
            // compressed (clones inherit it), handled by an earlier run (less churn), path.
            members.sort_by_key(|&(i, ci)| {
                (!ci.is_some_and(|c| c.fully_shared()), files[i].md.st_flags() & UF_COMPRESSED == 0, !known[i], files[i].path.clone())
            });
            let (src, src_ci) = members[0];
            let targets: Vec<(usize, Option<CloneInfo>)> = members[1..].iter().copied().filter(|(_, ci)| {
                // A clone of the source frees nothing when re-cloned: never re-propose it.
                let shared = ci.is_some_and(|c| c.fully_shared() && src_ci.is_some_and(|s| s.clone_id == c.clone_id));
                already_shared += shared as u64;
                !shared
            }).collect();
            if !targets.is_empty() {
                groups.push((blake3::Hash::from_bytes(h), src, targets));
            }
        }
    }
    if already_shared > 0 {
        skipped.lock().unwrap().insert(SKIP_SHARED, already_shared);
    }
    rep.already_shared = already_shared;
    let is_dup: Vec<bool> = {
        let mut d = vec![false; files.len()];
        for (_, _, g) in &groups {
            for &(i, _) in g {
                d[i] = true;
            }
        }
        d
    };

    // Phase 2: compress everything that is not a clone target (group sources first benefit clones).
    let comp_saved = AtomicU64::new(0);
    let comp_count = AtomicU64::new(0);
    let todo = |i: usize| eligible[i] && !known[i] && !is_dup[i];
    if opt.compress {
        progress("compressing");
        pool.install(|| {
            files.par_iter().enumerate().filter(|(i, _)| todo(*i)).for_each(|(_, f)| {
                if gate() {
                    return;
                }
                let r = compress_one(f, opt);
                done(&r, f, Verdict::Compressed);
                record(&r, &f.path, &comp_saved, &comp_count);
            })
        });
    } else if let (Some(cb), false) = (hooks.done, stopped.load(Relaxed)) {
        files.iter().enumerate().filter(|(i, _)| todo(*i)).for_each(|(_, f)| cb(&f.path, &f.md, Verdict::Unique));
    }

    // Phase 3: replace duplicates with clones of their (possibly now compressed) source.
    let dup_saved = AtomicU64::new(0);
    let dup_count = AtomicU64::new(0);
    if opt.dedup && !groups.is_empty() {
        progress("cloning duplicates");
        pool.install(|| {
            groups.par_iter().for_each(|(hash, src, targets)| {
                let src = &files[*src].path;
                for &(i, ci) in targets {
                    if gate() {
                        return;
                    }
                    // Saving = the duplicate's unshared allocation; the shared copy's
                    // compression is counted once, on the source.
                    let r = clone_one(src, &files[i], ci, *hash, opt);
                    done(&r, &files[i], Verdict::Cloned);
                    record(&r, &files[i].path, &dup_saved, &dup_count);
                }
            })
        });
    }
    rep.compress_saved = comp_saved.into_inner();
    rep.compressed_files = comp_count.into_inner();
    rep.dup_saved = dup_saved.into_inner();
    rep.dup_files = dup_count.into_inner();
    rep.codec_files = codec_files.into_inner().unwrap();
    rep.skipped = skipped.into_inner().unwrap();
    rep.errors = errors.into_inner().unwrap();
    rep.stopped = stopped.into_inner();
    if opt.apply {
        unsafe { libc::sync() };
        if let (Some(a), Some(b)) = (free_before, volume_free(root)) {
            rep.volume_free_delta = Some(b - a);
        }
    }
    Ok(rep)
}

/// Undo: rewrites every compressed file under `root` as a plain file (also un-shares clones).
pub fn decompress(root: &Path, apply: bool, pool: &rayon::ThreadPool) -> Result<(u64, Vec<String>)> {
    let Scan { files, errors: scan_errors, .. } = scan(root, &Excluder::new(&[])?)?;
    let done = AtomicU64::new(0);
    let errors = Mutex::new(scan_errors);
    pool.install(|| {
        files.par_iter().filter(|f| f.md.st_flags() & UF_COMPRESSED != 0).for_each(|f| {
            let r = (|| -> Result<()> {
                if let Some(r) = precheck(f) {
                    bail!("skipped: {r}");
                }
                if !apply {
                    return Ok(());
                }
                let xattrs = list_xattrs(&f.path)?;
                let mut tmp = Temp { path: Temp::path_for(&f.path), armed: true };
                let mut hasher = blake3::Hasher::new();
                {
                    use std::io::Write;
                    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp.path)?;
                    let mut inp = std::fs::File::open(&f.path)?;
                    let mut buf = vec![0u8; 1 << 20];
                    loop {
                        let r = inp.read(&mut buf)?;
                        if r == 0 {
                            break;
                        }
                        hasher.update(&buf[..r]);
                        out.write_all(&buf[..r])?;
                    }
                    out.sync_all()?;
                }
                finish_replace(&mut tmp, f, &xattrs, hasher.finalize(), false).map(|_| ())
            })();
            match r {
                Ok(()) => { done.fetch_add(1, Relaxed); }
                Err(e) => errors.lock().unwrap().push(format!("{}: {e:#}", f.path.display())),
            }
        })
    });
    Ok((done.into_inner(), errors.into_inner().unwrap()))
}
