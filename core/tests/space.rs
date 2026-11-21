//! A nearly full volume (store/space.rs): new data and new names are refused with ENOSPC before
//! the volume is full, deletes / renames / truncations never are, sealing waits instead of
//! failing (nothing is lost, it resumes once there is room), and the space reserve is kept and
//! given back.

use kraken_core::codec::Codec;
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{space, SealConfig, SetAttr, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-space-{name}-{}", std::process::id()));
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

fn open_store(dir: &Path) -> Store {
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(1);
    s.cache_bytes = 64 << 20;
    let st = Store::create(dir, s).unwrap();
    st.enable_ring(64 << 20).unwrap();
    st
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

fn is_enospc(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<std::io::Error>().and_then(|i| i.raw_os_error()) == Some(libc::ENOSPC))
}

fn assert_clean(st: &Store) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "fsck: {problems:?}");
    let (_, _, errors) = st.scrub().unwrap();
    assert!(errors.is_empty(), "scrub: {errors:?}");
}

#[test]
fn a_nearly_full_volume_refuses_new_data_and_names_but_never_deletes() {
    let _s = serial();
    let dir = tmpdir("floors");
    let st = open_store(&dir.join("store"));
    let (a, _) = st.create_file(ROOT_INO, b"a", 0o644, true).unwrap();
    let data = text(300_000, 1);
    st.write_at(a, 0, &data).unwrap();

    // Below the client floor (metadata floor + margin + the 64 MiB ring): WRITEs get ENOSPC.
    st.test_set_free_space(Some(space::META_FLOOR + (100 << 20)));
    let e = st.write_at(a, data.len() as u64, b"more").unwrap_err();
    assert!(is_enospc(&e), "{e:#}");
    assert_eq!(st.stat(a).unwrap().size, data.len() as u64, "nothing written");
    // Names and attributes still work above half the metadata floor.
    let (b, _) = st.create_file(ROOT_INO, b"b", 0o644, true).unwrap();
    let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    st.set_xattr(b, "user.k", b"v").unwrap();

    // Below half the metadata floor: new names and attributes are refused too…
    st.test_set_free_space(Some(space::META_FLOOR / 4));
    for e in [
        st.create_file(ROOT_INO, b"c", 0o644, true).map(|_| ()).unwrap_err(),
        st.mkdir(ROOT_INO, b"e", 0o755).map(|_| ()).unwrap_err(),
        st.symlink(ROOT_INO, b"l", b"a", 0o777).map(|_| ()).unwrap_err(),
        st.link(a, ROOT_INO, b"a2").map(|_| ()).unwrap_err(),
        st.set_xattr(b, "user.k2", b"v").unwrap_err(),
    ] {
        assert!(is_enospc(&e), "{e:#}");
    }
    // …but everything that gives space back, or changes nothing in size, works.
    st.rename(ROOT_INO, b"b", ROOT_INO, b"b2").unwrap();
    st.remove_xattr(b, "user.k").unwrap();
    st.setattr(a, SetAttr { mode: Some(0o600), ..Default::default() }).unwrap();
    st.truncate(a, 1000).unwrap();
    st.unlink(ROOT_INO, b"b2").unwrap();
    st.rmdir(ROOT_INO, b"d").unwrap();
    assert!(st.stat(d).is_err());

    // Room again: all back to normal.
    st.test_set_free_space(None);
    st.write_at(a, 1000, b"back").unwrap();
    st.create_file(ROOT_INO, b"c", 0o644, true).unwrap();
    let mut want = data[..1000].to_vec();
    want.extend_from_slice(b"back");
    assert_eq!(read_all(&st, a), want);
    st.seal_pass(&seal_now()).unwrap();
    assert_clean(&st);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sealing_waits_below_the_metadata_floor_and_loses_nothing() {
    let _s = serial();
    let dir = tmpdir("seal");
    let st = open_store(&dir.join("store"));
    // A small file (ring, batch seal), a 3 MiB one (ring, stream) and one written out of order
    // (hot file).
    let files: Vec<(u64, Vec<u8>)> = [(b"small".as_slice(), 200_000usize, 2u64), (b"medium", 3 << 20, 3)]
        .iter()
        .map(|(n, len, seed)| {
            let (ino, _) = st.create_file(ROOT_INO, n, 0o644, true).unwrap();
            let d = text(*len, *seed);
            for (i, c) in d.chunks(1 << 20).enumerate() {
                st.write_at(ino, (i << 20) as u64, c).unwrap();
            }
            (ino, d)
        })
        .collect();
    let (h, _) = st.create_file(ROOT_INO, b"hot", 0o644, true).unwrap();
    let hd = text(2 << 20, 4);
    st.write_at(h, 1 << 20, &hd[1 << 20..]).unwrap();
    st.write_at(h, 0, &hd[..1 << 20]).unwrap();
    let mut all = files.clone();
    all.push((h, hd));

    // Below the metadata floor nothing is appended to the segments: the passes fail or retry,
    // the data stays readable where it is.
    st.test_set_free_space(Some(space::META_FLOOR - (32 << 20)));
    for _ in 0..4 {
        let _ = st.seal_pass(&seal_now());
    }
    for (ino, d) in &all {
        assert!(st.stat(*ino).unwrap().hot, "inode {ino} sealed below the floor");
        assert!(read_all(&st, *ino) == *d, "inode {ino} while waiting");
    }

    // Room again: everything is sealed and reads back.
    st.test_set_free_space(None);
    for _ in 0..8 {
        st.seal_pass(&seal_now()).unwrap();
        if all.iter().all(|(ino, _)| !st.stat(*ino).unwrap().hot) {
            break;
        }
    }
    for (ino, d) in &all {
        assert!(!st.stat(*ino).unwrap().hot, "inode {ino} still hot");
        assert!(read_all(&st, *ino) == *d, "inode {ino} after sealing");
    }
    assert_clean(&st);
    // And after a reopen.
    drop(st);
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(1);
    let st = Store::open(&dir.join("store"), s).unwrap();
    for (ino, d) in &all {
        assert!(read_all(&st, *ino) == *d, "inode {ino} after reopen");
    }
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_space_reserve_is_kept_released_when_low_and_made_again() {
    let _s = serial();
    let dir = tmpdir("reserve");
    let root = dir.join("store");
    let st = open_store(&root);
    let reserve = root.join(space::RESERVE_FILE);
    assert!(!reserve.exists(), "only where the daemon asks for it");
    if st.volume_free() < space::RESERVE_RESTORE_ABOVE + space::RESERVE_BYTES {
        eprintln!("skipped: not enough free space on the test volume");
        return;
    }
    st.enable_space_reserve();
    assert_eq!(fs::metadata(&reserve).unwrap().len(), space::RESERVE_BYTES);
    // Another program left little free: the reserve goes.
    st.test_set_free_space(Some(space::RESERVE_RELEASE_BELOW / 2));
    assert!(!reserve.exists());
    // Room again: it comes back; a poisoned database releases it at once.
    st.test_set_free_space(None);
    assert!(reserve.exists());
    assert!(st.release_space_reserve());
    assert!(!reserve.exists());
    assert_clean(&st);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}
