//! Writable hybrid volume: namespace mutations, hot tier, sealer, group commit, crash safety.

use kraken_core::codec::Codec;
use kraken_core::meta::{Kind, ROOT_INO};
use kraken_core::profile::Profile;
use kraken_core::store::{CommitConfig, FsError, SealConfig, SetAttr, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Timing-sensitive tests take this exclusively; tests that hammer the disk with F_FULLFSYNC
/// (compaction with child processes, seal races) take it shared, so they never overlap.
static DISK_HEAVY: std::sync::RwLock<()> = std::sync::RwLock::new(());
fn heavy() -> std::sync::RwLockReadGuard<'static, ()> {
    DISK_HEAVY.read().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-mut-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut s = seed | 1;
    (0..len).map(|_| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s as u8 }).collect()
}

fn text_like(len: usize, seed: u64) -> Vec<u8> {
    let words = [&b"alpha "[..], b"beta ", b"gamma\n", b"delta ", b"{\"k\": 1} ", b"return x;\n"];
    let r = pseudo_random(len, seed);
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    while out.len() < len {
        out.extend_from_slice(words[r[i % r.len()] as usize % words.len()]);
        i += 1;
    }
    out.truncate(len);
    out
}

fn open_store(dir: &Path, create: bool) -> Store {
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(3);
    s.cache_bytes = 64 << 20;
    s.threads = 4;
    if create { Store::create(dir, s).unwrap() } else { Store::open(dir, s).unwrap() }
}

fn seal_now() -> SealConfig {
    SealConfig { seal_after: Duration::ZERO, ..Default::default() }
}

fn read_all(st: &Store, ino: u64) -> Vec<u8> {
    let size = st.stat(ino).unwrap().size;
    let mut out = vec![0u8; size as usize];
    let mut done = 0;
    while done < out.len() {
        let n = st.read_at(ino, done as u64, &mut out[done..]).unwrap();
        assert!(n > 0, "short read at {done}");
        done += n;
    }
    // a read past EOF returns 0
    let mut tail = [0u8; 8];
    assert_eq!(st.read_at(ino, size, &mut tail).unwrap(), 0);
    out
}

fn assert_clean(st: &Store) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "fsck: {problems:?}");
    let (_, _, errors) = st.scrub().unwrap();
    assert!(errors.is_empty(), "scrub: {errors:?}");
}

fn build_tree(root: &Path) {
    fs::create_dir_all(root.join("a/b")).unwrap();
    let big = text_like(3_000_000, 1);
    fs::write(root.join("a/big.txt"), &big).unwrap();
    fs::write(root.join("a/b/big-copy.txt"), &big).unwrap();
    fs::write(root.join("noise.bin"), pseudo_random(1_500_000, 7)).unwrap();
    fs::write(root.join("tiny.json"), b"{\"hello\": \"world\"}").unwrap();
    std::os::unix::fs::symlink("a/big.txt", root.join("link-to-big")).unwrap();
}

#[test]
fn create_write_read_back_and_persist() {
    let base = tmpdir("create");
    let store = open_store(&base.join("store"), true);
    let (dir, _) = store.mkdir(ROOT_INO, b"docs", 0o755).unwrap();
    assert_eq!(store.parent_of(dir).unwrap(), ROOT_INO);
    let (f, i) = store.create_file(dir, b"notes.txt", 0o644, true).unwrap();
    assert!(i.hot && i.size == 0);
    assert_eq!(read_all(&store, f), b"");
    let data = text_like(300_000, 3);
    // out-of-order writes, a hole, and an overwrite
    store.write_at(f, 100_000, &data[100_000..]).unwrap();
    store.write_at(f, 0, &data[..50_000]).unwrap();
    assert_eq!(store.stat(f).unwrap().size, 300_000);
    let mut expect = data.clone();
    expect[50_000..100_000].fill(0);
    assert_eq!(read_all(&store, f), expect);
    store.write_at(f, 50_000, &data[50_000..100_000]).unwrap();
    assert_eq!(read_all(&store, f), data);
    // positional reads across the hot file
    let mut buf = vec![0u8; 1000];
    let n = store.read_at(f, 299_500, &mut buf).unwrap();
    assert_eq!(&buf[..n], &data[299_500..]);
    // O_CREAT on an existing name returns it; exclusive create fails
    assert_eq!(store.create_file(dir, b"notes.txt", 0o644, false).unwrap().0, f);
    assert_eq!(FsError::of(&store.create_file(dir, b"notes.txt", 0o644, true).unwrap_err()), Some(FsError::Exists));
    assert_eq!(store.lookup("/docs/notes.txt").unwrap(), Some(f));
    assert_eq!(store.read_dir(dir).unwrap(), vec![(b"notes.txt".to_vec(), f)]);
    let stats = store.stats().unwrap();
    assert_eq!((stats.hot_files, stats.hot_bytes), (1, 300_000));
    assert_clean(&store);
    drop(store);

    let store = open_store(&base.join("store"), false);
    let f2 = store.lookup("/docs/notes.txt").unwrap().unwrap();
    assert_eq!(f2, f);
    assert!(store.stat(f2).unwrap().hot);
    assert_eq!(read_all(&store, f2), data);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn overwrite_and_truncate_sealed_file_with_refcounts() {
    let base = tmpdir("overwrite");
    let src = base.join("src");
    build_tree(&src);
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let big = store.lookup("/t/a/big.txt").unwrap().unwrap();
    let copy = store.lookup("/t/a/b/big-copy.txt").unwrap().unwrap();
    let before = store.stats().unwrap();
    assert_eq!(before.garbage_chunks, 0);
    let orig = fs::read(src.join("a/big.txt")).unwrap();

    // first write materializes: the file goes hot, its chunks lose one reference each but
    // stay referenced by the duplicate → no garbage
    store.write_at(big, 1000, b"PATCHED").unwrap();
    let i = store.stat(big).unwrap();
    assert!(i.hot);
    assert_eq!(i.size, orig.len() as u64);
    let mut expect = orig.clone();
    expect[1000..1007].copy_from_slice(b"PATCHED");
    assert_eq!(read_all(&store, big), expect);
    assert_eq!(read_all(&store, copy), orig, "the duplicate must be untouched");
    let mid = store.stats().unwrap();
    assert_eq!(mid.garbage_chunks, 0);
    assert_eq!(mid.hot_files, 1);
    assert_clean(&store);

    // truncating the duplicate (sealed) keeps only the prefix; its chunks are now garbage
    store.truncate(copy, 70_000).unwrap();
    assert_eq!(read_all(&store, copy), &orig[..70_000]);
    let after = store.stats().unwrap();
    assert!(after.garbage_chunks > 0, "unreferenced chunks must be reported as garbage");
    assert!(after.garbage_bytes > 0);
    // extend with a hole, shrink again
    store.truncate(copy, 100_000).unwrap();
    let mut e = orig[..70_000].to_vec();
    e.resize(100_000, 0);
    assert_eq!(read_all(&store, copy), e);
    store.truncate(copy, 0).unwrap();
    assert_eq!(read_all(&store, copy), b"");
    // truncating a sealed inline file
    let tiny = store.lookup("/t/tiny.json").unwrap().unwrap();
    store.truncate(tiny, 5).unwrap();
    assert_eq!(read_all(&store, tiny), b"{\"hel");
    assert_clean(&store);

    // seal everything back and verify content + accounting
    let rep = store.seal_pass(&seal_now()).unwrap();
    assert_eq!(rep.sealed, 3, "{rep:?}");
    assert!(!store.stat(big).unwrap().hot);
    assert_eq!(read_all(&store, big), expect);
    assert_eq!(read_all(&store, copy), b"");
    assert_eq!(read_all(&store, tiny), b"{\"hel");
    assert!(!base.join("store/hot").join(big.to_string()).exists());
    assert_eq!(store.stats().unwrap().hot_files, 0);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn setattr_rename_unlink_rmdir() {
    let base = tmpdir("ns");
    let store = open_store(&base.join("store"), true);
    let (d1, _) = store.mkdir(ROOT_INO, b"d1", 0o755).unwrap();
    let (d2, _) = store.mkdir(ROOT_INO, b"d2", 0o755).unwrap();
    let (sub, _) = store.mkdir(d1, b"sub", 0o700).unwrap();
    let (f1, _) = store.create_file(d1, b"f1", 0o644, true).unwrap();
    let (f2, _) = store.create_file(d2, b"f2", 0o644, true).unwrap();
    store.write_at(f1, 0, b"one").unwrap();
    store.write_at(f2, 0, b"two-two").unwrap();

    let i = store.setattr(f1, SetAttr { mode: Some(0o600), mtime_ns: Some(1_700_000_000_000_000_000), ..Default::default() }).unwrap();
    assert_eq!(i.mode & 0o7777, 0o600);
    assert_eq!(i.mtime_ns, 1_700_000_000_000_000_000);
    assert_eq!(store.stat(f1).unwrap().mode & 0o7777, 0o600);

    // rename over an existing file across directories: f2's inode and hot file go away
    store.rename(d1, b"f1", d2, b"f2").unwrap();
    assert_eq!(store.lookup("/d1/f1").unwrap(), None);
    assert_eq!(store.lookup("/d2/f2").unwrap(), Some(f1));
    assert_eq!(read_all(&store, f1), b"one");
    assert!(store.stat(f2).is_err(), "replaced inode must be gone");
    assert_eq!(store.stat(f1).unwrap().parent, d2);
    store.sync().unwrap();
    assert!(!base.join("store/hot").join(f2.to_string()).exists(), "hot file of the replaced inode must be deleted after commit");
    // directory renames: into own subtree is refused, over a non-empty dir is refused, over an empty dir works
    assert_eq!(FsError::of(&store.rename(ROOT_INO, b"d1", sub, b"x").unwrap_err()), Some(FsError::Invalid));
    assert_eq!(FsError::of(&store.rename(ROOT_INO, b"d1", ROOT_INO, b"d2").unwrap_err()), Some(FsError::NotEmpty));
    let (empty, _) = store.mkdir(ROOT_INO, b"empty", 0o755).unwrap();
    store.rename(ROOT_INO, b"d1", ROOT_INO, b"empty").unwrap();
    assert!(store.stat(empty).is_err());
    assert_eq!(store.lookup("/empty/sub").unwrap(), Some(sub));
    assert_eq!(store.parent_of(sub).unwrap(), d1);
    store.rename(d1, b"sub", d2, b"sub2").unwrap();
    assert_eq!(store.parent_of(sub).unwrap(), d2);
    assert_eq!(store.stat(sub).unwrap().parent, d2);
    // rename a file over a directory / a directory over a file
    assert_eq!(FsError::of(&store.rename(d2, b"f2", d2, b"sub2").unwrap_err()), Some(FsError::IsDir));
    assert_eq!(FsError::of(&store.rename(d2, b"sub2", d2, b"f2").unwrap_err()), Some(FsError::NotDir));

    // unlink / rmdir
    assert_eq!(FsError::of(&store.rmdir(ROOT_INO, b"d2").unwrap_err()), Some(FsError::NotEmpty));
    assert_eq!(FsError::of(&store.unlink(ROOT_INO, b"d2").unwrap_err()), Some(FsError::IsDir));
    assert_eq!(FsError::of(&store.unlink(d2, b"nope").unwrap_err()), Some(FsError::NotFound));
    store.remove(d2, b"f2").unwrap();
    store.remove(d2, b"sub2").unwrap();
    store.remove(ROOT_INO, b"d2").unwrap();
    store.remove(ROOT_INO, b"empty").unwrap();
    assert!(store.read_dir(ROOT_INO).unwrap().is_empty());
    store.sync().unwrap();
    assert_eq!(fs::read_dir(base.join("store/hot")).unwrap().count(), 0, "no hot files may survive their inodes");
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn unlink_refcount_accounting_and_garbage() {
    let base = tmpdir("refs");
    let src = base.join("src");
    build_tree(&src);
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let s0 = store.stats().unwrap();
    assert_eq!(s0.garbage_chunks, 0);
    // big.txt and big-copy.txt share every chunk: removing one frees nothing
    store.unlink(store.lookup("/t/a").unwrap().unwrap(), b"big.txt").unwrap();
    let s1 = store.stats().unwrap();
    assert_eq!(s1.garbage_chunks, 0);
    assert_eq!(s1.files, s0.files - 1);
    assert_clean(&store);
    // removing the second copy frees all its chunks (refcount 0 → garbage, never deleted here)
    let b = store.lookup("/t/a/b").unwrap().unwrap();
    store.unlink(b, b"big-copy.txt").unwrap();
    let s2 = store.stats().unwrap();
    assert!(s2.garbage_chunks >= 10, "{s2:?}");
    assert_eq!(s2.unique_chunks, s1.unique_chunks, "segments are append-only; garbage stays until compaction");
    assert!(s2.garbage_bytes > 100_000 && s2.garbage_bytes < s2.segment_bytes, "{s2:?}");
    assert_clean(&store);
    // a new identical file deduplicates against the garbage chunks and revives them
    let (f, _) = store.create_file(ROOT_INO, b"again.txt", 0o644, true).unwrap();
    store.write_at(f, 0, &fs::read(src.join("a/big.txt")).unwrap()).unwrap();
    let rep = store.seal_pass(&seal_now()).unwrap();
    assert_eq!(rep.sealed, 1);
    assert_eq!(rep.chunks_new, 0, "must dedup against unreferenced chunks");
    assert_eq!(store.stats().unwrap().garbage_chunks, 0);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn hard_links_symlinks_xattrs() {
    let base = tmpdir("links");
    let store = open_store(&base.join("store"), true);
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    store.write_at(f, 0, b"shared").unwrap();
    let (d, _) = store.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    let i = store.link(f, d, b"f-link").unwrap();
    assert_eq!(i.nlink, 2);
    assert_eq!(store.lookup("/d/f-link").unwrap(), Some(f));
    assert_eq!(FsError::of(&store.link(d, ROOT_INO, b"dlink").unwrap_err()), Some(FsError::IsDir));
    store.unlink(ROOT_INO, b"f").unwrap();
    assert_eq!(store.stat(f).unwrap().nlink, 1);
    assert_eq!(read_all(&store, f), b"shared");
    store.seal_pass(&seal_now()).unwrap();
    assert_eq!(read_all(&store, f), b"shared");
    store.write_at(f, 6, b"!").unwrap();
    assert_eq!(read_all(&store, f), b"shared!");

    let (l, li) = store.symlink(ROOT_INO, b"lnk", b"d/f-link", 0o777).unwrap();
    assert_eq!(li.kind, Kind::Symlink);
    assert_eq!(store.readlink(l).unwrap(), b"d/f-link");
    assert_eq!(store.stat(l).unwrap().size, 8);
    assert_eq!(FsError::of(&store.symlink(ROOT_INO, b"lnk", b"x", 0o777).unwrap_err()), Some(FsError::Exists));

    store.set_xattr(f, "user.color", b"blue").unwrap();
    store.set_xattr(f, "user.size", b"1").unwrap();
    store.set_xattr(f, "user.color", b"red").unwrap();
    assert_eq!(store.xattrs(f).unwrap(), vec![("user.color".to_string(), b"red".to_vec()), ("user.size".to_string(), b"1".to_vec())]);
    store.remove_xattr(f, "user.size").unwrap();
    assert_eq!(FsError::of(&store.remove_xattr(f, "user.size").unwrap_err()), Some(FsError::NoAttr));
    assert_eq!(store.xattrs(f).unwrap().len(), 1);
    // xattrs survive sealing and are dropped with the inode
    store.seal_pass(&seal_now()).unwrap();
    assert_eq!(store.xattrs(f).unwrap().len(), 1);
    assert_clean(&store);
    drop(store);
    let store = open_store(&base.join("store"), false);
    assert_eq!(store.xattrs(f).unwrap(), vec![("user.color".to_string(), b"red".to_vec())]);
    assert_eq!(store.readlink(l).unwrap(), b"d/f-link");
    store.unlink(d, b"f-link").unwrap();
    assert!(store.stat(f).is_err());
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn seal_after_writes_content_identical_hot_file_gone() {
    let base = tmpdir("seal");
    let store = open_store(&base.join("store"), true);
    let mut inos = vec![];
    let mut datas = vec![];
    for (k, len) in [(0usize, 0usize), (1, 10), (2, 4096), (3, 4097), (4, 2_000_000), (5, 700_000)].into_iter() {
        let (f, _) = store.create_file(ROOT_INO, format!("f{k}").as_bytes(), 0o644, true).unwrap();
        let data = if k == 5 { pseudo_random(len, 5) } else { text_like(len, k as u64 + 10) };
        if !data.is_empty() {
            for (i, piece) in data.chunks(300_000).enumerate() {
                store.write_at(f, (i * 300_000) as u64, piece).unwrap();
            }
        }
        inos.push(f);
        datas.push(data);
    }
    // a file that is still being written must not be sealed
    let cfg = SealConfig { seal_after: Duration::from_secs(3600), ..Default::default() };
    assert_eq!(store.seal_pass(&cfg).unwrap().sealed, 0);
    // now seal: every file, the incompressible f5 included (its chunks are stored Raw: no file is
    // ever left plain by default)
    let rep = store.seal_pass(&seal_now()).unwrap();
    assert_eq!((rep.sealed, rep.declined, rep.raced, rep.failed.len()), (6, 0, 0, 0), "{rep:?}");
    assert!(rep.inline >= 3);
    for (f, data) in inos.iter().zip(&datas) {
        assert_eq!(read_all(&store, *f), *data);
    }
    for f in &inos {
        let i = store.stat(*f).unwrap();
        assert!(!i.hot, "inode {f} must be sealed");
        assert!(!base.join("store/hot").join(f.to_string()).exists(), "hot file of {f} must be gone");
    }
    assert_eq!(store.stats().unwrap().hot_files, 0);
    // the optional whole-file policy (min_gain > 0): an incompressible file is declined and stays
    // hot as a plain file, is not reconsidered until it changes, then is (and declined again)
    let policy = SealConfig { seal_after: Duration::ZERO, min_gain: 0.05, ..Default::default() };
    let (f6, _) = store.create_file(ROOT_INO, b"f6", 0o644, true).unwrap();
    let noise = pseudo_random(700_000, 6);
    store.write_at(f6, 0, &noise).unwrap();
    let rep = store.seal_pass(&policy).unwrap();
    assert_eq!((rep.sealed, rep.declined), (0, 1), "{rep:?}");
    assert!(store.stat(f6).unwrap().hot);
    assert!(base.join("store/hot").join(f6.to_string()).exists());
    let s = store.stats().unwrap();
    assert_eq!((s.hot_files, s.hot_declined), (1, 1));
    assert_eq!(store.seal_pass(&policy).unwrap().declined, 0);
    store.write_at(f6, 0, b"x").unwrap();
    assert_eq!(store.seal_pass(&policy).unwrap().declined, 1);
    // a compressible rewrite gets sealed
    store.truncate(f6, 0).unwrap();
    store.write_at(f6, 0, &text_like(500_000, 77)).unwrap();
    let rep = store.seal_pass(&policy).unwrap();
    assert_eq!(rep.sealed, 1);
    assert_eq!(read_all(&store, f6), text_like(500_000, 77));
    assert_eq!(store.stats().unwrap().hot_files, 0);
    assert_clean(&store);
    drop(store);
    let store = open_store(&base.join("store"), false);
    for (f, data) in inos.iter().zip(&datas) {
        assert_eq!(read_all(&store, *f), *data);
    }
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn write_racing_a_seal_is_never_lost() {
    let _heavy = heavy();
    let base = tmpdir("race");
    let store = open_store(&base.join("store"), true);
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let data = text_like(48 << 20, 9);
    store.write_at(f, 0, &data).unwrap();
    let mut expect = data.clone();
    let mut raced_total = 0;
    // Each round: the sealer ingests ~48 MB (tens of ms) while a writer patches the file.
    for round in 0..6u64 {
        let patch = format!("ROUND-{round}-PATCH");
        let off = 1_000_000 * (round + 1) + 12_345;
        expect[off as usize..off as usize + patch.len()].copy_from_slice(patch.as_bytes());
        std::thread::scope(|s| {
            let st = &store;
            let w = s.spawn(move || {
                std::thread::sleep(Duration::from_millis(5 * round));
                st.write_at(f, off, patch.as_bytes()).unwrap();
            });
            let rep = st.seal_pass(&seal_now()).unwrap();
            raced_total += rep.raced;
            w.join().unwrap();
        });
        // whatever interleaving happened, the patch is visible and the file is consistent
        assert_eq!(read_all(&store, f), expect, "round {round}");
        assert_clean(&store);
    }
    // a quiet final pass seals it with the last content
    let rep = store.seal_pass(&seal_now()).unwrap();
    assert!(!store.stat(f).unwrap().hot, "{rep:?}");
    assert_eq!(read_all(&store, f), expect);
    eprintln!("seal/write races observed: {raced_total}");
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn crash_mid_batch_leaves_consistent_namespace() {
    let base = tmpdir("crash");
    let src = base.join("src");
    build_tree(&src);
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    // long interval: nothing after the import becomes durable unless asked for
    store.set_commit_config(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    std::thread::sleep(Duration::from_millis(100)); // let the committer pick the new interval up
    let (keep_dir, _) = store.mkdir(ROOT_INO, b"kept", 0o755).unwrap();
    let (kept, _) = store.create_file(keep_dir, b"fsynced.txt", 0o644, true).unwrap();
    let kept_data = text_like(200_000, 21);
    store.write_at(kept, 0, &kept_data).unwrap();
    store.fsync(kept).unwrap(); // client asked for durability
    let durable_epoch = store.epoch();
    // now a batch of mutations that never gets committed: creates, writes, an overwrite of a
    // sealed file (materialization), unlinks, a rename, xattrs
    let (lost_dir, _) = store.mkdir(ROOT_INO, b"lost", 0o755).unwrap();
    for k in 0..50 {
        let (f, _) = store.create_file(lost_dir, format!("f{k}").as_bytes(), 0o644, true).unwrap();
        store.write_at(f, 0, &text_like(10_000 + k, k as u64)).unwrap();
    }
    let big = store.lookup("/t/a/big.txt").unwrap().unwrap();
    store.write_at(big, 5, b"LOST").unwrap();
    assert!(store.stat(big).unwrap().hot);
    store.unlink(store.lookup("/t").unwrap().unwrap(), b"noise.bin").unwrap();
    store.rename(ROOT_INO, b"kept", ROOT_INO, b"renamed").unwrap();
    store.set_xattr(kept, "user.x", b"y").unwrap();
    assert!(store.epoch() > durable_epoch);
    let hot_files_before = fs::read_dir(base.join("store/hot")).unwrap().count();
    assert!(hot_files_before >= 52);
    store.simulate_crash();

    let store = open_store(&base.join("store"), false);
    let (problems, _, _, _) = store.fsck().unwrap();
    assert!(problems.is_empty(), "fsck after crash: {problems:?}");
    let (_, _, errors) = store.scrub().unwrap();
    assert!(errors.is_empty(), "scrub after crash: {errors:?}");
    // what was fsynced is intact, under its pre-crash name
    assert_eq!(store.lookup("/kept/fsynced.txt").unwrap(), Some(kept));
    assert_eq!(store.lookup("/renamed").unwrap(), None);
    assert_eq!(read_all(&store, kept), kept_data);
    assert!(store.xattrs(kept).unwrap().is_empty());
    // what was not: gone, with no dangling state
    assert_eq!(store.lookup("/lost").unwrap(), None);
    assert!(!store.stat(big).unwrap().hot, "uncommitted materialization must roll back");
    assert_eq!(read_all(&store, big), fs::read(src.join("a/big.txt")).unwrap());
    assert_eq!(store.lookup("/t/noise.bin").unwrap().map(|_| ()), Some(()));
    let orphans: Vec<_> = fs::read_dir(base.join("store/hot")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(base.join("store/kraken.open").exists(), "open marker must exist while open");
    assert_eq!(orphans.len(), 1, "only the fsynced hot file may remain: {orphans:?}");
    assert_eq!(orphans[0].to_str().unwrap(), kept.to_string());
    // and the store keeps working: inode numbers restart after the durable ones without clashes
    let (f, _) = store.create_file(ROOT_INO, b"after.txt", 0o644, true).unwrap();
    store.write_at(f, 0, b"after the crash").unwrap();
    assert_eq!(store.seal_pass(&seal_now()).unwrap().sealed, 2);
    assert_eq!(read_all(&store, f), b"after the crash");
    assert_eq!(read_all(&store, kept), kept_data);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn group_commit_batches_mutations() {
    let _exclusive = DISK_HEAVY.write().unwrap_or_else(|e| e.into_inner());
    let base = tmpdir("gc");
    let store = open_store(&base.join("store"), true);
    store.set_commit_config(CommitConfig { interval: Duration::from_millis(20), checkpoint: Duration::from_millis(60), ..Default::default() });
    let t0 = std::time::Instant::now();
    for k in 0..2000 {
        let (f, _) = store.create_file(ROOT_INO, format!("f{k}").as_bytes(), 0o644, true).unwrap();
        store.write_at(f, 0, b"hello").unwrap();
    }
    let el = t0.elapsed();
    std::thread::sleep(Duration::from_millis(80));
    let cs = store.commit_stats();
    eprintln!("4000 mutations in {el:?}: {cs:?}");
    assert!(cs.mutations >= 4000);
    assert!(cs.periodic_commits >= 1 && cs.periodic_commits < 20, "{cs:?}");
    assert!(cs.log_flushes >= 3 && cs.log_flushes < 100, "{cs:?}");
    assert!(el < Duration::from_secs(2), "mutations must not wait for disk flushes: {el:?}");
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn intent_log_replays_fsynced_mutations_after_crash() {
    let base = tmpdir("wal");
    let src = base.join("src");
    build_tree(&src);
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    store.set_commit_config(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    std::thread::sleep(Duration::from_millis(100));
    let t = store.lookup("/t").unwrap().unwrap();
    // every kind of mutation, then one fsync (→ intent log only, no redb commit)
    let (d, _) = store.mkdir(ROOT_INO, b"d", 0o750).unwrap();
    let (f, _) = store.create_file(d, b"f", 0o600, true).unwrap();
    let data = text_like(150_000, 5);
    store.write_at(f, 0, &data).unwrap();
    store.setattr(f, SetAttr { mode: Some(0o640), mtime_ns: Some(1_600_000_000_000_000_000), btime_ns: Some(1_500_000_000_000_000_000), ..Default::default() }).unwrap();
    store.set_xattr(f, "user.a", b"1").unwrap();
    store.set_xattr(f, "user.b", b"2").unwrap();
    store.remove_xattr(f, "user.a").unwrap();
    store.link(f, ROOT_INO, b"f-link").unwrap();
    let (l, _) = store.symlink(d, b"lnk", b"../f-link", 0o777).unwrap();
    let (g, _) = store.create_file(d, b"g", 0o644, true).unwrap();
    store.write_at(g, 0, b"gone").unwrap();
    store.unlink(d, b"g").unwrap();
    store.rename(d, b"f", ROOT_INO, b"f2").unwrap();
    store.rename(ROOT_INO, b"d", ROOT_INO, b"d2").unwrap();
    let big = store.lookup("/t/a/big.txt").unwrap().unwrap();
    store.write_at(big, 0, b"HOT!").unwrap(); // materialization of a sealed file
    store.truncate(big, 1_000_000).unwrap();
    store.unlink(t, b"tiny.json").unwrap();
    store.fsync(f).unwrap();
    store.fsync(big).unwrap();
    // and a few that are not fsynced
    let (lost, _) = store.create_file(ROOT_INO, b"lost", 0o644, true).unwrap();
    store.write_at(lost, 0, b"x").unwrap();
    store.rename(ROOT_INO, b"f2", ROOT_INO, b"f3").unwrap();
    let cs = store.commit_stats();
    assert_eq!(cs.periodic_commits, 0, "{cs:?}");
    store.simulate_crash();

    let store = open_store(&base.join("store"), false);
    assert_clean(&store);
    let f2 = store.lookup("/f2").unwrap().expect("renamed file must be back");
    assert_eq!(f2, f);
    let i = store.stat(f2).unwrap();
    assert_eq!((i.mode & 0o7777, i.nlink, i.mtime_ns, i.parent), (0o640, 2, 1_600_000_000_000_000_000, ROOT_INO));
    assert_eq!(i.btime_ns, 1_500_000_000_000_000_000, "birth time replayed from the log");
    assert_eq!(store.lookup("/f-link").unwrap(), Some(f));
    assert_eq!(read_all(&store, f), data);
    assert_eq!(store.xattrs(f).unwrap(), vec![("user.b".to_string(), b"2".to_vec())]);
    assert_eq!(store.lookup("/d2/lnk").unwrap(), Some(l));
    assert_eq!(store.readlink(l).unwrap(), b"../f-link");
    assert_eq!(store.lookup("/d2/g").unwrap(), None);
    assert!(store.stat(g).is_err());
    assert_eq!(store.lookup("/d").unwrap(), None);
    assert_eq!(store.parent_of(d).unwrap(), ROOT_INO);
    let bi = store.stat(big).unwrap();
    assert!(bi.hot && bi.size == 1_000_000);
    let mut expect = fs::read(src.join("a/big.txt")).unwrap();
    expect[..4].copy_from_slice(b"HOT!");
    expect.truncate(1_000_000);
    assert_eq!(read_all(&store, big), expect);
    assert_eq!(store.lookup("/t/tiny.json").unwrap(), None);
    assert_eq!(store.lookup("/lost").unwrap(), None);
    assert_eq!(store.lookup("/f3").unwrap(), None);
    // the log was consumed: a second open replays nothing and the store is still clean
    drop(store);
    let store = open_store(&base.join("store"), false);
    assert_eq!(store.lookup("/f2").unwrap(), Some(f));
    assert_eq!(store.seal_pass(&seal_now()).unwrap().sealed, 2);
    assert_eq!(read_all(&store, big), expect);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn unclean_open_reconciles_hot_sizes_with_hot_files() {
    let base = tmpdir("reconcile");
    let store = open_store(&base.join("store"), true);
    store.set_commit_config(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    std::thread::sleep(Duration::from_millis(100));
    let (a, _) = store.create_file(ROOT_INO, b"a", 0o644, true).unwrap();
    let (b, _) = store.create_file(ROOT_INO, b"b", 0o644, true).unwrap();
    store.write_at(a, 0, &text_like(100_000, 1)).unwrap();
    store.write_at(b, 0, &text_like(100_000, 2)).unwrap();
    store.fsync(a).unwrap();
    store.fsync(b).unwrap();
    store.simulate_crash();
    // what a power loss can leave behind: a's data write lost after its size was logged,
    // b's hot file longer than its logged size
    fs::OpenOptions::new().write(true).open(base.join("store/hot").join(a.to_string())).unwrap().set_len(40_000).unwrap();
    fs::OpenOptions::new().write(true).open(base.join("store/hot").join(b.to_string())).unwrap().set_len(120_000).unwrap();
    let store = open_store(&base.join("store"), false);
    assert_eq!(store.stat(a).unwrap().size, 40_000);
    assert_eq!(store.stat(b).unwrap().size, 120_000);
    assert_eq!(read_all(&store, a), &text_like(100_000, 1)[..40_000]);
    assert_clean(&store);
    drop(store);
    assert!(!base.join("store/kraken.open").exists(), "clean shutdown removes the marker");
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn declined_file_sharing_chunks_never_blocks_a_seal_batch() {
    let base = tmpdir("claims");
    let store = open_store(&base.join("store"), true);
    for round in 0..5u64 {
        // fresh noise each round (otherwise it deduplicates against the previous round: a gain)
        let noise = pseudo_random(2_000_000, 99 + round);
        // compressible head (the decision window sees text), shared incompressible tail
        let mut mixed = text_like(6_000_000, round);
        mixed.extend_from_slice(&noise);
        let (a, _) = store.create_file(ROOT_INO, format!("noise{round}").as_bytes(), 0o644, true).unwrap();
        let (b, _) = store.create_file(ROOT_INO, format!("mixed{round}").as_bytes(), 0o644, true).unwrap();
        store.write_at(a, 0, &noise).unwrap();
        store.write_at(b, 0, &mixed).unwrap();
        let cfg = SealConfig { seal_after: Duration::ZERO, decision_window: 1 << 20, min_gain: 0.05, ..Default::default() };
        let mut sealed_b = false;
        for _ in 0..3 {
            let rep = store.seal_pass(&cfg).expect("a seal pass must never fail because of another file");
            sealed_b |= !store.stat(b).unwrap().hot;
            if sealed_b { break; }
            assert!(rep.retry > 0 || rep.sealed > 0, "{rep:?}");
        }
        assert!(sealed_b, "round {round}");
        // `a` may end up declined (it claimed the shared chunks first) or sealed (b wrote them
        // first, so a is pure dedup gain) — both are right; neither may break b's batch.
        assert_eq!(read_all(&store, b), mixed);
        assert_eq!(read_all(&store, a), noise);
        assert_clean(&store);
        store.unlink(ROOT_INO, format!("noise{round}").as_bytes()).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// Bytes allocated on APFS by everything under `<store>/hot`.
fn hot_dir_alloc(store: &Path) -> u64 {
    use std::os::macos::fs::MetadataExt;
    fs::read_dir(store.join("hot")).unwrap().map(|e| e.unwrap().metadata().unwrap().st_blocks() * 512).sum()
}

/// Range copy-on-write benchmark (run manually: `cargo test --release --test mutable bench_cow -- --ignored --nocapture`):
/// a 2 GB sealed file gets 4 KB writes at 10 random offsets; reports time, bytes materialized in
/// the hot tier, re-seal time and how many chunks changed; content must be byte-identical.
#[test]
#[ignore]
fn bench_cow_random_writes_2gb() {
    let base = tmpdir("bench-cow");
    let store = open_store(&base.join("store"), true);
    const BLOCK: usize = 64 << 20;
    const BLOCKS: usize = 32; // 2 GB
    let (f, _) = store.create_file(ROOT_INO, b"vm.img", 0o644, true).unwrap();
    let mut blocks = Vec::with_capacity(BLOCKS);
    let t0 = std::time::Instant::now();
    for k in 0..BLOCKS {
        let b = text_like(BLOCK, 1000 + k as u64);
        store.write_at(f, (k * BLOCK) as u64, &b).unwrap();
        blocks.push(b);
    }
    eprintln!("wrote 2 GB hot in {:.1}s", t0.elapsed().as_secs_f64());
    let t0 = std::time::Instant::now();
    let rep = store.seal_pass(&seal_now()).unwrap();
    assert_eq!(rep.sealed, 1, "{rep:?}");
    let s0 = store.stats().unwrap();
    let ext0 = store.layout(f).unwrap().extents.len();
    eprintln!("sealed in {:.1}s: {} unique chunks ({:.3} GB raw), {} extents, segments {:.3} GB", t0.elapsed().as_secs_f64(), s0.unique_chunks, s0.unique_raw_bytes as f64 / 1e9, ext0, s0.segment_bytes as f64 / 1e9);
    assert!(!store.stat(f).unwrap().hot);

    // 10 random 4 KB writes
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut offsets = vec![];
    for _ in 0..10 {
        seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
        offsets.push((seed % ((BLOCKS * BLOCK) as u64 - 4096)) & !4095);
    }
    let t0 = std::time::Instant::now();
    for (k, off) in offsets.iter().enumerate() {
        let patch = pseudo_random(4096, 500 + k as u64);
        store.write_at(f, *off, &patch).unwrap();
        let (b, i) = ((*off as usize) / BLOCK, (*off as usize) % BLOCK);
        blocks[b][i..i + 4096].copy_from_slice(&patch);
    }
    let write_t = t0.elapsed();
    store.fsync(f).unwrap();
    let hot_alloc = hot_dir_alloc(&base.join("store"));
    let s1 = store.stats().unwrap();
    eprintln!("10 x 4 KB random writes: {:.3}s, hot tier allocated {:.1} MB, hot files {}, cow files {} ({} overlay bytes), garbage chunks {}", write_t.as_secs_f64(), hot_alloc as f64 / 1048576.0, s1.hot_files, s1.cow_files, s1.cow_bytes, s1.garbage_chunks);
    eprintln!("overlay ranges: {:?}, extents {} -> {}", store.layout(f).unwrap().overlay, ext0, store.layout(f).unwrap().extents.len());
    // content check (random positional reads + full sequential compare)
    for off in &offsets {
        let mut buf = vec![0u8; 8192];
        let o = off.saturating_sub(2048);
        let n = store.read_at(f, o, &mut buf).unwrap();
        let (b, i) = ((o as usize) / BLOCK, (o as usize) % BLOCK);
        assert_eq!(&buf[..n], &blocks[b][i..i + n], "read around {off}");
    }
    let t0 = std::time::Instant::now();
    let rep = store.seal_pass(&seal_now()).unwrap();
    let reseal_t = t0.elapsed();
    let s2 = store.stats().unwrap();
    eprintln!("re-seal: {:.3}s ({rep:?}); chunks {} -> {} (+{} new), segments {:.3} GB, garbage {} chunks {:.1} MB",
        reseal_t.as_secs_f64(), s0.unique_chunks, s2.unique_chunks, rep.chunks_new, s2.segment_bytes as f64 / 1e9, s2.garbage_chunks, s2.garbage_bytes as f64 / 1048576.0);
    assert!(!store.stat(f).unwrap().hot);
    let ext2 = store.layout(f).unwrap().extents.len();
    let old_ids: std::collections::HashSet<[u8; 32]> = std::collections::HashSet::new();
    let _ = old_ids;
    eprintln!("extents after re-seal: {ext2} (before writes {ext0})");
    assert_eq!(hot_dir_alloc(&base.join("store")), 0);
    let t0 = std::time::Instant::now();
    let mut buf = vec![0u8; 8 << 20];
    let mut pos = 0u64;
    while pos < (BLOCKS * BLOCK) as u64 {
        let n = store.read_at(f, pos, &mut buf).unwrap();
        assert!(n > 0);
        let (b, i) = ((pos as usize) / BLOCK, (pos as usize) % BLOCK);
        assert_eq!(&buf[..n], &blocks[b][i..i + n], "mismatch at {pos}");
        pos += n as u64;
    }
    eprintln!("full compare after re-seal OK in {:.1}s", t0.elapsed().as_secs_f64());
    assert_clean(&store);

    // dense phase: 500 random 4 KB writes (~4 MB apart: APFS would zero-fill every gap < 16 MB)
    let t0 = std::time::Instant::now();
    for k in 0..500u64 {
        seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
        let off = (seed % ((BLOCKS * BLOCK) as u64 - 4096)) & !4095;
        let patch = pseudo_random(4096, 9000 + k);
        store.write_at(f, off, &patch).unwrap();
        let (b, i) = ((off as usize) / BLOCK, (off as usize) % BLOCK);
        blocks[b][i..i + 4096].copy_from_slice(&patch);
    }
    store.fsync(f).unwrap();
    let dense_t = t0.elapsed();
    let s3 = store.stats().unwrap();
    eprintln!("500 x 4 KB random writes: {:.3}s, hot tier allocated {:.1} MB for {:.1} MB of overlay ranges",
        dense_t.as_secs_f64(), hot_dir_alloc(&base.join("store")) as f64 / 1048576.0, s3.cow_bytes as f64 / 1048576.0);
    let t0 = std::time::Instant::now();
    let rep = store.seal_pass(&seal_now()).unwrap();
    eprintln!("re-seal after 500 writes: {:.3}s, {} new chunks", t0.elapsed().as_secs_f64(), rep.chunks_new);
    let mut pos = 0u64;
    while pos < (BLOCKS * BLOCK) as u64 {
        let n = store.read_at(f, pos, &mut buf).unwrap();
        let (b, i) = ((pos as usize) / BLOCK, (pos as usize) % BLOCK);
        assert_eq!(&buf[..n], &blocks[b][i..i + n], "mismatch at {pos}");
        pos += n as u64;
    }
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}


fn check_windows(st: &Store, ino: u64, model: &[u8], windows: &[(u64, usize)]) {
    for &(off, len) in windows {
        let mut buf = vec![0u8; len];
        let n = st.read_at(ino, off, &mut buf).unwrap();
        let end = (off as usize + len).min(model.len());
        let expect = if (off as usize) < model.len() { &model[off as usize..end] } else { &[][..] };
        assert_eq!(n, expect.len(), "read length at {off}+{len}");
        assert!(&buf[..n] == expect, "content mismatch in window {off}+{len}");
    }
}

#[test]
fn range_cow_writes_truncates_and_reseal_touch_only_their_ranges() {
    let _heavy = heavy();
    let base = tmpdir("cow");
    let src = base.join("src");
    fs::create_dir_all(&src).unwrap();
    let orig = text_like(20 << 20, 100);
    fs::write(src.join("big.img"), &orig).unwrap();
    fs::write(src.join("dup.img"), &orig).unwrap();
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let f = store.lookup("/t/big.img").unwrap().unwrap();
    let dup = store.lookup("/t/dup.img").unwrap().unwrap();
    let ext0: std::collections::HashSet<(u64, [u8; 32])> = store.layout(f).unwrap().extents.iter().map(|e| (e.0, e.1)).collect();
    let chunks0 = store.stats().unwrap().unique_chunks;
    let mut model = orig.clone();
    let put = |model: &mut Vec<u8>, off: usize, data: &[u8]| {
        if model.len() < off + data.len() { model.resize(off + data.len(), 0); }
        model[off..off + data.len()].copy_from_slice(data);
    };

    // a small patch: the file stays sealed, one chunk-aligned range goes to the overlay
    store.write_at(f, 5_000_000, b"PATCHED").unwrap();
    put(&mut model, 5_000_000, b"PATCHED");
    let i = store.stat(f).unwrap();
    assert!(!i.hot && i.cow && i.size == orig.len() as u64, "{i:?}");
    let l = store.layout(f).unwrap();
    assert_eq!(l.overlay.len(), 1);
    let (o, len) = l.overlay[0];
    assert!(o <= 5_000_000 && o + len >= 5_000_007 && len <= 512 << 10, "range {o}+{len} must be chunk-aligned and small");
    let alloc = hot_dir_alloc(&base.join("store"));
    assert!(alloc < 1 << 20, "no full copy: {alloc} bytes allocated, overlay {:?}", store.layout(f).unwrap().overlay);
    assert_eq!(store.stats().unwrap().hot_files, 0);
    assert_eq!(read_all(&store, f), model);
    assert_eq!(read_all(&store, dup), orig, "the duplicate must be untouched");
    assert_clean(&store);

    // more writes: spanning many chunks, at offset 0, at the last byte, inside an existing range
    let big_patch = pseudo_random(600_000, 5);
    store.write_at(f, 9_000_000, &big_patch).unwrap();
    put(&mut model, 9_000_000, &big_patch);
    store.write_at(f, 0, b"HEAD").unwrap();
    put(&mut model, 0, b"HEAD");
    let last = orig.len() - 3;
    store.write_at(f, last as u64, b"END").unwrap();
    put(&mut model, last, b"END");
    let ranges = store.layout(f).unwrap().overlay.len();
    store.write_at(f, 5_000_003, b"--").unwrap();
    put(&mut model, 5_000_003, b"--");
    assert_eq!(store.layout(f).unwrap().overlay.len(), ranges, "write inside an overlay range needs no copy-on-write");
    // positional reads straddling overlay/sealed boundaries
    let mut windows = vec![(0u64, 100usize), (4_900_000, 300_000), (8_999_990, 700_000), (last as u64 - 10, 100)];
    for r in store.layout(f).unwrap().overlay.iter() {
        windows.push((r.0.saturating_sub(1000), 2000));
        windows.push((r.0 + r.1 - 1000, 2000));
    }
    check_windows(&store, f, &model, &windows);
    assert_eq!(read_all(&store, f), model);
    assert_clean(&store);

    // extending write with a gap: the gap reads as zeros
    let size = model.len();
    store.write_at(f, (size + 100_000) as u64, b"TAIL").unwrap();
    put(&mut model, size + 100_000, b"TAIL");
    assert!(!store.stat(f).unwrap().hot);
    assert_eq!(read_all(&store, f), model);
    assert_clean(&store);

    // shrink in the middle of a sealed extent, grow again (zeros), write into the grown area
    store.truncate(f, 15_123_457).unwrap();
    model.truncate(15_123_457);
    assert!(!store.stat(f).unwrap().hot);
    assert_eq!(read_all(&store, f), model);
    assert_clean(&store);
    store.truncate(f, 17_000_000).unwrap();
    model.resize(17_000_000, 0);
    assert_eq!(read_all(&store, f), model);
    store.write_at(f, 16_000_000, b"GROWN").unwrap();
    put(&mut model, 16_000_000, b"GROWN");
    // shrink inside an overlay range: the leftover overlay bytes must not come back on growth
    store.truncate(f, 9_300_000).unwrap();
    model.truncate(9_300_000);
    store.truncate(f, 9_500_000).unwrap();
    model.resize(9_500_000, 0);
    assert_eq!(read_all(&store, f), model);
    assert!(!store.stat(f).unwrap().hot, "large files are never materialized");
    assert!(hot_dir_alloc(&base.join("store")) < 2 << 20);
    assert_clean(&store);

    // re-seal: only the overlay ranges are chunked; the rest keeps its chunks
    let rep = store.seal_pass(&seal_now()).unwrap();
    assert_eq!((rep.sealed, rep.cow_sealed), (1, 1), "{rep:?}");
    let covered: u64 = rep.sealed_bytes;
    assert!(covered < 3 << 20, "only overlay ranges are re-chunked: {rep:?}");
    let i = store.stat(f).unwrap();
    assert!(!i.hot && !i.cow);
    assert!(!base.join("store/hot").join(f.to_string()).exists());
    assert_eq!(read_all(&store, f), model);
    let kept = store.layout(f).unwrap().extents.iter().filter(|e| ext0.contains(&(e.0, e.1))).count();
    let total = store.layout(f).unwrap().extents.len();
    assert!(kept + 20 >= total, "untouched extents keep their chunks: {kept} of {total}");
    assert!(store.stats().unwrap().unique_chunks <= chunks0 + 20);
    assert_clean(&store);
    drop(store);
    let store = open_store(&base.join("store"), false);
    assert_eq!(read_all(&store, f), model);
    assert_eq!(read_all(&store, dup), orig);
    assert_clean(&store);

    // a copy-on-write file truncated below COW_MIN stays copy-on-write (no destructive copy);
    // the next write materializes the (now small) file
    store.write_at(f, 100, b"x").unwrap();
    put(&mut model, 100, b"x");
    assert!(store.stat(f).unwrap().cow);
    store.truncate(f, 1_000_000).unwrap();
    model.truncate(1_000_000);
    let i = store.stat(f).unwrap();
    assert!(!i.hot && i.cow, "{i:?}");
    assert_eq!(read_all(&store, f), model);
    assert_clean(&store);
    store.write_at(f, 999_000, b"small now").unwrap();
    put(&mut model, 999_000, b"small now");
    let i = store.stat(f).unwrap();
    assert!(i.hot && !i.cow, "{i:?}");
    assert_eq!(read_all(&store, f), model);
    assert_clean(&store);
    store.seal_pass(&seal_now()).unwrap();
    assert_eq!(read_all(&store, f), model);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn range_cow_survives_crash_with_intent_log_replay() {
    let _heavy = heavy();
    let base = tmpdir("cow-crash");
    let src = base.join("src");
    fs::create_dir_all(&src).unwrap();
    let a0 = text_like(12 << 20, 200);
    let b0 = text_like(12 << 20, 210);
    fs::write(src.join("a"), &a0).unwrap();
    fs::write(src.join("b"), &b0).unwrap();
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let a = store.lookup("/t/a").unwrap().unwrap();
    let b = store.lookup("/t/b").unwrap().unwrap();
    store.set_commit_config(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    std::thread::sleep(Duration::from_millis(100));
    let mut ma = a0.clone();
    store.write_at(a, 1_000_000, b"DURABLE").unwrap();
    ma[1_000_000..1_000_007].copy_from_slice(b"DURABLE");
    store.truncate(a, 11_000_001).unwrap();
    ma.truncate(11_000_001);
    store.write_at(a, 11_500_000, b"EXT").unwrap();
    ma.resize(11_500_003, 0);
    ma[11_500_000..].copy_from_slice(b"EXT");
    store.fsync(a).unwrap();
    // not committed: another patch of a, and the first copy-on-write of b
    store.write_at(a, 3_000_000, b"LOST").unwrap();
    store.write_at(b, 2_000_000, b"LOST").unwrap();
    assert!(store.stat(b).unwrap().cow);
    store.simulate_crash();

    let store = open_store(&base.join("store"), false);
    assert_clean(&store);
    let ia = store.stat(a).unwrap();
    assert!(ia.cow && ia.size == ma.len() as u64, "{ia:?}");
    assert_eq!(read_all(&store, a), ma);
    let ib = store.stat(b).unwrap();
    assert!(!ib.cow && !ib.hot, "uncommitted copy-on-write rolls back: {ib:?}");
    assert_eq!(read_all(&store, b), b0);
    assert!(!base.join("store/hot").join(b.to_string()).exists(), "orphan overlay removed");
    let rep = store.seal_pass(&seal_now()).unwrap();
    assert_eq!(rep.cow_sealed, 1, "{rep:?}");
    assert_eq!(read_all(&store, a), ma);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn range_cow_write_racing_seal_and_readers() {
    let _heavy = heavy();
    let base = tmpdir("cow-race");
    let store = open_store(&base.join("store"), true);
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let data = text_like(48 << 20, 300);
    store.write_at(f, 0, &data).unwrap();
    store.seal_pass(&seal_now()).unwrap();
    assert!(!store.stat(f).unwrap().hot);
    let mut expect = data.clone();
    let mut raced_total = 0;
    let stable_windows: std::sync::Mutex<Vec<(u64, usize)>> = std::sync::Mutex::new(vec![(0, 1 << 20)]);
    for round in 0..8u64 {
        let patch = format!("ROUND-{round}-PATCH");
        let off = 4_000_000 * (round + 1) + 12_345;
        let snapshot = expect.clone();
        expect[off as usize..off as usize + patch.len()].copy_from_slice(patch.as_bytes());
        let windows = stable_windows.lock().unwrap().clone();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            let st = &store;
            let (stop, snapshot, windows) = (&stop, &snapshot, &windows);
            let w = s.spawn(move || {
                std::thread::sleep(Duration::from_millis(2 * round));
                st.write_at(f, off, patch.as_bytes()).unwrap();
            });
            // readers of ranges that do not change this round: must always see stable content
            let reader = s.spawn(move || {
                let mut n = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || n < 3 {
                    check_windows(st, f, snapshot, windows);
                    n += 1;
                }
            });
            let rep = st.seal_pass(&seal_now()).unwrap();
            raced_total += rep.raced;
            w.join().unwrap();
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            reader.join().unwrap();
        });
        stable_windows.lock().unwrap().push((off - 70_000, 140_000));
        assert_eq!(read_all(&store, f), expect, "round {round}");
        assert_clean(&store);
    }
    store.seal_pass(&seal_now()).unwrap();
    let i = store.stat(f).unwrap();
    assert!(!i.hot && !i.cow);
    assert_eq!(read_all(&store, f), expect);
    eprintln!("cow seal/write races observed: {raced_total}");
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

fn remove_tree(st: &Store, parent: u64, name: &[u8]) {
    let ino = st.lookup_child(parent, name).unwrap().unwrap();
    if st.stat(ino).unwrap().kind == Kind::Dir {
        for (child, _) in st.read_dir(ino).unwrap() {
            remove_tree(st, ino, &child);
        }
    }
    st.remove(parent, name).unwrap();
}

/// keep/: files that stay (with duplicates); gone/: distinct data that is deleted (> 50 % of
/// the segment bytes once removed).
fn build_gc_tree(root: &Path) {
    fs::create_dir_all(root.join("keep/sub")).unwrap();
    fs::create_dir_all(root.join("gone/sub")).unwrap();
    let big = text_like(6_000_000, 40);
    fs::write(root.join("keep/big.txt"), &big).unwrap();
    fs::write(root.join("keep/sub/big-copy.txt"), &big).unwrap();
    fs::write(root.join("keep/noise.bin"), pseudo_random(2_000_000, 41)).unwrap();
    fs::write(root.join("keep/tiny"), b"tiny file").unwrap();
    // shares its first half with keep/big.txt: those chunks must survive
    let mut half = big[..3_000_000].to_vec();
    half.extend_from_slice(&text_like(3_000_000, 42));
    fs::write(root.join("gone/half-shared.txt"), &half).unwrap();
    fs::write(root.join("gone/text.txt"), text_like(20_000_000, 43)).unwrap();
    fs::write(root.join("gone/sub/noise.bin"), pseudo_random(9_000_000, 44)).unwrap();
}

fn keep_contents(st: &Store) -> Vec<(u64, Vec<u8>)> {
    st.walk_files().unwrap().into_iter().filter(|(p, _, _)| p.starts_with("/t/keep")).map(|(_, ino, _)| (ino, read_all(st, ino))).collect()
}

#[test]
fn compaction_reclaims_garbage_while_readers_writers_and_sealer_run() {
    let _heavy = heavy();
    use kraken_core::store::CompactPolicy;
    let base = tmpdir("compact");
    let src = base.join("src");
    build_gc_tree(&src);
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let keep = keep_contents(&store);
    let gone_text = fs::read(src.join("gone/text.txt")).unwrap();
    // a copy-on-write file (sealed, then patched) whose overlay the sealer re-seals meanwhile
    let big = store.lookup("/t/keep/big.txt").unwrap().unwrap();
    let mut big_model = fs::read(src.join("keep/big.txt")).unwrap();
    remove_tree(&store, store.lookup("/t").unwrap().unwrap(), b"gone");
    let s1 = store.stats().unwrap();
    eprintln!("before: segments {} garbage {} ({} chunks) unindexed {}", s1.segment_bytes, s1.garbage_bytes, s1.garbage_chunks, s1.unindexed_bytes);
    assert!(s1.garbage_bytes * 2 > s1.segment_bytes, "{s1:?}");
    let dry = store.compact(&CompactPolicy { dry_run: true, ..Default::default() }).unwrap();
    assert_eq!(dry.candidates.len(), 1);
    assert_eq!(store.stats().unwrap().segment_bytes, s1.segment_bytes, "dry run changes nothing");

    let stop = std::sync::atomic::AtomicBool::new(false);
    let report = std::thread::scope(|s| {
        let st = &store;
        let stop = &stop;
        // readers: cached layouts go stale when the segment is retired
        let keep = &keep;
        let readers: Vec<_> = (0..3).map(|_| s.spawn(move || {
            let mut rounds = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) || rounds < 2 {
                for (ino, data) in keep.iter().filter(|(i, _)| *i != big) {
                    assert!(read_all(st, *ino) == *data, "reader saw wrong content of inode {ino}");
                }
                rounds += 1;
            }
            rounds
        })).collect();
        // sealer: a new file with the deleted content deduplicates against garbage chunks
        // (resurrection) while compaction wants to drop them
        let gone_text = &gone_text;
        let sealer = s.spawn(move || {
            let (f, _) = st.create_file(ROOT_INO, b"resurrected.txt", 0o644, true).unwrap();
            st.write_at(f, 0, gone_text).unwrap();
            let mut passes = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) || passes < 2 {
                st.seal_pass(&seal_now()).unwrap();
                passes += 1;
            }
            f
        });
        let big_model = &mut big_model;
        let writer = s.spawn(move || {
            let mut k = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) || k < 5 {
                let off = (k * 700_001) % 5_900_000;
                let patch = format!("W{k:06}");
                st.write_at(big, off, patch.as_bytes()).unwrap();
                big_model[off as usize..off as usize + patch.len()].copy_from_slice(patch.as_bytes());
                k += 1;
            }
        });
        std::thread::sleep(Duration::from_millis(30));
        let r = st.compact(&CompactPolicy::default()).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let rounds: Vec<_> = readers.into_iter().map(|h| h.join().unwrap()).collect();
        let f = sealer.join().unwrap();
        writer.join().unwrap();
        eprintln!("reader rounds {rounds:?}");
        (r, f)
    });
    let (r, resurrected) = report;
    eprintln!("{r:?}");
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
    assert!(r.segments_compacted >= 1 && r.records_copied > 0 && r.garbage_records_dropped > 0, "{r:?}");
    assert_eq!(read_all(&store, big), big_model);
    assert_eq!(read_all(&store, resurrected), gone_text);
    for (ino, data) in &keep {
        if *ino != big { assert!(read_all(&store, *ino) == *data); }
    }
    assert_clean(&store);
    // everything sealed and compacted once more: no garbage from the original data is left
    store.seal_pass(&seal_now()).unwrap();
    store.compact(&CompactPolicy { min_garbage_fraction: 0.0, min_unindexed_bytes: 1, ..Default::default() }).unwrap();
    let s2 = store.stats().unwrap();
    eprintln!("after: segments {} garbage {} unindexed {} (reclaimed {})", s2.segment_bytes, s2.garbage_bytes, s2.unindexed_bytes, r.bytes_reclaimed());
    assert_eq!((s2.garbage_chunks, s2.unindexed_bytes), (0, 0), "{s2:?}");
    assert!(s2.segment_bytes < s1.segment_bytes - s1.garbage_bytes + gone_text.len() as u64 / 4, "{s2:?} vs {s1:?}");
    assert_clean(&store);
    drop(store);
    let store = open_store(&base.join("store"), false);
    assert_eq!(read_all(&store, big), big_model);
    for (ino, data) in &keep {
        if *ino != big { assert!(read_all(&store, *ino) == *data); }
    }
    assert_clean(&store);
    assert!(store.compact(&CompactPolicy::default()).unwrap().candidates.is_empty());
    fs::remove_dir_all(&base).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

#[test]
fn compaction_killed_at_any_stage_leaves_a_consistent_store() {
    let _heavy = heavy();
    use kraken_core::store::CompactPolicy;
    use std::io::{BufRead, BufReader};
    let base = tmpdir("compact-kill");
    let src = base.join("src");
    build_gc_tree(&src);
    let master = base.join("master");
    {
        let store = open_store(&master, true);
        store.import_tree(&src, "t", |_| {}).unwrap();
        remove_tree(&store, store.lookup("/t").unwrap().unwrap(), b"gone");
    }
    let expect = { let st = open_store(&master, false); keep_contents(&st) };
    let exe = env!("CARGO_BIN_EXE_kraken");
    let stages = ["planned", "copying", "copied", "synced", "committed", "old segments deleted"];
    let master_stats = { let st = open_store(&master, false); st.stats().unwrap() };
    let master_segments: Vec<_> = fs::read_dir(master.join("segments")).unwrap().map(|e| e.unwrap().file_name()).collect();
    let mut cases: Vec<(String, Option<&str>, u64)> = stages.iter().map(|s| (format!("stage {s}"), Some(*s), 0)).collect();
    for ms in [5u64, 40, 120] {
        cases.push((format!("kill after {ms} ms"), None, ms));
    }
    for (label, stage, delay) in cases {
        let dir = base.join("case");
        let _ = fs::remove_dir_all(&dir);
        copy_dir(&master, &dir);
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["compact", dir.to_str().unwrap(), "--threads", "2", "--cache-mb", "16"]);
        if stage.is_some() {
            cmd.args(["--stage-pause-ms", "250"]);
        }
        let mut child = cmd.stderr(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        if let Some(stage) = stage {
            let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
            loop {
                let line = lines.next().expect("compaction ended before the stage").unwrap();
                if line.strip_prefix("kraken-compact-stage: ").is_some_and(|l| l.starts_with(stage)) {
                    break;
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(delay));
        }
        child.kill().unwrap(); // SIGKILL
        let status = child.wait().unwrap();
        let st = open_store(&dir, false);
        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "{label} ({status}): fsck {problems:?}");
        let (_, _, errors) = st.scrub().unwrap();
        assert!(errors.is_empty(), "{label}: scrub {errors:?}");
        let got = keep_contents(&st);
        assert!(got == expect, "{label}: content differs after the kill");
        let s = st.stats().unwrap();
        eprintln!("{label} ({status}): segments {} garbage {} unindexed {}", s.segment_bytes, s.garbage_bytes, s.unindexed_bytes);
        let old_present = master_segments.iter().all(|n| dir.join("segments").join(n).exists());
        match stage {
            Some("planned" | "copying" | "copied" | "synced") => {
                assert!(old_present && s.garbage_bytes == master_stats.garbage_bytes, "{label}: before the commit nothing may change: {s:?}");
            }
            Some("committed" | "old segments deleted") => {
                assert!(!old_present, "{label}: retired segments must be gone after reopen");
                assert_eq!((s.garbage_chunks, s.unindexed_bytes), (0, 0), "{label}: {s:?}");
            }
            _ => {}
        }
        // and a new compaction finishes the job
        let r = st.compact(&CompactPolicy { min_garbage_fraction: 0.0, min_unindexed_bytes: 1, ..Default::default() }).unwrap();
        assert!(r.skipped.is_empty(), "{label}: {:?}", r.skipped);
        let s = st.stats().unwrap();
        assert_eq!((s.garbage_chunks, s.unindexed_bytes), (0, 0), "{label}: {s:?}");
        assert!(keep_contents(&st) == expect, "{label}: content after second compaction");
        assert_clean(&st);
        drop(st);
    }
    fs::remove_dir_all(&base).unwrap();
}

unsafe extern "C" {
    #[link_name = "sync"]
    fn libc_sync();
}

/// Hot-tier write path vs plain APFS (run manually with --ignored --nocapture): 4 GB of 1 MB
/// sequential writes (the NFS client's wsize), then the same as in-place rewrites.
#[test]
#[ignore]
fn bench_hot_write_path() {
    use std::os::unix::fs::FileExt;
    let base = tmpdir("bench-write");
    let block: Vec<u8> = pseudo_random(1 << 20, 3);
    const N: u64 = 4096;
    let gbps = |t: std::time::Duration| (N as f64 / 1024.0) / t.as_secs_f64();
    for round in 0..2 {
        unsafe { libc_sync() };
        std::thread::sleep(Duration::from_secs(3));
        let p = base.join(format!("plain{round}"));
        let f = fs::OpenOptions::new().create(true).write(true).truncate(true).open(&p).unwrap();
        let t0 = std::time::Instant::now();
        for k in 0..N { f.write_all_at(&block, k << 20).unwrap(); }
        let t_plain = t0.elapsed();
        let t0 = std::time::Instant::now();
        for k in 0..N { f.write_all_at(&block, k << 20).unwrap(); }
        let t_plain_re = t0.elapsed();
        drop(f);
        fs::remove_file(&p).unwrap();
        unsafe { libc_sync() };
        std::thread::sleep(Duration::from_secs(3));

        eprintln!("round {round}: APFS pwrite {:.2} GB/s (rewrite {:.2})", gbps(t_plain), gbps(t_plain_re));
        let variants: Vec<(&str, Option<CommitConfig>)> = vec![
            ("default (log F_FULLFSYNC every 50 ms)", None),
            ("periodic F_BARRIERFSYNC", Some(CommitConfig { periodic: kraken_core::store::SyncMode::Barrier, ..Default::default() })),
            ("no periodic flush/checkpoint", Some(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() })),
        ];
        for (label, cfg) in variants {
            let dir = base.join(format!("store{round}"));
            let store = open_store(&dir, true);
            if let Some(c) = cfg { store.set_commit_config(c); std::thread::sleep(Duration::from_millis(100)); }
            let (ino, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
            let t0 = std::time::Instant::now();
            for k in 0..N { store.write_at(ino, k << 20, &block).unwrap(); }
            let t_eng = t0.elapsed();
            let cs = store.commit_stats();
            let t0 = std::time::Instant::now();
            for k in 0..N { store.write_at(ino, k << 20, &block).unwrap(); }
            let t_eng_re = t0.elapsed();
            eprintln!("   engine [{label}]: write_at {:.2} GB/s (rewrite {:.2}); {} mutations, {} log flushes, {} checkpoints",
                gbps(t_eng), gbps(t_eng_re), cs.mutations, cs.log_flushes, cs.periodic_commits);
            drop(store);
            fs::remove_dir_all(&dir).unwrap();
            unsafe { libc_sync() };
            std::thread::sleep(Duration::from_secs(3));
        }
    }
    fs::remove_dir_all(&base).unwrap();
}

#[test]
#[ignore]
fn bench_write_meta_txn() {
    let base = tmpdir("bench-meta");
    let store = open_store(&base.join("store"), true);
    let (ino, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    for round in 0..3 {
        let start = store.stat(ino).unwrap().size;
        let t0 = std::time::Instant::now();
        for k in 0..20_000u64 { store.write_at(ino, start + k, b"x").unwrap(); }
        let el = t0.elapsed();
        eprintln!("round {round}: {:.1} µs per extending 1-byte write", el.as_secs_f64() * 1e6 / 20_000.0);
    }
    drop(store);
    fs::remove_dir_all(&base).unwrap();
}

/// `shutdown()` closes redb even while the store is still referenced (the daemons end with
/// exit(), never dropping it): the header's recovery flag is clear, so the next open does not
/// repair the whole database (~27 s for 2.3 GB of metadata). Afterwards transactions fail
/// cleanly instead of touching a closed database.
#[test]
fn shutdown_closes_redb_so_the_next_open_needs_no_repair() {
    let dir = tmpdir("redb-close");
    let store = std::sync::Arc::new(open_store(&dir, true));
    store.mkdir(ROOT_INO, b"docs", 0o755).unwrap();
    let recovery_flag = || fs::read(dir.join("kraken.redb")).unwrap()[9] & 2 != 0;
    assert!(recovery_flag(), "a writable open database carries the recovery flag");
    let still_referenced = store.clone();
    store.shutdown().unwrap();
    assert!(!recovery_flag(), "shutdown must leave a cleanly closed database");
    // A mutation after shutdown fails and leaves nothing behind (not even for log replay).
    assert!(still_referenced.mkdir(ROOT_INO, b"late", 0o755).is_err());
    std::mem::forget(still_referenced); // like exit(): never dropped
    std::mem::forget(store);
    let reopened = open_store(&dir, false);
    assert!(reopened.lookup("/docs").unwrap().is_some());
    assert!(reopened.lookup("/late").unwrap().is_none());
    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
}

/// fcntl(F_FULLFSYNC) through the kext reaches `fsync_full`: the data is on the media (a crash
/// right after keeps it), also when a plain fsync already ran.
#[test]
fn fsync_full_makes_data_durable() {
    let base = tmpdir("fsync-full");
    let store = open_store(&base.join("store"), true);
    let (f, _) = store.create_file(ROOT_INO, b"db.sqlite", 0o644, true).unwrap();
    let data = text_like(200_000, 7);
    store.write_at(f, 0, &data).unwrap();
    store.fsync(f).unwrap();
    store.fsync_full(f).unwrap();
    store.write_at(f, 200_000, b"tail").unwrap();
    store.fsync_full(f).unwrap();
    store.simulate_crash();
    let reopened = open_store(&base.join("store"), false);
    let ino = reopened.lookup("/db.sqlite").unwrap().unwrap();
    let mut want = data.clone();
    want.extend_from_slice(b"tail");
    assert_eq!(read_all(&reopened, ino), want);
    drop(reopened);
    let _ = fs::remove_dir_all(&base);
}

/// A file deleted and compacted away while a scrub runs (its chunks dropped as garbage, their
/// segments unlinked, the survivors moved): the scrub reads its snapshot's locations, finds the
/// segments gone and must report nothing — the dropped chunks were garbage and no file points at
/// them; the moved ones are verified where they live now. (A 9-minute scrub of the user's disk
/// reported 55 such chunks of photos converted to JPEG XL meanwhile as errors.)
#[test]
fn scrub_racing_a_deletion_and_compaction_reports_nothing() {
    let _h = heavy();
    let base = tmpdir("scrub-race");
    let st = open_store(&base.join("store"), true);
    let (gone, _) = st.create_file(ROOT_INO, b"gone.jpg", 0o644, true).unwrap();
    let (kept, _) = st.create_file(ROOT_INO, b"kept.bin", 0o644, true).unwrap();
    let (gone_data, kept_data) = (pseudo_random(6 << 20, 3), text_like(6 << 20, 4));
    st.write_at(gone, 0, &gone_data).unwrap();
    st.write_at(kept, 0, &kept_data).unwrap();
    st.seal_pass(&seal_now()).unwrap();
    st.checkpoint().unwrap();
    let report = std::sync::Arc::new(std::sync::Mutex::new(None));
    let r2 = report.clone();
    st.test_after_scrub_snapshot(move |s| {
        s.unlink(ROOT_INO, b"gone.jpg").unwrap();
        let r = s.compact(&kraken_core::store::CompactPolicy { min_garbage_fraction: 0.0, min_unindexed_bytes: 1, ..Default::default() }).unwrap();
        *r2.lock().unwrap() = Some(r);
    });
    let (_, _, errors) = st.scrub().unwrap();
    let r = report.lock().unwrap().take().expect("the hook ran");
    assert!(r.segments_compacted >= 1 && r.garbage_records_dropped > 0 && r.records_copied > 0, "{r:?}");
    assert!(errors.is_empty(), "scrub: {errors:?}");
    assert!(read_all(&st, kept) == kept_data);
    assert_clean(&st);
    // A segment that is really gone while a file still points at it is still reported (closed
    // first: an open segment fd keeps an unlinked file readable).
    drop(st);
    for e in fs::read_dir(base.join("store/segments")).unwrap() {
        fs::remove_file(e.unwrap().path()).unwrap();
    }
    let st = open_store(&base.join("store"), false);
    let (_, _, errors) = st.scrub().unwrap();
    assert!(!errors.is_empty() && errors.iter().all(|e| e.contains("No such file")), "{errors:?}");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}
