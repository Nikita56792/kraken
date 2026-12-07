//! `KfsCore` and the prefetcher against a temporary store (no mount needed).

use super::adapter::Pool;
use super::core::*;
use super::prefetch::{PrefetchConfig, Prefetcher};
use crate::auto::Activity;
use kraken_core::codec::Codec;
use kraken_core::meta::{Kind, ROOT_INO};
use kraken_core::profile::Profile;
use kraken_core::store::{SealConfig, Store};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

struct T {
    dir: PathBuf,
    core: Option<Arc<KfsCore>>,
    unlinks: Arc<AtomicU64>,
}

impl T {
    fn c(&self) -> &KfsCore {
        self.core.as_ref().unwrap()
    }
    fn store(&self) -> &Arc<Store> {
        &self.c().store
    }
    fn seal(&self) {
        let r = self.store().seal_pass(&SealConfig { seal_after: Duration::ZERO, ..Default::default() }).unwrap();
        assert!(r.failed.is_empty(), "{:?}", r.failed);
    }
    /// A fresh `KfsCore` over the same store (a restart of the front-end).
    fn restart(&mut self) {
        let old = self.core.take().unwrap();
        let (store, pf) = (old.store.clone(), old.prefetch.cfg);
        drop(old);
        self.core = Some(Arc::new(core(store, pf, self.unlinks.clone())));
    }
}

impl Drop for T {
    fn drop(&mut self) {
        self.core.take();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn core(store: Arc<Store>, pf: PrefetchConfig, unlinks: Arc<AtomicU64>) -> KfsCore {
    let prefetch = Prefetcher::new(store.clone(), pf);
    KfsCore::new(store, Arc::new(Activity::new()), prefetch, 1 << 20, Box::new(move || {
        unlinks.fetch_add(1, Relaxed);
    }))
}

fn setup_with(name: &str, pf: PrefetchConfig) -> T {
    let dir = std::env::temp_dir().join(format!("kraken-kfs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(3);
    s.cache_bytes = 32 << 20;
    s.threads = 4;
    let store = Arc::new(Store::create(&dir, s).unwrap());
    let unlinks = Arc::new(AtomicU64::new(0));
    T { dir, core: Some(Arc::new(core(store, pf, unlinks.clone()))), unlinks }
}

fn setup(name: &str) -> T {
    setup_with(name, PrefetchConfig { block: 1 << 20, ahead: 8 << 20, budget: 64 << 20 })
}

fn text_like(len: usize, seed: u64) -> Vec<u8> {
    let words = [&b"alpha "[..], b"beta ", b"gamma\n", b"delta ", b"{\"k\": 1} ", b"return x;\n", b"0123456789 "];
    let mut s = seed | 1;
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        out.extend_from_slice(words[(s % words.len() as u64) as usize]);
    }
    out.truncate(len);
    out
}

fn rng(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

/// Creates `name` in `dir` with `data` (released again); returns its inode.
fn put(c: &KfsCore, dir: u64, name: &[u8], data: &[u8]) -> u64 {
    let (ino, _, _) = c.create(dir, name, 0o644, libc::O_RDWR).unwrap();
    for (i, chunk) in data.chunks(4 << 20).enumerate() {
        assert_eq!(c.write(ino, (i * (4 << 20)) as u64, chunk).unwrap() as usize, chunk.len());
    }
    c.release(ino, libc::O_RDWR);
    ino
}

fn read_all(c: &KfsCore, ino: u64, req: u32) -> Vec<u8> {
    let mut out = vec![];
    loop {
        let d = c.read(ino, out.len() as u64, req).unwrap();
        if d.is_empty() {
            return out;
        }
        out.extend_from_slice(&d);
    }
}

fn names(c: &KfsCore, dir: u64) -> Vec<String> {
    let fh = c.opendir(dir).unwrap();
    let (_, l, _) = c.dir_stream(dir, fh, 0).unwrap();
    c.releasedir(fh);
    l.iter().map(|e| String::from_utf8_lossy(&e.name).into_owned()).collect()
}

/// The kext shares one directory handle among all openers of a directory (Finder, Spotlight,
/// `ls`): every pass from offset 0 sees the current contents, and interleaved passes each
/// continue their own snapshot through the cookies they were given.
#[test]
fn shared_directory_handle_passes() {
    let t = setup("dirreuse");
    let c = t.c();
    for k in 0..5 {
        c.create(ROOT_INO, format!("f{k}").as_bytes(), 0o644, 0).unwrap();
    }
    let fh = c.opendir(ROOT_INO).unwrap();
    // pass A reads ".", "..", f0 and stops; its next cookie points after index 2
    let (ga, la, start) = c.dir_stream(ROOT_INO, fh, 0).unwrap();
    assert_eq!(start, 0);
    let cookie_a = dir_cookie(ga, 2);
    // meanwhile the directory changes and pass B starts on the same handle
    c.create(ROOT_INO, b"late.txt", 0o644, 0).unwrap();
    c.unlink(ROOT_INO, b"f1").unwrap();
    let (gb, lb, _) = c.dir_stream(ROOT_INO, fh, 0).unwrap();
    assert_ne!(ga, gb);
    let names = |l: &[DirEnt]| l.iter().map(|e| String::from_utf8_lossy(&e.name).into_owned()).collect::<Vec<_>>();
    assert!(names(&lb).contains(&"late.txt".to_string()) && !names(&lb).contains(&"f1".to_string()), "a new pass sees the change");
    // pass A continues from ITS snapshot: no entry skipped or repeated
    let (ga2, la2, start2) = c.dir_stream(ROOT_INO, fh, cookie_a).unwrap();
    assert_eq!((ga2, start2), (ga, 3));
    assert!(Arc::ptr_eq(&la, &la2));
    let mut seen = names(&la[..3]);
    seen.extend(names(&la2[start2..]));
    assert_eq!(seen, names(&la), "pass A lists its snapshot exactly once");
    // pass B continues its own snapshot too
    let (gb2, lb2, _) = c.dir_stream(ROOT_INO, fh, dir_cookie(gb, 1)).unwrap();
    assert!(gb2 == gb && Arc::ptr_eq(&lb, &lb2));
    // an evicted snapshot: a fresh listing at the same index, not an error
    for _ in 0..20 {
        c.dir_stream(ROOT_INO, fh, 0).unwrap();
    }
    let (g3, _, start3) = c.dir_stream(ROOT_INO, fh, cookie_a).unwrap();
    assert!(g3 != ga && start3 == 3);
    c.releasedir(fh);
}

#[test]
fn namespace_basics() {
    let t = setup("ns");
    let c = t.c();
    let (d, di) = c.mkdir(ROOT_INO, b"Docs", 0o755).unwrap();
    assert_eq!(di.kind, Kind::Dir);
    assert_eq!(c.mkdir(ROOT_INO, b"docs", 0o755), Err(libc::EEXIST), "names are case-insensitive");
    let f = put(c, d, b"a.txt", b"hello world");
    assert_eq!(c.lookup(d, b"A.TXT").unwrap().0, f);
    assert_eq!(c.lookup(ROOT_INO, b"docs").unwrap().0, d);
    assert_eq!(c.lookup(d, b"..").unwrap().0, ROOT_INO);
    assert_eq!(c.lookup(d, b".").unwrap().0, d);
    assert_eq!(c.lookup(d, b"missing"), Err(libc::ENOENT));
    assert_eq!(&*c.read(f, 0, 100).unwrap(), b"hello world");
    assert_eq!(&*c.read(f, 6, 3).unwrap(), b"wor");
    assert!(c.read(f, 50, 10).unwrap().is_empty());
    let a = c.attr(f, &c.getattr(f).unwrap());
    assert_eq!((a.size, a.blocks, a.perm, a.nlink, a.kind), (11, 1, 0o644, 1, fuser::FileType::RegularFile));
    assert_eq!(a.uid, unsafe { libc::getuid() });

    // AppleDouble companions are reachable by name but not listed.
    put(c, d, b"._a.txt", b"\x00\x05\x16\x07");
    assert!(c.lookup(d, b"._a.txt").is_ok());
    assert_eq!(names(c, d), [".", "..", "a.txt"]);

    // Symlinks, hard links.
    let (s, _) = c.symlink(d, b"link", b"a.txt").unwrap();
    assert_eq!(c.readlink(s).unwrap(), b"a.txt");
    assert_eq!(c.readlink(f), Err(libc::EINVAL));
    assert_eq!(c.getattr(s).unwrap().mode & 0o777, 0o755);
    assert_eq!(c.link(f, ROOT_INO, b"hard").unwrap().nlink, 2);
    assert_eq!(c.link(d, ROOT_INO, b"dirlink"), Err(libc::EISDIR));
    c.unlink(ROOT_INO, b"hard").unwrap();
    assert_eq!(c.getattr(f).unwrap().nlink, 1);
    assert!(t.unlinks.load(Relaxed) >= 1, "unlinks wake the compactor");

    // mknod: regular files only.
    let (m, mi) = c.mknod(d, b"node", libc::S_IFREG as u32 | 0o600).unwrap();
    assert_eq!((mi.kind, mi.mode & 0o777), (Kind::File, 0o600));
    assert_eq!(c.mknod(d, b"node", libc::S_IFREG as u32 | 0o600), Err(libc::EEXIST));
    assert_eq!(c.mknod(d, b"fifo", libc::S_IFIFO as u32 | 0o600), Err(libc::EPERM));
    assert_eq!(c.mknod(d, b"sock", libc::S_IFSOCK as u32 | 0o600), Err(libc::EPERM));
    c.unlink(d, b"node").unwrap();
    assert_eq!(c.getattr(m), Err(libc::ENOENT));

    // create: O_EXCL, O_TRUNC.
    assert_eq!(c.create(d, b"a.txt", 0o644, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL).err(), Some(libc::EEXIST));
    let (f2, i2, fh) = c.create(d, b"a.txt", 0o644, libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC).unwrap();
    assert_eq!((f2, i2.size), (f, 0));
    c.release(f2, libc::O_RDWR);
    assert!(fh > 0);

    // rmdir.
    assert_eq!(c.rmdir(ROOT_INO, b"docs"), Err(libc::ENOTEMPTY));
    for n in [&b"a.txt"[..], b"link"] {
        c.unlink(d, n).unwrap();
    }
    c.rmdir(ROOT_INO, b"Docs").unwrap(); // the AppleDouble companion goes with it
    assert_eq!(c.lookup(ROOT_INO, b"Docs"), Err(libc::ENOENT));
    let plain = put(c, ROOT_INO, b"plain", b"p");
    assert_eq!(c.opendir(plain), Err(libc::ENOTDIR));
    assert_eq!(c.open(ROOT_INO), Err(libc::EISDIR));

    let s = c.statfs().unwrap();
    assert!(s.blocks >= s.bfree && s.bfree > 0 && s.frsize == 4096 && s.bsize == 1 << 20 && s.namelen == 255, "{s:?}");
    c.set_iosize(8 << 20);
    assert_eq!(c.statfs().unwrap().bsize, 8 << 20, "f_iosize follows the mount's iosize");
    let (bk, cr) = c.getxtimes(plain).unwrap();
    assert_eq!(bk, std::time::UNIX_EPOCH);
    assert!(cr > std::time::UNIX_EPOCH);
}

#[test]
fn setattr_and_access() {
    let t = setup("attr");
    let c = t.c();
    let f = put(c, ROOT_INO, b"f", &text_like(10_000, 1));
    let i = c.setattr(f, Changes { size: Some(100), ..Default::default() }).unwrap();
    assert_eq!(i.size, 100);
    assert_eq!(read_all(c, f, 4096), text_like(10_000, 1)[..100]);
    let i = c.setattr(f, Changes { size: Some(5000), ..Default::default() }).unwrap();
    assert_eq!(i.size, 5000);
    let back = read_all(c, f, 4096);
    assert_eq!(&back[..100], &text_like(10_000, 1)[..100]);
    assert!(back[100..].iter().all(|b| *b == 0), "extension reads as zeros");
    let i = c.setattr(f, Changes { mode: Some(0o600), uid: Some(501), gid: Some(20), mtime_ns: Some(1_000_000_123), atime_ns: Some(2_000_000_456), flags: Some(libc::UF_HIDDEN), ..Default::default() }).unwrap();
    let a = c.attr(f, &i);
    assert_eq!((a.perm, a.uid, a.gid, a.flags), (0o600, 501, 20, libc::UF_HIDDEN));
    assert_eq!(a.mtime, to_time(1_000_000_123));
    assert_eq!(a.atime, to_time(2_000_000_456));
    assert_eq!(from_time(to_time(-1_500_000_000)), -1_500_000_000, "pre-1970 times survive");
    // Creation time (setattrlist / `cp -p` / ditto) is kept; chgtime / bkuptime alone change nothing.
    let i = c.setattr(f, Changes { crtime_ns: Some(900_000_000_007), ..Default::default() }).unwrap();
    assert_eq!(c.attr(f, &i).crtime, to_time(900_000_000_007));
    assert_eq!(c.getxtimes(f).unwrap().1, to_time(900_000_000_007));
    assert_eq!(c.setattr(f, Changes::default()).unwrap(), i);
    assert_eq!(c.setattr(ROOT_INO, Changes { size: Some(0), ..Default::default() }), Err(libc::EISDIR));

    // access(2): owner 6, group 4, other 0 (uid 501 / gid 20 own it).
    c.setattr(f, Changes { mode: Some(0o640), ..Default::default() }).unwrap();
    assert_eq!(c.access(f, libc::R_OK | libc::W_OK, 501, 20), Ok(()));
    assert_eq!(c.access(f, libc::X_OK, 501, 20), Err(libc::EACCES));
    assert_eq!(c.access(f, libc::R_OK, 777, 20), Ok(()));
    assert_eq!(c.access(f, libc::W_OK, 777, 20), Err(libc::EACCES));
    assert_eq!(c.access(f, libc::R_OK, 777, 777), Err(libc::EACCES));
    assert_eq!(c.access(f, libc::F_OK, 777, 777), Ok(()));
    assert_eq!(c.access(f, libc::R_OK | libc::W_OK, 0, 0), Ok(()));
    assert_eq!(c.access(f, libc::X_OK, 0, 0), Err(libc::EACCES), "root cannot execute a file without x bits");
    assert_eq!(c.access(ROOT_INO, libc::X_OK, 0, 0), Ok(()));
}

#[test]
fn renames() {
    let t = setup("rename");
    let c = t.c();
    let a = put(c, ROOT_INO, b"a", b"A");
    let b = put(c, ROOT_INO, b"b", b"B");
    let (d, _) = c.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    c.rename(ROOT_INO, b"a", d, b"a2", 0).unwrap();
    assert_eq!(c.lookup(d, b"a2").unwrap().0, a);
    // Replacing rename frees the old target.
    let before = t.unlinks.load(Relaxed);
    c.rename(d, b"a2", ROOT_INO, b"b", 0).unwrap();
    assert_eq!(c.lookup(ROOT_INO, b"b").unwrap().0, a);
    assert_eq!(c.getattr(b), Err(libc::ENOENT));
    assert!(t.unlinks.load(Relaxed) > before);
    // Case-only rename changes the stored spelling.
    c.rename(ROOT_INO, b"b", ROOT_INO, b"B", 0).unwrap();
    assert!(names(c, ROOT_INO).contains(&"B".to_string()));
    assert!(!names(c, ROOT_INO).contains(&"b".to_string()));
    // renamex_np flags.
    let x = put(c, ROOT_INO, b"x", b"X");
    assert_eq!(c.rename(ROOT_INO, b"x", ROOT_INO, b"B", RENAME_EXCL), Err(libc::EEXIST));
    assert_eq!(c.rename(ROOT_INO, b"x", ROOT_INO, b"b", RENAME_EXCL), Err(libc::EEXIST), "case-insensitive destination");
    c.rename(ROOT_INO, b"x", ROOT_INO, b"X", RENAME_EXCL).unwrap(); // itself, other spelling
    c.rename(ROOT_INO, b"X", ROOT_INO, b"y", RENAME_EXCL).unwrap();
    assert_eq!(c.lookup(ROOT_INO, b"y").unwrap().0, x);
    // RENAME_SWAP: the names exchange their files atomically.
    let bb = c.lookup(ROOT_INO, b"B").unwrap().0;
    c.rename(ROOT_INO, b"y", ROOT_INO, b"B", RENAME_SWAP).unwrap();
    assert_eq!((c.lookup(ROOT_INO, b"y").unwrap().0, c.lookup(ROOT_INO, b"B").unwrap().0), (bb, x));
    assert_eq!(c.rename(ROOT_INO, b"y", ROOT_INO, b"absent", RENAME_SWAP), Err(libc::ENOENT));
    assert_eq!(c.rename(ROOT_INO, b"y", ROOT_INO, b"B", RENAME_SWAP | RENAME_EXCL), Err(libc::EINVAL));
    assert_eq!(c.rename(ROOT_INO, b"y", ROOT_INO, b"B", 0x10), Err(libc::EINVAL));
    assert_eq!(c.rename(ROOT_INO, b"nope", ROOT_INO, b"z", 0), Err(libc::ENOENT));
    // Directory into itself; non-empty directory target.
    let (e, _) = c.mkdir(d, b"e", 0o755).unwrap();
    assert_eq!(c.rename(ROOT_INO, b"d", e, b"loop", 0), Err(libc::EINVAL));
    put(c, e, b"inner", b"1");
    let (_f, _) = c.mkdir(ROOT_INO, b"f", 0o755).unwrap();
    assert_eq!(c.rename(ROOT_INO, b"f", d, b"e", 0), Err(libc::ENOTEMPTY));
    // The orphan directory's name is reserved.
    assert_eq!(c.rename(ROOT_INO, b"y", ROOT_INO, ORPHANS, 0), Err(libc::EPERM));
    assert_eq!(c.mkdir(ROOT_INO, b".KRAKEN-KFS-ORPHANS", 0o755), Err(libc::EPERM));
}

#[test]
fn xattrs() {
    let t = setup("xattr");
    let c = t.c();
    let f = put(c, ROOT_INO, b"f", b"data");
    let q = b"com.apple.quarantine";
    assert_eq!(c.getxattr(f, q, 0, 0), Err(libc::ENOATTR));
    assert_eq!(c.listxattr(f, 0), Ok(Xattr::Size(0)));
    c.setxattr(f, q, b"0081;5f000000;Safari;", 0, 0).unwrap();
    assert_eq!(c.getxattr(f, q, 0, 0), Ok(Xattr::Size(21)));
    assert_eq!(c.getxattr(f, q, 64, 0), Ok(Xattr::Data(b"0081;5f000000;Safari;".to_vec())));
    assert_eq!(c.getxattr(f, q, 4, 0), Err(libc::ERANGE));
    assert_eq!(c.setxattr(f, q, b"x", XATTR_CREATE, 0), Err(libc::EEXIST));
    assert_eq!(c.setxattr(f, b"user.new", b"x", XATTR_REPLACE, 0), Err(libc::ENOATTR));
    assert_eq!(c.setxattr(f, b"user.new", b"x", XATTR_REPLACE | XATTR_CREATE, 0), Err(libc::EINVAL));
    c.setxattr(f, b"user.new", b"1", XATTR_CREATE, 0).unwrap();
    c.setxattr(f, b"user.new", b"22", XATTR_REPLACE, 0).unwrap();
    assert_eq!(c.getxattr(f, b"user.new", 10, 0), Ok(Xattr::Data(b"22".to_vec())));
    let tags = b"com.apple.metadata:_kMDItemUserTags";
    c.setxattr(f, tags, b"bplist00\xa1\x01URed\n6", 0, 0).unwrap();
    let mut want = vec![];
    for n in [&q[..], tags, b"user.new"] {
        want.extend_from_slice(n);
        want.push(0);
    }
    assert_eq!(c.listxattr(f, 0), Ok(Xattr::Size(want.len() as u32)));
    let Ok(Xattr::Data(mut list)) = c.listxattr(f, 4096) else { panic!() };
    let sorted = |v: &mut Vec<u8>| {
        let mut parts: Vec<Vec<u8>> = v.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| p.to_vec()).collect();
        parts.sort();
        parts
    };
    assert_eq!(sorted(&mut list), sorted(&mut want));
    assert_eq!(c.listxattr(f, 3), Err(libc::ERANGE));
    c.removexattr(f, b"user.new").unwrap();
    assert_eq!(c.removexattr(f, b"user.new"), Err(libc::ENOATTR));
    assert_eq!(c.getxattr(f, b"user.new", 10, 0), Err(libc::ENOATTR));
    assert_eq!(c.setxattr(f, &[b'n'; 128], b"x", 0, 0), Err(libc::ENAMETOOLONG));
    assert_eq!(c.setxattr(f, b"", b"x", 0, 0), Err(libc::EINVAL));
    // Directories and symlinks carry xattrs too.
    c.setxattr(ROOT_INO, b"com.apple.FinderInfo", &[0u8; 32], 0, 0).unwrap();
    assert_eq!(c.getxattr(ROOT_INO, b"com.apple.FinderInfo", 0, 0), Ok(Xattr::Size(32)));

    // Resource fork: written and read in chunks at positions, as the kernel's shadow files do.
    let rf = RESOURCE_FORK.as_bytes();
    let fork = text_like(300_000, 7);
    for (i, chunk) in fork.chunks(65536).enumerate() {
        c.setxattr(f, rf, chunk, 0, (i * 65536) as u32).unwrap();
    }
    assert_eq!(c.getxattr(f, rf, 0, 0), Ok(Xattr::Size(fork.len() as u32)));
    let mut back = vec![];
    while back.len() < fork.len() {
        let Ok(Xattr::Data(d)) = c.getxattr(f, rf, 65536, back.len() as u32) else { panic!() };
        assert!(!d.is_empty());
        back.extend_from_slice(&d);
    }
    assert_eq!(back, fork);
    assert_eq!(c.getxattr(f, rf, 0, 250_000), Ok(Xattr::Size(50_000)), "size probe at a position");
    assert_eq!(c.getxattr(f, rf, 100, fork.len() as u32 + 5), Ok(Xattr::Data(vec![])));
    // Position 0 replaces the whole fork; a position on another name is invalid.
    c.setxattr(f, rf, b"small", 0, 0).unwrap();
    assert_eq!(c.getxattr(f, rf, 100, 0), Ok(Xattr::Data(b"small".to_vec())));
    assert_eq!(c.setxattr(f, q, b"x", 0, 5), Err(libc::EINVAL));
    assert_eq!(c.getxattr(f, q, 100, 5), Err(libc::EINVAL));
    // Writing past the end leaves a zero gap.
    c.setxattr(f, rf, b"end", 0, 10).unwrap();
    assert_eq!(c.getxattr(f, rf, 100, 0), Ok(Xattr::Data(b"small\0\0\0\0\0end".to_vec())));
}

#[test]
fn unlinked_open_files_stay_readable() {
    let mut t = setup("orphans");
    let c = t.c();
    let data = text_like(200_000, 3);
    let f = put(c, ROOT_INO, b"tmp", &data);
    let fh = c.open(f).unwrap();
    assert!(fh > 0);
    c.unlink(ROOT_INO, b"tmp").unwrap();
    assert_eq!(c.lookup(ROOT_INO, b"tmp"), Err(libc::ENOENT));
    assert_eq!(read_all(c, f, 65536), data, "an open file outlives its last name");
    assert_eq!(c.write(f, 0, b"still writable").unwrap(), 14);
    let fi = c.getattr(f).unwrap();
    assert_eq!(c.attr(f, &fi).nlink, 0, "unlinked open file reports nlink == 0");
    assert!(!names(c, ROOT_INO).iter().any(|n| n.contains("orphans")), "the orphan directory is not listed");
    assert_eq!(c.lookup(ROOT_INO, ORPHANS), Err(libc::ENOENT));
    // A second open, then both released: gone.
    c.open(f).unwrap();
    c.release(f, libc::O_RDONLY);
    assert!(c.getattr(f).is_ok());
    c.release(f, libc::O_RDONLY);
    assert_eq!(c.getattr(f), Err(libc::ENOENT));

    // A file replaced by rename while open.
    let old = put(c, ROOT_INO, b"doc", b"old version");
    c.open(old).unwrap();
    put(c, ROOT_INO, b"doc.new", b"new version");
    c.rename(ROOT_INO, b"doc.new", ROOT_INO, b"doc", 0).unwrap();
    assert_eq!(&*c.read(old, 0, 100).unwrap(), b"old version");
    let (cur, _) = c.lookup(ROOT_INO, b"doc").unwrap();
    assert_eq!(&*c.read(cur, 0, 100).unwrap(), b"new version");
    c.release(old, libc::O_RDONLY);
    assert_eq!(c.getattr(old), Err(libc::ENOENT));

    // Not released before a restart (crash, kill): cleaned at the next start.
    let g = put(c, ROOT_INO, b"leak", b"x");
    c.open(g).unwrap();
    c.unlink(ROOT_INO, b"leak").unwrap();
    assert!(t.store().lookup_child(ROOT_INO, ORPHANS).unwrap().is_some());
    t.restart();
    assert_eq!(t.c().getattr(g), Err(libc::ENOENT));
    assert!(t.store().lookup_child(ROOT_INO, ORPHANS).unwrap().is_none());
}

#[test]
fn inline_and_hot_reads() {
    let t = setup("small");
    let c = t.c();
    let f = put(c, ROOT_INO, b"small", b"tiny file");
    // Hot (not sealed yet): needs a worker.
    assert!(c.read_fast(f, 0, 100).is_none());
    t.seal();
    let i = c.getattr(f).unwrap();
    assert!(!i.hot);
    assert_eq!(&*c.read_fast(f, 0, 100).expect("inline data is served on the session thread"), b"tiny file");
    assert_eq!(&*c.read_fast(f, 5, 2).unwrap(), b"fi");
    assert!(c.read_fast(f, 100, 2).unwrap().is_empty());
}

/// Sealed, compressible file of `len` bytes.
fn sealed_file(t: &T, name: &[u8], len: usize, seed: u64) -> (u64, Vec<u8>) {
    let data = text_like(len, seed);
    let f = put(t.c(), ROOT_INO, name, &data);
    t.seal();
    let i = t.c().getattr(f).unwrap();
    assert!(!i.hot && !i.cow, "sealed");
    (f, data)
}

#[test]
fn prefetch_serves_sequential_reads_and_random_offsets() {
    let t = setup("pf-random");
    let c = t.c();
    let (f, data) = sealed_file(&t, b"big", 24 << 20, 11);
    // Sequential reader: after the second read the window is decoded ahead.
    assert_eq!(read_all(c, f, 512 << 10), data);
    assert!(c.prefetch.quiesce(Duration::from_secs(30)));
    let hits = c.prefetch.hits.load(Relaxed);
    assert!(hits > 20, "most sequential reads came from prefetched blocks ({hits})");
    assert!(c.prefetch.blocks_filled.load(Relaxed) >= 16);
    // Blocks behind the reader were dropped as it advanced.
    assert!(c.prefetch.used() <= 4 << 20, "{}", c.prefetch.used());
    // Random offsets and sizes, across block boundaries and EOF, interleaved with sequential runs.
    let mut s = 0x9e3779b97f4a7c15u64;
    for round in 0..400 {
        let off = if round % 3 == 0 { (rng(&mut s) % (data.len() as u64 + 1000)) & !4095 } else { rng(&mut s) % (data.len() as u64 + 1000) };
        let size = (rng(&mut s) % (3 << 20)) as u32 + 1;
        let got = c.read(f, off, size).unwrap();
        let lo = (off as usize).min(data.len());
        let hi = (off as usize + size as usize).min(data.len());
        assert_eq!(&*got, &data[lo..hi], "round {round}: off {off} size {size}");
        if round % 50 == 0 {
            // A sequential run from here (prefetch kicks in again).
            let mut o = off;
            for _ in 0..8 {
                let got = c.read(f, o, 1 << 20).unwrap();
                let lo = (o as usize).min(data.len());
                let hi = (o as usize + (1 << 20)).min(data.len());
                assert_eq!(&*got, &data[lo..hi]);
                o += 1 << 20;
            }
        }
    }
    // Non-blocking fast path: only fully decoded blocks.
    assert!(c.prefetch.quiesce(Duration::from_secs(30)));
    let mut o = 0;
    let mut fast = 0;
    while o < data.len() as u64 {
        match c.read_fast(f, o, 256 << 10) {
            Some(d) => {
                assert_eq!(&*d, &data[o as usize..(o as usize + d.len())]);
                fast += 1;
            }
            None => assert_eq!(&*c.read(f, o, 256 << 10).unwrap(), &data[o as usize..(o as usize + (256 << 10)).min(data.len())]),
        }
        o += 256 << 10;
    }
    assert!(fast > 0);
}

#[test]
fn prefetch_concurrent_readers() {
    let t = setup_with("pf-conc", PrefetchConfig { block: 1 << 20, ahead: 8 << 20, budget: 12 << 20 });
    let (f1, d1) = sealed_file(&t, b"one", 20 << 20, 21);
    let (f2, d2) = sealed_file(&t, b"two", 13 << 20, 22);
    let core = t.core.clone().unwrap();
    let files = Arc::new([(f1, d1), (f2, d2)]);
    let peak = Arc::new(AtomicU64::new(0));
    std::thread::scope(|sc| {
        for r in 0..6u64 {
            let (core, files, peak) = (core.clone(), files.clone(), peak.clone());
            sc.spawn(move || {
                let (f, data) = &files[(r % 2) as usize];
                let req = [128u32 << 10, 1 << 20, 700_000][(r % 3) as usize];
                for pass in 0..2 {
                    let mut o = 0u64;
                    while o < data.len() as u64 {
                        let d = core.read(*f, o, req).unwrap();
                        assert_eq!(&*d, &data[o as usize..(o as usize + d.len())], "reader {r} pass {pass} at {o}");
                        assert!(!d.is_empty());
                        o += d.len() as u64;
                        peak.fetch_max(core.prefetch.used(), Relaxed);
                    }
                }
            });
        }
    });
    assert!(peak.load(Relaxed) <= 12 << 20, "budget exceeded: {}", peak.load(Relaxed));
    assert!(core.prefetch.hits.load(Relaxed) > 0);
}

#[test]
fn prefetch_invalidation() {
    let t = setup("pf-inval");
    let c = t.c();
    let (f, mut data) = sealed_file(&t, b"f", 16 << 20, 31);
    // Populate the window.
    for i in 0..4u64 {
        assert_eq!(&*c.read(f, i << 20, 1 << 20).unwrap(), &data[(i << 20) as usize..((i + 1) << 20) as usize]);
    }
    assert!(c.prefetch.quiesce(Duration::from_secs(30)));
    assert!(c.prefetch.used() > 0);
    // Overwrite inside the prefetched window: never served stale.
    let patch = vec![b'#'; 300_000];
    c.write(f, (5 << 20) + 1234, &patch).unwrap();
    data[(5 << 20) + 1234..(5 << 20) + 1234 + patch.len()].copy_from_slice(&patch);
    assert_eq!(c.prefetch.used(), 0, "a write drops the inode's blocks");
    assert_eq!(read_all(c, f, 1 << 20), data);
    assert!(c.prefetch.quiesce(Duration::from_secs(30)));
    // Truncate: nothing beyond the new end.
    c.setattr(f, Changes { size: Some(6 << 20), ..Default::default() }).unwrap();
    data.truncate(6 << 20);
    assert_eq!(read_all(c, f, 1 << 20), data);
    assert!(c.read(f, 7 << 20, 1 << 20).unwrap().is_empty());
    // Sealed again, then replaced wholesale (O_TRUNC + rewrite) and read through the prefetcher.
    t.seal();
    let _ = read_all(c, f, 1 << 20);
    let (g, _, _) = c.create(ROOT_INO, b"f", 0o644, libc::O_RDWR | libc::O_TRUNC).unwrap();
    assert_eq!(g, f);
    let new = text_like(9 << 20, 99);
    c.write(f, 0, &new).unwrap();
    c.release(f, libc::O_RDWR);
    assert_eq!(read_all(c, f, 1 << 20), new);
    t.seal();
    assert_eq!(read_all(c, f, 1 << 20), new);
    // Concurrent writer and sequential readers: every read equals some committed state of the
    // range (old or new pattern), never a mix from a stale block after the write returned.
    let core = t.core.clone().unwrap();
    let a = vec![b'a'; 1 << 20];
    std::thread::scope(|sc| {
        let w = core.clone();
        let a2 = a.clone();
        sc.spawn(move || {
            for i in 0..9u64 {
                w.write(f, i << 20, &a2).unwrap();
            }
        });
        for _ in 0..3 {
            let r = core.clone();
            sc.spawn(move || {
                for _ in 0..3 {
                    let _ = read_all(&r, f, 1 << 20);
                }
            });
        }
    });
    assert_eq!(read_all(c, f, 1 << 20), vec![b'a'; 9 << 20]);
}

#[test]
fn prefetch_budget_and_memory_pressure() {
    let t = setup_with("pf-budget", PrefetchConfig { block: 1 << 20, ahead: 16 << 20, budget: 5 << 20 });
    let c = t.c();
    let (f, data) = sealed_file(&t, b"f", 20 << 20, 41);
    let (g, gdata) = sealed_file(&t, b"g", 20 << 20, 42);
    for i in 0..6u64 {
        c.read(f, i << 20, 1 << 20).unwrap();
        c.read(g, i << 20, 1 << 20).unwrap();
        assert!(c.prefetch.used() <= 5 << 20);
    }
    assert!(c.prefetch.quiesce(Duration::from_secs(30)));
    assert!(c.prefetch.used() > 0 && c.prefetch.used() <= 5 << 20);
    c.prefetch.on_pressure();
    assert_eq!(c.prefetch.used(), 0);
    // Paused: reads still correct, nothing scheduled.
    for i in 6..10u64 {
        assert_eq!(&*c.read(f, i << 20, 1 << 20).unwrap(), &data[(i << 20) as usize..((i + 1) << 20) as usize]);
    }
    assert_eq!(c.prefetch.used(), 0);
    assert_eq!(read_all(c, g, 3 << 20), gdata);
}

#[test]
fn prefetch_off() {
    let t = setup_with("pf-off", PrefetchConfig { block: 1 << 20, ahead: 0, budget: 0 });
    let (f, data) = sealed_file(&t, b"f", 6 << 20, 51);
    assert_eq!(read_all(t.c(), f, 1 << 20), data);
    assert_eq!(t.c().prefetch.hits.load(Relaxed), 0);
}

#[test]
fn pool_runs_and_drains() {
    let pool = Pool::new(4);
    let n = Arc::new(AtomicU64::new(0));
    for _ in 0..100 {
        let n = n.clone();
        pool.spawn(move || {
            std::thread::sleep(Duration::from_millis(2));
            n.fetch_add(1, Relaxed);
        });
    }
    pool.spawn(|| panic!("a panicking job does not kill its worker"));
    assert!(pool.drain(Duration::from_secs(30)));
    assert_eq!(n.load(Relaxed), 100);
}

/// Kext build 11 (kfs "complete directories"): the adapter answers a rename with attributes —
/// and the kext then forgets the source name — only when the source entry really left its
/// directory (`rename_moved` is Some): not for a no-op between two names of one inode, a change
/// of spelling only, or RENAME_SWAP.
#[test]
fn rename_moved_only_when_the_source_entry_left() {
    let t = setup("renmoved");
    let c = t.c();
    let (d, _) = c.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    let a = put(c, d, b"tmp.1", b"A");
    // ditto's pattern: temp name → final name.
    assert_eq!(c.rename_moved(d, b"tmp.1", d, b"final", 0), Ok(Some(a)));
    assert_eq!(c.lookup(d, b"tmp.1"), Err(libc::ENOENT));
    // Across directories, replacing a target.
    let b = put(c, ROOT_INO, b"b", b"B");
    assert_eq!(c.rename_moved(ROOT_INO, b"b", d, b"final", 0), Ok(Some(b)));
    // Two names of one inode: POSIX no-op, both stay.
    c.link(b, d, b"hard").unwrap();
    assert_eq!(c.rename_moved(d, b"hard", d, b"final", 0), Ok(None));
    assert_eq!(c.lookup(d, b"hard").unwrap().0, b);
    assert_eq!(c.rename_moved(d, b"FINAL", d, b"hard", 0), Ok(None), "any spelling of the source");
    // A change of spelling only: the entry (its folded key) stays.
    assert_eq!(c.rename_moved(d, b"hard", d, b"Hard", 0), Ok(None));
    assert!(names(c, d).contains(&"Hard".to_string()));
    // RENAME_EXCL moves; RENAME_SWAP never "moves" a name away.
    assert_eq!(c.rename_moved(d, b"Hard", d, b"x", RENAME_EXCL), Ok(Some(b)));
    let e = put(c, d, b"e", b"E");
    assert_eq!(c.rename_moved(d, b"x", d, b"e", RENAME_SWAP), Ok(None));
    assert_eq!(c.lookup(d, b"x").unwrap().0, e);
    assert_eq!(c.rename_moved(d, b"nothere", d, b"z", 0), Err(libc::ENOENT));
    assert_eq!(c.rename_moved(d, b"e", d, b"z", 0), Ok(Some(b)));
}

/// Kext features are passed only when the loaded kext's build has them (its marker sysctl):
/// on a build-10 kext a new daemon mounts without the build-11 options, which are also opt-in
/// per disk until they passed their tests.
#[test]
fn kext_features_follow_the_loaded_kext_build() {
    let all = kraken_core::disk::effective_kext_features(&[]);
    let build = |n: u32| {
        move |sysctl: &str| match sysctl {
            "vfs.generic.krakenfs.tunables.neg_cache" => n >= 8,
            "vfs.generic.krakenfs.counters.clones" => n >= 10,
            "vfs.generic.krakenfs.counters.attr_replies" => n >= 11,
            _ => false,
        }
    };
    // Built in: build 8, 10, and 11 features; an older kext only receives what its build supports.
    let b10 = super::kext_feature_options_with(&all, build(10));
    assert_eq!(b10.join(","), "kfs_async_writes,kfs_neg_cache,kfs_attr_identity,kfs_clone,kfs_renamex");
    assert_eq!(super::kext_feature_options_with(&all, build(11)).join(","), "kfs_async_writes,kfs_neg_cache,kfs_attr_identity,kfs_clone,kfs_renamex,kfs_attr_reply,kfs_complete_dirs");
    let off = kraken_core::disk::effective_kext_features(&["no-attr-reply".into(), "no-complete-dirs".into()]);
    assert_eq!(super::kext_feature_options_with(&off, build(11)).join(","), b10.join(","), "no-<feature> disables built-in features");
    assert_eq!(super::kext_feature_options_with(&all, build(10)).join(","), b10.join(","), "never on an older kext");
    let b8 = super::kext_feature_options_with(&all, build(8));
    assert_eq!(b8.join(","), "kfs_async_writes,kfs_neg_cache,kfs_attr_identity");
    assert!(super::kext_feature_options_with(&all, build(7)).is_empty());
}

#[test]
fn options_and_mount_options() {
    let o = super::Options::new(super::Frontend::Kfs, "/tmp/x".into(), "My, Disk".into()).unwrap();
    let allow = if kraken_core::disk::can_use_allow_other() { "allow_other," } else { "" };
    assert_eq!(o.mount_options().join(","), format!("volname=My  Disk,fsname=kraken,iosize=8388608,local,default_permissions,{allow}nosyncwrites,daemon_timeout={},native_xattr", o.daemon_timeout));
    assert_eq!(o.blksize(), 1 << 20);
    assert!(o.threads >= 2);
    // disk.toml kext features go last (only those the loaded kext supports: kext_feature_options).
    let o = super::Options { features: vec!["kfs_async_writes".into(), "kfs_neg_cache".into()], ..o };
    assert!(o.mount_options().join(",").ends_with(",native_xattr,kfs_async_writes,kfs_neg_cache"));
    assert!(super::kext_feature_options(&[]).is_empty());
}

/// Sequential 8 MiB READs of a 512 MiB compressible sealed file, one at a time as a kernel
/// reader issues them (the reply is copied once more, standing in for the kernel's copy-out),
/// with and without prefetching, on the max profile's pool and cache. Decode-bound: the
/// segment files are small and in the page cache.
/// `cargo test --release -- --ignored prefetch_throughput --nocapture`
#[test]
#[ignore]
fn prefetch_throughput() {
    for (label, ahead) in [("prefetch off", 0u64), ("prefetch 64 MiB", 64 << 20)] {
        let dir = std::env::temp_dir().join(format!("kraken-kfs-tp-{ahead}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::create(&dir, Profile::Max.settings()).unwrap());
        let unlinks = Arc::new(AtomicU64::new(0));
        let t = T { dir, core: Some(Arc::new(core(store, PrefetchConfig { block: 4 << 20, ahead, budget: 1 << 30 }, unlinks.clone()))), unlinks };
        let (f, data) = sealed_file(&t, b"big", 512 << 20, 61);
        let c = t.c();
        let mut sink = vec![0u8; 8 << 20];
        for run in 0..3 {
            t.store().clear_cache();
            c.prefetch.invalidate(f);
            let t0 = std::time::Instant::now();
            let mut o = 0u64;
            while o < data.len() as u64 {
                let d = c.read(f, o, 8 << 20).unwrap();
                sink[..d.len()].copy_from_slice(&d);
                assert_eq!(&sink[..64], &data[o as usize..o as usize + 64]);
                o += d.len() as u64;
            }
            let s = t0.elapsed().as_secs_f64();
            eprintln!("{label}, run {run}: {:.0} MB/s ({} hits)", data.len() as f64 / s / 1e6, c.prefetch.hits.load(Relaxed));
        }
    }
}

/// clonefile(2) (FUSE_KFS_CLONEFILE): a sealed file shares its chunks, a just-written one is
/// copied, symlinks and whole directory trees clone, attributes and times follow the source,
/// the caller must be able to read the whole tree, a directory never clones into itself.
#[test]
fn clonefile() {
    use kraken_core::store::CloneAttr;
    let t = setup("clone");
    let c = t.c();
    let st = c.store.clone();
    let data = text_like(5 << 20, 9);
    let (d, _) = c.mkdir(ROOT_INO, b"proj", 0o755).unwrap();
    let f = put(c, d, b"big.txt", &data);
    // Just written (hot): copied, still the same bytes.
    let (hot_clone, hi) = c.clonefile((501, 20), f, ROOT_INO, b"hot copy", CloneAttr::default()).unwrap();
    assert_eq!(read_all(c, hot_clone, 1 << 20), data);
    assert_eq!(hi.size, data.len() as u64);
    st.seal_pass(&SealConfig { seal_after: std::time::Duration::ZERO, ..SealConfig::realtime() }).unwrap();
    // Sealed: shared chunks, attributes and times from the source (mode as the kernel asks).
    c.setxattr(f, b"user.color", b"blue", 0, 0).unwrap();
    let fi = c.getattr(f).unwrap();
    let chunks_before = st.stats().unwrap().unique_chunks;
    let (fc, _) = c.clonefile((501, 20), f, ROOT_INO, b"cloned.txt", CloneAttr { mode: Some(0o600), ..Default::default() }).unwrap();
    let ci = c.getattr(fc).unwrap();
    assert_eq!((ci.size, ci.mode & 0o7777, ci.mtime_ns, ci.btime_ns), (fi.size, 0o600, fi.mtime_ns, fi.btime_ns));
    assert_eq!(st.stats().unwrap().unique_chunks, chunks_before, "no new chunk");
    assert_eq!(read_all(c, fc, 1 << 20), data);
    assert_eq!(st.xattrs(fc).unwrap(), vec![("user.color".to_string(), b"blue".to_vec())]);
    // Symlinks and trees.
    c.symlink(d, b"lnk", b"big.txt").unwrap();
    let (sub, _) = c.mkdir(d, b"sub", 0o750).unwrap();
    put(c, sub, b"a", b"AAA");
    let (tree, _) = c.clonefile((501, 20), d, ROOT_INO, b"proj copy", CloneAttr::default()).unwrap();
    let mut n = names(c, tree);
    n.sort();
    assert_eq!(n, vec![".", "..", "big.txt", "lnk", "sub"]);
    let sub2 = c.lookup(tree, b"sub").unwrap().0;
    assert_eq!(c.getattr(sub2).unwrap().mode & 0o7777, 0o750);
    assert_eq!(read_all(c, c.lookup(sub2, b"a").unwrap().0, 1 << 20), b"AAA");
    assert_eq!(st.readlink(c.lookup(tree, b"lnk").unwrap().0).unwrap(), b"big.txt");
    assert_eq!(read_all(c, c.lookup(tree, b"big.txt").unwrap().0, 1 << 20), data);
    // Refused: a taken name, into itself, an entry the caller may not read (nothing is made).
    assert_eq!(c.clonefile((501, 20), f, ROOT_INO, b"cloned.txt", CloneAttr::default()).map(|_| ()), Err(libc::EEXIST));
    assert_eq!(c.clonefile((501, 20), d, sub, b"loop", CloneAttr::default()).map(|_| ()), Err(libc::EINVAL));
    let secret = put(c, sub, b"secret", b"s");
    st.setattr(secret, kraken_core::store::SetAttr { mode: Some(0o600), uid: Some(0), ..Default::default() }).unwrap();
    assert_eq!(c.clonefile((501, 20), d, ROOT_INO, b"stolen", CloneAttr::default()).map(|_| ()), Err(libc::EACCES));
    assert!(c.lookup(ROOT_INO, b"stolen").is_err());
    assert!(c.clonefile((0, 0), d, ROOT_INO, b"as root", CloneAttr::default()).is_ok(), "root may");
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "{problems:?}");
}

#[test]
fn clonefile_root_rejected() {
    use kraken_core::store::CloneAttr;
    let t = setup("clone-root");
    let c = t.c();
    let (sub, _) = c.mkdir(ROOT_INO, b"sub", 0o755).unwrap();
    assert_eq!(c.clonefile((0, 0), ROOT_INO, ROOT_INO, b"root-copy", CloneAttr::default()).map(|_| ()), Err(libc::EINVAL));
    assert_eq!(c.clonefile((0, 0), ROOT_INO, sub, b"root-copy", CloneAttr::default()).map(|_| ()), Err(libc::EINVAL));
    assert!(c.lookup(ROOT_INO, b"root-copy").is_err());
    assert!(c.lookup(sub, b"root-copy").is_err());
}

#[test]
fn prefetch_repeated_reads_do_not_run_away() {
    let t = setup_with("pf-repeat", PrefetchConfig { block: 4 << 20, ahead: 64 << 20, budget: 128 << 20 });
    let c = t.c();
    let (f, data) = sealed_file(&t, b"big", 20 << 20, 77);
    // Repeated reads of 0..4096 must never ramp up the sequential streak or prefetch ahead.
    for _ in 0..32 {
        assert_eq!(&*c.read(f, 0, 4096).unwrap(), &data[..4096]);
    }
    assert!(c.prefetch.quiesce(Duration::from_secs(10)));
    assert_eq!(c.prefetch.used(), 0, "repeated reads must not schedule prefetch");
    assert_eq!(c.prefetch.blocks_filled.load(Relaxed), 0);
}

#[test]
fn create_o_trunc_serializes_with_writes() {
    let t = setup("trunc-race");
    let c = t.c();
    let f = put(c, ROOT_INO, b"target", &vec![b'x'; 256 << 10]);
    let (ino, i, _fh) = c.create(ROOT_INO, b"target", 0o644, libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC).unwrap();
    assert_eq!(ino, f);
    assert_eq!(i.size, 0);
    assert!(read_all(c, f, 4096).is_empty());
    c.release(f, libc::O_RDWR);
}

#[test]
fn setxattr_rejects_oversized_position() {
    let t = setup("xattr-bound");
    let c = t.c();
    let f = put(c, ROOT_INO, b"f", b"data");
    let rf = RESOURCE_FORK.as_bytes();
    assert_eq!(c.setxattr(f, rf, b"boom", 0, XATTR_MAX_SIZE as u32), Err(libc::EFBIG));
    assert_eq!(c.setxattr(f, rf, b"boom", 0, u32::MAX), Err(libc::EFBIG));
    assert_eq!(c.getxattr(f, rf, 0, 0), Err(libc::ENOATTR));
}

#[test]
fn activity_arm_and_touch_wakes_waiter() {
    let act = Arc::new(Activity::new());
    let t0 = std::time::Instant::now();
    for _ in 0..50 {
        let a = act.clone();
        let ready = Arc::new(std::sync::Barrier::new(2));
        let r2 = ready.clone();
        let handle = std::thread::spawn(move || {
            a.arm();
            r2.wait();
            std::thread::park_timeout(Duration::from_secs(2));
            a.used_within(Duration::from_secs(5))
        });
        ready.wait();
        act.touch();
        assert!(handle.join().unwrap(), "waiter must observe touch and wake promptly");
    }
    assert!(t0.elapsed() < Duration::from_secs(2), "lost Activity wakeup: {:?}", t0.elapsed());
}

#[test]
fn pool_rejects_spawns_after_drain() {
    let pool = Pool::new(2);
    let ran = Arc::new(AtomicU64::new(0));
    let r1 = ran.clone();
    pool.spawn(move || {
        r1.fetch_add(1, Relaxed);
    });
    assert!(pool.drain(Duration::from_secs(5)));
    assert_eq!(ran.load(Relaxed), 1);
    let r2 = ran.clone();
    pool.spawn(move || {
        r2.fetch_add(1, Relaxed);
    });
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(ran.load(Relaxed), 1, "tasks spawned after drain must be ignored");
}

#[test]
fn try_write_inline_skips_sealed_files_and_from_time_saturates() {
    let t = setup("inline-sealed");
    let c = t.c();
    let (f, _) = sealed_file(&t, b"sealed.bin", 64 << 10, 7);
    assert!(c.try_write_inline(f, 0, b"hello").is_none(), "sealed files must offload writes to the worker pool");
    let (hot_ino, _, _) = c.create(ROOT_INO, b"hot.bin", 0o644, libc::O_RDWR).unwrap();
    assert_eq!(c.try_write_inline(hot_ino, 0, b"hello"), Some(Ok(5)), "hot files can write inline");
    c.release(hot_ino, libc::O_RDWR);

    // Extreme SystemTime values must saturate cleanly rather than wrap u128 as i64.
    let far_future = std::time::UNIX_EPOCH + Duration::from_secs(20_000_000_000);
    assert_eq!(from_time(far_future), i64::MAX);
    let far_past = std::time::UNIX_EPOCH - Duration::from_secs(20_000_000_000);
    assert_eq!(from_time(far_past), i64::MIN);
}
