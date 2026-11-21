//! Logged, non-durable streaming publishes (`Op::Append`, stream.rs): the record's wire format,
//! crashes at every step of a checkpoint (kill -9, OS crash, log cut), replay refusing records
//! that did not survive, streaming a 300 MB file under kill -9, and dedup against a publish
//! that is not durable yet. Everything ends fsck + scrub clean.

use kraken_core::codec::Codec;
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::segment::{ChunkId, Loc};
use kraken_core::store::{CommitConfig, Op, PublishStage, SealConfig, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::Duration;

/// CPU/disk heavy: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-append-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Compressible, non-repeating text.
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

fn settings() -> kraken_core::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(1);
    s.cache_bytes = 64 << 20;
    s.threads = 8;
    s
}

fn open_store(dir: &Path, create: bool) -> Store {
    if create { Store::create(dir, settings()).unwrap() } else { Store::open(dir, settings()).unwrap() }
}

/// No periodic log flush or durable commit on its own: what is recoverable is exactly what the
/// test (and the publishes) flushed.
fn quiet_committer(st: &Store) {
    st.set_commit_config(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    std::thread::sleep(Duration::from_millis(100));
}

/// Streaming thresholds scaled down (the file is not quiet: `seal_pass` only streams it).
fn stream_cfg() -> SealConfig {
    SealConfig { stream_min_bytes: 8 << 20, stream_lag_bytes: 1 << 20, checkpoint_bytes: 16 << 20, ..SealConfig::realtime() }
}

fn seal_now() -> SealConfig {
    SealConfig { seal_after: Duration::ZERO, ..stream_cfg() }
}

fn write_range(st: &Store, f: u64, data: &[u8], from: usize, to: usize) {
    let mut off = from;
    while off < to {
        let end = (off + (1 << 20)).min(to);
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

/// Seals everything and checks the content did not change.
fn seal_and_check(st: &Store, f: u64, want: &[u8], what: &str) {
    let r = st.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty() && sealed(st, f), "{what}: {r:?}");
    assert!(read_all(st, f) == want, "{what}: sealing changed the content");
    assert_clean(st, what);
}

fn id(i: u32) -> ChunkId {
    *blake3::hash(&i.to_le_bytes()).as_bytes()
}

#[test]
fn append_record_wire_round_trip() {
    let op = Op::Append {
        ino: 0x1234_5678_9abc,
        hot: true,
        base: 0,
        extents: (0..5000).map(|i| (id(i), 16_384 + i)).collect(),
        new_chunks: (0..3000).map(|i| (id(i * 3), Loc { segment: 7 + i, offset: (i as u64) << 22, stored_len: 999 + i, raw_len: 16_384 + i })).collect(),
    };
    let b = op.to_bytes();
    assert_eq!(Op::from_bytes(&b).unwrap(), op);
    // A torn record never decodes (the log's own checksum catches it first; this is the second line).
    for cut in [0, 1, 9, 17, 21, b.len() / 2, b.len() - 1] {
        assert!(Op::from_bytes(&b[..cut]).is_err(), "cut at {cut}");
    }
    let cow = Op::Append { ino: 9, hot: false, base: 123 << 20, extents: vec![(id(1), 1)], new_chunks: vec![] };
    assert_eq!(Op::from_bytes(&cow.to_bytes()).unwrap(), cow);
    assert!(op.summary().contains("5000 extents") && op.summary().len() < 200, "{}", op.summary());
}

/// A checkpoint is logged, not durable: no redb commit while streaming, the file is
/// copy-on-write at once, and a kill -9 keeps it (the replay re-applies it).
#[test]
fn logged_checkpoints_make_no_durable_commit_and_survive_kill9() {
    let _s = serial();
    let base = tmpdir("logged");
    let store = base.join("store");
    let st = open_store(&store, true);
    quiet_committer(&st);
    let data = text(100 << 20, 3);
    let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    write_range(&st, f, &data, 0, data.len());
    st.fsync(f).unwrap();
    let syncs = st.commit_stats().file_syncs;
    let r = st.seal_pass(&stream_cfg()).unwrap();
    // (A stream step reads at least one 32 MiB window: a checkpoint per window here.)
    assert!(r.checkpoints >= 3 && r.failed.is_empty(), "{r:?}");
    assert_eq!(st.commit_stats().file_syncs, syncs, "a logged checkpoint makes no redb commit");
    assert!(st.stat(f).unwrap().cow, "the file is copy-on-write after its first checkpoint");
    assert!(read_all(&st, f) == data);
    st.simulate_kill9();
    let st = open_store(&store, false);
    assert!(st.stat(f).unwrap().cow, "replay re-applied the checkpoints");
    assert!(read_all(&st, f) == data);
    assert_clean(&st, "after kill -9");
    seal_and_check(&st, f, &data, "after kill -9");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Crash {
    /// Process death: the log keeps everything written, the segment writer's buffer is lost.
    Kill9,
    /// The log loses its unsynced tail.
    LogCut,
    /// OS crash: the log and the open segment lose their unsynced tails.
    Os,
}

/// A crash at every step of a logged checkpoint, of every kind: nothing fsynced is lost, no
/// extent dangles, fsck and scrub are clean, the file seals to the same content.
#[test]
fn crash_at_every_step_of_a_logged_publish() {
    let _s = serial();
    let base = tmpdir("steps");
    let data = text(72 << 20, 11);
    for stage in [PublishStage::BeforeFlush, PublishStage::BeforeLog, PublishStage::BeforePunch, PublishStage::AfterPunch] {
        for crash in [Crash::Kill9, Crash::LogCut, Crash::Os] {
            let what = format!("{stage:?} + {crash:?}");
            let store = base.join(format!("{stage:?}-{crash:?}"));
            let st = open_store(&store, true);
            quiet_committer(&st);
            let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
            // Earlier checkpoints that completed (logged, barrier-flushed, punched) ...
            write_range(&st, f, &data, 0, 36 << 20);
            let r = st.seal_pass(&stream_cfg()).unwrap();
            assert!(r.checkpoints >= 1 && r.failed.is_empty(), "{what}: {r:?}");
            // ... then more data, all of it fsynced, and a checkpoint that stops at `stage`.
            write_range(&st, f, &data, 36 << 20, data.len());
            st.fsync(f).unwrap();
            st.stop_logged_publish_at(Some(stage));
            let r = st.seal_pass(&stream_cfg()).unwrap();
            assert!(r.failed.iter().any(|(_, e)| e.contains("test hook")), "{what}: the publish must have stopped: {r:?}");
            match crash {
                Crash::Kill9 => st.simulate_kill9(),
                Crash::LogCut => st.simulate_crash(),
                Crash::Os => st.simulate_os_crash(),
            }
            let st = open_store(&store, false);
            assert_clean(&st, &what);
            assert_eq!(st.stat(f).unwrap().size, data.len() as u64, "{what}");
            assert!(read_all(&st, f) == data, "{what}: fsynced bytes lost");
            seal_and_check(&st, f, &data, &what);
            drop(st);
            fs::remove_dir_all(&store).unwrap();
        }
    }
    fs::remove_dir_all(&base).unwrap();
}

/// The log record survived, its segment bytes did not (what an OS crash could do if the log
/// were flushed without W3): replay stops the prefix at that `Append`; the file is back in its
/// state before the publish, which its (unpunched) hot file backs.
#[test]
fn replay_refuses_an_append_whose_records_are_gone() {
    let _s = serial();
    let base = tmpdir("torn");
    let store = base.join("store");
    let st = open_store(&store, true);
    quiet_committer(&st);
    let data = text(40 << 20, 5);
    let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    write_range(&st, f, &data, 0, data.len());
    st.fsync(f).unwrap();
    st.stop_logged_publish_at(Some(PublishStage::BeforePunch));
    let r = st.seal_pass(&stream_cfg()).unwrap();
    assert_eq!(r.checkpoints, 1, "{r:?}");
    assert!(st.stat(f).unwrap().cow);
    st.simulate_kill9();
    // The records of that (only) publish are all in the last segment: tear it in the middle.
    let seg_dir = store.join("segments");
    let mut segs: Vec<PathBuf> = fs::read_dir(&seg_dir).unwrap().map(|e| e.unwrap().path()).collect();
    segs.sort();
    let last = segs.last().unwrap();
    let len = fs::metadata(last).unwrap().len();
    fs::OpenOptions::new().write(true).open(last).unwrap().set_len(len / 2).unwrap();
    let st = open_store(&store, false);
    let i = st.stat(f).unwrap();
    assert!(i.hot && !i.cow, "the publish must not have been replayed: {i:?}");
    assert!(read_all(&st, f) == data);
    assert_clean(&st, "torn records");
    seal_and_check(&st, f, &data, "torn records");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// OS crash in the middle of a copy: fsynced checkpoints and data survive, the unsynced tail
/// may not, nothing dangles.
#[test]
fn os_crash_keeps_everything_fsynced() {
    let _s = serial();
    let base = tmpdir("os");
    let store = base.join("store");
    let st = open_store(&store, true);
    quiet_committer(&st);
    let data = text(120 << 20, 21);
    let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let mut committed = 0;
    for (from, to) in [(0, 30 << 20), (30 << 20, 70 << 20), (70 << 20, 95 << 20)] {
        write_range(&st, f, &data, from, to);
        st.seal_pass(&stream_cfg()).unwrap();
        st.fsync(f).unwrap();
        committed = to;
    }
    // Unsynced: more data and a checkpoint whose log record was not flushed yet.
    write_range(&st, f, &data, 95 << 20, data.len());
    st.stop_logged_publish_at(Some(PublishStage::BeforePunch));
    st.seal_pass(&stream_cfg()).unwrap();
    st.simulate_os_crash();
    let st = open_store(&store, false);
    assert_clean(&st, "os crash");
    let got = read_all(&st, f);
    assert!(got.len() >= committed && got[..committed] == data[..committed], "fsynced bytes lost ({} of {committed})", got.len());
    let r = st.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty() && sealed(&st, f), "{r:?}");
    assert!(read_all(&st, f) == got);
    assert_clean(&st, "os crash, sealed");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// A second identical copy deduplicates against chunks whose rows only a logged (not yet
/// durable) publish created; both survive a kill -9 and an OS crash.
#[test]
fn second_copy_dedups_against_a_logged_publish() {
    let _s = serial();
    let base = tmpdir("dedup");
    let data = text(64 << 20, 33);
    for os in [false, true] {
        let store = base.join(format!("store-{os}"));
        let st = open_store(&store, true);
        quiet_committer(&st);
        let (a, _) = st.create_file(ROOT_INO, b"a", 0o644, true).unwrap();
        write_range(&st, a, &data, 0, data.len());
        let ra = st.seal_pass(&stream_cfg()).unwrap();
        let after_a = st.stats().unwrap().segment_bytes;
        let (b, _) = st.create_file(ROOT_INO, b"b", 0o644, true).unwrap();
        write_range(&st, b, &data, 0, data.len());
        let rb = st.seal_pass(&stream_cfg()).unwrap();
        let after_b = st.stats().unwrap().segment_bytes;
        assert!(ra.checkpoints >= 2 && rb.checkpoints >= 2, "{ra:?} {rb:?}");
        assert!(after_b < after_a + (1 << 20), "the second copy must deduplicate: {after_a} → {after_b}");
        st.fsync(a).unwrap();
        st.fsync(b).unwrap();
        if os { st.simulate_os_crash() } else { st.simulate_kill9() }
        let st = open_store(&store, false);
        assert_clean(&st, "dedup after crash");
        assert!(read_all(&st, a) == data && read_all(&st, b) == data);
        let r = st.seal_pass(&seal_now()).unwrap();
        assert!(r.failed.is_empty() && sealed(&st, a) && sealed(&st, b), "{r:?}");
        assert!(read_all(&st, a) == data && read_all(&st, b) == data);
        let s = st.stats().unwrap();
        assert!(s.segment_bytes < s.logical_bytes / 4, "two copies of compressible text stored once: {s:?}");
        assert_clean(&st, "dedup sealed");
        drop(st);
        fs::remove_dir_all(&store).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// A sealed file's hot file is renamed aside under `seal_gate` and unlinked after it: nothing is
/// left behind, and trash a crash left behind is removed at open.
#[test]
fn sealing_leaves_no_trash_and_leftover_trash_is_removed_at_open() {
    let _s = serial();
    let base = tmpdir("trash");
    let store = base.join("store");
    let st = open_store(&store, true);
    let big = text(40 << 20, 8);
    let mut files = vec![];
    for (k, len) in [(0u64, 100_000usize), (1, 3 << 20), (2, big.len())] {
        let (f, _) = st.create_file(ROOT_INO, format!("f{k}").as_bytes(), 0o644, true).unwrap();
        write_range(&st, f, &big, 0, len);
        files.push((f, len));
    }
    let r = st.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty() && files.iter().all(|&(f, _)| sealed(&st, f)), "{r:?}");
    let left: Vec<_> = fs::read_dir(store.join("hot")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.is_empty(), "hot/ must be empty after sealing: {left:?}");
    // What a crash between the rename and the unlink leaves.
    fs::write(store.join("hot").join(format!("{}.trash-7", files[2].0)), b"stale bytes").unwrap();
    st.simulate_crash();
    let st = open_store(&store, false);
    let left: Vec<_> = fs::read_dir(store.join("hot")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.is_empty(), "trash must be removed at open: {left:?}");
    for &(f, len) in &files {
        assert!(read_all(&st, f) == big[..len]);
    }
    assert_clean(&st, "trash");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// Child side of the kill test (runs only when spawned by `streamed_300mb_file_survives_kill9`).
#[test]
#[ignore]
fn append_child_writer() {
    use std::io::Write;
    let Ok(dir) = std::env::var("KRAKEN_APPEND_CHILD") else { return };
    let st = open_store(Path::new(&dir), true);
    st.start_sealer(SealConfig { interval: Duration::from_millis(20), stream_min_bytes: 16 << 20, stream_lag_bytes: 2 << 20, checkpoint_bytes: 32 << 20, ..SealConfig::realtime() });
    let (f, _) = st.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let data = text(300 << 20, 99);
    let mut out = std::io::stdout();
    for (k, piece) in data.chunks(1 << 20).enumerate() {
        st.write_at(f, (k as u64) << 20, piece).unwrap();
        if (k + 1) % 16 == 0 {
            st.fsync(f).unwrap();
            writeln!(out, "COMMITTED {}", (k + 1) << 20).unwrap();
            out.flush().unwrap();
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    st.notify_commit(f);
    writeln!(out, "DONE").unwrap();
    out.flush().unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// kill -9 (a real one) of a process streaming a 300 MB file with logged checkpoints: every
/// fsynced byte is back, fsck/scrub are clean, the file seals to the same content.
#[test]
fn streamed_300mb_file_survives_kill9() {
    use std::io::{BufRead, BufReader};
    let _s = serial();
    let base = tmpdir("kill");
    let exe = std::env::current_exe().unwrap();
    let data = text(300 << 20, 99);
    for (round, delay) in [300u64, 900, 1600, 2600].into_iter().enumerate() {
        let dir = base.join(format!("r{round}"));
        let mut child = std::process::Command::new(&exe)
            .args(["--exact", "append_child_writer", "--ignored", "--nocapture", "--test-threads", "1"])
            .env("KRAKEN_APPEND_CHILD", &dir)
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
        let st = open_store(&dir, false);
        let what = format!("round {round} (kill after {delay} ms)");
        assert_clean(&st, &what);
        let Some(f) = st.lookup("/f").unwrap() else {
            assert_eq!(c, 0, "{what}: committed file missing");
            continue;
        };
        let i = st.stat(f).unwrap();
        assert!(i.size as usize >= c, "{what}: size {} < committed {c}", i.size);
        let got = read_all(&st, f);
        assert!(got[..c] == data[..c], "{what}: committed bytes differ");
        eprintln!("{what}: committed {:.0} MB, size {:.0} MB, cow {}", c as f64 / 1e6, i.size as f64 / 1e6, i.cow);
        seal_and_check(&st, f, &got, &what);
        drop(st);
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}
