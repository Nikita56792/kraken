//! The kfs front-end's file-system semantics as plain methods over the store (errno results),
//! independent of the FUSE transport (`adapter.rs`) so that they can be tested without a mount.
//!
//! Conventions shared with the NFS front-end (main.rs): attributes are the store's own (uid/gid
//! as stored; new objects belong to the server's user, `chown` sets anything), `used` = size,
//! AppleDouble `._name` entries are not listed but stay reachable by name, engine errors map
//! through `FsError` (ENOSPC/EDQUOT/ENOENT/EFBIG pass through, anything else is EIO), unlinks and
//! renames wake the compactor, a closed or fsynced file is handed to the real-time ingest at once
//! (`notify_commit`). What NFS could not express is native here: extended attributes (the
//! store's XATTRS, incl. resource-fork positions and XATTR_CREATE/REPLACE), `chflags`,
//! creation times, renamex(2) flags, and files that stay readable after their last unlink while
//! open (moved into a hidden orphan directory until the last release, like a local disk).

use super::prefetch::{Data, Prefetcher};
use crate::auto::Activity;
use fuser::{FileAttr, FileType, INodeNo};
use kraken_core::meta::{fold_name, is_appledouble, Inode, Kind, ROOT_INO};
use kraken_core::store::{CloneAttr, CloneOutcome, FsError, SetAttr, Store};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// errno result.
pub type Res<T> = Result<T, i32>;

/// Hidden directory (in the root) holding files unlinked while open. Not listed, not reachable
/// by name, emptied at every start.
pub const ORPHANS: &[u8] = b".kraken-kfs-orphans";

/// macOS renamex(2) flags (sys/stdio.h).
pub const RENAME_SWAP: u32 = 0x2;
pub const RENAME_EXCL: u32 = 0x4;
/// setxattr(2) options (sys/xattr.h).
pub const XATTR_CREATE: i32 = 0x2;
pub const XATTR_REPLACE: i32 = 0x4;
pub const RESOURCE_FORK: &str = "com.apple.ResourceFork";
/// XATTR_MAXNAMELEN
const XATTR_NAME_MAX: usize = 127;
/// Maximum xattr/resource-fork size (64 MiB): guards against unbounded allocation on bad offsets.
pub const XATTR_MAX_SIZE: usize = 64 << 20;

/// Engine error → errno (the NFS front-end's mapping, with errno instead of nfsstat3).
pub fn errno(e: &anyhow::Error) -> i32 {
    if let Some(f) = FsError::of(e) {
        return f.errno();
    }
    match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()).and_then(|io| io.raw_os_error()) {
        Some(n @ (libc::ENOSPC | libc::EDQUOT | libc::ENOENT | libc::EFBIG)) => n,
        _ => {
            // An EIO the application sees must be explainable from the log.
            eprintln!("kraken-nfs: kfs: EIO: {e:#}");
            libc::EIO
        }
    }
}

fn er<T>(r: anyhow::Result<T>) -> Res<T> {
    r.map_err(|e| errno(&e))
}

pub fn to_time(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_nanos(ns as u64)).unwrap_or(UNIX_EPOCH)
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_nanos(ns.unsigned_abs())).unwrap_or(UNIX_EPOCH)
    }
}

pub fn from_time(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => {
            let n = e.duration().as_nanos();
            if n >= (i64::MAX as u128) + 1 {
                i64::MIN
            } else {
                -(n as i64)
            }
        }
    }
}

fn is_orphans(parent: u64, name: &[u8]) -> bool {
    parent == ROOT_INO && fold_name(name) == ORPHANS
}

/// Requested attribute changes (FUSE SETATTR). The macOS creation / change / backup times are
/// accepted and not kept: the store has no setter for its creation time yet.
#[derive(Debug, Default, Clone, Copy)]
pub struct Changes {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime_ns: Option<i64>,
    pub mtime_ns: Option<i64>,
    pub flags: Option<u32>,
    pub crtime_ns: Option<i64>,
}

/// getxattr / listxattr answer: the size (a probe with size 0) or the bytes.
#[derive(Debug, PartialEq, Eq)]
pub enum Xattr {
    Size(u32),
    Data(Vec<u8>),
}

/// One directory entry of an open directory (".", ".." included).
pub struct DirEnt {
    pub ino: u64,
    pub name: Vec<u8>,
}

/// Listing snapshots of one open directory handle (see `KfsCore::dir_stream`).
#[derive(Default)]
struct DirSnaps {
    next_generation: u32,
    snaps: std::collections::VecDeque<(u32, Arc<Vec<DirEnt>>)>,
}

/// Snapshots kept per directory handle (concurrent passes over one directory).
const DIR_SNAPS: usize = 8;

/// READDIR cookie of the entry after `index` in snapshot `generation`.
pub fn dir_cookie(generation: u32, index: usize) -> u64 {
    ((generation as u64) << 32) | (index as u64 + 1)
}

#[derive(Default)]
pub struct KfsStats {
    pub lookups: AtomicU64,
    pub getattrs: AtomicU64,
    pub reads: AtomicU64,
    pub read_bytes: AtomicU64,
    pub read_ns: AtomicU64,
    pub writes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub mutations: AtomicU64,
    pub fsyncs: AtomicU64,
    pub xattr_ops: AtomicU64,
}

/// Open files per inode, and inodes parked in the orphan directory.
#[derive(Default)]
struct Opens {
    count: HashMap<u64, u32>,
    orphaned: HashSet<u64>,
}

pub struct KfsCore {
    pub store: Arc<Store>,
    pub activity: Arc<Activity>,
    pub prefetch: Arc<Prefetcher>,
    pub stats: KfsStats,
    /// st_blksize reported for every object.
    blksize: u32,
    /// Preferred I/O size of the volume (statfs f_iosize): copyfile(3) — cp, Finder — sizes its
    /// uncached transfers by it; 16 KiB made `cp` of a large file run at ~440 MB/s.
    iosize: AtomicU32,
    /// Called after an unlink / rmdir / replacing rename (the compactor looks ~2 s later).
    on_unlink: Box<dyn Fn() + Send + Sync>,
    /// WRITEs to one file are applied one at a time (see the NFS front-end: parallel pwrites
    /// into one APFS file only contend on its vnode lock).
    write_locks: Vec<Mutex<()>>,
    /// Per-inode serialization for xattr read-modify-write (XATTR_CREATE/REPLACE, resource fork chunks).
    xattr_locks: Vec<Mutex<()>>,
    /// Per-inode serialization for orphan link transitions (`unlink`, `rename_moved`, `release`).
    orphan_locks: Vec<Mutex<()>>,
    /// Open directory handles → listing snapshots (see `dir_stream`).
    dirs: Mutex<HashMap<u64, DirSnaps>>,
    next_fh: AtomicU64,
    opens: Mutex<Opens>,
    /// Fast-path count of currently orphaned inodes so `attr()` skips locking `opens` when 0.
    orphan_count: AtomicU64,
    orphan_dir: Mutex<Option<u64>>,
}

impl KfsCore {
    pub fn new(store: Arc<Store>, activity: Arc<Activity>, prefetch: Arc<Prefetcher>, blksize: u32, on_unlink: Box<dyn Fn() + Send + Sync>) -> KfsCore {
        let core = KfsCore {
            store,
            activity,
            prefetch,
            stats: KfsStats::default(),
            blksize,
            iosize: AtomicU32::new(blksize),
            on_unlink,
            write_locks: (0..64).map(|_| Mutex::new(())).collect(),
            xattr_locks: (0..64).map(|_| Mutex::new(())).collect(),
            orphan_locks: (0..64).map(|_| Mutex::new(())).collect(),
            dirs: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            opens: Mutex::new(Opens::default()),
            orphan_count: AtomicU64::new(0),
            orphan_dir: Mutex::new(None),
        };
        core.clean_orphans();
        core
    }

    /// Removes what a previous run left in the orphan directory (it crashed or was killed while
    /// unlinked files were open), and the directory itself.
    fn clean_orphans(&self) {
        let Ok(Some(dir)) = self.store.lookup_child(ROOT_INO, ORPHANS) else { return };
        let mut n = 0;
        for (name, _) in self.store.read_dir(dir).unwrap_or_default() {
            if self.store.unlink(dir, &name).is_ok() {
                n += 1;
            }
        }
        let _ = self.store.rmdir(ROOT_INO, ORPHANS);
        if n > 0 {
            eprintln!("kraken-nfs: kfs: removed {n} orphaned file(s) left by the previous run");
            (self.on_unlink)();
        }
    }

    fn orphan_dir(&self) -> Res<u64> {
        let mut g = self.orphan_dir.lock().unwrap();
        if let Some(d) = *g {
            return Ok(d);
        }
        let d = match er(self.store.lookup_child(ROOT_INO, ORPHANS))? {
            Some(d) => d,
            None => er(self.store.mkdir(ROOT_INO, ORPHANS, 0o700))?.0,
        };
        *g = Some(d);
        Ok(d)
    }

    fn mutated(&self) {
        self.stats.mutations.fetch_add(1, Relaxed);
        self.activity.touch();
    }

    pub fn attr(&self, ino: u64, i: &Inode) -> FileAttr {
        let nlink = if self.orphan_count.load(Relaxed) > 0 && self.opens.lock().unwrap().orphaned.contains(&ino) {
            i.nlink.saturating_sub(1)
        } else {
            i.nlink
        };
        FileAttr {
            ino: INodeNo(ino),
            size: i.size,
            blocks: i.size.div_ceil(512),
            atime: to_time(i.atime_ns),
            mtime: to_time(i.mtime_ns),
            ctime: to_time(i.ctime_ns),
            crtime: to_time(i.btime_ns),
            kind: kind_of(i.kind),
            perm: (i.mode & 0o7777) as u16,
            nlink,
            uid: i.uid,
            gid: i.gid,
            rdev: 0,
            blksize: self.blksize,
            flags: i.flags,
        }
    }

    // ------------------------------------------------------------------ namespace (read)

    pub fn lookup(&self, parent: u64, name: &[u8]) -> Res<(u64, Inode)> {
        self.stats.lookups.fetch_add(1, Relaxed);
        self.activity.touch();
        let ino = match name {
            b"." => parent,
            b".." => er(self.store.parent_of(parent))?,
            _ if is_orphans(parent, name) => return Err(libc::ENOENT),
            _ => er(self.store.lookup_child(parent, name))?.ok_or(libc::ENOENT)?,
        };
        Ok((ino, er(self.store.stat(ino))?))
    }

    pub fn getattr(&self, ino: u64) -> Res<Inode> {
        self.stats.getattrs.fetch_add(1, Relaxed);
        er(self.store.stat(ino))
    }

    pub fn readlink(&self, ino: u64) -> Res<Vec<u8>> {
        if er(self.store.stat(ino))?.kind != Kind::Symlink {
            return Err(libc::EINVAL);
        }
        er(self.store.readlink(ino))
    }

    /// Opens a directory stream (the listing is taken per pass, see `dir_stream`; AppleDouble
    /// companions and the orphan directory are never listed).
    pub fn opendir(&self, ino: u64) -> Res<u64> {
        self.activity.touch();
        let i = er(self.store.stat(ino))?;
        if i.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        let fh = self.next_fh.fetch_add(1, Relaxed);
        self.dirs.lock().unwrap().insert(fh, DirSnaps::default());
        Ok(fh)
    }

    fn listing(&self, ino: u64) -> Res<Arc<Vec<DirEnt>>> {
        let i = er(self.store.stat(ino))?;
        if i.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        let raw = er(self.store.read_dir(ino))?;
        let mut list = Vec::with_capacity(raw.len() + 2);
        list.push(DirEnt { ino, name: b".".to_vec() });
        list.push(DirEnt { ino: er(self.store.parent_of(ino))?, name: b"..".to_vec() });
        for (name, child) in raw {
            if is_appledouble(&name) || (ino == ROOT_INO && name == ORPHANS) {
                continue;
            }
            list.push(DirEnt { ino: child, name });
        }
        Ok(Arc::new(list))
    }

    /// The listing a READDIR at `offset` continues, as (generation, listing, first index).
    ///
    /// The kext shares ONE directory handle among all openers of a directory (Finder, Spotlight,
    /// `ls`), so a listing kept per handle went stale (a new file in the root stayed invisible)
    /// and a listing replaced at every pass made a reader in the middle of its pass skip or
    /// repeat entries. Each pass from offset 0 therefore gets its own snapshot generation, and
    /// the cookies handed out are `(generation << 32) | (index + 1)` (`dir_cookie`): a continuing
    /// pass is served from its own snapshot. The last `DIR_SNAPS` snapshots per handle are kept;
    /// a pass whose snapshot is gone (evicted, or a handle the kernel did not open) continues
    /// from a fresh listing at the same index — best effort, as any directory changing under a
    /// reader.
    pub fn dir_stream(&self, ino: u64, fh: u64, offset: u64) -> Res<(u32, Arc<Vec<DirEnt>>, usize)> {
        if offset > 0 {
            let (generation, index) = ((offset >> 32) as u32, (offset & 0xffff_ffff) as usize);
            if let Some(d) = self.dirs.lock().unwrap().get(&fh) {
                if let Some((_, l)) = d.snaps.iter().find(|(g, _)| *g == generation) {
                    return Ok((generation, l.clone(), index));
                }
            }
            let list = self.listing(ino)?;
            return Ok((self.new_snapshot(fh, list.clone()), list, index));
        }
        let list = self.listing(ino)?;
        Ok((self.new_snapshot(fh, list.clone()), list, 0))
    }

    fn new_snapshot(&self, fh: u64, list: Arc<Vec<DirEnt>>) -> u32 {
        let mut dirs = self.dirs.lock().unwrap();
        // Only track snapshots for handles that are currently open (avoid leaking entries on
        // unopened or already-released handles).
        let Some(d) = dirs.get_mut(&fh) else {
            return 0;
        };
        // < 2^31: the cookie stays a positive off_t in the kernel.
        let generation = d.next_generation & 0x7fff_ffff;
        d.next_generation = d.next_generation.wrapping_add(1);
        d.snaps.push_back((generation, list));
        while d.snaps.len() > DIR_SNAPS {
            d.snaps.pop_front();
        }
        generation
    }

    pub fn releasedir(&self, fh: u64) {
        self.dirs.lock().unwrap().remove(&fh);
    }

    /// Type of a listed entry (d_type); None if it vanished since the listing was taken.
    pub fn entry_kind(&self, ino: u64) -> Option<FileType> {
        self.store.stat(ino).ok().map(|i| kind_of(i.kind))
    }

    /// Sets the volume's preferred I/O size reported by statfs (the mount's iosize).
    pub fn set_iosize(&self, bytes: u32) {
        self.iosize.store(bytes.max(4096), Relaxed);
    }

    pub fn statfs(&self) -> Res<StatFs> {
        // Like the NFS front-end's FSSTAT: O(1) logical bytes + inodes via `statfs_fast()`,
        // and real free space of the APFS volume that backs the store.
        let (logical_bytes, inodes) = self.store.statfs_fast();
        let free = crate::free_space(&self.store.root);
        const BS: u64 = 4096;
        Ok(StatFs {
            blocks: logical_bytes.saturating_add(free) / BS,
            bfree: free / BS,
            bavail: free / BS,
            files: inodes.saturating_add(free / BS),
            ffree: free / BS,
            // bsize becomes f_iosize (preferred transfer size), frsize f_bsize (block unit).
            bsize: self.iosize.load(Relaxed),
            namelen: 255,
            frsize: BS as u32,
        })
    }

    /// access(2) for the caller (uid, gid): owner / group / other bits; root may do anything
    /// but execute a file without any execute bit.
    pub fn access(&self, ino: u64, mask: i32, uid: u32, gid: u32) -> Res<()> {
        let i = er(self.store.stat(ino))?;
        if mask == libc::F_OK {
            return Ok(());
        }
        let want = (mask & 7) as u32; // R_OK 4, W_OK 2, X_OK 1
        if uid == 0 {
            if want & 1 != 0 && i.kind != Kind::Dir && i.mode & 0o111 == 0 {
                return Err(libc::EACCES);
            }
            return Ok(());
        }
        let bits = if uid == i.uid { i.mode >> 6 } else if gid == i.gid { i.mode >> 3 } else { i.mode } & 7;
        if want & !bits != 0 { Err(libc::EACCES) } else { Ok(()) }
    }

    pub fn getxtimes(&self, ino: u64) -> Res<(SystemTime, SystemTime)> {
        let i = er(self.store.stat(ino))?;
        Ok((UNIX_EPOCH, to_time(i.btime_ns)))
    }

    // ------------------------------------------------------------------ namespace (mutations)

    pub fn setattr(&self, ino: u64, c: Changes) -> Res<Inode> {
        let a = SetAttr { size: c.size, mode: c.mode, uid: c.uid, gid: c.gid, mtime_ns: c.mtime_ns, atime_ns: c.atime_ns, flags: c.flags, btime_ns: c.crtime_ns };
        if a == SetAttr::default()
            || (a.atime_ns.is_some()
                && a.size.is_none()
                && a.mode.is_none()
                && a.uid.is_none()
                && a.gid.is_none()
                && a.mtime_ns.is_none()
                && a.flags.is_none()
                && a.btime_ns.is_none())
        {
            return er(self.store.stat(ino)); // chgtime / bkuptime / ctime / atime-only
        }
        self.mutated();
        // A size change is serialized with this file's WRITEs (the same per-inode lock), so a
        // page-out of pre-truncate data that the kernel sent just before cannot be applied after
        // the truncate and re-extend the file (the kext also pushes dirty pages first).
        let _serial = c.size.map(|_| self.write_locks[(ino % 64) as usize].lock().unwrap());
        let r = er(self.store.setattr(ino, a));
        if c.size.is_some() {
            self.prefetch.invalidate(ino);
        }
        r
    }

    /// mknod(2): regular files only (the store has no device, FIFO or socket nodes).
    pub fn mknod(&self, parent: u64, name: &[u8], mode: u32) -> Res<(u64, Inode)> {
        if mode & libc::S_IFMT as u32 != 0 && mode & libc::S_IFMT as u32 != libc::S_IFREG as u32 {
            return Err(libc::EPERM);
        }
        self.check_new_name(parent, name)?;
        self.mutated();
        er(self.store.create_file(parent, name, mode & 0o7777, true))
    }

    pub fn mkdir(&self, parent: u64, name: &[u8], mode: u32) -> Res<(u64, Inode)> {
        self.check_new_name(parent, name)?;
        self.mutated();
        er(self.store.mkdir(parent, name, mode & 0o7777))
    }

    pub fn symlink(&self, parent: u64, name: &[u8], target: &[u8]) -> Res<(u64, Inode)> {
        self.check_new_name(parent, name)?;
        self.mutated();
        er(self.store.symlink(parent, name, target, 0o755))
    }

    pub fn link(&self, ino: u64, parent: u64, name: &[u8]) -> Res<Inode> {
        self.check_new_name(parent, name)?;
        self.mutated();
        er(self.store.link(ino, parent, name))
    }

    /// clonefile(2) (FUSE_KFS_CLONEFILE from the kext, which pushed the source's dirty pages
    /// first): `parent/name` becomes a copy of `src` sharing its chunks — a file or symlink in
    /// one store transaction; a directory entry by entry (a failure removes what was made). A
    /// source whose data is not all in chunks yet (just written) is copied. The kernel checked
    /// that the caller may read `src`; for a directory, every entry below must be readable by
    /// `(uid, gid)` too (the kext's caller), else EACCES and nothing is made.
    pub fn clonefile(&self, caller: (u32, u32), src: u64, parent: u64, name: &[u8], attr: CloneAttr) -> Res<(u64, Inode)> {
        self.check_new_name(parent, name)?;
        self.mutated();
        let si = er(self.store.stat(src))?;
        if si.kind != Kind::Dir {
            return self.clone_one(src, &si, parent, name, attr);
        }
        // The volume root cannot be cloned into anywhere inside itself (would recurse infinitely).
        if src == ROOT_INO {
            return Err(libc::EINVAL);
        }
        // Not into itself (the walk would meet the clone).
        let mut d = parent;
        while d != ROOT_INO && d != 0 {
            if d == src {
                return Err(libc::EINVAL);
            }
            d = er(self.store.stat(d))?.parent;
        }
        self.clone_readable(caller, src, &si)?;
        let (ino, _) = er(self.store.mkdir(parent, name, si.mode & 0o7777))?;
        match self.clone_dir_into(src, &si, ino, attr) {
            Ok(i) => Ok((ino, i)),
            Err(e) => {
                let _ = self.remove_tree(parent, name);
                Err(e)
            }
        }
    }

    /// Every entry of the tree `dir` can be read (files) or listed (directories) by `caller`.
    fn clone_readable(&self, caller: (u32, u32), dir: u64, di: &Inode) -> Res<()> {
        let may = |i: &Inode, need: u32| {
            if caller.0 == 0 {
                return true;
            }
            let bits = if i.uid == caller.0 { i.mode >> 6 } else if i.gid == caller.1 { i.mode >> 3 } else { i.mode } & 7;
            bits & need == need
        };
        if !may(di, 5) {
            return Err(libc::EACCES);
        }
        for (n, c) in er(self.store.read_dir(dir))? {
            if is_orphans(dir, &n) {
                continue;
            }
            let ci = er(self.store.stat(c))?;
            match ci.kind {
                Kind::Dir => self.clone_readable(caller, c, &ci)?,
                Kind::File if !may(&ci, 4) => return Err(libc::EACCES),
                _ => {}
            }
        }
        Ok(())
    }

    /// The entries of `src` cloned into the new directory `dst` (made by the caller), then its
    /// attributes: `attr` (mode, owner, flags), `src`'s extended attributes and times.
    fn clone_dir_into(&self, src: u64, si: &Inode, dst: u64, attr: CloneAttr) -> Res<Inode> {
        for (n, c) in er(self.store.read_dir(src))? {
            if src == ROOT_INO && is_orphans(src, &n) {
                continue;
            }
            let ci = er(self.store.stat(c))?;
            // Entries keep their own mode and flags; the owner is the clone's.
            let a = CloneAttr { mode: Some(ci.mode & 0o7777), flags: Some(ci.flags), ..attr };
            if ci.kind == Kind::Dir {
                let (d, _) = er(self.store.mkdir(dst, &n, ci.mode & 0o7777))?;
                self.clone_dir_into(c, &ci, d, a)?;
            } else {
                self.clone_one(c, &ci, dst, &n, a)?;
            }
        }
        self.clone_finish(src, si, dst, attr)
    }

    /// A file or symlink: shared chunks, or (not sealed yet) a copy of its data.
    fn clone_one(&self, src: u64, si: &Inode, parent: u64, name: &[u8], attr: CloneAttr) -> Res<(u64, Inode)> {
        if let CloneOutcome::Cloned(ino, i) = er(self.store.clone_file(src, parent, name, attr))? {
            return Ok((ino, i));
        }
        let (ino, _) = er(self.store.create_file(parent, name, si.mode & 0o7777, true))?;
        let copied = (|| -> Res<Inode> {
            let buf_len = si.size.min(8 << 20).max(4096) as usize;
            let mut buf = vec![0u8; buf_len];
            let mut off = 0u64;
            while off < si.size {
                let n = er(self.store.read_at(src, off, &mut buf[..(si.size - off).min(buf_len as u64) as usize]))?;
                if n == 0 {
                    break;
                }
                er(self.store.write_at(ino, off, &buf[..n]))?;
                off += n as u64;
            }
            self.clone_finish(src, si, ino, attr)
        })();
        match copied {
            Ok(i) => Ok((ino, i)),
            Err(e) => {
                let _ = self.store.unlink(parent, name);
                Err(e)
            }
        }
    }

    /// Mode, owner and flags from `attr` (else the source's), the source's extended attributes
    /// and times (ctime: now).
    fn clone_finish(&self, src: u64, si: &Inode, dst: u64, attr: CloneAttr) -> Res<Inode> {
        for (k, v) in er(self.store.xattrs(src))? {
            er(self.store.set_xattr(dst, &k, &v))?;
        }
        er(self.store.setattr(dst, SetAttr {
            mode: Some(attr.mode.unwrap_or(si.mode & 0o7777)),
            uid: attr.uid,
            gid: attr.gid,
            flags: Some(attr.flags.unwrap_or(si.flags)),
            mtime_ns: Some(si.mtime_ns),
            atime_ns: Some(si.atime_ns),
            btime_ns: Some(si.btime_ns),
            ..Default::default()
        }))
    }

    /// Removes `parent/name` and everything below it (a failed directory clone).
    fn remove_tree(&self, parent: u64, name: &[u8]) -> Res<()> {
        let ino = er(self.store.lookup_child(parent, name))?.ok_or(libc::ENOENT)?;
        if er(self.store.stat(ino))?.kind == Kind::Dir {
            for (n, _) in er(self.store.read_dir(ino))? {
                self.remove_tree(ino, &n)?;
            }
            er(self.store.rmdir(parent, name))
        } else {
            er(self.store.unlink(parent, name))
        }
    }

    fn check_new_name(&self, parent: u64, name: &[u8]) -> Res<()> {
        if is_orphans(parent, name) { Err(libc::EPERM) } else { Ok(()) }
    }

    /// Before `ino` loses a name: if it is an open file, give it a name in the orphan directory
    /// so that it (and its data) outlive the unlink until the last release — as on a local
    /// disk. Returns `true` if this call created the orphan link (so the caller can roll it back
    /// if the subsequent unlink/rename fails).
    fn keep_if_open(&self, ino: u64) -> Res<bool> {
        {
            let o = self.opens.lock().unwrap();
            if o.count.get(&ino).copied().unwrap_or(0) == 0 || o.orphaned.contains(&ino) {
                return Ok(false);
            }
        }
        let dir = self.orphan_dir()?;
        let name = ino.to_string();
        let linked = match self.store.link(ino, dir, name.as_bytes()) {
            Ok(_) => true,
            Err(e) if FsError::of(&e) == Some(FsError::Exists) => false,
            Err(e) => return Err(errno(&e)),
        };
        let mut o = self.opens.lock().unwrap();
        if o.count.get(&ino).copied().unwrap_or(0) == 0 {
            drop(o);
            if linked {
                let _ = self.store.unlink(dir, name.as_bytes());
            }
            return Ok(false);
        }
        if !o.orphaned.insert(ino) {
            return Ok(false);
        }
        self.orphan_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(linked)
    }

    /// Rolls back an orphan link added by `keep_if_open` when the subsequent unlink/rename failed.
    /// Caller must hold `self.orphan_locks[(ino % 64) as usize]`.
    fn undo_orphan(&self, ino: u64) {
        if !self.store.stat(ino).is_ok_and(|i| i.nlink > 1) {
            // The orphan entry is the only remaining link of a still-open file: keep it
            // orphaned so `release` cleans it up once closed.
            return;
        }
        let remove = self.opens.lock().unwrap().orphaned.remove(&ino);
        if remove {
            self.orphan_count.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            if let Ok(dir) = self.orphan_dir() {
                let _ = self.store.unlink(dir, ino.to_string().as_bytes());
            }
        }
    }

    /// The name went away: its data changed as far as readers of other names are concerned.
    fn forget_data(&self, ino: u64) {
        if !self.opens.lock().unwrap().orphaned.contains(&ino) {
            self.prefetch.invalidate(ino);
        }
    }

    pub fn unlink(&self, parent: u64, name: &[u8]) -> Res<()> {
        if is_orphans(parent, name) {
            return Err(libc::ENOENT);
        }
        self.mutated();
        for _ in 0..16 {
            let ino = er(self.store.lookup_child(parent, name))?.ok_or(libc::ENOENT)?;
            let i = match er(self.store.stat(ino)) {
                Ok(i) => i,
                Err(libc::ENOENT) => continue,
                Err(e) => return Err(e),
            };
            if i.kind != Kind::File {
                er(self.store.unlink(parent, name))?;
                self.forget_data(ino);
                (self.on_unlink)();
                return Ok(());
            }
            let _orphan_guard = self.orphan_locks[(ino % 64) as usize].lock().unwrap();
            match er(self.store.lookup_child(parent, name))? {
                Some(cur) if cur == ino => {}
                Some(_) => continue,
                None => return Err(libc::ENOENT),
            }
            let orphaned = self.keep_if_open(ino)?;
            if let Err(e) = er(self.store.unlink(parent, name)) {
                if orphaned {
                    self.undo_orphan(ino);
                }
                return Err(e);
            }
            self.forget_data(ino);
            drop(_orphan_guard);
            (self.on_unlink)();
            return Ok(());
        }
        Err(libc::EAGAIN)
    }

    pub fn rmdir(&self, parent: u64, name: &[u8]) -> Res<()> {
        if is_orphans(parent, name) {
            return Err(libc::ENOENT);
        }
        self.mutated();
        er(self.store.rmdir(parent, name))?;
        (self.on_unlink)();
        Ok(())
    }

    /// rename / renamex_np (the kext sends macOS's flags in FUSE_RENAME2). RENAME_EXCL: EEXIST
    /// if the destination exists (a case-only rename of the entry itself is allowed), decided
    /// in the store's transaction; RENAME_SWAP: the two entries exchange their inodes
    /// atomically (both must exist); both: EINVAL.
    #[cfg_attr(not(test), allow(dead_code))] // the adapter uses rename_moved
    pub fn rename(&self, parent: u64, name: &[u8], newparent: u64, newname: &[u8], flags: u32) -> Res<()> {
        self.rename_moved(parent, name, newparent, newname, flags).map(|_| ())
    }

    /// `rename`, returning the moved inode when the source entry left `parent` (store
    /// `rename_moved`: not for RENAME_SWAP, a no-op between two names of one inode, or a change
    /// of spelling only). Kext build 11 answers with attributes only then (adapter.rs).
    pub fn rename_moved(&self, parent: u64, name: &[u8], newparent: u64, newname: &[u8], flags: u32) -> Res<Option<u64>> {
        if flags & !(RENAME_SWAP | RENAME_EXCL) != 0 || flags == RENAME_SWAP | RENAME_EXCL {
            return Err(libc::EINVAL);
        }
        if is_orphans(parent, name) || (flags & RENAME_SWAP != 0 && is_orphans(newparent, newname)) {
            return Err(libc::ENOENT);
        }
        self.check_new_name(newparent, newname)?;
        self.mutated();
        if flags & RENAME_SWAP != 0 {
            // Nothing loses a name: no orphan bookkeeping; the data of neither inode changed.
            return er(self.store.rename_swap(parent, name, newparent, newname)).map(|_| None);
        }
        if flags & RENAME_EXCL != 0 {
            return er(self.store.rename_excl_moved(parent, name, newparent, newname));
        }
        for _ in 0..16 {
            let src = er(self.store.lookup_child(parent, name))?.ok_or(libc::ENOENT)?;
            let dst = er(self.store.lookup_child(newparent, newname))?.filter(|d| *d != src);
            let mut _orphan_guard = None;
            let mut orphaned = None;
            if let Some(d) = dst {
                match er(self.store.stat(d)) {
                    Ok(di) if di.kind == Kind::File => {
                        _orphan_guard = Some(self.orphan_locks[(d % 64) as usize].lock().unwrap());
                        if er(self.store.lookup_child(newparent, newname))? != Some(d) {
                            continue;
                        }
                        if self.keep_if_open(d)? {
                            orphaned = Some(d);
                        }
                    }
                    Ok(_) => {}
                    Err(libc::ENOENT) => continue,
                    Err(e) => return Err(e),
                }
            }
            let moved = match er(self.store.rename_moved(parent, name, newparent, newname)) {
                Ok(m) => m,
                Err(e) => {
                    if let Some(d) = orphaned {
                        self.undo_orphan(d);
                    }
                    return Err(e);
                }
            };
            if let Some(d) = dst {
                self.forget_data(d);
            }
            drop(_orphan_guard);
            if dst.is_some() {
                (self.on_unlink)();
            }
            return Ok(moved);
        }
        Err(libc::EAGAIN)
    }

    // ------------------------------------------------------------------ files

    fn opened(&self, ino: u64) -> u64 {
        *self.opens.lock().unwrap().count.entry(ino).or_insert(0) += 1;
        self.next_fh.fetch_add(1, Relaxed)
    }

    pub fn open(&self, ino: u64) -> Res<u64> {
        self.activity.touch();
        let _orphan_guard = self.orphan_locks[(ino % 64) as usize].lock().unwrap();
        if er(self.store.stat(ino))?.kind == Kind::Dir {
            return Err(libc::EISDIR);
        }
        Ok(self.opened(ino))
    }

    /// open(O_CREAT): an existing file is opened (truncated with O_TRUNC) unless O_EXCL.
    pub fn create(&self, parent: u64, name: &[u8], mode: u32, flags: i32) -> Res<(u64, Inode, u64)> {
        self.check_new_name(parent, name)?;
        self.mutated();
        let (ino, mut i) = er(self.store.create_file(parent, name, mode & 0o7777, flags & libc::O_EXCL != 0))?;
        if flags & libc::O_TRUNC != 0 {
            let _serial = self.write_locks[(ino % 64) as usize].lock().unwrap();
            i = er(self.store.stat(ino))?;
            if i.size > 0 {
                i = er(self.store.setattr(ino, SetAttr { size: Some(0), ..Default::default() }))?;
                self.prefetch.invalidate(ino);
            }
        }
        let _orphan_guard = self.orphan_locks[(ino % 64) as usize].lock().unwrap();
        Ok((ino, i, self.opened(ino)))
    }

    /// `create` propagating the caller's `(uid, gid)` when a new file is created by another user
    /// or group under `allow_other` (existing files keep their owner).
    pub fn create_for(&self, parent: u64, name: &[u8], mode: u32, flags: i32, uid: u32, gid: u32) -> Res<(u64, Inode, u64)> {
        let (daemon_uid, daemon_gid) = unsafe { (libc::getuid(), libc::getgid()) };
        if uid == daemon_uid && gid == daemon_gid {
            return self.create(parent, name, mode, flags);
        }
        self.check_new_name(parent, name)?;
        self.mutated();
        for _ in 0..16 {
            match self.store.create_file(parent, name, mode & 0o7777, true) {
                Ok((ino, mut i)) => {
                    if i.uid != uid || i.gid != gid {
                        match er(self.store.setattr(ino, SetAttr { uid: Some(uid), gid: Some(gid), ..Default::default() })) {
                            Ok(updated) => i = updated,
                            Err(e) => {
                                if self.store.lookup_child(parent, name).ok().flatten() == Some(ino) {
                                    let _ = self.store.unlink(parent, name);
                                }
                                return Err(e);
                            }
                        }
                    }
                    let _orphan_guard = self.orphan_locks[(ino % 64) as usize].lock().unwrap();
                    return Ok((ino, i, self.opened(ino)));
                }
                Err(e) if FsError::of(&e) == Some(FsError::Exists) && flags & libc::O_EXCL == 0 => {
                    let Some(ino) = er(self.store.lookup_child(parent, name))? else {
                        continue;
                    };
                    let mut i = match er(self.store.stat(ino)) {
                        Ok(i) => i,
                        Err(libc::ENOENT) => continue,
                        Err(err) => return Err(err),
                    };
                    if i.kind == Kind::Dir {
                        return Err(libc::EISDIR);
                    }
                    if flags & libc::O_TRUNC != 0 {
                        let _serial = self.write_locks[(ino % 64) as usize].lock().unwrap();
                        i = match er(self.store.stat(ino)) {
                            Ok(i) => i,
                            Err(libc::ENOENT) => continue,
                            Err(err) => return Err(err),
                        };
                        if i.size > 0 {
                            i = er(self.store.setattr(ino, SetAttr { size: Some(0), ..Default::default() }))?;
                            self.prefetch.invalidate(ino);
                        }
                    }
                    let fh = match self.open(ino) {
                        Ok(fh) => fh,
                        Err(libc::ENOENT) => continue,
                        Err(err) => return Err(err),
                    };
                    return Ok((ino, i, fh));
                }
                Err(e) => return Err(errno(&e)),
            }
        }
        self.create(parent, name, mode, flags)
    }

    /// Last close of one open: a file opened for writing goes to the real-time ingest now; the
    /// last release of an orphaned file deletes it.
    pub fn release(&self, ino: u64, flags: i32) {
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            // (Also finishes a file staged in the ring at once.)
            self.store.notify_release(ino);
        }
        let _orphan_guard = self.orphan_locks[(ino % 64) as usize].lock().unwrap();
        let orphan = {
            let mut o = self.opens.lock().unwrap();
            let last = match o.count.get_mut(&ino) {
                Some(n) if *n > 1 => {
                    *n -= 1;
                    false
                }
                Some(_) => {
                    o.count.remove(&ino);
                    true
                }
                None => false,
            };
            last && o.orphaned.remove(&ino)
        };
        if orphan {
            self.orphan_count.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let unlinked = self.orphan_dir().ok().is_some_and(|dir| self.store.unlink(dir, ino.to_string().as_bytes()).is_ok());
            drop(_orphan_guard);
            if unlinked {
                (self.on_unlink)();
            }
            self.prefetch.invalidate(ino);
        }
    }

    /// A new volume name (Finder rename): validated and left in `<store>/volname.pending` for the
    /// supervisor (`kraken_core::disk::VOLNAME_PENDING`), which updates the config. The kext
    /// shows the new name as soon as this returns Ok.
    pub fn set_volname(&self, name: &[u8]) -> Res<()> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let name = std::str::from_utf8(name).map_err(|_| libc::EINVAL)?;
        kraken_core::disk::validate_name(name).map_err(|_| libc::EINVAL)?;
        let path = self.store.root.join(kraken_core::disk::VOLNAME_PENDING);
        let seq = TMP_SEQ.fetch_add(1, Relaxed);
        let tmp = self.store.root.join(format!("{}.{}.{seq}.tmp", kraken_core::disk::VOLNAME_PENDING, std::process::id()));
        if let Err(e) = std::fs::write(&tmp, name).and_then(|_| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.raw_os_error().unwrap_or(libc::EIO));
        }
        eprintln!("kraken-nfs: volume renamed to {name:?} (Finder)");
        Ok(())
    }

    /// fcntl(F_FULLFSYNC): `fsync` that also flushes the drive's cache.
    pub fn fsync_full(&self, ino: u64) -> Res<()> {
        self.stats.fsyncs.fetch_add(1, Relaxed);
        self.activity.touch();
        er(self.store.fsync_full(ino))?;
        self.store.notify_commit(ino);
        Ok(())
    }

    pub fn fsync(&self, ino: u64) -> Res<()> {
        self.stats.fsyncs.fetch_add(1, Relaxed);
        self.activity.touch();
        er(self.store.fsync(ino))?;
        self.store.notify_commit(ino);
        Ok(())
    }

    /// READ without blocking the session thread: served from decoded prefetch blocks, or from
    /// an inline (≤ inline_max, stored in the metadata) file. None: needs a worker.
    pub fn read_fast(&self, ino: u64, offset: u64, size: u32) -> Option<Data> {
        if let Some(d) = self.prefetch.serve(ino, offset, size, false) {
            self.activity.touch(); // a long read served from prefetch keeps `auto` boosted
            self.count_read(d.len(), None);
            return Some(d);
        }
        let i = self.store.stat(ino).ok()?;
        if i.kind != Kind::File || i.hot || i.cow || i.size > self.store.settings.inline_max as u64 {
            return None;
        }
        let layout = self.store.layout(ino).ok()?;
        let data = layout.inline.as_ref()?;
        self.activity.touch();
        let off = (offset as usize).min(data.len());
        let end = (off + size as usize).min(data.len());
        self.count_read(end - off, None);
        Some(Data::Owned(data[off..end].to_vec()))
    }

    fn count_read(&self, n: usize, t0: Option<std::time::Instant>) {
        self.stats.reads.fetch_add(1, Relaxed);
        self.stats.read_bytes.fetch_add(n as u64, Relaxed);
        if let Some(t0) = t0 {
            self.stats.read_ns.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
        }
    }

    pub fn read(&self, ino: u64, offset: u64, size: u32) -> Res<Data> {
        self.activity.touch();
        let t0 = std::time::Instant::now();
        if let Some(d) = self.prefetch.serve(ino, offset, size, true) {
            self.count_read(d.len(), Some(t0));
            return Ok(d);
        }
        let layout = er(self.store.layout(ino))?;
        if let Some(data) = &layout.inline {
            let off = (offset as usize).min(data.len());
            let end = (off + size as usize).min(data.len());
            self.count_read(end - off, Some(t0));
            return Ok(Data::Owned(data[off..end].to_vec()));
        }
        let want = (size as u64).min(layout.size.saturating_sub(offset)) as usize;
        let mut buf = vec![0u8; want]; // never the full request size for a small file
        let mut done = 0;
        while done < want {
            match er(self.store.read_at(ino, offset + done as u64, &mut buf[done..]))? {
                0 => break,
                n => done += n,
            }
        }
        buf.truncate(done);
        // Hot files are plain APFS files (the kernel caches and reads ahead of them itself).
        if !layout.hot {
            self.prefetch.note_read(ino, offset, done as u64, layout.size);
        }
        self.count_read(done, Some(t0));
        Ok(Data::Owned(buf))
    }

    /// Runs a small, uncontended write inline on the session thread ONLY when the file is already
    /// hot (non-COW) or ring-staged; returns `None` if the file is sealed/COW (offloading
    /// decompression / `ensure_hot` / `cow_range` / `F_BARRIERFSYNC` to the worker pool), if the
    /// per-inode write lock is held, a durable metadata commit is in progress, or the write is
    /// large enough to risk stalling the session thread.
    pub fn try_write_inline(&self, ino: u64, offset: u64, data: &[u8]) -> Option<Res<u32>> {
        const INLINE_WRITE_MAX: usize = 128 << 10;
        if data.len() > INLINE_WRITE_MAX || self.store.metadata_commit_in_progress() {
            return None;
        }
        if !self.store.ring_attached(ino) {
            let i = self.store.stat(ino).ok()?;
            if !i.hot || i.cow || i.media {
                return None;
            }
        }
        let _serial = self.write_locks[(ino % 64) as usize].try_lock().ok()?;
        self.stats.writes.fetch_add(1, Relaxed);
        self.stats.write_bytes.fetch_add(data.len() as u64, Relaxed);
        self.activity.touch();
        let r = er(self.store.write_at(ino, offset, data));
        self.prefetch.invalidate(ino);
        Some(r.map(|_| data.len() as u32))
    }

    pub fn write(&self, ino: u64, offset: u64, data: &[u8]) -> Res<u32> {
        self.stats.writes.fetch_add(1, Relaxed);
        self.stats.write_bytes.fetch_add(data.len() as u64, Relaxed);
        self.activity.touch();
        let _serial = self.write_locks[(ino % 64) as usize].lock().unwrap();
        let r = er(self.store.write_at(ino, offset, data));
        self.prefetch.invalidate(ino);
        r.map(|_| data.len() as u32)
    }

    // ------------------------------------------------------------------ extended attributes

    fn xattr_name(name: &[u8]) -> Res<&str> {
        let name = std::str::from_utf8(name).map_err(|_| libc::EINVAL)?;
        if name.is_empty() {
            return Err(libc::EINVAL);
        }
        if name.len() > XATTR_NAME_MAX {
            return Err(libc::ENAMETOOLONG);
        }
        Ok(name)
    }

    fn xattr_value(&self, ino: u64, name: &str) -> Res<Option<Vec<u8>>> {
        er(self.store.get_xattr(ino, name))
    }

    /// getxattr(2): `size` 0 probes the size; a too small buffer is ERANGE. `position` is an
    /// offset into the resource fork (read in chunks by the kernel), EINVAL for other names.
    pub fn getxattr(&self, ino: u64, name: &[u8], size: u32, position: u32) -> Res<Xattr> {
        self.stats.xattr_ops.fetch_add(1, Relaxed);
        let name = Self::xattr_name(name)?;
        if position != 0 && name != RESOURCE_FORK {
            return Err(libc::EINVAL);
        }
        let v = self.xattr_value(ino, name)?.ok_or(libc::ENOATTR)?;
        let rest = &v[(position as usize).min(v.len())..];
        if size == 0 {
            return Ok(Xattr::Size(rest.len() as u32));
        }
        if name == RESOURCE_FORK {
            // Chunked reads ask for at most `size` bytes of the fork at `position`.
            return Ok(Xattr::Data(rest[..rest.len().min(size as usize)].to_vec()));
        }
        if rest.len() > size as usize {
            return Err(libc::ERANGE);
        }
        Ok(Xattr::Data(rest.to_vec()))
    }

    /// setxattr(2): XATTR_CREATE fails if the name exists, XATTR_REPLACE if it does not. A
    /// resource-fork write at `position` 0 replaces the fork, at a larger one writes into it
    /// (extending it: the kernel writes a fork in chunks).
    pub fn setxattr(&self, ino: u64, name: &[u8], value: &[u8], flags: i32, position: u32) -> Res<()> {
        self.stats.xattr_ops.fetch_add(1, Relaxed);
        let name = Self::xattr_name(name)?;
        if flags & XATTR_CREATE != 0 && flags & XATTR_REPLACE != 0 {
            return Err(libc::EINVAL);
        }
        if position != 0 && name != RESOURCE_FORK {
            return Err(libc::EINVAL);
        }
        let end = (position as usize).checked_add(value.len()).ok_or(libc::EFBIG)?;
        if end > XATTR_MAX_SIZE {
            return Err(libc::EFBIG);
        }
        self.mutated();
        let _serial = self.xattr_locks[(ino % 64) as usize].lock().unwrap();
        let old = if flags & (XATTR_CREATE | XATTR_REPLACE) != 0 || position != 0 { self.xattr_value(ino, name)? } else { None };
        if flags & XATTR_CREATE != 0 && old.is_some() {
            return Err(libc::EEXIST);
        }
        if flags & XATTR_REPLACE != 0 && old.is_none() {
            return Err(libc::ENOATTR);
        }
        if position != 0 {
            let mut v = old.unwrap_or_default();
            let pos = position as usize;
            if v.len() < end {
                v.resize(end, 0);
            }
            v[pos..end].copy_from_slice(value);
            return er(self.store.set_xattr(ino, name, &v));
        }
        er(self.store.set_xattr(ino, name, value))
    }

    pub fn listxattr(&self, ino: u64, size: u32) -> Res<Xattr> {
        self.stats.xattr_ops.fetch_add(1, Relaxed);
        let mut out = vec![];
        for (n, _) in er(self.store.xattrs(ino))? {
            out.extend_from_slice(n.as_bytes());
            out.push(0);
        }
        if size == 0 {
            return Ok(Xattr::Size(out.len() as u32));
        }
        if out.len() > size as usize {
            return Err(libc::ERANGE);
        }
        Ok(Xattr::Data(out))
    }

    pub fn removexattr(&self, ino: u64, name: &[u8]) -> Res<()> {
        self.stats.xattr_ops.fetch_add(1, Relaxed);
        let name = Self::xattr_name(name)?;
        self.mutated();
        let _serial = self.xattr_locks[(ino % 64) as usize].lock().unwrap();
        er(self.store.remove_xattr(ino, name))
    }

    /// Diagnostics line (KRAKEN_TRACE).
    pub fn describe(&self) -> String {
        let s = &self.stats;
        let (reads, writes) = (s.reads.load(Relaxed), s.writes.load(Relaxed));
        // One lock of `opens`: a guard in a format! argument lives to the end of the statement,
        // so locking it twice there deadlocked (and with it every create).
        let (open_files, orphans) = {
            let o = self.opens.lock().unwrap();
            (o.count.len(), o.orphaned.len())
        };
        format!(
            "kfs: lookups {} getattrs {} | reads {reads} ({:.1} MB, avg {:.0} us) | writes {writes} ({:.1} MB), fsyncs {} | mutations {}, xattr ops {} | open files {}, orphans {} | {}",
            s.lookups.load(Relaxed), s.getattrs.load(Relaxed), s.read_bytes.load(Relaxed) as f64 / 1e6,
            s.read_ns.load(Relaxed) as f64 / 1e3 / reads.max(1) as f64, s.write_bytes.load(Relaxed) as f64 / 1e6,
            s.fsyncs.load(Relaxed), s.mutations.load(Relaxed), s.xattr_ops.load(Relaxed),
            open_files, orphans, self.prefetch.describe()
        )
    }
}

pub fn kind_of(k: Kind) -> FileType {
    match k {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
    }
}

/// statvfs numbers (FUSE STATFS).
#[derive(Debug, Clone, Copy)]
pub struct StatFs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}
