//! Compress-before-write (docs/WRITE-ENGINE.md, design B): large sequential writes of new files
//! staged in the shared-memory ring and ingested from there. Raw bytes never reach the hot file;
//! a kill -9 at any step loses no acknowledged byte (the ring outlives the process); an OS crash
//! keeps the fsynced prefix; every fallback (detach) and the ENOSPC path keep the data; dedup,
//! audio and all profiles work through the ring. Every test ends fsck + scrub clean and with the
//! shm object removed.

use kraken_core::codec::Codec;
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::{Profile, Settings};
use kraken_core::store::{ring_shm_name, PublishStage, RingStage, SealConfig, Store};
use std::fs;
use std::os::macos::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-ring-{name}-{}", std::process::id()));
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

fn random(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn settings_of(p: Profile) -> Settings {
    let mut s = p.settings();
    s.cache_bytes = 64 << 20;
    s.threads = s.threads.clamp(2, 8);
    s
}

fn settings() -> Settings {
    let mut s = settings_of(Profile::Balanced);
    s.codec = Codec::Zstd(1);
    s
}

const MIB: usize = 1 << 20;

fn ring_store_with(dir: &Path, create: bool, ring_mb: u64, s: Settings) -> Store {
    let st = if create { Store::create(dir, s).unwrap() } else { Store::open(dir, s).unwrap() };
    st.enable_ring(ring_mb << 20).unwrap();
    st
}

fn ring_store(dir: &Path, create: bool, ring_mb: u64) -> Store {
    ring_store_with(dir, create, ring_mb, settings())
}

/// The shm object of the store's ring does not exist.
fn shm_gone(dir: &Path) -> bool {
    let name = std::ffi::CString::new(ring_shm_name(dir).unwrap()).unwrap();
    let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
    if fd >= 0 {
        unsafe { libc::close(fd) };
        return false;
    }
    true
}

/// Passes that advance streams but never finish a file on their own.
fn advance_cfg() -> SealConfig {
    SealConfig { seal_after: Duration::from_secs(3600), commit_grace: Duration::from_secs(3600), ..SealConfig::realtime() }
}

fn seal_now() -> SealConfig {
    SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }
}

fn write_range(st: &Store, f: u64, data: &[u8], from: usize, to: usize, piece: usize) {
    let mut off = from;
    while off < to {
        let end = (off + piece).min(to);
        st.write_at(f, off as u64, &data[off..end]).unwrap();
        off = end;
    }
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

/// Bytes allocated by the hot/overlay file of `ino`.
fn plain_alloc(store: &Path, ino: u64) -> u64 {
    fs::metadata(store.join("hot").join(ino.to_string())).map(|m| m.st_blocks() * 512).unwrap_or(0)
}

/// RELEASE, then passes until sealed.
fn release_and_seal(st: &Store, f: u64, what: &str) {
    st.notify_release(f);
    let t0 = Instant::now();
    while !sealed(st, f) {
        let r = st.seal_pass(&advance_cfg()).unwrap();
        assert!(r.failed.is_empty(), "{what}: {r:?}");
        assert!(t0.elapsed() < Duration::from_secs(30), "{what}: not sealed");
    }
    assert!(!st.ring_attached(f), "{what}: still attached after its seal");
}

// ---------------------------------------------------------------------------------------------

/// The core promise: a file written through the ring never has its raw bytes in a hot file
/// (only an fsync's small leftover), is compressed while written (back-pressure: the ring is
/// much smaller than the file), sealed at RELEASE, and reads back exactly — also while staged.
#[test]
fn ring_write_never_reaches_the_hot_file() {
    let _s = serial();
    let base = tmpdir("raw");
    let store = base.join("store");
    let st = ring_store(&store, true, 48);
    st.start_sealer(advance_cfg());
    let data = text(200 * MIB, 1);
    let (f, _) = st.create_file(ROOT_INO, b"big.txt", 0o644, true).unwrap();
    let mut max_alloc = 0;
    for (k, piece) in data.chunks(8 * MIB).enumerate() {
        st.write_at(f, (k * 8 * MIB) as u64, piece).unwrap();
        max_alloc = max_alloc.max(plain_alloc(&store, f));
        if k == 3 {
            // A read of the staged tail is served from the ring (the file stays attached).
            let mut buf = vec![0u8; 5 * MIB];
            let n = st.read_at(f, (27 * MIB) as u64, &mut buf).unwrap();
            assert!(n > 0 && buf[..n] == data[27 * MIB..27 * MIB + n]);
            assert!(st.ring_attached(f));
        }
    }
    assert_eq!(max_alloc, 0, "no byte of the file may reach its hot file before an fsync");
    assert!(st.ring_attached(f));
    st.fsync(f).unwrap();
    let after_fsync = plain_alloc(&store, f);
    assert!(after_fsync < 4 << 20, "an fsync drains to the last cut: {after_fsync} bytes written plain");
    assert!(read_all(&st, f) == data);
    st.notify_release(f);
    let t0 = Instant::now();
    while !sealed(&st, f) {
        assert!(t0.elapsed() < Duration::from_secs(30), "not sealed: {:?}", st.stat(f).unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!store.join("hot").join(f.to_string()).exists());
    assert_eq!(st.ring_staged_bytes(), 0);
    assert!(read_all(&st, f) == data);
    let s = st.stats().unwrap();
    assert!(s.segment_bytes < s.logical_bytes / 2, "{s:?}");
    assert_clean(&st, "ring write");
    drop(st);
    assert!(shm_gone(&store), "a clean shutdown removes the ring");
    let st = ring_store(&store, false, 48);
    assert!(read_all(&st, f) == data);
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Ring(RingStage),
    Publish(PublishStage),
}

/// kill -9 at every step of staging: after a slot copy, after its size is logged, in a publish
/// before the flush / before the `Append` / before the slot free, mid-detach, mid-fsync. Every
/// acknowledged byte is back after the restart (the ring is recovered), fsck/scrub clean, and
/// the file seals to the same content.
#[test]
fn kill9_at_every_step_of_staging() {
    let _s = serial();
    let base = tmpdir("kill-steps");
    let data = text(160 * MIB, 7);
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
        let store = base.join(format!("{step:?}").replace(['(', ')'], "-"));
        let st = ring_store(&store, true, 256);
        let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
        // 80 MiB acknowledged; one pass publishes the first 64 MiB (slots freed).
        write_range(&st, f, &data, 0, 80 * MIB, 8 * MIB);
        let r = st.seal_pass(&advance_cfg()).unwrap();
        assert!(r.failed.is_empty() && st.stat(f).unwrap().cow, "{what}: {r:?}");
        let mut acked = 80 * MIB;
        match step {
            Step::Ring(RingStage::AfterCopy) => {
                st.stop_ring_at(Some(RingStage::AfterCopy));
                assert!(st.write_at(f, acked as u64, &data[acked..acked + 8 * MIB]).is_err());
            }
            Step::Ring(RingStage::AfterMeta) => {
                st.stop_ring_at(Some(RingStage::AfterMeta));
                assert!(st.write_at(f, acked as u64, &data[acked..acked + 8 * MIB]).is_err());
                acked += 8 * MIB; // its size is logged: as good as acknowledged
            }
            Step::Publish(stage) => {
                write_range(&st, f, &data, acked, 150 * MIB, 8 * MIB);
                acked = 150 * MIB;
                st.stop_logged_publish_at(Some(stage));
                let r = st.seal_pass(&advance_cfg()).unwrap();
                assert!(r.failed.iter().any(|e| e.1.contains("test hook")), "{what}: {r:?}");
            }
            Step::Ring(RingStage::BeforeFree) => {
                write_range(&st, f, &data, acked, 150 * MIB, 8 * MIB);
                acked = 150 * MIB;
                st.stop_ring_at(Some(RingStage::BeforeFree));
                let r = st.seal_pass(&advance_cfg()).unwrap();
                assert!(r.failed.iter().any(|e| e.1.contains("test hook")), "{what}: {r:?}");
            }
            Step::Ring(RingStage::MidDetach) => {
                st.stop_ring_at(Some(RingStage::MidDetach));
                // A rewrite of staged bytes detaches the file first.
                assert!(st.write_at(f, (70 * MIB) as u64, &[1u8; 4096]).is_err());
            }
            Step::Ring(RingStage::MidDrain) => {
                st.stop_ring_at(Some(RingStage::MidDrain));
                assert!(st.fsync(f).is_err());
            }
        }
        st.simulate_kill9();
        assert!(!shm_gone(&store), "{what}: the ring outlives a killed process");
        let st = ring_store(&store, false, 256);
        assert_clean(&st, &what);
        let i = st.stat(f).unwrap();
        assert!(i.size as usize >= acked, "{what}: size {} < acknowledged {acked}", i.size);
        let got = read_all(&st, f);
        assert!(got[..acked] == data[..acked], "{what}: acknowledged bytes lost");
        let r = st.seal_pass(&seal_now()).unwrap();
        assert!(r.failed.is_empty() && sealed(&st, f), "{what}: {r:?}");
        assert!(read_all(&st, f) == got, "{what}: sealing changed the content");
        assert_clean(&st, &what);
        drop(st);
        assert!(shm_gone(&store), "{what}");
        fs::remove_dir_all(&store).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// OS crash (the ring and unsynced log/segment bytes gone): the fsynced prefix is intact — with
/// fsync and with F_FULLFSYNC — and nothing dangles.
#[test]
fn os_crash_keeps_the_fsynced_prefix() {
    let _s = serial();
    let base = tmpdir("os");
    let data = text(140 * MIB, 9);
    for full in [false, true] {
        let store = base.join(format!("full-{full}"));
        let st = ring_store(&store, true, 256);
        let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
        write_range(&st, f, &data, 0, 72 * MIB, 8 * MIB);
        st.seal_pass(&advance_cfg()).unwrap();
        write_range(&st, f, &data, 72 * MIB, 100 * MIB, 8 * MIB);
        if full { st.fsync_full(f).unwrap() } else { st.fsync(f).unwrap() }
        let synced = 100 * MIB;
        // Acknowledged, not fsynced; one more publish of it.
        write_range(&st, f, &data, synced, data.len(), 8 * MIB);
        st.seal_pass(&advance_cfg()).unwrap();
        st.simulate_os_crash();
        assert!(shm_gone(&store), "an OS crash takes the ring");
        let st = ring_store(&store, false, 256);
        let what = format!("os crash (full {full})");
        assert_clean(&st, &what);
        let got = read_all(&st, f);
        assert!(got.len() >= synced && got[..synced] == data[..synced], "{what}: fsynced bytes lost");
        let r = st.seal_pass(&seal_now()).unwrap();
        assert!(r.failed.is_empty() && sealed(&st, f), "{what}: {r:?}");
        assert!(read_all(&st, f) == got);
        assert_clean(&st, &what);
        drop(st);
        assert!(shm_gone(&store));
        fs::remove_dir_all(&store).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// A second identical copy and a shifted one (a few bytes inserted in front) deduplicate against
/// a file written through the ring.
#[test]
fn second_and_shifted_copies_deduplicate() {
    let _s = serial();
    let base = tmpdir("dedup");
    let store = base.join("store");
    let st = ring_store(&store, true, 256);
    let data = text(96 * MIB, 13);
    let mut shifted = b"a small header that shifts every byte after it\n".repeat(64);
    shifted.extend_from_slice(&data);
    let mut stored = vec![];
    let mut files = vec![];
    for (name, content) in [("a", &data), ("b", &data), ("c", &shifted)] {
        let (f, _) = st.create_file(ROOT_INO, name.as_bytes(), 0o644, true).unwrap();
        write_range(&st, f, content, 0, content.len(), 8 * MIB);
        assert!(st.ring_attached(f), "{name}");
        release_and_seal(&st, f, name);
        stored.push(st.stats().unwrap().segment_bytes);
        files.push((f, content));
    }
    let first = stored[0];
    assert!(stored[1] < first + (1 << 20), "identical copy: {first} → {}", stored[1]);
    assert!(stored[2] < stored[1] + first / 10, "shifted copy: {} → {}", stored[1], stored[2]);
    for (f, content) in &files {
        assert!(read_all(&st, *f) == **content);
    }
    assert_clean(&st, "dedup");
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

/// Every fallback: out-of-order WRITEs within the window stay staged; an off-frontier WRITE, a
/// rewrite of staged bytes and a truncate detach (bytes into the hot file); unlink drops; a
/// small or non-zero first WRITE never attaches; a clean shutdown detaches. Content is exact
/// throughout and after sealing.
#[test]
fn every_fallback_keeps_the_data() {
    let _s = serial();
    let base = tmpdir("fallbacks");
    let store = base.join("store");
    let st = ring_store(&store, true, 256);
    let data = text(96 * MIB, 17);
    let mut n = 0;
    let mut new_file = |st: &Store| {
        n += 1;
        st.create_file(ROOT_INO, format!("f{n}").as_bytes(), 0o644, true).unwrap().0
    };

    // Out of order within the reorder window (several WRITEs of one file in flight).
    let f = new_file(&st);
    let order = [0usize, 2, 1, 4, 3, 6, 5, 8, 7, 11, 10, 9];
    for &k in &order {
        st.write_at(f, (k * 8 * MIB) as u64, &data[k * 8 * MIB..(k + 1) * 8 * MIB]).unwrap();
    }
    assert!(st.ring_attached(f), "out-of-order WRITEs within the window stay staged");
    st.seal_pass(&advance_cfg()).unwrap();
    assert!(read_all(&st, f) == data);
    release_and_seal(&st, f, "out of order");
    assert!(read_all(&st, f) == data);

    // Off the frontier (a sparse write far ahead): detached, the hole reads zeros.
    let f = new_file(&st);
    write_range(&st, f, &data, 0, 16 * MIB, 8 * MIB);
    st.write_at(f, 200 << 20, b"far away").unwrap();
    assert!(!st.ring_attached(f));
    let got = read_all(&st, f);
    assert!(got[..16 * MIB] == data[..16 * MIB] && got[16 * MIB..200 * MIB].iter().all(|&b| b == 0) && &got[200 * MIB..] == b"far away");
    st.seal_pass(&seal_now()).unwrap();
    assert!(sealed(&st, f) && read_all(&st, f) == got);

    // A rewrite of staged bytes (after a publish).
    let f = new_file(&st);
    write_range(&st, f, &data, 0, 80 * MIB, 8 * MIB);
    st.seal_pass(&advance_cfg()).unwrap();
    st.write_at(f, (70 * MIB) as u64, &[7u8; 5000]).unwrap();
    assert!(!st.ring_attached(f));
    let mut want = data[..80 * MIB].to_vec();
    want[70 * MIB..70 * MIB + 5000].fill(7);
    assert!(read_all(&st, f) == want);
    st.seal_pass(&seal_now()).unwrap();
    assert!(sealed(&st, f) && read_all(&st, f) == want);

    // A truncate.
    let f = new_file(&st);
    write_range(&st, f, &data, 0, 24 * MIB, 8 * MIB);
    st.truncate(f, 10 * MIB as u64).unwrap();
    assert!(!st.ring_attached(f));
    assert!(read_all(&st, f) == data[..10 * MIB]);
    st.seal_pass(&seal_now()).unwrap();
    assert!(sealed(&st, f) && read_all(&st, f) == data[..10 * MIB]);

    // Unlink drops the staged bytes.
    let f = st.create_file(ROOT_INO, b"doomed", 0o644, true).unwrap().0;
    write_range(&st, f, &data, 0, 24 * MIB, 8 * MIB);
    assert!(st.ring_staged_bytes() > 0);
    st.unlink(ROOT_INO, b"doomed").unwrap();
    assert!(!st.ring_attached(f));
    assert_eq!(st.ring_staged_bytes(), 0);

    // A small first WRITE at offset 0 is staged too (the small-file path); one not at offset 0
    // takes the hot path.
    let f = new_file(&st);
    st.write_at(f, 0, &data[..100_000]).unwrap();
    assert!(st.ring_attached(f));
    release_and_seal(&st, f, "small");
    assert!(read_all(&st, f) == data[..100_000]);
    let g = new_file(&st);
    st.write_at(g, 4096, &data[..2 * MIB]).unwrap();
    assert!(!st.ring_attached(g));

    // Many tiny WRITEs (smaller than a quarter slot each): the file leaves the ring before it
    // holds a slot per piece.
    let t = new_file(&st);
    for k in 0..400usize {
        st.write_at(t, (k * 1000) as u64, &data[k * 1000..(k + 1) * 1000]).unwrap();
    }
    assert!(!st.ring_attached(t));
    assert!(read_all(&st, t) == data[..400_000]);

    // A clean shutdown with a file still staged: it is detached into its hot file.
    let f = new_file(&st);
    write_range(&st, f, &data, 0, 40 * MIB, 8 * MIB);
    assert!(st.ring_attached(f));
    assert_clean(&st, "fallbacks");
    drop(st);
    assert!(shm_gone(&store));
    let st = ring_store(&store, false, 256);
    assert!(read_all(&st, f) == data[..40 * MIB]);
    let r = st.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty() && sealed(&st, f), "{r:?}");
    assert!(read_all(&st, f) == data[..40 * MIB]);
    assert_clean(&st, "after shutdown");
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

/// Several WRITEs of one file in flight at once (NFS; the kext with write-behind), the first ones
/// racing the attach: no byte may end up in the hot file while the rest is staged (the ingest
/// would read the gap as zeros). Exact content while staged and after the seal, 12 rounds.
#[test]
fn concurrent_writers_of_one_file() {
    let _s = serial();
    let base = tmpdir("concurrent");
    let store = base.join("store");
    let st = ring_store(&store, true, 256);
    let data = text(64 * MIB, 29);
    for round in 0..12 {
        let (f, _) = st.create_file(ROOT_INO, format!("f{round}").as_bytes(), 0o644, true).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|sc| {
            for t in 0..4 {
                let (st, data, start) = (&st, &data, &start);
                sc.spawn(move || {
                    start.wait();
                    for k in (t..64).step_by(4) {
                        st.write_at(f, (k * MIB) as u64, &data[k * MIB..(k + 1) * MIB]).unwrap();
                    }
                });
            }
        });
        let what = format!("round {round} (attached {})", st.ring_attached(f));
        assert!(read_all(&st, f) == data, "{what}: content while written");
        st.notify_release(f);
        let r = st.seal_pass(&seal_now()).unwrap();
        assert!(r.failed.is_empty() && sealed(&st, f), "{what}: {r:?}");
        assert!(read_all(&st, f) == data, "{what}: content after the seal");
    }
    assert_clean(&st, "concurrent");
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

/// While a writer waits on the ring — an fsync drain, back-pressure in `write_at` — ring ingest
/// runs on the burst pool (the max profile's threads); otherwise, and always in eco, on the
/// profile's own pool, to which it returns as soon as nobody waits.
#[test]
fn burst_pool_only_while_a_writer_waits() {
    let _s = serial();
    let base = tmpdir("burst");
    let data = text(96 * MIB, 31);
    let burst_threads = Profile::Max.settings().threads;
    for p in [Profile::Balanced, Profile::Eco, Profile::Max] {
        let own = p.settings().threads;
        let mut s = p.settings();
        s.cache_bytes = 64 << 20;
        // fsync drain.
        let store = base.join(format!("{p:?}"));
        let st = ring_store_with(&store, true, 256, s.clone());
        let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
        write_range(&st, f, &data, 0, 48 * MIB, 8 * MIB);
        st.seal_pass(&advance_cfg()).unwrap();
        let (b0, threads) = st.ingest_pool_stats();
        assert_eq!((b0, threads), (0, own), "{p:?}: nobody waits: the profile's pool");
        write_range(&st, f, &data, 48 * MIB, 80 * MIB, 8 * MIB);
        st.fsync(f).unwrap();
        let (b1, threads) = st.ingest_pool_stats();
        if p == Profile::Eco {
            assert_eq!((b1, threads), (0, own), "eco keeps its own pool, even for an fsync");
        } else {
            assert!(b1 > 0 && threads == burst_threads, "{p:?}: an fsync drain runs on the burst pool ({b1}, {threads})");
        }
        write_range(&st, f, &data, 80 * MIB, 96 * MIB, 8 * MIB);
        st.seal_pass(&advance_cfg()).unwrap();
        let (b2, threads) = st.ingest_pool_stats();
        assert_eq!((b2, threads), (b1, own), "{p:?}: back to the profile's pool once nobody waits");
        release_and_seal(&st, f, &format!("{p:?}"));
        assert!(read_all(&st, f) == data);
        drop(st);
        assert!(shm_gone(&store));
        fs::remove_dir_all(&store).unwrap();
        // Back-pressure: a 16 MiB ring, a writer much faster than it, the sealer thread ingesting.
        let store = base.join(format!("{p:?}-full"));
        let st = ring_store_with(&store, true, 16, s);
        st.start_sealer(advance_cfg());
        let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
        write_range(&st, f, &data, 0, data.len(), 8 * MIB);
        assert!(st.ring_attached(f), "{p:?}: back-pressure, not a detach");
        let (b, _) = st.ingest_pool_stats();
        if p == Profile::Eco {
            assert_eq!(b, 0, "eco keeps its own pool under back-pressure");
        } else {
            assert!(b > 0, "{p:?}: a writer held back by a full ring gets the burst pool");
        }
        st.notify_release(f);
        let t0 = Instant::now();
        while !sealed(&st, f) {
            assert!(t0.elapsed() < Duration::from_secs(30), "{p:?}: not sealed");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(read_all(&st, f) == data);
        assert_clean(&st, &format!("{p:?} burst"));
        drop(st);
        assert!(shm_gone(&store));
        fs::remove_dir_all(&store).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// A ring left by another store at the same path (the store deleted and re-created) is ignored.
#[test]
fn a_foreign_ring_is_ignored() {
    let _s = serial();
    let base = tmpdir("foreign");
    let store = base.join("store");
    let st = ring_store(&store, true, 64);
    let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    write_range(&st, f, &text(8 * MIB, 1), 0, 8 * MIB, 8 * MIB);
    st.simulate_kill9();
    assert!(!shm_gone(&store));
    fs::remove_dir_all(&store).unwrap();
    let st = ring_store(&store, true, 64);
    assert!(st.lookup("/f").unwrap().is_none());
    assert_clean(&st, "foreign");
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

/// Audio (WAV) through the ring: the audio codec still applies (the header is read from the
/// ring), bit-exact.
#[test]
fn audio_through_the_ring() {
    let _s = serial();
    let base = tmpdir("audio");
    let store = base.join("store");
    let st = ring_store(&store, true, 256);
    // 16-bit stereo "music": a few partials with vibrato and a little noise.
    let frames = 44100 * 60;
    let mut pcm = Vec::with_capacity(frames * 4);
    let mut x = 0x1234_5678u64;
    for i in 0..frames {
        let t = i as f64 / 44100.0;
        for c in 0..2 {
            let f = 220.0 * (1.0 + c as f64 * 0.01);
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let v = 0.3 * (2.0 * std::f64::consts::PI * f * t + 0.3 * (5.0 * t).sin()).sin() + 0.15 * (2.0 * std::f64::consts::PI * f * 2.01 * t).sin() + ((x % 2001) as f64 - 1000.0) / 1000.0 * 0.002;
            pcm.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
        }
    }
    let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
    wav.extend_from_slice(&44100u32.to_le_bytes());
    wav.extend_from_slice(&(44100u32 * 4).to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    let n = (wav.len() - 8) as u32;
    wav[4..8].copy_from_slice(&n.to_le_bytes());
    let (f, _) = st.create_file(ROOT_INO, b"song.wav", 0o644, true).unwrap();
    write_range(&st, f, &wav, 0, wav.len(), 8 * MIB);
    assert!(st.ring_attached(f));
    release_and_seal(&st, f, "wav");
    assert!(read_all(&st, f) == wav);
    let s = st.stats().unwrap();
    // zstd-1 makes ~90 % of such PCM; the audio codec well under 70 %.
    assert!(s.segment_bytes * 100 < wav.len() as u64 * 70, "stored {} of {}", s.segment_bytes, wav.len());
    assert_clean(&st, "audio");
    drop(st);
    assert!(shm_gone(&store));
    fs::remove_dir_all(&base).unwrap();
}

/// Every profile stages, compresses and seals through the ring.
#[test]
fn every_profile_uses_the_ring() {
    let _s = serial();
    let base = tmpdir("profiles");
    let data = text(40 * MIB, 23);
    for p in [Profile::Max, Profile::Balanced, Profile::Eco] {
        let store = base.join(format!("{p:?}"));
        let st = ring_store_with(&store, true, 128, settings_of(p));
        let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
        write_range(&st, f, &data, 0, data.len(), 8 * MIB);
        assert!(st.ring_attached(f), "{p:?}");
        release_and_seal(&st, f, &format!("{p:?}"));
        assert!(read_all(&st, f) == data, "{p:?}");
        assert!(plain_alloc(&store, f) == 0 && !store.join("hot").join(f.to_string()).exists(), "{p:?}");
        let s = st.stats().unwrap();
        assert!(s.segment_bytes < s.logical_bytes / 2, "{p:?}: {s:?}");
        assert_clean(&st, &format!("{p:?}"));
        drop(st);
        assert!(shm_gone(&store));
        fs::remove_dir_all(&store).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// ENOSPC while a file is staged (a small store on a sparse disk image filled by another file):
/// errors reach the writer / fsync, no acknowledged byte is lost — neither in-process once space
/// is back, nor across a kill -9 — and the store stays fsck clean.
#[test]
fn enospc_while_staged_loses_nothing() {
    let _s = serial();
    let base = tmpdir("enospc");
    let img = base.join("img.sparseimage");
    let mnt = base.join("mnt");
    fs::create_dir_all(&mnt).unwrap();
    let ok = std::process::Command::new("hdiutil").args(["create", "-size", "400m", "-type", "SPARSE", "-fs", "APFS", "-volname", "KrakenRingENOSPC", "-quiet"]).arg(&img).status().is_ok_and(|s| s.success())
        && std::process::Command::new("hdiutil").args(["attach", "-nobrowse", "-quiet", "-mountpoint"]).arg(&mnt).arg(&img).status().is_ok_and(|s| s.success());
    if !ok {
        eprintln!("hdiutil unavailable: ENOSPC test skipped");
        let _ = fs::remove_dir_all(&base);
        return;
    }
    let detach = |mnt: &Path| {
        for _ in 0..5 {
            if std::process::Command::new("hdiutil").args(["detach", "-quiet"]).arg(mnt).status().is_ok_and(|s| s.success()) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let _ = std::process::Command::new("hdiutil").args(["detach", "-force", "-quiet"]).arg(mnt).status();
    };
    let result = std::panic::catch_unwind(|| {
        for kill in [false, true] {
            let store = mnt.join(format!("store-{kill}"));
            let st = ring_store(&store, true, 16);
            // (a 400 MB volume: the free-space floors of store/space.rs scaled down to it)
            st.test_set_space_floor(4 * MIB as u64);
            let data = random(96 * MIB, 5);
            let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
            // Attached while there is room, then the volume fills up (another file).
            write_range(&st, f, &data, 0, 8 * MIB, 8 * MIB);
            assert!(st.ring_attached(f), "attached");
            let filler = mnt.join(format!("filler-{kill}"));
            {
                use std::io::Write;
                let mut w = fs::File::create(&filler).unwrap();
                let block = vec![0x5au8; 4 * MIB];
                while w.write_all(&block).is_ok() {}
                let _ = w.flush();
            }
            // Keep writing: staged while the ring has room, the ingest fails on ENOSPC, then the
            // writes / the fsync report errors. Record what was acknowledged.
            let mut acked = 8 * MIB;
            let mut errors = 0;
            for _ in 0..40 {
                let r = st.write_at(f, acked as u64, &data[acked..acked + MIB]);
                let _ = st.seal_pass(&advance_cfg());
                match r {
                    Ok(_) => acked += MIB,
                    Err(_) => errors += 1,
                }
                if acked + MIB > data.len() {
                    break;
                }
            }
            if st.fsync(f).is_err() {
                errors += 1;
            }
            assert!(errors > 0, "ENOSPC must reach the writer or fsync");
            if kill {
                st.simulate_kill9();
                fs::remove_file(&filler).unwrap();
                let st = ring_store(&store, false, 16);
                let got = read_all(&st, f);
                assert!(got.len() >= acked && got[..acked] == data[..acked], "acknowledged bytes lost across kill -9 ({} of {acked})", got.len());
                assert_clean(&st, "enospc + kill -9");
                drop(st);
            } else {
                fs::remove_file(&filler).unwrap();
                // Space is back: the next pass detaches / finishes it.
                st.notify_release(f);
                for _ in 0..50 {
                    let _ = st.seal_pass(&seal_now());
                    if !st.ring_attached(f) && sealed(&st, f) {
                        break;
                    }
                }
                let got = read_all(&st, f);
                assert!(got.len() >= acked && got[..acked] == data[..acked], "acknowledged bytes lost ({} of {acked})", got.len());
                assert_clean(&st, "enospc");
                drop(st);
            }
            assert!(shm_gone(&store));
            fs::remove_dir_all(&store).unwrap();
        }
    });
    detach(&mnt);
    let _ = fs::remove_dir_all(&base);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Child side of the kill test (runs only when spawned by `killed_ring_writer_loses_no_committed_byte`).
#[test]
#[ignore]
fn ring_child_writer() {
    use std::io::Write;
    let Ok(dir) = std::env::var("KRAKEN_RING_CHILD") else { return };
    let st = ring_store(Path::new(&dir), true, 64);
    st.start_sealer(SealConfig { interval: Duration::from_millis(20), ..advance_cfg() });
    let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let data = text(300 * MIB, 99);
    let mut out = std::io::stdout();
    for (k, piece) in data.chunks(8 * MIB).enumerate() {
        st.write_at(f, (k * 8 * MIB) as u64, piece).unwrap();
        if (k + 1) % 4 == 0 {
            st.fsync(f).unwrap();
            writeln!(out, "COMMITTED {}", (k + 1) * 8 * MIB).unwrap();
            out.flush().unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    st.notify_release(f);
    writeln!(out, "DONE").unwrap();
    out.flush().unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// A real SIGKILL of a process writing a 300 MB file through the ring (staging, ingest, publishes,
/// fsync drains at arbitrary moments): the restarted store recovers the ring, every fsynced byte
/// is back, fsck/scrub clean, the file seals to the same content, the ring is gone after.
#[test]
fn killed_ring_writer_loses_no_committed_byte() {
    use std::io::{BufRead, BufReader};
    let _s = serial();
    let base = tmpdir("kill");
    let exe = std::env::current_exe().unwrap();
    let data = text(300 * MIB, 99);
    for (round, delay) in [300u64, 800, 1400, 2200, 4000].into_iter().enumerate() {
        let dir = base.join(format!("r{round}"));
        let mut child = std::process::Command::new(&exe)
            .args(["--exact", "ring_child_writer", "--ignored", "--nocapture", "--test-threads", "1"])
            .env("KRAKEN_RING_CHILD", &dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let committed = std::sync::Arc::new(AtomicU64::new(0));
        let c2 = committed.clone();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if let Some(n) = line.strip_prefix("COMMITTED ") {
                    c2.fetch_max(n.trim().parse().unwrap(), SeqCst);
                }
            }
        });
        std::thread::sleep(Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();
        reader.join().unwrap();
        let c = committed.load(SeqCst) as usize;
        if !dir.join("kraken.redb").exists() {
            assert_eq!(c, 0);
            continue;
        }
        let what = format!("round {round} (kill after {delay} ms)");
        let st = ring_store(&dir, false, 64);
        assert_clean(&st, &what);
        let Some(f) = st.lookup("/f").unwrap() else {
            assert_eq!(c, 0, "{what}: committed file missing");
            drop(st);
            continue;
        };
        let got = read_all(&st, f);
        assert!(got.len() >= c && got[..c] == data[..c], "{what}: committed bytes lost ({} of {c})", got.len());
        eprintln!("{what}: committed {} MiB, size {} MiB", c >> 20, got.len() >> 20);
        let r = st.seal_pass(&seal_now()).unwrap();
        assert!(r.failed.is_empty() && sealed(&st, f), "{what}: {r:?}");
        assert!(read_all(&st, f) == got);
        assert_clean(&st, &what);
        drop(st);
        assert!(shm_gone(&dir), "{what}");
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// Idle memory release (`release_memory`): free slots give their pages back, slots taken again
/// are reclaimed before their fill, staged (VALID) slots are never touched — a kill -9 right after
/// a release loses nothing acknowledged.
#[test]
fn released_ring_pages_keep_staged_data() {
    let _s = serial();
    let store = tmpdir("ring-release");
    let st = ring_store(&store, true, 64);
    let (a, b) = (text(40 * MIB, 11), random(40 * MIB, 12));
    let (f1, _) = st.create_file(ROOT_INO, b"a", 0o644, true).unwrap();
    write_range(&st, f1, &a, 0, a.len(), MIB);
    release_and_seal(&st, f1, "first file");
    assert!(st.release_memory() >= 32 * MIB, "the free slots' pages are given back");
    // The same slots again (LIFO free list), then a release while they are staged.
    let (f2, _) = st.create_file(ROOT_INO, b"b", 0o644, true).unwrap();
    write_range(&st, f2, &b, 0, b.len(), MIB);
    st.release_memory();
    assert!(read_all(&st, f2) == b, "staged bytes after a release");
    st.simulate_kill9();
    let st = ring_store(&store, false, 64);
    assert_clean(&st, "after kill -9");
    assert!(read_all(&st, f1) == a && read_all(&st, f2) == b, "acknowledged bytes lost");
    st.release_memory();
    let (f3, _) = st.create_file(ROOT_INO, b"c", 0o644, true).unwrap();
    write_range(&st, f3, &a, 0, a.len(), MIB);
    release_and_seal(&st, f3, "after recovery");
    assert!(read_all(&st, f3) == a);
    assert_clean(&st, "end");
    drop(st);
    fs::remove_dir_all(&store).unwrap();
}
