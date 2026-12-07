//! Thin `fuser::Filesystem` adapter over `KfsCore`.
//!
//! fuser reads one request at a time on its session thread and calls these methods there.
//! Anything that can wait on the disk or the store's locks (READs not served from memory,
//! WRITEs, fsync, every mutation, statfs) is handed to a worker pool and answered from the
//! worker (fuser replies are Send), so a slow request never holds up the lookups and cached
//! reads queued behind it and many READs/WRITEs run in parallel. Lookups, getattr, listings,
//! xattr reads and reads served from prefetched or inline data are answered inline (µs, from
//! the engine's caches).

use super::core::{dir_cookie, from_time, Changes, KfsCore, Xattr};
use fuser::{
    AccessFlags, BsdFileFlags, Errno, FileHandle, Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig, LockOwner, OpenFlags, RenameFlags,
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXTimes, ReplyXattr,
    Request, TimeOrNow, WriteFlags,
};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

type Job = Box<dyn FnOnce() + Send>;

/// Fixed-size worker pool (FIFO). `drain` waits for queued and running jobs (shutdown: every
/// WRITE the kernel sent before the unmount must land before the store checkpoints).
pub struct Pool {
    q: Mutex<(VecDeque<Job>, bool)>,
    cv: Condvar,
    idle: Condvar,
    busy: AtomicUsize,
}

impl Pool {
    pub fn new(threads: usize) -> Arc<Pool> {
        let p = Arc::new(Pool { q: Mutex::new((VecDeque::new(), false)), cv: Condvar::new(), idle: Condvar::new(), busy: AtomicUsize::new(0) });
        for i in 0..threads.max(1) {
            let p = p.clone();
            std::thread::Builder::new().name(format!("kraken-kfs-{i}")).spawn(move || p.work()).expect("spawn kfs worker");
        }
        p
    }

    fn work(&self) {
        loop {
            let job = {
                let mut q = self.q.lock().unwrap();
                loop {
                    if let Some(j) = q.0.pop_front() {
                        self.busy.fetch_add(1, SeqCst);
                        break j;
                    }
                    if q.1 {
                        return;
                    }
                    q = self.cv.wait(q).unwrap();
                }
            };
            // A panicking job must not take the worker (and the reply) down silently: the
            // reply's Drop answers EIO.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            let _q = self.q.lock().unwrap();
            self.busy.fetch_sub(1, SeqCst);
            self.idle.notify_all();
        }
    }

    pub fn spawn(&self, f: impl FnOnce() + Send + 'static) {
        let mut q = self.q.lock().unwrap();
        if q.1 {
            return;
        }
        q.0.push_back(Box::new(f));
        self.cv.notify_one();
    }

    /// Rejects new tasks immediately, waits until all already-queued and running tasks finish
    /// (false on timeout), and stops the workers.
    pub fn drain(&self, timeout: Duration) -> bool {
        let t0 = Instant::now();
        let mut q = self.q.lock().unwrap();
        q.1 = true;
        self.cv.notify_all();
        while !q.0.is_empty() || self.busy.load(SeqCst) > 0 {
            let left = timeout.saturating_sub(t0.elapsed());
            if left.is_zero() {
                return false;
            }
            q = self.idle.wait_timeout(q, left).unwrap().0;
        }
        self.cv.notify_all();
        true
    }
}

pub struct KfsFs {
    pub core: Arc<KfsCore>,
    pub pool: Arc<Pool>,
    /// Entry and attribute validity: this daemon is the only writer of the store, and every
    /// change reaches the kernel through its own requests.
    pub ttl: Duration,
    pub max_write: u32,
    /// Negotiated (kernel ABI, max_write), for the log.
    pub negotiated: Arc<Mutex<Option<String>>>,
    /// Short metadata changes run on the session thread (see `entry_on_pool`).
    pub inline_meta: bool,
    /// WRITEs run on the session thread (see `write`).
    pub inline_writes: bool,
    /// Kext build 11, mount option `kfs_attr_reply`: mutations are answered with the attributes
    /// of the nodes they changed, taken from the store right after the change (the kext caches
    /// them instead of asking with GETATTR; kext/PROTOCOL.md §4.2). Per opcode: SETXATTR,
    /// REMOVEXATTR, RELEASE, RELEASEDIR → the node; UNLINK, RMDIR → the directory; RENAME(2) →
    /// source directory, target directory, moved node — only when the source entry really left
    /// (the kext then forgets its name in a complete directory), never for RENAME_SWAP; CREATE,
    /// MKNOD, MKDIR, SYMLINK, LINK, KFS_CLONEFILE → the entry, then the directory. Whenever an
    /// attribute cannot be read the answer is the plain one (the kext then invalidates).
    pub attr_reply: bool,
}

/// The attributes of `inos` as the store has them now, or None if any is gone.
fn attrs_now(core: &KfsCore, inos: &[u64]) -> Option<Vec<fuser::FileAttr>> {
    inos.iter().map(|&i| core.store.stat(i).ok().map(|n| core.attr(i, &n))).collect()
}

/// A mutation answered empty, or (kfs_attr_reply) with the attributes of `inos` after it.
fn empty_with_attrs(reply: ReplyEmpty, core: &KfsCore, ttl: &Duration, r: Result<(), i32>, inos: &[u64]) {
    match r {
        Ok(()) => match attrs_now(core, inos) {
            Some(a) => reply.ok_with_attrs(ttl, &a.iter().collect::<Vec<_>>()),
            None => reply.ok(),
        },
        Err(e) => reply.error(err(e)),
    }
}

/// An entry answer, with (kfs_attr_reply, `parent` Some) the directory's attributes after it.
fn entry_with_parent(reply: ReplyEntry, core: &KfsCore, ttl: &Duration, ino: u64, i: &kraken_core::meta::Inode, parent: Option<u64>) {
    let attr = core.attr(ino, i);
    match parent.and_then(|p| attrs_now(core, &[p])) {
        Some(p) => reply.entry_with_parent(ttl, &attr, Generation(0), &p[0]),
        None => reply.entry(ttl, &attr, Generation(0)),
    }
}

fn err(e: i32) -> Errno {
    Errno::from_i32(e)
}

fn ns(t: TimeOrNow) -> i64 {
    match t {
        TimeOrNow::SpecificTime(t) => from_time(t),
        TimeOrNow::Now => from_time(SystemTime::now()),
    }
}

impl KfsFs {
    fn entry(&self, reply: ReplyEntry, r: Result<(u64, kraken_core::meta::Inode), i32>) {
        match r {
            Ok((ino, i)) => reply.entry(&self.ttl, &self.core.attr(ino, &i), Generation(0)),
            Err(e) => reply.error(err(e)),
        }
    }

    fn empty(reply: ReplyEmpty, r: Result<(), i32>) {
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(e)),
        }
    }

    fn xattr(reply: ReplyXattr, r: Result<Xattr, i32>) {
        match r {
            Ok(Xattr::Size(n)) => reply.size(n),
            Ok(Xattr::Data(d)) => reply.data(&d),
            Err(e) => reply.error(err(e)),
        }
    }

    /// Runs `f` (a namespace change in `parent`: tens of µs) and answers with its entry (and,
    /// kfs_attr_reply, the parent's attributes): on the session thread when `inline_meta` (no
    /// hand-off to a pool thread and its wake-up), else on the pool.
    fn entry_on_pool(&self, reply: ReplyEntry, parent: u64, f: impl FnOnce(&KfsCore) -> Result<(u64, kraken_core::meta::Inode), i32> + Send + 'static) {
        let (core, ttl) = (self.core.clone(), self.ttl);
        let parent = self.attr_reply.then_some(parent);
        let run = move || match f(&core) {
            Ok((ino, i)) => entry_with_parent(reply, &core, &ttl, ino, &i, parent),
            Err(e) => reply.error(err(e)),
        };
        if self.meta_inline() { run() } else { self.pool.spawn(run) }
    }

    /// Short metadata changes run on the session thread (no hand-off to a pool thread and its
    /// wake-up; measured −3 % ditto time, −5 % rm -rf of small files) — except while a durable
    /// metadata commit holds the mutation lock across a drive flush: a session thread must not
    /// wait out milliseconds (the other one keeps serving, but both could end up waiting).
    fn meta_inline(&self) -> bool {
        self.inline_meta && !self.core.store.metadata_commit_in_progress()
    }

    /// A short metadata change answered with (kfs_attr_reply) the attributes of the inodes `f`
    /// returns — read after the change — or empty; like `entry_on_pool`.
    fn attrs_meta(&self, reply: ReplyEmpty, f: impl FnOnce(&KfsCore) -> Result<Vec<u64>, i32> + Send + 'static) {
        let (core, ttl, with) = (self.core.clone(), self.ttl, self.attr_reply);
        let run = move || match f(&core) {
            Ok(inos) if with => empty_with_attrs(reply, &core, &ttl, Ok(()), &inos),
            Ok(_) => reply.ok(),
            Err(e) => reply.error(err(e)),
        };
        if self.meta_inline() { run() } else { self.pool.spawn(run) }
    }

    fn empty_on_pool(&self, reply: ReplyEmpty, f: impl FnOnce(&KfsCore) -> Result<(), i32> + Send + 'static) {
        let core = self.core.clone();
        self.pool.spawn(move || Self::empty(reply, f(&core)));
    }
}

fn name(n: &OsStr) -> Vec<u8> {
    n.as_bytes().to_vec()
}

/// Propagates the caller's `(uid, gid)` to a newly created object when another user or group
/// creates under `allow_other` (no-op when the caller matches the daemon's uid and gid).
/// Rolls back the newly created entry if the subsequent `setattr` fails.
fn chown_new(
    core: &KfsCore,
    parent: u64,
    name: &[u8],
    res: Result<(u64, kraken_core::meta::Inode), i32>,
    uid: u32,
    gid: u32,
) -> Result<(u64, kraken_core::meta::Inode), i32> {
    let (ino, i) = res?;
    let (daemon_uid, daemon_gid) = unsafe { (libc::getuid(), libc::getgid()) };
    if !(uid == daemon_uid && gid == daemon_gid) && (i.uid != uid || i.gid != gid) {
        match core.setattr(ino, Changes { uid: Some(uid), gid: Some(gid), ..Default::default() }) {
            Ok(updated) => return Ok((ino, updated)),
            Err(e) => {
                if core.store.lookup_child(parent, name).ok().flatten() == Some(ino) {
                    if i.kind == kraken_core::meta::Kind::Dir {
                        let _ = core.store.rmdir(parent, name);
                    } else {
                        let _ = core.store.unlink(parent, name);
                    }
                }
                return Err(e);
            }
        }
    }
    Ok((ino, i))
}

impl Filesystem for KfsFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        // The largest WRITE the kernel may send (the session buffer holds 16 MiB + headers).
        let max_write = match config.set_max_write(self.max_write) {
            Ok(_) => self.max_write,
            Err(v) => {
                let _ = config.set_max_write(v);
                v
            }
        };
        // Writes larger than a page (osxfuse 3 honours max_write regardless; ask when offered).
        let _ = config.add_capabilities(InitFlags::FUSE_BIG_WRITES);
        #[cfg(target_os = "macos")]
        {
            // Renaming the volume in Finder (setattrlist ATTR_VOL_NAME → SETVOLNAME),
            // case-insensitive namespace semantics, and creation times (crtime / getxtimes).
            let _ = config.add_capabilities(InitFlags::FUSE_VOL_RENAME);
            let _ = config.add_capabilities(InitFlags::FUSE_CASE_INSENSITIVE);
            let _ = config.add_capabilities(InitFlags::FUSE_XTIMES);
        }
        let abi = config.kernel_abi();
        *self.negotiated.lock().unwrap() = Some(format!("FUSE ABI {}.{}, max_write {} KiB, capabilities {:#x}", abi.0, abi.1, max_write >> 10, config.capabilities().bits()));
        Ok(())
    }

    fn destroy(&mut self) {}

    fn lookup(&self, _req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEntry) {
        self.entry(reply, self.core.lookup(parent.0, n.as_bytes()));
    }

    fn forget(&self, _req: &Request, _ino: INodeNo, _nlookup: u64) {
        // Inode numbers are the store's own and never reused: nothing to forget.
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.core.getattr(ino.0) {
            Ok(i) => reply.attr(&self.ttl, &self.core.attr(ino.0, &i)),
            Err(e) => reply.error(err(e)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let c = Changes {
            mode,
            uid,
            gid,
            size,
            atime_ns: atime.map(ns),
            mtime_ns: mtime.map(ns),
            flags: flags.map(|f| f.bits()),
            crtime_ns: crtime.map(|t| ns(TimeOrNow::SpecificTime(t))),
        };
        let (core, ttl) = (self.core.clone(), self.ttl);
        let truncate = c.size.is_some();
        let run = move || match core.setattr(ino.0, c) {
            Ok(i) => reply.attr(&ttl, &core.attr(ino.0, &i)),
            Err(e) => reply.error(err(e)),
        };
        // A truncate waits for writes in flight (write lock): on the pool.
        if self.meta_inline() && !truncate { run() } else { self.pool.spawn(run) }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.core.readlink(ino.0) {
            Ok(t) => reply.data(&t),
            Err(e) => reply.error(err(e)),
        }
    }

    fn mknod(&self, req: &Request, parent: INodeNo, n: &OsStr, mode: u32, umask: u32, _rdev: u32, reply: ReplyEntry) {
        let (n, uid, gid) = (name(n), req.uid(), req.gid());
        self.entry_on_pool(reply, parent.0, move |c| chown_new(c, parent.0, &n, c.mknod(parent.0, &n, mode & !umask), uid, gid));
    }

    fn mkdir(&self, req: &Request, parent: INodeNo, n: &OsStr, mode: u32, umask: u32, reply: ReplyEntry) {
        let (n, uid, gid) = (name(n), req.uid(), req.gid());
        self.entry_on_pool(reply, parent.0, move |c| chown_new(c, parent.0, &n, c.mkdir(parent.0, &n, mode & !umask), uid, gid));
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = name(n);
        self.attrs_meta(reply, move |c| c.unlink(parent.0, &n).map(|()| vec![parent.0]));
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = name(n);
        self.attrs_meta(reply, move |c| c.rmdir(parent.0, &n).map(|()| vec![parent.0]));
    }

    fn symlink(&self, req: &Request, parent: INodeNo, link_name: &OsStr, target: &Path, reply: ReplyEntry) {
        let (n, t, uid, gid) = (name(link_name), target.as_os_str().as_bytes().to_vec(), req.uid(), req.gid());
        self.entry_on_pool(reply, parent.0, move |c| chown_new(c, parent.0, &n, c.symlink(parent.0, &n, &t), uid, gid));
    }

    fn rename(&self, _req: &Request, parent: INodeNo, n: &OsStr, newparent: INodeNo, newname: &OsStr, flags: RenameFlags, reply: ReplyEmpty) {
        let (n, nn) = (name(n), name(newname));
        // kfs_attr_reply: attributes only when the source entry left (see `attr_reply`).
        self.attrs_meta(reply, move |c| {
            c.rename_moved(parent.0, &n, newparent.0, &nn, flags.bits()).map(|moved| moved.map(|m| vec![parent.0, newparent.0, m]).unwrap_or_default())
        });
    }

    fn link(&self, _req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, reply: ReplyEntry) {
        let n = name(newname);
        self.entry_on_pool(reply, newparent.0, move |c| c.link(ino.0, newparent.0, &n).map(|i| (ino.0, i)));
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        // KEEP_CACHE: the kernel's page cache serves repeated reads across opens (nothing but
        // this daemon changes the data, and it does so through the kernel).
        match self.core.open(ino.0) {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE),
            Err(e) => reply.error(err(e)),
        }
    }

    fn read(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, size: u32, _flags: OpenFlags, _lock: Option<LockOwner>, reply: ReplyData) {
        if let Some(d) = self.core.read_fast(ino.0, offset, size) {
            reply.data(&d);
            return;
        }
        let core = self.core.clone();
        self.pool.spawn(move || match core.read(ino.0, offset, size) {
            Ok(d) => reply.data(&d),
            Err(e) => reply.error(err(e)),
        });
    }

    fn write(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, data: &[u8], _wflags: WriteFlags, _flags: OpenFlags, _lock: Option<LockOwner>, reply: ReplyWrite) {
        if self.inline_writes {
            // Only small, uncontended writes run inline on the session thread so large writes
            // (ring back-pressure FULL_WAIT) or lock contention never stall the session threads.
            if let Some(r) = self.core.try_write_inline(ino.0, offset, data) {
                return match r {
                    Ok(n) => reply.written(n),
                    Err(e) => reply.error(err(e)),
                };
            }
        }
        // The request buffer is reused for the next request: copy (≤ max_write, far cheaper
        // than the pwrite it feeds).
        let (core, data) = (self.core.clone(), data.to_vec());
        self.pool.spawn(move || match core.write(ino.0, offset, &data) {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(err(e)),
        });
    }

    /// Not implemented on purpose: the kext then stops sending FLUSH, one round trip less on
    /// every close(2) (~2 400 of ~74 000 requests of a 3 000-file copy). The dirty pages are
    /// pushed by the kext before it would send FLUSH anyway, and RELEASE of a writable handle
    /// hands the file to the real-time ingest.
    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock: LockOwner, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Finder renamed the volume: recorded for the supervisor, which puts the name into the
    /// disk's config (the mountpoint path stays, so every link into the disk keeps working).
    #[cfg(target_os = "macos")]
    fn setvolname(&self, req: &Request, n: &OsStr, reply: ReplyEmpty) {
        let owner = unsafe { libc::getuid() };
        if req.uid() != owner && req.uid() != 0 {
            return reply.error(Errno::EPERM);
        }
        Self::empty(reply, self.core.set_volname(n.as_bytes()));
    }

    fn release(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, flags: OpenFlags, _lock: Option<LockOwner>, _flush: bool, reply: ReplyEmpty) {
        let (core, ttl, with) = (self.core.clone(), self.ttl, self.attr_reply);
        self.pool.spawn(move || {
            core.release(ino.0, flags.0);
            // kfs_attr_reply: the file as it is after every WRITE of the handle (a GETATTR's
            // answer; none if the last release deleted an unlinked file).
            if with { empty_with_attrs(reply, &core, &ttl, Ok(()), &[ino.0]) } else { reply.ok() }
        });
    }

    fn fsync(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        self.empty_on_pool(reply, move |c| c.fsync(ino.0));
    }

    fn fsync_full(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, reply: ReplyEmpty) {
        self.empty_on_pool(reply, move |c| c.fsync_full(ino.0));
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.core.opendir(ino.0) {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(err(e)),
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let (generation, list, start) = match self.core.dir_stream(ino.0, fh.0, offset) {
            Ok(l) => l,
            Err(e) => return reply.error(err(e)),
        };
        for (i, e) in list.iter().enumerate().skip(start) {
            let kind = if i < 2 { fuser::FileType::Directory } else { match self.core.entry_kind(e.ino) { Some(k) => k, None => continue } };
            if reply.add(INodeNo(e.ino), dir_cookie(generation, i), kind, OsStr::from_bytes(&e.name)) {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        let (generation, list, start) = match self.core.dir_stream(ino.0, fh.0, offset) {
            Ok(l) => l,
            Err(e) => return reply.error(err(e)),
        };
        for (i, e) in list.iter().enumerate().skip(start) {
            let Ok(a) = self.core.getattr(e.ino) else { continue };
            if reply.add(INodeNo(e.ino), dir_cookie(generation, i), OsStr::from_bytes(&e.name), &self.ttl, &self.core.attr(e.ino, &a), Generation(0)) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.core.releasedir(fh.0);
        if self.attr_reply { empty_with_attrs(reply, &self.core, &self.ttl, Ok(()), &[ino.0]) } else { reply.ok() }
    }

    fn fsyncdir(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        // Namespace changes are atomic and in the intent log at once; fsync makes them durable.
        self.empty_on_pool(reply, |c| c.store.sync().map_err(|e| super::core::errno(&e)));
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let core = self.core.clone();
        self.pool.spawn(move || match core.statfs() {
            Ok(s) => reply.statfs(s.blocks, s.bfree, s.bavail, s.files, s.ffree, s.bsize, s.namelen, s.frsize),
            Err(e) => reply.error(err(e)),
        });
    }

    fn setxattr(&self, _req: &Request, ino: INodeNo, n: &OsStr, value: &[u8], flags: i32, position: u32, reply: ReplyEmpty) {
        let (n, v) = (name(n), value.to_vec());
        self.attrs_meta(reply, move |c| c.setxattr(ino.0, &n, &v, flags, position).map(|()| vec![ino.0]));
    }

    fn getxattr(&self, req: &Request, ino: INodeNo, n: &OsStr, size: u32, reply: ReplyXattr) {
        self.getxattr_at(req, ino, n, size, 0, reply);
    }

    fn getxattr_at(&self, _req: &Request, ino: INodeNo, n: &OsStr, size: u32, position: u32, reply: ReplyXattr) {
        Self::xattr(reply, self.core.getxattr(ino.0, n.as_bytes(), size, position));
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        Self::xattr(reply, self.core.listxattr(ino.0, size));
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = name(n);
        self.attrs_meta(reply, move |c| c.removexattr(ino.0, &n).map(|()| vec![ino.0]));
    }

    fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        Self::empty(reply, self.core.access(ino.0, mask.bits(), req.uid(), req.gid()));
    }

    fn create(&self, req: &Request, parent: INodeNo, n: &OsStr, mode: u32, umask: u32, flags: i32, reply: ReplyCreate) {
        let (core, ttl, n, with, uid, gid) = (self.core.clone(), self.ttl, name(n), self.attr_reply, req.uid(), req.gid());
        let truncate = flags & libc::O_TRUNC != 0;
        let run = move || match core.create_for(parent.0, &n, mode & !umask, flags, uid, gid) {
            Ok((ino, i, fh)) => {
                let attr = core.attr(ino, &i);
                // kfs_attr_reply: followed by the directory's attributes after the create.
                match with.then(|| attrs_now(&core, &[parent.0])).flatten() {
                    Some(p) => reply.created_with_parent(&ttl, &attr, Generation(0), FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE, &p[0]),
                    None => reply.created(&ttl, &attr, Generation(0), FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE),
                }
            }
            Err(e) => reply.error(err(e)),
        };
        if self.meta_inline() && !truncate { run() } else { self.pool.spawn(run) }
    }

    /// clonefile(2) from the krakenfs kext (FUSE_KFS_CLONEFILE): on the pool — a directory
    /// tree, or a copy of a just-written file, can take a while.
    #[allow(clippy::too_many_arguments)]
    fn kfs_clonefile(&self, req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, valid: u32, mode: u32, uid: u32, gid: u32, flags: u32, reply: ReplyEntry) {
        let n = name(newname);
        let caller = (req.uid(), req.gid());
        let attr = kraken_core::store::CloneAttr {
            mode: (valid & 1 != 0).then_some(mode & 0o7777),
            uid: (valid & 2 != 0).then_some(uid),
            gid: (valid & 4 != 0).then_some(gid),
            flags: (valid & 8 != 0).then_some(flags),
        };
        let (core, ttl) = (self.core.clone(), self.ttl);
        let parent = self.attr_reply.then_some(newparent.0);
        self.pool.spawn(move || match core.clonefile(caller, ino.0, newparent.0, &n, attr) {
            Ok((ino, i)) => entry_with_parent(reply, &core, &ttl, ino, &i, parent),
            Err(e) => reply.error(err(e)),
        });
    }

    fn exchange(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, _newparent: INodeNo, _newname: &OsStr, _options: u64, reply: ReplyEmpty) {
        // exchangedata(2) needs an atomic swap of two files' contents, which the store does not
        // have; callers (deprecated API) fall back on ENOTSUP.
        reply.error(Errno::from_i32(libc::ENOTSUP));
    }

    fn getxtimes(&self, _req: &Request, ino: INodeNo, reply: ReplyXTimes) {
        match self.core.getxtimes(ino.0) {
            Ok((bkup, cr)) => reply.xtimes(bkup, cr),
            Err(e) => reply.error(err(e)),
        }
    }
}
