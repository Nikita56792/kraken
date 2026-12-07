//! NFSv3 loopback server over the Kraken engine — the kext-less mount path, now read-write.
//! The kernel's own NFS client provides the page cache, readahead (several outstanding 1 MiB
//! reads), write coalescing (1 MiB WRITEs), mmap and exec; no entitlement and no security
//! downgrade are needed.
//!
//!   kraken-nfs <store> [--port N] [--profile max|balanced|eco|auto] [--seal-after SECS] [--no-seal] [--compact-every SECS]
//!              [--auto] [--config DISK.toml] [--export-name NAME]
//!              [--frontend nfs|kfs|macfuse] [--mountpoint DIR] [--volname NAME]
//!   mkdir ~/KrakenVol && mount_nfs -o vers=3,tcp,port=N,mountport=N,locallocks,rsize=1048576,wsize=1048576,readahead=128,rdirplus,soft 127.0.0.1:/ ~/KrakenVol
//!
//! `--frontend kfs` (or `macfuse`) serves the same store through a FUSE-protocol kernel
//! extension instead: no TCP listener; the server mounts `--mountpoint` itself and unmounts it
//! on SIGTERM / SIGINT (kfs/mod.rs). Everything else — profiles, real-time sealing, `--auto`
//! maintenance, control socket, status file — is set up by the same code in both modes.
//!
//! Real-time ingest in every mode and profile: data is compressed and deduplicated while it is
//! written (the sealer is woken by writes and COMMITs; see auto.rs). `--auto` adds the managed
//! maintenance: compactor, weekly scrub with repair, one-time dictionary training, idle deep
//! recompression, live profile switching (SIGHUP, `--profile auto`). Every mode writes
//! `<store>/status.json` and uses file handles that survive a server restart.
//!
//! Durability (see core/src/store/journal.rs): every mutation is atomic and visible at once and
//! is appended to the store's intent log; the log is flushed (F_FULLFSYNC) at most 50 ms later
//! and folded into redb every second. UNSTABLE writes are answered UNSTABLE; COMMIT and
//! FILE_SYNC/DATA_SYNC writes fsync(2) the hot file and the intent log before replying, then tell
//! the engine the file was committed (`notify_commit`: sealed ~100 ms later, not 1 s). A server
//! process crash loses nothing that reached the server; a kernel panic or power loss can lose
//! the last ≤ 50 ms of changes the client did not ask to be committed — the client re-sends
//! uncommitted writes itself after a restart (the write verifier changes).

mod auto;
mod fast;
mod kfs;

use async_trait::async_trait;
use kraken_core::meta::{Inode, Kind, ROOT_INO};
use kraken_core::disk::DiskProfile;
use kraken_core::store::{CompactPolicy, FsError, SealConfig, SetAttr, Store};
use nfsserve::nfs::*;
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use std::sync::Arc;

struct KrakenFs {
    store: Arc<Store>,
    stats: Arc<Stats>,
    /// Directory listings with attributes, built once per directory and reused while nothing
    /// in the store changed (the client pages through READDIRPLUS per directory; attr() for
    /// every entry on every page otherwise). Tagged with the store's mutation epoch.
    dirs: Arc<quick_cache::sync::Cache<u64, Arc<(u64, Vec<(Vec<u8>, u64, fattr3)>)>>>,
    uid: u32,
    gid: u32,
    /// WRITEs to one file are applied one at a time: the client sends up to 128 concurrent
    /// 1 MB WRITEs, and parallel pwrites into one APFS file only contend on its vnode lock.
    write_locks: Vec<tokio::sync::Mutex<()>>,
    /// Last user operation (maintenance waits for an idle volume).
    activity: Arc<auto::Activity>,
    /// File-handle generation, stable per store (see `auto::handle_generation`).
    fh_gen: u64,
    /// Maintenance controller: told about unlinks (the compactor reclaims their space at once).
    ctl: Arc<auto::Ctl>,
    /// Local unpack-on-use shadow cache for sealed high-speed files on NFS.
    fast: Arc<fast::FastUnpack>,
}

#[derive(Default)]
struct Stats {
    reads: std::sync::atomic::AtomicU64,
    read_ns: std::sync::atomic::AtomicU64,
    inflight: std::sync::atomic::AtomicU64,
    max_inflight: std::sync::atomic::AtomicU64,
    attrs: std::sync::atomic::AtomicU64,
    writes: std::sync::atomic::AtomicU64,
    write_bytes: std::sync::atomic::AtomicU64,
    commits: std::sync::atomic::AtomicU64,
    stable_writes: std::sync::atomic::AtomicU64,
    mutations: std::sync::atomic::AtomicU64,
    /// size, mode, uid/gid, mtime, atime
    setattr_kinds: [std::sync::atomic::AtomicU64; 5],
}
impl Stats {
    fn enter(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let n = self.inflight.fetch_add(1, Relaxed) + 1;
        self.max_inflight.fetch_max(n, Relaxed);
    }
    fn leave(&self, t0: std::time::Instant) {
        use std::sync::atomic::Ordering::Relaxed;
        self.inflight.fetch_sub(1, Relaxed);
        self.reads.fetch_add(1, Relaxed);
        self.read_ns.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
    }
}

struct ReadGuard {
    stats: Arc<Stats>,
    t0: std::time::Instant,
}
impl ReadGuard {
    fn new(stats: Arc<Stats>) -> Self {
        stats.enter();
        Self { stats, t0: std::time::Instant::now() }
    }
}
impl Drop for ReadGuard {
    fn drop(&mut self) {
        self.stats.leave(self.t0);
    }
}

fn trace_ops() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("KRAKEN_TRACE_OPS").is_some())
}

fn ts(ns: i64) -> nfstime3 {
    if ns < 0 {
        return nfstime3 { seconds: 0, nseconds: 0 };
    }
    nfstime3 {
        seconds: ns.div_euclid(1_000_000_000).min(u32::MAX as i64) as u32,
        nseconds: ns.rem_euclid(1_000_000_000) as u32,
    }
}

fn from_ts(t: &nfstime3) -> i64 {
    t.seconds as i64 * 1_000_000_000 + t.nseconds as i64
}

fn now_ns() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

/// Engine error → NFS status.
fn nfs_err(e: &anyhow::Error) -> nfsstat3 {
    match FsError::of(e) {
        Some(FsError::NotFound) => nfsstat3::NFS3ERR_NOENT,
        Some(FsError::Exists) => nfsstat3::NFS3ERR_EXIST,
        Some(FsError::NotDir) => nfsstat3::NFS3ERR_NOTDIR,
        Some(FsError::IsDir) => nfsstat3::NFS3ERR_ISDIR,
        Some(FsError::NotEmpty) => nfsstat3::NFS3ERR_NOTEMPTY,
        Some(FsError::Invalid) => nfsstat3::NFS3ERR_INVAL,
        Some(FsError::NameTooLong) => nfsstat3::NFS3ERR_NAMETOOLONG,
        Some(FsError::NoAttr) => nfsstat3::NFS3ERR_NOENT,
        None => match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()).and_then(|io| io.raw_os_error()) {
            Some(libc::ENOSPC) => nfsstat3::NFS3ERR_NOSPC,
            Some(libc::EDQUOT) => nfsstat3::NFS3ERR_DQUOT,
            Some(libc::ENOENT) => nfsstat3::NFS3ERR_NOENT,
            Some(libc::EFBIG) => nfsstat3::NFS3ERR_FBIG,
            _ => nfsstat3::NFS3ERR_IO,
        },
    }
}

const ACCESS3_READ: u32 = 0x0001;
const ACCESS3_LOOKUP: u32 = 0x0002;
const ACCESS3_MODIFY: u32 = 0x0004;
const ACCESS3_EXTEND: u32 = 0x0008;
const ACCESS3_DELETE: u32 = 0x0010;
const ACCESS3_EXECUTE: u32 = 0x0020;

fn name_of(f: &filename3) -> &[u8] {
    &f.0
}

impl KrakenFs {
    fn fattr(&self, ino: u64, i: &Inode) -> fattr3 {
        fattr3 {
            ftype: match i.kind { Kind::File => ftype3::NF3REG, Kind::Dir => ftype3::NF3DIR, Kind::Symlink => ftype3::NF3LNK },
            mode: i.mode & 0o7777,
            nlink: i.nlink,
            uid: i.uid,
            gid: i.gid,
            size: i.size,
            used: i.size,
            rdev: specdata3::default(),
            fsid: 0x4b52_414b,
            fileid: ino,
            atime: ts(i.atime_ns),
            mtime: ts(i.mtime_ns),
            ctime: ts(i.ctime_ns),
        }
    }

    fn attr(&self, ino: u64) -> Result<fattr3, nfsstat3> {
        let i = self.store.stat(ino).map_err(|_| nfsstat3::NFS3ERR_NOENT)?;
        Ok(self.fattr(ino, &i))
    }

    fn sattr(&self, a: &sattr3) -> SetAttr {
        SetAttr {
            size: match a.size { set_size3::size(s) => Some(s), _ => None },
            mode: match a.mode { set_mode3::mode(m) => Some(m), _ => None },
            uid: match a.uid { set_uid3::uid(u) => Some(u), _ => None },
            gid: match a.gid { set_gid3::gid(g) => Some(g), _ => None },
            mtime_ns: match &a.mtime { set_mtime::SET_TO_CLIENT_TIME(t) => Some(from_ts(t)), set_mtime::SET_TO_SERVER_TIME => Some(now_ns()), _ => None },
            atime_ns: match &a.atime { set_atime::SET_TO_CLIENT_TIME(t) => Some(from_ts(t)), set_atime::SET_TO_SERVER_TIME => Some(now_ns()), _ => None },
            flags: None,
            btime_ns: None,
        }
    }

    fn mode_of(a: &sattr3, default: u32) -> u32 {
        match a.mode { set_mode3::mode(m) => m, _ => default }
    }

    /// Runs an engine mutation on the blocking pool (a first write to a large sealed file
    /// materializes it, which can take seconds; a plain metadata mutation is ~20 µs).
    async fn blocking<R: Send + 'static>(&self, f: impl FnOnce(&Store) -> anyhow::Result<R> + Send + 'static) -> Result<R, nfsstat3> {
        self.stats.mutations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.activity.touch();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || f(&store)).await.map_err(|_| nfsstat3::NFS3ERR_IO)?.map_err(|e| nfs_err(&e))
    }
}

#[async_trait]
impl NFSFileSystem for KrakenFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }
    fn root_dir(&self) -> fileid3 {
        ROOT_INO
    }
    fn id_to_fh(&self, id: fileid3) -> nfs_fh3 {
        let mut data = Vec::with_capacity(16);
        data.extend_from_slice(&self.fh_gen.to_le_bytes());
        data.extend_from_slice(&id.to_le_bytes());
        nfs_fh3 { data }
    }
    fn fh_to_id(&self, fh: &nfs_fh3) -> Result<fileid3, nfsstat3> {
        if fh.data.len() != 16 {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        if u64::from_le_bytes(fh.data[0..8].try_into().unwrap()) != self.fh_gen {
            return Err(nfsstat3::NFS3ERR_STALE);
        }
        Ok(u64::from_le_bytes(fh.data[8..16].try_into().unwrap()))
    }
    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = name_of(filename);
        self.activity.touch();
        if name == b"." { return Ok(dirid); }
        if name == b".." { return self.store.parent_of(dirid).map_err(|e| nfs_err(&e)); }
        // Dentry-cached in the engine, and a miss is one B-tree probe in redb's page cache:
        // not worth a blocking-pool hand-off.
        let ino = self.store.lookup_child(dirid, name)
            .map_err(|e| nfs_err(&e))?
            .ok_or(nfsstat3::NFS3ERR_NOENT)?;
        self.fast.note_name(ino, name);
        Ok(ino)
    }
    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        self.stats.attrs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.attr(id)
    }
    async fn access(&self, id: fileid3, requested: u32) -> Result<u32, nfsstat3> {
        // AUTH_UNIX credentials are not decoded (the volume is exported to the local user who
        // runs the server), so the caller is taken to be the server's uid/gid.
        let i = self.store.stat(id).map_err(|_| nfsstat3::NFS3ERR_NOENT)?;
        let allowed = if self.uid == 0 {
            let mut a = ACCESS3_READ | ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE | ACCESS3_LOOKUP;
            if i.kind == Kind::Dir || i.mode & 0o111 != 0 {
                a |= ACCESS3_EXECUTE;
            }
            a
        } else {
            let bits = (if self.uid == i.uid { i.mode >> 6 } else if self.gid == i.gid { i.mode >> 3 } else { i.mode }) & 7;
            let mut a = 0;
            if bits & 4 != 0 { a |= ACCESS3_READ; }
            if bits & 2 != 0 { a |= ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE; }
            if bits & 1 != 0 { a |= ACCESS3_EXECUTE | ACCESS3_LOOKUP; }
            a
        };
        Ok(requested & allowed)
    }
    async fn setattr(&self, id: fileid3, s: sattr3) -> Result<fattr3, nfsstat3> {
        let a = self.sattr(&s);
        {
            use std::sync::atomic::Ordering::Relaxed;
            let k = &self.stats.setattr_kinds;
            if a.size.is_some() { k[0].fetch_add(1, Relaxed); }
            if a.mode.is_some() { k[1].fetch_add(1, Relaxed); }
            if a.uid.is_some() || a.gid.is_some() { k[2].fetch_add(1, Relaxed); }
            if a.mtime_ns.is_some() { k[3].fetch_add(1, Relaxed); }
            if a.atime_ns.is_some() { k[4].fetch_add(1, Relaxed); }
        }
        if trace_ops() { eprintln!("SETATTR {id} {a:?}"); }
        // Access time only (a client mounted without noatime sends 100–285 of these per app
        // launch): answer with the current attributes — no journal record, no flush, no ctime bump.
        if a.atime_ns.is_some() && a.size.is_none() && a.mode.is_none() && a.uid.is_none() && a.gid.is_none() && a.mtime_ns.is_none() && a.flags.is_none() {
            return self.attr(id);
        }
        let invalidate_fast = a.size.is_some() || a.mtime_ns.is_some();
        let _serial = if a.size.is_some() { Some(self.write_locks[(id % 64) as usize].lock().await) } else { None };
        if invalidate_fast {
            self.fast.invalidate(id);
        }
        let i = self.blocking(move |st| st.setattr(id, a)).await?;
        if invalidate_fast {
            self.fast.invalidate(id);
        }
        Ok(self.fattr(id, &i))
    }
    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let store = self.store.clone();
        self.activity.touch();
        let _guard = ReadGuard::new(self.stats.clone());
        // Inline files (≤ 4 KB, the majority of an app bundle) never touch disk: serve them on
        // the async thread instead of paying a blocking-pool hand-off.
        let layout = store.layout(id).map_err(|e| nfs_err(&e))?;
        if let Some(data) = &layout.inline {
            let off = (offset as usize).min(data.len());
            let end = (off + count as usize).min(data.len());
            return Ok((data[off..end].to_vec(), end >= data.len()));
        }
        // Measured: serving non-inline reads directly on the tokio workers (skipping this
        // hand-off) is ~6 % slower for a 16-thread small-file read of an app bundle — a worker
        // stuck in pread + zstd stalls the tasks queued behind it.
        let size = layout.size;
        let sealed = !layout.hot && layout.overlay.is_empty();
        let fast = self.fast.clone();
        tokio::task::spawn_blocking(move || {
            if sealed && fast.is_enabled() {
                if let Ok(inode) = store.stat(id) {
                    if !inode.hot && !inode.cow && inode.kind == Kind::File {
                        if let Some(hit) = fast.try_read(id, &inode, offset, count) {
                            return Ok(hit);
                        }
                        fast.consider_unpack(id, &inode, &store);
                    }
                }
            }
            let want = (count as u64).min(size.saturating_sub(offset)) as usize;
            let mut buf = vec![0u8; want]; // never allocate the full rsize for a small file
            let mut filled = 0usize;
            let mut hit_eof = false;
            while filled < want {
                match store.read_at(id, offset + filled as u64, &mut buf[filled..]).map_err(|e| nfs_err(&e))? {
                    0 => {
                        hit_eof = true;
                        break;
                    }
                    n => filled += n,
                }
            }
            buf.truncate(filled);
            let cur_size = store.stat(id).map(|i| i.size).unwrap_or(size);
            Ok((buf, hit_eof || offset.saturating_add(filled as u64) >= cur_size))
        })
        .await
        .map_err(|_| nfsstat3::NFS3ERR_IO)?
    }
    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        self.write_stable(id, offset, data, 2).await.map(|(a, _)| a)
    }
    async fn write_stable(&self, id: fileid3, offset: u64, data: &[u8], stable: u32) -> Result<(fattr3, u32), nfsstat3> {
        use std::sync::atomic::Ordering::Relaxed;
        self.stats.writes.fetch_add(1, Relaxed);
        self.stats.write_bytes.fetch_add(data.len() as u64, Relaxed);
        if trace_ops() { eprintln!("WRITE {id} off {offset} len {} stable {stable}", data.len()); }
        let data = data.to_vec();
        let stable_req = stable != 0;
        if stable_req {
            self.stats.stable_writes.fetch_add(1, Relaxed);
        }
        // Measured with dd bs=8m of 4 GB (after the engine stopped flushing the intent log for
        // every WRITE): 5.0–5.6 GB/s serialized vs 3.6–3.9 GB/s in parallel, APFS itself 6.7–6.8.
        // Parallel pwrites into one APFS file only contend on its vnode lock.
        let _serial = self.write_locks[(id % 64) as usize].lock().await;
        self.fast.invalidate(id);
        let i = self.blocking(move |st| {
            let i = st.write_at(id, offset, &data)?;
            if stable_req {
                st.fsync(id)?;
                st.notify_commit(id);
            }
            Ok(i)
        }).await?;
        self.fast.invalidate(id);
        Ok((self.fattr(id, &i), if stable_req { 2 } else { 0 }))
    }
    async fn commit(&self, id: fileid3, _offset: u64, _count: u32) -> Result<fattr3, nfsstat3> {
        self.stats.commits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if trace_ops() { eprintln!("COMMIT {id}"); }
        self.blocking(move |st| {
            st.fsync(id)?;
            // The client closed / fsynced the file: ingest it now instead of after the quiescence.
            st.notify_commit(id);
            Ok(())
        }).await?;
        self.attr(id)
    }
    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_of(filename).to_vec();
        if trace_ops() { eprintln!("CREATE {dirid}/{} {attr:?}", String::from_utf8_lossy(&name)); }
        let mode = Self::mode_of(&attr, 0o644);
        let a = self.sattr(&attr);
        let (ino, mut i) = self.blocking(move |st| st.create_file(dirid, &name, mode, false)).await?;
        // UNCHECKED create of an existing file may carry size 0: truncate it under the write lock.
        if a.size.is_some() || a.mtime_ns.is_some() || a.uid.is_some() || a.gid.is_some() {
            let invalidate_fast = a.size.is_some() || a.mtime_ns.is_some();
            let _serial = if a.size.is_some() { Some(self.write_locks[(ino % 64) as usize].lock().await) } else { None };
            if invalidate_fast {
                self.fast.invalidate(ino);
            }
            i = self.blocking(move |st| st.setattr(ino, SetAttr { mode: None, ..a })).await?;
            if invalidate_fast {
                self.fast.invalidate(ino);
            }
        }
        self.fast.note_name(ino, name_of(filename));
        Ok((ino, self.fattr(ino, &i)))
    }
    async fn create_guarded(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_of(filename).to_vec();
        if trace_ops() { eprintln!("CREATE(GUARDED) {dirid}/{} {attr:?}", String::from_utf8_lossy(&name)); }
        let mode = Self::mode_of(&attr, 0o644);
        let a = self.sattr(&attr);
        let (ino, i) = self.blocking(move |st| {
            let (ino, mut i) = st.create_file(dirid, &name, mode, true)?;
            if a.size.is_some_and(|s| s > 0) || a.mtime_ns.is_some() || a.uid.is_some() || a.gid.is_some() {
                i = st.setattr(ino, SetAttr { mode: None, ..a })?;
            }
            Ok((ino, i))
        }).await?;
        self.fast.note_name(ino, name_of(filename));
        Ok((ino, self.fattr(ino, &i)))
    }
    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3, verf: u64) -> Result<fileid3, nfsstat3> {
        let name = name_of(filename).to_vec();
        let ino = self.blocking(move |st| st.create_exclusive(dirid, &name, verf)).await.map(|(ino, _)| ino)?;
        self.fast.note_name(ino, name_of(filename));
        Ok(ino)
    }
    async fn mkdir(&self, dirid: fileid3, dirname: &filename3, attr: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_of(dirname).to_vec();
        let mode = Self::mode_of(attr, 0o755);
        let a = self.sattr(attr);
        let (ino, i) = self.blocking(move |st| {
            let (ino, mut i) = st.mkdir(dirid, &name, mode)?;
            if a.uid.is_some() || a.gid.is_some() || a.mtime_ns.is_some() || a.atime_ns.is_some() {
                i = st.setattr(ino, SetAttr { mode: None, size: None, ..a })?;
            }
            Ok((ino, i))
        }).await?;
        Ok((ino, self.fattr(ino, &i)))
    }
    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = name_of(filename).to_vec();
        if trace_ops() { eprintln!("REMOVE {dirid}/{}", String::from_utf8_lossy(&name)); }
        let victim = self.blocking(move |st| {
            let victim = st.lookup_child(dirid, &name).ok().flatten();
            st.unlink(dirid, &name)?;
            Ok(victim)
        }).await?;
        if let Some(ino) = victim {
            self.fast.invalidate(ino);
        }
        self.ctl.note_unlink();
        Ok(())
    }
    async fn rmdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(), nfsstat3> {
        let name = name_of(dirname).to_vec();
        self.blocking(move |st| st.rmdir(dirid, &name)).await
    }
    async fn rename(&self, from_dirid: fileid3, from_filename: &filename3, to_dirid: fileid3, to_filename: &filename3) -> Result<(), nfsstat3> {
        let (from, to) = (name_of(from_filename).to_vec(), name_of(to_filename).to_vec());
        let to_for_name = to.clone();
        let (src, dst) = self.blocking(move |st| {
            let src = st.lookup_child(from_dirid, &from).ok().flatten();
            let dst = st.lookup_child(to_dirid, &to).ok().flatten().filter(|d| Some(*d) != src);
            st.rename(from_dirid, &from, to_dirid, &to)?;
            Ok((src, dst))
        }).await?;
        if let Some(ino) = dst {
            self.fast.invalidate(ino);
        }
        if let Some(ino) = src {
            self.fast.note_name(ino, &to_for_name);
        }
        // May have replaced (freed) the target; the client's silly-rename of an open file is
        // followed by a REMOVE on close, which notes it again.
        self.ctl.note_unlink();
        Ok(())
    }
    async fn link(&self, id: fileid3, dirid: fileid3, name: &filename3) -> Result<fattr3, nfsstat3> {
        let name = name_of(name).to_vec();
        let i = self.blocking(move |st| st.link(id, dirid, &name)).await?;
        Ok(self.fattr(id, &i))
    }
    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        self.activity.touch();
        let epoch = self.store.epoch();
        let list = match self.dirs.get(&dirid) {
            Some(l) if l.0 == epoch => l,
            _ => {
                let store = self.store.clone();
                let fast = self.fast.clone();
                let built = tokio::task::spawn_blocking(move || -> Result<Vec<(Vec<u8>, u64, fattr3)>, nfsstat3> {
                    let raw = store.read_dir(dirid).map_err(|e| nfs_err(&e))?;
                    let mut list = Vec::with_capacity(raw.len());
                    // AppleDouble "._name" companions are not listed (see `meta::is_appledouble`):
                    // the client reaches them by name; programs that read whole directories must
                    // not see them, as they do not on APFS.
                    for (name, ino) in raw.into_iter().filter(|(n, _)| !kraken_core::meta::is_appledouble(n)) {
                        if let Ok(i) = store.stat(ino) {
                            if i.kind == Kind::File {
                                fast.note_name(ino, &name);
                            }
                            let attr = fattr3 {
                                ftype: match i.kind { Kind::File => ftype3::NF3REG, Kind::Dir => ftype3::NF3DIR, Kind::Symlink => ftype3::NF3LNK },
                                mode: i.mode & 0o7777,
                                nlink: i.nlink,
                                uid: i.uid,
                                gid: i.gid,
                                size: i.size,
                                used: i.size,
                                rdev: specdata3::default(),
                                fsid: 0x4b52_414b,
                                fileid: ino,
                                atime: ts(i.atime_ns),
                                mtime: ts(i.mtime_ns),
                                ctime: ts(i.ctime_ns),
                            };
                            list.push((name, ino, attr));
                        }
                    }
                    Ok(list)
                })
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)??;
                let list = Arc::new((epoch, built));
                self.dirs.insert(dirid, list.clone());
                list
            }
        };
        let list = &list.1;
        // 1-based position cookie (0 = start from beginning, k = skip first k entries): hard links
        // in the same directory never loop, and deleting an entry between pages never truncates.
        let skip = start_after as usize;
        let mut out = ReadDirResult::default();
        for (name, ino, attr) in list.iter().skip(skip) {
            if out.entries.len() >= max_entries {
                return Ok(out);
            }
            out.entries.push(DirEntry { fileid: *ino, name: name.clone().into(), attr: attr.clone() });
        }
        out.end = true;
        Ok(out)
    }
    async fn symlink(&self, dirid: fileid3, linkname: &filename3, symlink: &nfspath3, attr: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let (name, target) = (name_of(linkname).to_vec(), symlink.0.clone());
        let mode = Self::mode_of(attr, 0o777);
        let a = self.sattr(attr);
        let (ino, i) = self.blocking(move |st| {
            let (ino, mut i) = st.symlink(dirid, &name, &target, mode)?;
            if a.uid.is_some() || a.gid.is_some() || a.mtime_ns.is_some() || a.atime_ns.is_some() {
                i = st.setattr(ino, SetAttr { mode: None, size: None, ..a })?;
            }
            Ok((ino, i))
        }).await?;
        Ok((ino, self.fattr(ino, &i)))
    }
    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        self.store.readlink(id).map(|t| t.into()).map_err(|e| nfs_err(&e))
    }
    async fn fsstat(&self) -> Option<(u64, u64, u64)> {
        // O(1) logical bytes + inodes via `statfs_fast()`; "free" = real free space of the APFS
        // volume that backs the store (segments and hot files land there).
        let (logical_bytes, inodes) = self.store.statfs_fast();
        let free = free_space(&self.store.root);
        Some((logical_bytes.saturating_add(free), free, inodes))
    }
    async fn fsinfo(&self, root_fileid: fileid3) -> Result<fsinfo3, nfsstat3> {
        let attr = post_op_attr::attributes(self.attr(root_fileid)?);
        Ok(fsinfo3 {
            obj_attributes: attr,
            rtmax: 1 << 20, rtpref: 1 << 20, rtmult: 65536,
            wtmax: 1 << 20, wtpref: 1 << 20, wtmult: 65536,
            dtpref: 1 << 20,
            maxfilesize: 1 << 50,
            time_delta: nfstime3 { seconds: 0, nseconds: 1 },
            properties: FSF_LINK | FSF_SYMLINK | FSF_HOMOGENEOUS | FSF_CANSETTIME,
        })
    }
}

fn free_space(path: &std::path::Path) -> u64 {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else { return 0 };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    st.f_bavail as u64 * st.f_bsize as u64
}

const USAGE: &str = "usage: kraken-nfs <store> [--port N] [--profile max|balanced|eco|auto] [--seal-after SECS (real-time: 1)] [--no-seal] [--compact-every SECS (30, 0 = off)]
                  [--auto] [--config DISK.toml (re-read on SIGHUP)] [--export-name NAME (mount 127.0.0.1:/NAME)]
  Compression + dedup run while data is written, in every profile (a profile sizes the thread pool, codec and cache, applied live).
  --auto: compactor (empty segments at once; copying at >= --compact-min-mb 64 or 25 % dead), scrub with repair every
          --scrub-every SECS (604800; 0 = once per start), dictionaries once >= --dict-min-files N (2000) small files, deep
          recompression (--recompress-mb 256 per call); heavy work only after --idle-secs SECS (60) idle, on AC, thermal < serious,
          no memory pressure; conditions checked every --tick SECS (30); status.json every --status-every SECS (5).
          --profile defaults to auto (max while in use — balanced in Low Power Mode; quiet 90 s: balanced, eco on battery;
          eco when thermal serious). --ignore-conditions: tests only.
  --frontend nfs (default) | kfs | macfuse: kfs mounts --mountpoint DIR through the KrakenFS kext (macfuse: through macFUSE,
          a build with --features macfuse) as volume --volname NAME (default: --export-name, else \"Kraken\"); no TCP port.
          Env: KRAKENFS_IOSIZE (8388608), KRAKENFS_DAEMON_TIMEOUT (600), KRAKENFS_THREADS, KRAKENFS_TTL_SECS (3600),
          KRAKENFS_PREFETCH_MB (64), KRAKENFS_PREFETCH_BUDGET_MB (1024), KRAKENFS_MOUNT_HELPER, KRAKEN_FAST_UNPACK_MB (2048).";

/// What both front-ends share: the store, its maintenance controller and how they were set up.
struct Server {
    store: Arc<Store>,
    ctl: Arc<auto::Ctl>,
    activity: Arc<auto::Activity>,
    store_path: String,
    profile: String,
    auto: bool,
    seal_after: Option<std::time::Duration>,
    compact_every: f64,
}

/// Opens the store and sets up real-time sealing, compaction and the maintenance controller
/// (not started yet: `start_services`, once the front-end serves). `port` is reported in
/// status.json (0 for the kernel front-ends).
fn setup(args: &[String], port: u16, is_nfs: bool, mountpoint: Option<std::path::PathBuf>) -> anyhow::Result<Server> {
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let auto = args.iter().any(|a| a == "--auto");
    let profile = arg("--profile").unwrap_or_else(|| if auto { "auto" } else { "max" }.into());
    // Real-time quiescence unless overridden (tests; never needed in normal use).
    let seal_after: Option<std::time::Duration> = arg("--seal-after").and_then(|p| p.parse::<f64>().ok()).map(|s| std::time::Duration::from_secs_f64(s.max(0.0)));
    let realtime = SealConfig::realtime();
    let secs = |name: &str, default: f64| -> anyhow::Result<std::time::Duration> {
        match arg(name) {
            Some(v) => Ok(std::time::Duration::from_secs_f64(v.parse::<f64>().map_err(|_| anyhow::anyhow!("{name}: not a number: {v}"))?.max(0.0))),
            None => Ok(std::time::Duration::from_secs_f64(default)),
        }
    };
    let configured = DiskProfile::parse(&profile)?;
    let base = configured.base();
    let settings = base.settings();
    // The engine keeps up to 2048 hot files open, plus segments; a launchd-started process has a
    // soft limit of 256 descriptors.
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 && rl.rlim_cur < 10240 {
            for want in [16384, 10240, 4096] {
                rl.rlim_cur = rl.rlim_max.min(want);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) == 0 {
                    break;
                }
            }
        }
    }
    let store = Arc::new(Store::open(std::path::Path::new(&args[1]), settings)?);
    store.watch_memory_pressure();
    store.enable_space_reserve();
    // A metadata database that failed on I/O (the volume filled up) refuses every transaction
    // until it is reopened: give the space reserve back and exit; the supervisor starts us again
    // and the open replays the intent log, as after a kill -9 (core/src/store/space.rs).
    {
        let store = store.clone();
        // Tests of this path: with KRAKEN_TEST_POISON set, a `test-poison` file in the store
        // poisons it once (it is removed).
        let test_poison = std::env::var_os("KRAKEN_TEST_POISON").is_some();
        let marker = std::path::Path::new(&args[1]).join("test-poison");
        std::thread::Builder::new().name("kraken-poison-watch".into()).spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if test_poison && marker.exists() && std::fs::remove_file(&marker).is_ok() {
                store.note_error(&anyhow::anyhow!("test-poison: Previous I/O error occurred. Please close and re-open the database."));
            }
            if store.is_poisoned() {
                let freed = store.release_space_reserve();
                eprintln!("kraken-nfs: the metadata database failed on I/O ({} MiB free on the store's volume{}): shutting down cleanly so that it is reopened",
                    store.volume_free() >> 20, if freed { ", space reserve released" } else { "" });
                // Signal ourselves SIGTERM so KFS unmounts cleanly (no VQ_DEAD) before exiting
                // with EXIT_STORE_REOPEN; fall back to forced unmount + hard exit if shutdown stalls > 25 s.
                unsafe { libc::raise(libc::SIGTERM); }
                std::thread::sleep(std::time::Duration::from_secs(25));
                if let Some(ref mnt) = mountpoint {
                    let _ = kfs::unmount(mnt);
                }
                std::process::exit(kraken_core::disk::EXIT_STORE_REOPEN);
            }
        })?;
    }
    let no_seal = args.iter().any(|a| a == "--no-seal");
    // Compress-before-write: large sequential writes of new files are staged in shared memory
    // and ingested from there, never written raw to the SSD (core/src/store/ring.rs).
    // KRAKEN_RING_MB sizes the ring (default 1024; 0 = off: every write goes to a hot file).
    let ring_mb: u64 = std::env::var("KRAKEN_RING_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(if no_seal { 0 } else { 1024 });
    if let Err(e) = store.enable_ring(ring_mb << 20) {
        eprintln!("kraken-nfs: staging ring unavailable ({e:#}); writes go to hot files");
    }
    if !auto && !no_seal {
        store.start_sealer(SealConfig { seal_after: seal_after.unwrap_or(realtime.seal_after), ..realtime.clone() });
    }
    // Background segment compaction (garbage from deleted/overwritten files, crash leftovers):
    // looked at every --compact-every seconds (--auto: also ~2 s after an unlink).
    let compact_every: f64 = arg("--compact-every").and_then(|p| p.parse().ok()).unwrap_or(30.0);
    let compact_min: u64 = arg("--compact-min-mb").and_then(|p| p.parse::<u64>().ok()).unwrap_or(64) << 20;
    if !auto && compact_every > 0.0 {
        store.start_compactor(CompactPolicy::default(), std::time::Duration::from_secs_f64(compact_every), compact_min);
    }
    let activity = Arc::new(auto::Activity::new());
    let ctl = auto::Ctl::new(store.clone(), auto::Options {
        auto,
        port,
        is_nfs,
        config: arg("--config").map(std::path::PathBuf::from),
        seal: !no_seal,
        seal_after,
        compact_every: std::time::Duration::from_secs_f64(compact_every.max(0.0)),
        compact_min,
        recompress_bytes: arg("--recompress-mb").and_then(|p| p.parse::<u64>().ok()).unwrap_or(256).max(1) << 20,
        status_every: secs("--status-every", 5.0)?,
        scrub_every: secs("--scrub-every", 7.0 * 86400.0)?,
        idle_before: secs("--idle-secs", 60.0)?,
        dict_min_files: arg("--dict-min-files").and_then(|p| p.parse().ok()).unwrap_or(2000),
        tick: secs("--tick", 30.0)?.max(std::time::Duration::from_millis(100)),
        ignore_conditions: args.iter().any(|a| a == "--ignore-conditions"),
    }, configured, base, activity.clone());
    Ok(Server { store, ctl, activity, store_path: args[1].clone(), profile, auto, seal_after, compact_every })
}

impl Server {
    /// Status, maintenance and the control socket: started once the front-end serves (a second
    /// server on the same store fails on the store lock before this; one on a busy port fails
    /// at bind, one on a busy mountpoint at mount).
    /// Starts status + maintenance and the control socket (space-map queries for `kraken disk
    /// usage` and the app's disk map, AppleDouble absorption). `nfs_clients`: the volume is served
    /// over NFS, whose macOS client keeps extended attributes in `._` files only.
    fn start_services(&self, nfs_clients: bool) {
        // Bind the control socket BEFORE starting `status_loop` so any caller observing
        // `status.json` `state == "running"` is guaranteed to find the socket already listening.
        let sock = kraken_core::disk::control_socket_path(&self.store.root);
        let _ = std::fs::remove_file(&sock);
        match tokio::net::UnixListener::bind(&sock) {
            Ok(l) => {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
                tokio::spawn(control_loop(l, self.store.clone(), self.ctl.clone(), nfs_clients));
            }
            Err(e) => eprintln!("kraken-nfs: control socket {}: {e}", sock.display()),
        }
        self.ctl.start();
    }

    fn describe(&self) -> String {
        format!("profile {}{}, real-time ingest: quiescence {:.2} s, compaction check every {} s", self.profile, if self.auto { ", automatic maintenance" } else { "" },
            self.seal_after.unwrap_or(SealConfig::realtime().seal_after).as_secs_f64(), self.compact_every)
    }
}

struct Signals {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
}

fn signals() -> anyhow::Result<Signals> {
    use tokio::signal::unix::{signal, SignalKind};
    Ok(Signals { term: signal(SignalKind::terminate())?, int: signal(SignalKind::interrupt())?, hup: signal(SignalKind::hangup())? })
}

/// Serves signals until the server must stop: SIGTERM / SIGINT (→ exit code 0) or a SIGHUP whose
/// profile the engine refused to apply live (→ `disk::EXIT_RESTART`, the supervisor starts us
/// again at once); other SIGHUPs re-read the profile from --config. `done` ending also stops (0).
async fn wait_for_stop(ctl: Arc<auto::Ctl>, sig: &mut Signals, done: impl std::future::Future<Output = ()>) -> i32 {
    tokio::pin!(done);
    loop {
        tokio::select! {
            _ = sig.term.recv() => {
                return if ctl.store.poisoned() { kraken_core::disk::EXIT_STORE_REOPEN } else { 0 };
            }
            _ = sig.int.recv() => return 0,
            _ = &mut done => return 0,
            _ = sig.hup.recv() => {
                let c = ctl.clone();
                // Applied live; true only if the engine refused a profile that needs another base.
                if tokio::task::spawn_blocking(move || c.reload_config()).await.unwrap_or(false) {
                    return kraken_core::disk::EXIT_RESTART;
                }
            }
        }
    }
}

/// Stops maintenance (a running seal pass finishes), checkpoints the metadata and exits
/// (otherwise the next open has to replay the intent log — safe, but slower and reported as an
/// unclean shutdown). `before`: the front-end's own stop, run first.
async fn shutdown(ctl: Arc<auto::Ctl>, code: i32, before: impl FnOnce() + Send + 'static) -> ! {
    let r = tokio::task::spawn_blocking(move || {
        before();
        ctl.shutdown()
    }).await;
    eprintln!("kraken-nfs: shutdown ({r:?}){}", if code == kraken_core::disk::EXIT_RESTART { "; restart requested to apply the profile" } else { "" });
    std::process::exit(code);
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && (args[1] == "--help" || args[1] == "-h" || args[1] == "--version") {
        if args[1] == "--version" { println!("kraken-nfs {}", env!("CARGO_PKG_VERSION")); return Ok(()); }
        eprintln!("{USAGE}");
        return Ok(());
    }
    if args.len() < 2 {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let frontend = match arg("--frontend").as_deref() {
        None | Some("nfs") => None,
        Some("kfs") => Some(kfs::Frontend::Kfs),
        Some("macfuse") => Some(kfs::Frontend::Macfuse),
        Some(f) => anyhow::bail!("--frontend {f}: expected nfs, kfs or macfuse"),
    };
    if let Some(frontend) = frontend {
        return serve_kfs(&args, frontend).await;
    }
    let port: u16 = arg("--port").and_then(|p| p.parse().ok()).unwrap_or(11111);
    // Install signal handlers before opening the store (matching serve_kfs) so a stop request
    // while opening closes the store cleanly instead of terminating mid-open.
    let mut sig = signals()?;
    let server = setup(&args, port, true, None)?;
    let stop_requested = tokio::select! {
        biased;
        _ = sig.term.recv() => true,
        _ = sig.int.recv() => true,
        _ = std::future::ready(()) => false,
    };
    if stop_requested {
        eprintln!("kraken-nfs: stop requested while the store opened: closing it");
        let code = if server.store.is_poisoned() { kraken_core::disk::EXIT_STORE_REOPEN } else { 0 };
        shutdown(server.ctl.clone(), code, || {}).await;
    }
    // The macOS NFS client keeps extended attributes in `._` files: absorbed at the next kext start.
    let _ = std::fs::remove_file(server.store.root.join(kraken_core::store::APPLEDOUBLE_CLEAN));
    let fh_gen = auto::handle_generation(&server.store.root)?;
    let stats = Arc::new(Stats::default());
    if std::env::var("KRAKEN_TRACE").is_ok() {
        let st = stats.clone();
        let store2 = server.store.clone();
        tokio::spawn(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let (mut last, mut last_w, mut last_m) = (0, 0, 0);
            let mut last_hot = (u64::MAX, 0);
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let (n, w, m) = (st.reads.load(Relaxed), st.writes.load(Relaxed), st.mutations.load(Relaxed));
                let hot = store2.stats_fast().map(|x| (x.hot_files, x.hot_declined)).unwrap_or((0, 0));
                if n != last || w != last_w || m != last_m || hot.0 != last_hot.0 {
                    last_hot = hot;
                    eprintln!("hot {} ({} declined)", hot.0, hot.1);
                    let cs = store2.commit_stats();
                    let k: Vec<u64> = st.setattr_kinds.iter().map(|a| a.load(Relaxed)).collect();
                    eprintln!("reads {n} (+{}), avg {:.0} us, max in-flight {}, getattr {} | writes {w} (+{}, {:.1} MB, {} stable) commits {} | mutations {m} (+{}), setattr size/mode/owner/mtime/atime {k:?}, journal: {} txns, {} checkpoints, {} log flushes + {} forced, {:.1} ms in sync",
                        n - last, st.read_ns.load(Relaxed) as f64 / 1e3 / n.max(1) as f64, st.max_inflight.load(Relaxed), st.attrs.load(Relaxed),
                        w - last_w, st.write_bytes.load(Relaxed) as f64 / 1048576.0, st.stable_writes.load(Relaxed), st.commits.load(Relaxed),
                        m - last_m, cs.mutations, cs.periodic_commits, cs.log_flushes, cs.forced_commits, cs.commit_ns as f64 / 1e6);
                    (last, last_w, last_m) = (n, w, m);
                }
            }
        });
    }
    // SIGTERM / SIGINT: stop cleanly (see `shutdown`). SIGHUP: re-read the profile from --config.
    {
        let ctl = server.ctl.clone();
        tokio::spawn(async move {
            let code = wait_for_stop(ctl.clone(), &mut sig, std::future::pending()).await;
            shutdown(ctl, code, || {}).await;
        });
    }
    let fast = fast::FastUnpack::new(&server.store.root, server.ctl.fast_unpack_initial());
    server.ctl.set_fast_unpack(fast.clone());
    {
        let (a, b) = (fast.clone(), fast.clone());
        server.ctl.add_memory_user(
            Box::new(move || a.idle_for()),
            Box::new(move || {
                b.evict_all();
            }),
        );
    }
    let dirs = Arc::new(quick_cache::sync::Cache::new(1 << 16));
    {
        let d = dirs.clone();
        server.ctl.add_memory_user(Box::new(|| std::time::Duration::MAX), Box::new(move || d.clear()));
    }
    let fs = KrakenFs {
        store: server.store.clone(),
        stats,
        dirs,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        write_locks: (0..64).map(|_| tokio::sync::Mutex::new(())).collect(),
        activity: server.activity.clone(),
        fh_gen,
        ctl: server.ctl.clone(),
        fast,
    };
    let mut listener = NFSTcpListener::bind(&format!("127.0.0.1:{port}"), fs).await?;
    if let Some(name) = arg("--export-name") {
        listener.with_export_name(&name);
    }
    let export = arg("--export-name").map(|n| format!("/{}", n.trim_matches('/'))).unwrap_or_else(|| "/".into());
    server.start_services(true);
    eprintln!("kraken-nfs: serving {} read-write on 127.0.0.1:{port} ({})", server.store_path, server.describe());
    eprintln!("mount: mount_nfs -o vers=3,tcp,port={port},mountport={port},locallocks,rsize=1048576,wsize=1048576,readahead=64,rdirplus,soft '127.0.0.1:{export}' <dir>");
    listener.handle_forever().await?;
    Ok(())
}

/// `--frontend kfs | macfuse`: the store mounted through a FUSE-protocol kernel extension.
async fn serve_kfs(args: &[String], frontend: kfs::Frontend) -> anyhow::Result<()> {
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let mountpoint = std::path::PathBuf::from(arg("--mountpoint").ok_or_else(|| anyhow::anyhow!("--frontend kfs/macfuse needs --mountpoint DIR"))?);
    std::fs::create_dir_all(&mountpoint).map_err(|e| anyhow::anyhow!("mountpoint {}: {e}", mountpoint.display()))?;
    // unmount(2) and the mount table use the resolved path (/tmp → /private/tmp).
    let mountpoint = mountpoint.canonicalize()?;
    let volname = arg("--volname").or_else(|| arg("--export-name")).unwrap_or_else(|| "Kraken".into());
    let mut opts = kfs::Options::new(frontend, mountpoint.clone(), volname)?;
    if matches!(frontend, kfs::Frontend::Kfs) {
        // The built-in kext features plus disk.toml `kext_features` (switched on only after they
        // passed their tests on this Mac); KRAKENFS_NO_KEXT_FEATURES=1: none (A/B baselines).
        let cfg = arg("--config").and_then(|p| kraken_core::disk::DiskConfig::load(std::path::Path::new(&p)).ok()).map(|c| c.kext_features).unwrap_or_default();
        let features = if std::env::var_os("KRAKENFS_NO_KEXT_FEATURES").is_some() { vec![] } else { kraken_core::disk::effective_kext_features(&cfg) };
        opts.features = kfs::kext_feature_options(&features);
        if !opts.features.is_empty() {
            eprintln!("kraken-nfs: kext features: {}", opts.features.join(","));
        }
    }
    // Signals from here on stop cleanly — also while the store opens: killed there, the next open
    // would repair the metadata database first.
    let mut sig = signals()?;
    let t_open = std::time::Instant::now();
    let server = setup(args, 0, false, Some(mountpoint.clone()))?;
    eprintln!("kraken-nfs: store opened in {:.1} s", t_open.elapsed().as_secs_f64());
    let stop_requested = tokio::select! {
        biased;
        _ = sig.term.recv() => true,
        _ = sig.int.recv() => true,
        _ = std::future::ready(()) => false,
    };
    if stop_requested {
        eprintln!("kraken-nfs: stop requested while the store opened: closing it");
        let code = if server.store.poisoned() { kraken_core::disk::EXIT_STORE_REOPEN } else { 0 };
        shutdown(server.ctl.clone(), code, || {}).await;
    }
    // Extended attributes written while the disk was served over NFS or macFUSE live in `._`
    // companion files; the kernel front-end serves them natively, so fold them in before mounting
    // — only when such a front-end ran since the last pass (store/appledouble.rs).
    let clean = server.store.root.join(kraken_core::store::APPLEDOUBLE_CLEAN);
    if !clean.exists() {
        let store = server.store.clone();
        let t0 = std::time::Instant::now();
        match tokio::task::spawn_blocking(move || store.absorb_appledouble(false)).await? {
            Ok(st) => {
                eprintln!("kraken-nfs: AppleDouble absorption: {st:?} in {:.1} s", t0.elapsed().as_secs_f64());
                if matches!(frontend, kfs::Frontend::Kfs) {
                    let _ = std::fs::File::create(&clean);
                }
            }
            Err(e) => eprintln!("kraken-nfs: AppleDouble absorption failed (attributes stay in ._ files): {e:#}"),
        }
    }
    if !matches!(frontend, kfs::Frontend::Kfs) {
        let _ = std::fs::remove_file(&clean); // macFUSE: the kernel keeps attributes in `._` files
    }
    let prefetch = kfs::prefetch::Prefetcher::new(server.store.clone(), kfs::prefetch::PrefetchConfig::from_env(opts.iosize));
    prefetch.watch_memory_pressure();
    {
        let (a, b) = (prefetch.clone(), prefetch.clone());
        server.ctl.add_memory_user(Box::new(move || a.idle_for()), Box::new(move || b.release()));
    }
    let ctl = server.ctl.clone();
    let core = Arc::new(kfs::core::KfsCore::new(server.store.clone(), server.activity.clone(), prefetch, opts.blksize(), Box::new(move || ctl.note_unlink())));
    core.set_iosize(opts.iosize);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let t_mount = std::time::Instant::now();
    let mounting = tokio::task::spawn_blocking({
        let (core, opts) = (core.clone(), opts.clone());
        move || kfs::mount(core, &opts, done_tx)
    });
    tokio::pin!(mounting);
    // A stop request while mounting waits for the attempt (bounded by its own timeouts) and
    // then unmounts: exiting now could leave a mount without its daemon.
    let (mounted, stop_early) = tokio::select! {
        r = &mut mounting => (r?, false),
        _ = sig.term.recv() => ((&mut mounting).await?, true),
        _ = sig.int.recv() => ((&mut mounting).await?, true),
    };
    let stop_code = if server.store.poisoned() { kraken_core::disk::EXIT_STORE_REOPEN } else { 0 };
    let mounted = match mounted {
        Ok(m) if stop_early => shutdown(server.ctl.clone(), stop_code, move || m.stop()).await,
        Ok(m) => m,
        Err(e) => {
            eprintln!("kraken-nfs: {e:#}");
            // The store was opened: close it cleanly (checkpoint) before failing.
            let code = if server.store.poisoned() {
                kraken_core::disk::EXIT_STORE_REOPEN
            } else if stop_early {
                0
            } else {
                1
            };
            shutdown(server.ctl.clone(), code, || {}).await;
        }
    };
    let mount_secs = t_mount.elapsed().as_secs_f64();
    server.start_services(false);
    eprintln!("kraken-nfs: serving {} read-write at {} via {:?} ({}; {}; mounted in {mount_secs:.1} s)", server.store_path, mountpoint.display(), frontend, mounted.negotiated, server.describe());
    if std::env::var("KRAKEN_TRACE").is_ok() {
        let core = mounted.core.clone();
        tokio::spawn(async move {
            let mut last = String::new();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let d = core.describe();
                if d != last {
                    eprintln!("{d}");
                    last = d;
                }
            }
        });
    }
    let code = wait_for_stop(server.ctl.clone(), &mut sig, async {
        let _ = done_rx.await;
        eprintln!("kraken-nfs: the volume was unmounted");
    }).await;
    shutdown(server.ctl.clone(), code, move || mounted.stop()).await
}

/// Answers control requests: one JSON request line, one JSON reply. `usage`: space-map queries
/// (the map is kept in memory and rebuilt when the store changed and the copy is older than
/// 120 s — a copy in progress does not trigger a rebuild per query). `set_option`: live options
/// (`{"cmd":"set_option","name":"jpeg_xl","value":true}` or `"fast_unpack"`). `fast_evict` /
/// `fast_unpack`: manage the NFS local unpack cache. `absorb_appledouble`: AppleDouble absorption;
/// with `nfs_clients` (the volume is served over NFS, whose macOS client reads extended attributes
/// from `._` files only) only as a dry run or with `"force": true`.
async fn control_loop(listener: tokio::net::UnixListener, store: Arc<Store>, ctl: Arc<auto::Ctl>, nfs_clients: bool) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    const MAX_CTL_LINE: u64 = 64 << 10;
    let cache: Arc<std::sync::Mutex<Option<Arc<kraken_core::store::UsageMap>>>> = Arc::new(std::sync::Mutex::new(None));
    let build_lock: Arc<std::sync::Mutex<()>> = Arc::new(std::sync::Mutex::new(()));
    // Cap concurrent JPEG XL estimate tasks so repeated requests cannot spawn unbounded thread pools.
    let jxl_sem = Arc::new(tokio::sync::Semaphore::new(2));
    {
        // The Disk Map's usage map (~100 bytes an object) goes with the other caches when idle.
        let c = cache.clone();
        ctl.add_memory_user(
            Box::new(|| std::time::Duration::MAX),
            Box::new(move || *c.lock().unwrap_or_else(|e| e.into_inner()) = None),
        );
    }
    loop {
        let Ok((conn, _)) = listener.accept().await else { continue };
        let (store, cache, build_lock, jxl_sem, ctl) =
            (store.clone(), cache.clone(), build_lock.clone(), jxl_sem.clone(), ctl.clone());
        tokio::spawn(async move {
            let (rd, mut wr) = conn.into_split();
            let mut line = String::new();
            let read_res = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                BufReader::new(rd.take(MAX_CTL_LINE + 1)).read_line(&mut line),
            )
            .await;
            let Ok(Ok(n)) = read_res else { return };
            if n == 0 || line.len() as u64 > MAX_CTL_LINE {
                let _ = wr.write_all(b"{\"error\":\"request too large or empty\"}\n").await;
                let _ = wr.shutdown().await;
                return;
            }
            let parsed: serde_json::Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(e) => {
                    let msg = serde_json::json!({"error": format!("invalid JSON: {e}")});
                    let _ = wr.write_all(format!("{msg}\n").as_bytes()).await;
                    let _ = wr.shutdown().await;
                    return;
                }
            };
            let stream_progress = parsed["cmd"] == "usage" && parsed["progress"].as_bool().unwrap_or(false);
            let jxl_permit = if parsed["cmd"] == kraken_core::disk::JXL_ESTIMATE_CMD {
                match jxl_sem.acquire_owned().await {
                    Ok(p) => Some(p),
                    Err(_) => return,
                }
            } else {
                None
            };
            // Per-request progress slot so clients hitting cache or waiting never observe another
            // build's stale progress frames.
            let req_progress: Arc<std::sync::Mutex<Option<(String, u8)>>> = Arc::new(std::sync::Mutex::new(None));
            let progress_for_build = req_progress.clone();
            let mut task = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
                let _jxl_permit = jxl_permit;
                let v = parsed;
                if v["cmd"] == "set_option" {
                    return ctl.set_option(v["name"].as_str().unwrap_or(""), &v["value"]);
                }
                if v["cmd"] == "fast_evict" {
                    let Some(fast) = ctl.fast_unpack() else {
                        return Ok(serde_json::json!({"ok": true, "evicted_files": 0, "evicted_bytes": 0}));
                    };
                    let (files, bytes) = fast.evict_all();
                    return Ok(serde_json::json!({
                        "ok": true,
                        "evicted_files": files,
                        "evicted_bytes": bytes,
                        "fast_unpack": fast.stats().to_json(),
                    }));
                }
                if v["cmd"] == "fast_unpack" {
                    let Some(fast) = ctl.fast_unpack() else {
                        anyhow::bail!("fast_unpack is only available on the NFS front-end");
                    };
                    let ino = if let Some(ino) = v["ino"].as_u64() {
                        ino
                    } else if let Some(path) = v["path"].as_str() {
                        store.lookup(path)?.ok_or_else(|| anyhow::anyhow!("path not found: {path}"))?
                    } else {
                        anyhow::bail!("fast_unpack requires integer \"ino\" or string \"path\"");
                    };
                    let unpacked = fast.unpack_now(ino, &store)?;
                    return Ok(serde_json::json!({
                        "ok": true,
                        "ino": ino,
                        "unpacked": unpacked,
                        "fast_unpack": fast.stats().to_json(),
                    }));
                }
                // Kernel front-end request counters; `"reset": true` zeroes them afterwards.
                if v["cmd"] == "kfs_stats" {
                    let r = kfs::request_stats_json();
                    if v["reset"].as_bool().unwrap_or(false) {
                        fuser::stats::reset();
                    }
                    return Ok(r);
                }
                if v["cmd"] == kraken_core::disk::JXL_ESTIMATE_CMD {
                    let pool = rayon::ThreadPoolBuilder::new().num_threads(4).thread_name(|i| format!("kraken-jxlest-{i}")).build()?;
                    let e = store.jpeg_xl_estimate(24, &pool)?;
                    eprintln!("kraken-nfs: JPEG XL estimate: {} photos, {} converted, {} pending; sample {} ({} → {} bytes); on would free ~{} bytes, off would cost {} bytes; {:.1}s",
                        e.jpeg_files, e.converted_files, e.pending_files, e.sampled_files, e.sampled_stored_bytes, e.sampled_jxl_bytes, e.est_saving_bytes, e.converted_saved_bytes, e.secs);
                    return Ok(serde_json::to_value(e)?);
                }
                if v["cmd"] == kraken_core::disk::ABSORB_CMD {
                    let (dry_run, force) = (v["dry_run"].as_bool().unwrap_or(false), v["force"].as_bool().unwrap_or(false));
                    anyhow::ensure!(dry_run || force || !nfs_clients, "the volume is served over NFS: its macOS client reads extended attributes from ._ files only and would lose sight of absorbed ones (use the kext front-end, --dry-run, or --force)");
                    let r = store.absorb_appledouble(dry_run)?;
                    eprintln!("kraken-nfs: AppleDouble absorption{}: {} of {} absorbed, {} attribute(s) added, {} left, {:.1}s", if dry_run { " (dry run)" } else { "" }, r.absorbed, r.candidates, r.xattrs_added, r.left(), r.secs);
                    return Ok(serde_json::to_value(r)?);
                }
                let req: kraken_core::disk::UsageRequest = serde_json::from_value(v)?;
                anyhow::ensure!(req.cmd == "usage", "unknown command {}", req.cmd);
                let started = std::time::Instant::now();
                let fresh = |m: &Arc<kraken_core::store::UsageMap>| {
                    if req.refresh {
                        m.built_at >= started
                    } else {
                        m.epoch == store.epoch() || m.built_at.elapsed() < std::time::Duration::from_secs(120)
                    }
                };
                // IMPORTANT: drop the `cache` MutexGuard BEFORE entering `match` (a guard in a
                // `match` scrutinee lives for the whole match block and would self-deadlock!).
                let cached = { cache.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(fresh) };
                let map = match cached {
                    Some(m) => m,
                    None => {
                        let _g = build_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let cached2 = { cache.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(fresh) };
                        match cached2 {
                            Some(m) => m,
                            None => {
                                struct ClearProgress(Arc<std::sync::Mutex<Option<(String, u8)>>>);
                                impl Drop for ClearProgress {
                                    fn drop(&mut self) {
                                        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                    }
                                }
                                let _clear = ClearProgress(progress_for_build.clone());
                                let m = Arc::new(store.usage_map_progress(|stage, pct| {
                                    *progress_for_build.lock().unwrap_or_else(|e| e.into_inner()) = Some((stage.to_string(), pct));
                                })?);
                                *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(m.clone());
                                m
                            }
                        }
                    }
                };
                kraken_core::disk::answer_usage(&store, &map, &req)
            });
            let reply = if stream_progress {
                let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
                let mut last_sent: Option<(String, u8)> = None;
                let mut client_gone = false;
                let mut result = None;
                loop {
                    tokio::select! {
                        r = &mut task => {
                            result = Some(r);
                            break;
                        }
                        _ = tick.tick() => {
                            let cur = { req_progress.lock().unwrap_or_else(|e| e.into_inner()).clone() };
                            if let Some(p) = cur {
                                if last_sent.as_ref() != Some(&p) {
                                    let msg = serde_json::json!({"progress": p.1, "stage": p.0});
                                    if wr.write_all(format!("{msg}\n").as_bytes()).await.is_err() {
                                        client_gone = true;
                                        break;
                                    }
                                    last_sent = Some(p);
                                }
                            }
                        }
                    }
                }
                if client_gone {
                    return;
                }
                result.unwrap()
            } else {
                task.await
            };
            let v = match reply {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => serde_json::json!({"error": format!("{e:#}")}),
                Err(e) => serde_json::json!({"error": e.to_string()}),
            };
            let _ = wr.write_all(format!("{v}\n").as_bytes()).await;
            let _ = wr.shutdown().await;
        });
    }
}
