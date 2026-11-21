//! Small files through the staging ring: staged by their first WRITE (no APFS hot file is
//! created, read or unlinked), sealed at RELEASE in batches (`Op::SealSmall`: an INLINE row up to
//! `inline_max`, chunks above), every acknowledged byte kept across kill -9 at every step, the
//! fsynced ones across an OS crash, fsck + scrub clean, the shm object removed.

use kraken_core::codec::Codec;
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::segment::Loc;
use kraken_core::store::{ring_shm_name, Op, PublishStage, RingStage, SealConfig, SmallBody, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-small-{name}-{}", std::process::id()));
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
    let st = if create { Store::create(dir, s).unwrap() } else { Store::open(dir, s).unwrap() };
    st.enable_ring(64 << 20).unwrap();
    st
}

fn shm_gone(dir: &Path) -> bool {
    let name = std::ffi::CString::new(ring_shm_name(dir).unwrap()).unwrap();
    let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
    if fd >= 0 {
        unsafe { libc::close(fd) };
        return false;
    }
    true
}

/// Passes that seal only what was released (nothing is quiet or committed).
fn release_cfg() -> SealConfig {
    SealConfig { seal_after: Duration::from_secs(3600), commit_grace: Duration::from_secs(3600), ..SealConfig::realtime() }
}

fn seal_now() -> SealConfig {
    SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }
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
    out
}

fn assert_clean(st: &Store, what: &str) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "{what}: fsck {problems:?}");
    let (_, _, errors) = st.scrub().unwrap();
    assert!(errors.is_empty(), "{what}: scrub {errors:?}");
}

fn sealed(st: &Store, ino: u64) -> bool {
    let i = st.stat(ino).unwrap();
    !i.hot && !i.cow
}

fn hot_files(store: &Path) -> usize {
    fs::read_dir(store.join("hot")).map(|d| d.count()).unwrap_or(0)
}

/// Sizes a folder copy has: empty-ish, inline-sized, a few KiB, a few hundred KiB.
fn size_of(k: usize) -> usize {
    [1, 700, 4096, 4097, 9_000, 65_536, 65_537, 150_000, 700_000, 1 << 20][k % 10] + (k / 10) * 13
}

/// What a folder copy does per file: create, one WRITE, attributes, RELEASE. No file ever gets a
/// hot file; one seal pass seals all of them (a batch); ≤ inline_max ones are INLINE rows.
#[test]
fn small_files_never_touch_a_hot_file() {
    let _s = serial();
    let base = tmpdir("nohot");
    let store = base.join("store");
    let st = open_store(&store, true);
    let (d, _) = st.mkdir(ROOT_INO, b"d", 0o755).unwrap();
    let mut files = vec![];
    for k in 0..300 {
        let data = text(size_of(k), k as u64 + 1);
        let (f, _) = st.create_file(d, format!("f{k}").as_bytes(), 0o644, true).unwrap();
        st.write_at(f, 0, &data).unwrap();
        st.set_xattr(f, "com.apple.provenance", b"\x01\x02").unwrap();
        st.setattr(f, kraken_core::store::SetAttr { mode: Some(0o600), mtime_ns: Some(1_700_000_000_000_000_000), ..Default::default() }).unwrap();
        assert!(st.ring_attached(f), "{k}: a first WRITE at 0 stages the file");
        assert!(read_all(&st, f) == data, "{k}: read while staged");
        st.notify_release(f);
        files.push((f, data));
        if k % 100 == 99 {
            // The sealer (one pass per 100 released files here): one batch seals them all.
            let r = st.seal_pass(&release_cfg()).unwrap();
            assert!(r.failed.is_empty(), "{r:?}");
            assert_eq!(r.sealed, 100, "one pass seals every released small file: {r:?}");
        }
    }
    assert_eq!(hot_files(&store), 0, "no small file may get a hot file");
    for (k, (f, data)) in files.iter().enumerate() {
        assert!(sealed(&st, *f), "{k}");
        assert!(!st.ring_attached(*f));
        assert!(read_all(&st, *f) == *data, "{k}: sealed content");
        let l = st.layout(*f).unwrap();
        assert_eq!(l.inline.is_some(), data.len() <= 4096, "{k} ({} bytes): INLINE exactly up to inline_max", data.len());
        assert_eq!(st.stat(*f).unwrap().mode & 0o777, 0o600);
    }
    assert_eq!(hot_files(&store), 0);
    assert_eq!(st.ring_staged_bytes(), 0);
    assert_clean(&st, "small files");
    drop(st);
    assert!(shm_gone(&store));
    let st = open_store(&store, false);
    for (f, data) in &files {
        assert!(read_all(&st, *f) == *data);
    }
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// An unreleased small file stays staged (and readable); a quiet one is sealed by the small path
/// too; one that was fsynced (a stream drained it) is finished by its stream; an identical copy
/// of a chunked small file costs no segment bytes.
#[test]
fn quiet_fsynced_and_duplicate_small_files() {
    let _s = serial();
    let base = tmpdir("paths");
    let store = base.join("store");
    let st = open_store(&store, true);
    let data = text(300_000, 3);
    let (a, _) = st.create_file(ROOT_INO, b"a", 0o644, true).unwrap();
    st.write_at(a, 0, &data).unwrap();
    st.seal_pass(&release_cfg()).unwrap();
    assert!(st.ring_attached(a) && !sealed(&st, a), "not released, not quiet: still staged");
    let r = st.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty() && sealed(&st, a), "quiet: sealed ({r:?})");
    let seg = st.stats().unwrap().segment_bytes;
    let (b, _) = st.create_file(ROOT_INO, b"b", 0o644, true).unwrap();
    st.write_at(b, 0, &data).unwrap();
    st.notify_release(b);
    st.seal_pass(&release_cfg()).unwrap();
    assert!(sealed(&st, b));
    assert!(st.stats().unwrap().segment_bytes < seg + 4096, "an identical small file deduplicates");
    let (c, _) = st.create_file(ROOT_INO, b"c", 0o644, true).unwrap();
    st.write_at(c, 0, &data[..200_000]).unwrap();
    st.fsync(c).unwrap();
    st.write_at(c, 200_000, &data[200_000..]).unwrap();
    st.notify_release(c);
    let r = st.seal_pass(&release_cfg()).unwrap();
    assert!(r.failed.is_empty() && sealed(&st, c), "{r:?}");
    for (f, want) in [(a, &data), (b, &data), (c, &data)] {
        assert!(read_all(&st, f) == *want);
    }
    assert_clean(&st, "paths");
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Ring(RingStage),
    Publish(PublishStage),
}

/// kill -9 at every step of the small path: after the slot copy, after the size is logged,
/// before the records are flushed, before the seal record, before the slots are freed, mid-
/// detach, mid-fsync. Every acknowledged byte is back after the restart, fsck/scrub clean,
/// everything seals to the same content.
#[test]
fn kill9_at_every_step_of_the_small_path() {
    let _s = serial();
    let base = tmpdir("kill");
    let steps = [
        Step::Ring(RingStage::AfterCopy),
        Step::Ring(RingStage::AfterMeta),
        Step::Publish(PublishStage::BeforeFlush),
        Step::Publish(PublishStage::BeforeLog),
        Step::Ring(RingStage::BeforeFree),
        Step::Ring(RingStage::MidDetach),
        Step::Ring(RingStage::MidDrain),
    ];
    for step in steps {
        let what = format!("{step:?}");
        let store = base.join(what.replace(['(', ')'], "-"));
        let st = open_store(&store, true);
        // Acknowledged and released files (inline-sized and chunked), not yet sealed.
        let mut acked = vec![];
        for k in 0..40 {
            let data = text(size_of(k), 100 + k as u64);
            let (f, _) = st.create_file(ROOT_INO, format!("f{k}").as_bytes(), 0o644, true).unwrap();
            st.write_at(f, 0, &data).unwrap();
            st.notify_release(f);
            acked.push((f, data));
        }
        let extra = text(50_000, 7);
        let (x, _) = st.create_file(ROOT_INO, b"x", 0o644, true).unwrap();
        match step {
            Step::Ring(RingStage::AfterCopy) => {
                st.stop_ring_at(Some(RingStage::AfterCopy));
                assert!(st.write_at(x, 0, &extra).is_err());
            }
            Step::Ring(RingStage::AfterMeta) => {
                st.stop_ring_at(Some(RingStage::AfterMeta));
                assert!(st.write_at(x, 0, &extra).is_err());
                acked.push((x, extra.clone())); // its size is logged: as good as acknowledged
            }
            Step::Publish(stage) => {
                st.stop_logged_publish_at(Some(stage));
                let r = st.seal_pass(&release_cfg()).unwrap();
                assert!(r.failed.iter().any(|e| e.1.contains("test hook")), "{what}: {r:?}");
            }
            Step::Ring(RingStage::BeforeFree) => {
                st.stop_ring_at(Some(RingStage::BeforeFree));
                let r = st.seal_pass(&release_cfg()).unwrap();
                assert!(r.failed.iter().any(|e| e.1.contains("test hook")), "{what}: {r:?}");
            }
            Step::Ring(RingStage::MidDetach) => {
                st.write_at(x, 0, &extra).unwrap();
                st.stop_ring_at(Some(RingStage::MidDetach));
                // A truncate detaches the file first.
                assert!(st.truncate(x, 10).is_err());
                acked.push((x, extra.clone()));
            }
            Step::Ring(RingStage::MidDrain) => {
                st.write_at(x, 0, &extra).unwrap();
                st.stop_ring_at(Some(RingStage::MidDrain));
                assert!(st.fsync(x).is_err());
                acked.push((x, extra.clone()));
            }
        }
        st.simulate_kill9();
        let st = open_store(&store, false);
        assert_clean(&st, &what);
        for (f, data) in &acked {
            let got = read_all(&st, *f);
            assert!(got.len() >= data.len() && got[..data.len()] == data[..], "{what}: inode {f} lost acknowledged bytes");
        }
        let r = st.seal_pass(&seal_now()).unwrap();
        assert!(r.failed.is_empty(), "{what}: {r:?}");
        for (f, data) in &acked {
            assert!(sealed(&st, *f), "{what}");
            assert!(read_all(&st, *f)[..data.len()] == data[..], "{what}: after the seal");
        }
        assert_clean(&st, &what);
        drop(st);
        assert!(shm_gone(&store), "{what}");
        fs::remove_dir_all(&store).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// OS crash: the ring and the unsynced log tail are gone. Fsynced small files are intact;
/// released-and-sealed ones whose seal reached the log with a later flush are intact; nothing
/// dangles.
#[test]
fn os_crash_keeps_fsynced_small_files() {
    let _s = serial();
    let base = tmpdir("os");
    let store = base.join("store");
    let st = open_store(&store, true);
    let mut synced = vec![];
    for k in 0..30 {
        let data = text(size_of(k), 500 + k as u64);
        let (f, _) = st.create_file(ROOT_INO, format!("s{k}").as_bytes(), 0o644, true).unwrap();
        st.write_at(f, 0, &data).unwrap();
        if k % 3 == 0 {
            st.fsync(f).unwrap();
            synced.push((f, data));
        } else {
            st.notify_release(f);
        }
    }
    st.seal_pass(&release_cfg()).unwrap();
    // Released and sealed, then made recoverable by an fsync of the log (any file's fsync).
    let (g, _) = st.create_file(ROOT_INO, b"g", 0o644, true).unwrap();
    let gd = text(20_000, 9);
    st.write_at(g, 0, &gd).unwrap();
    st.notify_release(g);
    st.seal_pass(&release_cfg()).unwrap();
    assert!(sealed(&st, g));
    st.sync().unwrap();
    synced.push((g, gd));
    // Not synced at all.
    let (u, _) = st.create_file(ROOT_INO, b"u", 0o644, true).unwrap();
    st.write_at(u, 0, &text(30_000, 10)).unwrap();
    st.simulate_os_crash();
    assert!(shm_gone(&store));
    let st = open_store(&store, false);
    assert_clean(&st, "os crash");
    for (f, data) in &synced {
        assert!(read_all(&st, *f) == *data, "fsynced small file {f} damaged");
    }
    let r = st.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    assert_clean(&st, "os crash, sealed");
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn seal_small_record_wire_round_trip() {
    let id = |i: u32| *blake3::hash(&i.to_le_bytes()).as_bytes();
    let op = Op::SealSmall {
        files: vec![(7, 3, SmallBody::Inline(vec![0, 0, 1, 2, 3])), (9, 300_000, SmallBody::Extents((0..5).map(|i| (id(i), 60_000)).collect())), (11, 0, SmallBody::Inline(vec![0, 0]))],
        new_chunks: (0..3).map(|i| (id(i), Loc { segment: 1, offset: i as u64 * 70_000, stored_len: 30_000, raw_len: 60_000 })).collect(),
    };
    let b = op.to_bytes();
    assert_eq!(Op::from_bytes(&b).unwrap(), op);
    for cut in [0, 1, 5, 20, b.len() / 2, b.len() - 1] {
        assert!(Op::from_bytes(&b[..cut]).is_err(), "cut at {cut}");
    }
    assert!(op.summary().contains("3 files"));
}
