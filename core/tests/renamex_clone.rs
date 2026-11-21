//! renamex_np(RENAME_EXCL / RENAME_SWAP) and clonefile(2) in the store: exact semantics, the
//! intent log reproducing them after a kill -9, shared chunks counted right (fsck), clones
//! independent of their source.

use kraken_core::codec::Codec;
use kraken_core::meta::{Kind, ROOT_INO};
use kraken_core::profile::Profile;
use kraken_core::store::{CloneAttr, CloneOutcome, FsError, SealConfig, SetAttr, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-rxc-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn text(len: usize, seed: u64) -> Vec<u8> {
    let words: [&[u8]; 8] = [b"alpha ", b"beta ", b"gamma\n", b"delta ", b"{\"k\": 1} ", b"return x;\n", b"0x7f3a ", b"kraken "];
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(words[(x & 7) as usize]);
    }
    out.truncate(len);
    out
}

fn open_store(dir: &Path, create: bool) -> Store {
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(1);
    s.cache_bytes = 64 << 20;
    if create { Store::create(dir, s).unwrap() } else { Store::open(dir, s).unwrap() }
}

fn seal_now() -> SealConfig {
    SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }
}

fn read_all(st: &Store, ino: u64) -> Vec<u8> {
    let size = st.stat(ino).unwrap().size as usize;
    let mut out = vec![0u8; size];
    let mut at = 0;
    while at < size {
        let n = st.read_at(ino, at as u64, &mut out[at..(at + (4 << 20)).min(size)]).unwrap();
        assert!(n > 0);
        at += n;
    }
    out
}

fn file(st: &Store, dir: u64, name: &[u8], data: &[u8]) -> u64 {
    let (ino, _) = st.create_file(dir, name, 0o644, true).unwrap();
    for (i, c) in data.chunks(1 << 20).enumerate() {
        st.write_at(ino, (i << 20) as u64, c).unwrap();
    }
    ino
}

fn names(st: &Store, dir: u64) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = st.read_dir(dir).unwrap().into_iter().map(|e| e.0).collect();
    v.sort();
    v
}

fn child(st: &Store, dir: u64, name: &[u8]) -> Option<u64> {
    st.lookup_child(dir, name).unwrap()
}

fn fs_err(e: &anyhow::Error) -> Option<FsError> {
    FsError::of(e)
}

fn assert_clean(st: &Store, when: &str) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "{when}: fsck {problems:?}");
    let (_, _, errors) = st.scrub().unwrap();
    assert!(errors.is_empty(), "{when}: scrub {errors:?}");
}

#[test]
fn rename_excl_refuses_a_taken_name_inside_the_transaction() {
    let _s = serial();
    let dir = tmpdir("excl");
    let st = open_store(&dir.join("store"), true);
    let a = file(&st, ROOT_INO, b"a", b"one");
    file(&st, ROOT_INO, b"b", b"two");
    // Taken (also by another spelling): Exists, nothing changes.
    for to in [&b"b"[..], b"B"] {
        let e = st.rename_excl(ROOT_INO, b"a", ROOT_INO, to).unwrap_err();
        assert!(matches!(fs_err(&e), Some(FsError::Exists)), "{e:#}");
    }
    // Another name of the same inode (a hard link) is taken too.
    st.link(a, ROOT_INO, b"a2").unwrap();
    assert!(matches!(fs_err(&st.rename_excl(ROOT_INO, b"a", ROOT_INO, b"a2").unwrap_err()), Some(FsError::Exists)));
    // A new name, and a change of spelling of the entry itself: allowed.
    let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    st.rename_excl(ROOT_INO, b"a", d, b"moved").unwrap();
    assert_eq!(child(&st, d, b"moved"), Some(a));
    st.rename_excl(d, b"moved", d, b"Moved").unwrap();
    assert_eq!(names(&st, d), vec![b"Moved".to_vec()]);
    // Replayed from the log after a kill -9: the same result.
    st.sync().unwrap();
    st.simulate_kill9();
    let st = open_store(&dir.join("store"), false);
    assert_eq!(child(&st, d, b"Moved"), Some(a));
    assert_eq!(child(&st, ROOT_INO, b"a"), None);
    assert_eq!(read_all(&st, a), b"one");
    assert_clean(&st, "after replay");
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rename_swap_exchanges_two_entries_atomically() {
    let _s = serial();
    let dir = tmpdir("swap");
    let root = dir.join("store");
    let st = open_store(&root, true);
    let (d1, _) = st.mkdir(ROOT_INO, b"d1", 0o755).unwrap();
    let (d2, _) = st.mkdir(ROOT_INO, b"d2", 0o755).unwrap();
    let f = file(&st, d1, b"doc.txt", b"new version");
    let g = file(&st, d2, b"Doc.TXT", b"old version");
    let (sub, _) = st.mkdir(d2, b"sub", 0o755).unwrap();
    file(&st, sub, b"inner", b"inner");
    // Two files in different folders: each name now shows the other file; spellings stay.
    st.rename_swap(d1, b"doc.txt", d2, b"doc.txt").unwrap();
    assert_eq!(child(&st, d1, b"doc.txt"), Some(g));
    assert_eq!(child(&st, d2, b"Doc.TXT"), Some(f));
    assert_eq!(names(&st, d2), vec![b"Doc.TXT".to_vec(), b"sub".to_vec()]);
    assert_eq!(st.stat(g).unwrap().parent, d1);
    // A file and a directory: the directory's ".." follows.
    st.rename_swap(d1, b"doc.txt", d2, b"sub").unwrap();
    assert_eq!(child(&st, d1, b"doc.txt"), Some(sub));
    assert_eq!(st.stat(sub).unwrap().parent, d1);
    assert_eq!(child(&st, d2, b"sub"), Some(g));
    // Refused: a missing entry, a directory swapped into its own subtree.
    assert!(matches!(fs_err(&st.rename_swap(d1, b"nope", d2, b"sub").unwrap_err()), Some(FsError::NotFound)));
    // (sub is d1/doc.txt now: swapping d1 with sub/inner would put d1 inside itself.)
    let e = st.rename_swap(ROOT_INO, b"d1", sub, b"inner").unwrap_err();
    assert!(matches!(fs_err(&e), Some(FsError::Invalid)), "{e:#}");
    let (deeper, _) = st.mkdir(sub, b"deeper", 0o755).unwrap();
    let e = st.rename_swap(d1, b"doc.txt", deeper, b"nothing").unwrap_err();
    assert!(matches!(fs_err(&e), Some(FsError::NotFound)), "{e:#}");
    // The same inode under both names: nothing to do.
    st.link(f, d1, b"f-again").unwrap();
    st.rename_swap(d1, b"f-again", d2, b"Doc.TXT").unwrap();
    assert_eq!(child(&st, d1, b"f-again"), Some(f));
    // After a kill -9 the log reproduces every swap.
    let expect = [(d1, &b"doc.txt"[..], sub), (d2, b"sub", g), (d2, b"Doc.TXT", f)];
    st.sync().unwrap();
    st.simulate_kill9();
    let st = open_store(&root, false);
    for (d, n, want) in expect {
        assert_eq!(child(&st, d, n), Some(want), "{}", String::from_utf8_lossy(n));
    }
    assert_eq!(read_all(&st, f), b"new version");
    assert_eq!(read_all(&st, g), b"old version");
    assert_eq!(st.stat(sub).unwrap().parent, d1);
    assert_clean(&st, "after replay");
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn clonefile_shares_chunks_and_stays_independent() {
    let _s = serial();
    let dir = tmpdir("clone");
    let root = dir.join("store");
    let st = open_store(&root, true);
    let big = text(6 << 20, 7);
    let f = file(&st, ROOT_INO, b"big.txt", &big);
    let small = file(&st, ROOT_INO, b"small.txt", b"tiny");
    let (l, _) = st.symlink(ROOT_INO, b"lnk", b"big.txt", 0o755).unwrap();
    st.set_xattr(f, "user.tag", b"red").unwrap();
    st.setattr(f, SetAttr { mode: Some(0o640), flags: Some(libc::UF_HIDDEN), mtime_ns: Some(1_000_000_000_000_000_000), btime_ns: Some(900_000_000_000_000_000), ..Default::default() }).unwrap();

    // Hot (just written): the caller copies the data instead.
    assert!(matches!(st.clone_file(f, ROOT_INO, b"early", CloneAttr::default()).unwrap(), CloneOutcome::NeedsCopy));
    assert_eq!(child(&st, ROOT_INO, b"early"), None, "nothing created");
    st.seal_pass(&seal_now()).unwrap();
    assert!(!st.stat(f).unwrap().hot);
    let before = st.stats().unwrap();

    let CloneOutcome::Cloned(c, ci) = st.clone_file(f, ROOT_INO, b"big copy.txt", CloneAttr { mode: Some(0o600), ..Default::default() }).unwrap() else { panic!("not cloned") };
    let fi = st.stat(f).unwrap();
    assert_eq!((ci.size, ci.mode & 0o7777, ci.flags, ci.mtime_ns, ci.btime_ns), (fi.size, 0o600, libc::UF_HIDDEN, fi.mtime_ns, fi.btime_ns));
    assert!(ci.ctime_ns > fi.btime_ns && !ci.hot && ci.nlink == 1);
    assert_eq!(read_all(&st, c), big);
    assert_eq!(st.xattrs(c).unwrap(), vec![("user.tag".to_string(), b"red".to_vec())]);
    let after = st.stats().unwrap();
    assert_eq!(after.stored_chunk_bytes, before.stored_chunk_bytes, "no new chunk: the data is shared");
    assert_eq!(after.unique_chunks, before.unique_chunks);
    assert_eq!(after.logical_bytes, before.logical_bytes + big.len() as u64);
    // Inline small files and symlinks clone too.
    let CloneOutcome::Cloned(sc, _) = st.clone_file(small, ROOT_INO, b"small copy.txt", CloneAttr::default()).unwrap() else { panic!() };
    assert_eq!(read_all(&st, sc), b"tiny");
    let CloneOutcome::Cloned(lc, li) = st.clone_file(l, ROOT_INO, b"lnk2", CloneAttr::default()).unwrap() else { panic!() };
    assert_eq!((li.kind, st.readlink(lc).unwrap()), (Kind::Symlink, b"big.txt".to_vec()));
    // Refused: a taken name, a directory (cloned entry by entry by the caller).
    assert!(matches!(fs_err(&st.clone_file(f, ROOT_INO, b"small.txt", CloneAttr::default()).unwrap_err()), Some(FsError::Exists)));
    let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    assert!(matches!(fs_err(&st.clone_file(d, ROOT_INO, b"d2", CloneAttr::default()).unwrap_err()), Some(FsError::IsDir)));
    assert_clean(&st, "after cloning");

    // Independent: writing the clone leaves the source alone and vice versa.
    st.write_at(c, 0, b"CHANGED").unwrap();
    st.seal_pass(&seal_now()).unwrap();
    assert_eq!(read_all(&st, f), big);
    assert_eq!(&read_all(&st, c)[..7], b"CHANGED");
    // Deleting the source keeps the clone whole; deleting both frees the chunks (fsck counts
    // references exactly).
    st.unlink(ROOT_INO, b"big.txt").unwrap();
    st.seal_pass(&seal_now()).unwrap();
    assert_eq!(read_all(&st, c)[7..], big[7..]);
    assert_clean(&st, "after deleting the source");

    // Replayed after a kill -9: the clones are there, the references right.
    let CloneOutcome::Cloned(c2, _) = st.clone_file(c, ROOT_INO, b"third", CloneAttr::default()).unwrap() else { panic!() };
    st.sync().unwrap();
    st.simulate_kill9();
    let st = open_store(&root, false);
    assert_eq!(child(&st, ROOT_INO, b"third"), Some(c2));
    assert_eq!(read_all(&st, c2), read_all(&st, c));
    assert_clean(&st, "after replay");
    st.unlink(ROOT_INO, b"third").unwrap();
    st.unlink(ROOT_INO, b"big copy.txt").unwrap();
    st.seal_pass(&seal_now()).unwrap();
    assert_clean(&st, "after deleting every copy");
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}
