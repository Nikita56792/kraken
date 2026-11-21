//! The intent log's mapped region (journal.rs `LogMap`): records appended by memcpy survive a
//! real SIGKILL (page cache), an OS crash keeps the synced prefix, the region reused after a
//! checkpoint never replays older records, and records past the region (pwritten) replay too.

use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{CommitConfig, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-log-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn open_store(dir: &Path, create: bool) -> Store {
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 16 << 20;
    if create { Store::create(dir, s).unwrap() } else { Store::open(dir, s).unwrap() }
}

/// No periodic flush or checkpoint: what is recoverable is what the test made so.
fn quiet(st: &Store) {
    st.set_commit_config(CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    std::thread::sleep(Duration::from_millis(100));
}

fn names(st: &Store) -> Vec<String> {
    let mut v: Vec<String> = st.read_dir(ROOT_INO).unwrap().into_iter().map(|(n, _)| String::from_utf8(n).unwrap()).collect();
    v.sort();
    v
}

fn assert_clean(st: &Store, what: &str) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "{what}: fsck {problems:?}");
}

/// Child side of `sigkill_keeps_every_mapped_record` (runs only when spawned by it).
#[test]
#[ignore]
fn log_child() {
    use std::io::Write;
    let Ok(dir) = std::env::var("KRAKEN_LOG_CHILD") else { return };
    let st = open_store(Path::new(&dir), true);
    quiet(&st);
    let mut out = std::io::stdout();
    for k in 0.. {
        st.create_file(ROOT_INO, format!("f{k:06}").as_bytes(), 0o644, true).unwrap();
        st.set_xattr(st.lookup(&format!("/f{k:06}")).unwrap().unwrap(), "user.k", &vec![7u8; 1 + k % 3000]).unwrap();
        writeln!(out, "DONE {k}").unwrap();
        out.flush().unwrap();
    }
}

/// A real SIGKILL at arbitrary moments of a mutation stream with no flush at all: every
/// mutation that returned is back after the restart (the log region is in the page cache), in
/// order, fsck clean.
#[test]
fn sigkill_keeps_every_mapped_record() {
    use std::io::{BufRead, BufReader};
    let _s = serial();
    let base = tmpdir("kill");
    let exe = std::env::current_exe().unwrap();
    for (round, delay) in [150u64, 400, 900, 1600].into_iter().enumerate() {
        let dir = base.join(format!("r{round}"));
        let mut child = std::process::Command::new(&exe)
            .args(["--exact", "log_child", "--ignored", "--nocapture", "--test-threads", "1"])
            .env("KRAKEN_LOG_CHILD", &dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
        let d2 = done.clone();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if let Some(n) = line.strip_prefix("DONE ") {
                    d2.store(n.trim().parse().unwrap(), std::sync::atomic::Ordering::SeqCst);
                }
            }
        });
        std::thread::sleep(Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();
        reader.join().unwrap();
        let k = done.load(std::sync::atomic::Ordering::SeqCst);
        if !dir.join("kraken.redb").exists() {
            assert_eq!(k, -1);
            continue;
        }
        let st = open_store(&dir, false);
        let got = names(&st);
        assert!(got.len() as i64 > k, "round {round}: {} files back, {} acknowledged", got.len(), k + 1);
        for (i, n) in got.iter().enumerate().take((k + 1) as usize) {
            assert_eq!(n, &format!("f{i:06}"), "round {round}: a prefix, in order");
            let ino = st.lookup(&format!("/{n}")).unwrap().unwrap();
            if (i as i64) < k {
                assert_eq!(st.xattrs(ino).unwrap().len(), 1, "round {round}: {n} lost its xattr");
            }
        }
        assert_clean(&st, &format!("round {round}"));
        eprintln!("round {round}: kill after {delay} ms: {} acknowledged, {} back", k + 1, got.len());
        drop(st);
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// OS crash: the synced prefix of the mapped records is back, the rest is not, nothing torn.
#[test]
fn os_crash_keeps_the_synced_prefix() {
    let _s = serial();
    let base = tmpdir("os");
    let store = base.join("store");
    let st = open_store(&store, true);
    quiet(&st);
    for k in 0..200 {
        st.create_file(ROOT_INO, format!("a{k:03}").as_bytes(), 0o644, true).unwrap();
    }
    st.sync().unwrap();
    for k in 0..50 {
        st.create_file(ROOT_INO, format!("b{k:03}").as_bytes(), 0o644, true).unwrap();
    }
    st.simulate_os_crash();
    let st = open_store(&store, false);
    let got = names(&st);
    assert_eq!(got.len(), 200, "exactly the synced prefix");
    assert!(got.iter().all(|n| n.starts_with('a')));
    assert_clean(&st, "os crash");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// After a checkpoint the region is reused from offset 0 over older (longer) records: a kill -9
/// replays only the new ones — twice in a row, and with the region overflowing into the
/// pwritten tail before.
#[test]
fn reused_and_overflowing_log_replays_exactly() {
    let _s = serial();
    let base = tmpdir("reuse");
    let store = base.join("store");
    let st = open_store(&store, true);
    quiet(&st);
    // ~20 MiB of records: past the 16 MiB mapped region, into the pwritten tail.
    let big = vec![0x5au8; 200 << 10];
    let (f, _) = st.create_file(ROOT_INO, b"x", 0o644, true).unwrap();
    for k in 0..100 {
        st.set_xattr(f, &format!("user.big{k}"), &big).unwrap();
    }
    st.simulate_kill9();
    let st = open_store(&store, false);
    quiet(&st);
    assert_eq!(st.xattrs(f).unwrap().len(), 100, "records in the region and past it replay");
    assert_clean(&st, "overflow");
    // (Open checkpointed: the log is reused from 0.) Longer records first, then a checkpoint,
    // then a few short ones over them.
    for k in 0..300 {
        st.create_file(ROOT_INO, format!("old{k:03}-{}", "p".repeat(100)).as_bytes(), 0o644, true).unwrap();
    }
    st.checkpoint().unwrap();
    for k in 0..7 {
        st.create_file(ROOT_INO, format!("new{k}").as_bytes(), 0o644, true).unwrap();
    }
    st.simulate_kill9();
    let st = open_store(&store, false);
    quiet(&st);
    let got = names(&st);
    assert_eq!(got.len(), 1 + 300 + 7, "{got:?}");
    assert_clean(&st, "reuse 1");
    st.checkpoint().unwrap();
    st.create_file(ROOT_INO, b"last", 0o644, true).unwrap();
    st.simulate_kill9();
    let st = open_store(&store, false);
    assert_eq!(names(&st).len(), 1 + 300 + 7 + 1);
    assert_clean(&st, "reuse 2");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}
