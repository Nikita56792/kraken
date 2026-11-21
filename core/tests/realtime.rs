//! Real-time sealing: files are compressed and deduplicated WHILE they are written (streaming
//! ingest with durable checkpoints), sealed at once when quiet or committed, never declined.
//! Small data throughout (thresholds lowered through `SealConfig`).

use kraken_core::codec::Codec;
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{CompactPolicy, SealConfig, SealReport, Store};
use std::fs;
use std::os::macos::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
#[allow(unused_imports)]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// These tests are timing-sensitive and CPU/disk heavy: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-rt-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut s = seed | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        out.extend_from_slice(&s.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Compressible, non-repeating text (dedups only against itself where it repeats by chance).
fn text_like(len: usize, seed: u64) -> Vec<u8> {
    let words: [&[u8]; 8] = [b"alpha ", b"beta ", b"gamma\n", b"delta ", b"{\"k\": 1} ", b"return x;\n", b"0x7f3a ", b"kraken "];
    let r = pseudo_random(len / 4 + 16, seed);
    let mut out = Vec::with_capacity(len + 16);
    let mut i = 0;
    while out.len() < len {
        out.extend_from_slice(words[(r[i % r.len()] & 7) as usize]);
        i += 1;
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

/// Streaming thresholds scaled down for tests.
fn rt_cfg() -> SealConfig {
    SealConfig { stream_min_bytes: 16 << 20, stream_lag_bytes: 2 << 20, checkpoint_bytes: 32 << 20, ..SealConfig::realtime() }
}

fn seal_now() -> SealConfig {
    SealConfig { seal_after: Duration::ZERO, ..rt_cfg() }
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

fn assert_clean(st: &Store) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "fsck: {problems:?}");
    let (_, _, errors) = st.scrub().unwrap();
    assert!(errors.is_empty(), "scrub: {errors:?}");
}

fn sealed(st: &Store, ino: u64) -> bool {
    let i = st.stat(ino).unwrap();
    !i.hot && !i.cow
}

/// Bytes allocated on APFS by the hot/overlay file of `ino`.
fn plain_alloc(store: &Path, ino: u64) -> u64 {
    fs::metadata(store.join("hot").join(ino.to_string())).map(|m| m.st_blocks() * 512).unwrap_or(0)
}

fn add(t: &mut SealReport, r: &SealReport) {
    t.sealed += r.sealed;
    t.cow_sealed += r.cow_sealed;
    t.raced += r.raced;
    t.retry += r.retry;
    t.vanished += r.vanished;
    t.checkpoints += r.checkpoints;
    t.streamed_bytes += r.streamed_bytes;
    t.stored_bytes += r.stored_bytes;
    t.chunks_new += r.chunks_new;
    t.failed.extend(r.failed.iter().cloned());
}

/// A sealer loop like the managed one: park in `wait_for_work`, then one pass; totals in `acc`.
fn run_sealer<'s>(scope: &'s std::thread::Scope<'s, '_>, st: &'s Store, cfg: SealConfig, stop: &'s AtomicBool, acc: &'s Mutex<SealReport>) -> std::thread::ScopedJoinHandle<'s, ()> {
    scope.spawn(move || {
        while !stop.load(SeqCst) {
            st.wait_for_work(cfg.interval);
            let r = st.seal_pass(&cfg).unwrap();
            assert!(r.failed.is_empty(), "{:?}", r.failed);
            add(&mut acc.lock().unwrap(), &r);
        }
    })
}

fn wait_sealed(st: &Store, ino: u64, limit: Duration) -> Duration {
    let t0 = Instant::now();
    while !sealed(st, ino) {
        assert!(t0.elapsed() < limit, "not sealed within {limit:?}: {:?}", st.stat(ino).unwrap());
        std::thread::sleep(Duration::from_millis(5));
    }
    t0.elapsed()
}

// ---------------------------------------------------------------------------------------------

/// (a) Sequential 1 MiB writes of a 300 MB compressible file: checkpoints while writing, the plain
/// (hot/overlay) footprint stays bounded, fully sealed within 1.5 s after the last write.
#[test]
fn streaming_checkpoints_bound_the_plain_footprint() {
    let _s = serial();
    let base = tmpdir("stream");
    let store = open_store(&base.join("store"), true);
    let data = text_like(300 << 20, 1);
    let (f, _) = store.create_file(ROOT_INO, b"big.txt", 0o644, true).unwrap();
    let cfg = rt_cfg();
    let stop = AtomicBool::new(false);
    let acc = Mutex::new(SealReport::default());
    let mut max_alloc = 0u64;
    let mut cow_while_writing = false;
    let (t_write, t_seal) = std::thread::scope(|sc| {
        let sealer = run_sealer(sc, &store, cfg.clone(), &stop, &acc);
        let t0 = Instant::now();
        for (k, piece) in data.chunks(1 << 20).enumerate() {
            store.write_at(f, (k as u64) << 20, piece).unwrap();
            // ~400 MB/s: the pace of a fast copy the stream must keep up with
            let due = Duration::from_micros(2500 * (k as u64 + 1));
            if let Some(d) = due.checked_sub(t0.elapsed()) {
                std::thread::sleep(d);
            }
            max_alloc = max_alloc.max(plain_alloc(&base.join("store"), f));
            cow_while_writing |= store.stat(f).unwrap().cow;
        }
        let t_write = t0.elapsed();
        let t_seal = wait_sealed(&store, f, Duration::from_secs(10));
        stop.store(true, SeqCst);
        store.notify_commit(f); // wake the sealer loop
        sealer.join().unwrap();
        (t_write, t_seal)
    });
    let rep = acc.lock().unwrap().clone();
    eprintln!("wrote 300 MB in {t_write:?}, sealed {t_seal:?} after the last write; max plain alloc {:.1} MB; {rep:?}", max_alloc as f64 / 1e6);
    assert!(cow_while_writing, "a checkpoint must publish a prefix while the file is written");
    assert!(rep.checkpoints >= 4, "{rep:?}");
    assert!(max_alloc < 160 << 20, "plain footprint {max_alloc} must stay near checkpoint + lag + window, not grow with the file");
    assert!(t_seal < Duration::from_millis(1500), "sealed {t_seal:?} after the last write");
    assert!(!base.join("store/hot").join(f.to_string()).exists());
    assert!(read_all(&store, f) == data, "content differs");
    let s = store.stats().unwrap();
    eprintln!("stored {:.1} MB of {:.1} MB (ratio {:.2})", s.segment_bytes as f64 / 1e6, s.logical_bytes as f64 / 1e6, s.logical_bytes as f64 / s.segment_bytes as f64);
    assert!(s.segment_bytes < s.logical_bytes / 2, "{s:?}");
    assert_clean(&store);
    drop(store);
    let store = open_store(&base.join("store"), false);
    assert!(read_all(&store, f) == data);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// (i) No whole-file decline: an incompressible file is sealed (Raw chunks) and its identical
/// second copy costs nothing but metadata.
#[test]
fn incompressible_files_are_sealed_and_deduplicated() {
    let _s = serial();
    let base = tmpdir("noise");
    let store = open_store(&base.join("store"), true);
    let noise = pseudo_random(24 << 20, 7);
    let (a, _) = store.create_file(ROOT_INO, b"a.bin", 0o644, true).unwrap();
    for (k, piece) in noise.chunks(1 << 20).enumerate() {
        store.write_at(a, (k as u64) << 20, piece).unwrap();
    }
    let r1 = store.seal_pass(&seal_now()).unwrap();
    assert_eq!((r1.sealed, r1.declined), (1, 0), "{r1:?}");
    let (b, _) = store.create_file(ROOT_INO, b"b.bin", 0o644, true).unwrap();
    for (k, piece) in noise.chunks(1 << 20).enumerate() {
        store.write_at(b, (k as u64) << 20, piece).unwrap();
    }
    let r2 = store.seal_pass(&seal_now()).unwrap();
    assert_eq!((r2.sealed, r2.declined), (1, 0), "{r2:?}");
    assert!(sealed(&store, a) && sealed(&store, b));
    assert_eq!(read_all(&store, a), noise);
    assert_eq!(read_all(&store, b), noise);
    let s = store.stats().unwrap();
    assert_eq!(s.hot_files, 0);
    assert!(s.unique_raw_bytes <= noise.len() as u64 + (1 << 20), "the second copy deduplicates: {s:?}");
    assert!(r2.stored_bytes < 1 << 20, "{r2:?}");
    // Raw records: stored ≈ raw (+ 64-byte headers), read without decoding
    assert!(s.stored_chunk_bytes <= noise.len() as u64 + 4096, "{s:?}");
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// Writes `data` in 1 MiB pieces in the given piece order, pausing `pause` after each.
fn write_pieces(st: &Store, f: u64, data: &[u8], order: &[usize], pause: Duration) {
    for &k in order {
        let lo = k << 20;
        let hi = (lo + (1 << 20)).min(data.len());
        st.write_at(f, lo as u64, &data[lo..hi]).unwrap();
        if !pause.is_zero() {
            std::thread::sleep(pause);
        }
    }
}

/// (b) NFS-like reordering (4 WRITEs in flight) plus pieces delayed well past the stream lag:
/// the late ones land below the stream cursor (rewind) or below a checkpoint (copy-on-write).
#[test]
fn out_of_order_writes_are_streamed_correctly() {
    let _s = serial();
    let base = tmpdir("ooo");
    let store = open_store(&base.join("store"), true);
    let data = text_like(120 << 20, 2);
    let n = data.len() >> 20;
    let mut order: Vec<usize> = (0..n).collect();
    let mut r = 0x1234_5678u64;
    for g in order.chunks_mut(4) {
        r ^= r << 13;
        r ^= r >> 7;
        r ^= r << 17;
        g.rotate_left((r % 4) as usize);
        g.swap(0, (r >> 8) as usize % g.len());
    }
    // pieces 30, 60 and 90 arrive 40 pieces late (beyond lag and a checkpoint)
    for late in [30usize, 60, 90] {
        let pos = order.iter().position(|&k| k == late).unwrap();
        order.remove(pos);
        order.insert((pos + 40).min(order.len()), late);
    }
    let (f, _) = store.create_file(ROOT_INO, b"ooo.txt", 0o644, true).unwrap();
    let stop = AtomicBool::new(false);
    let acc = Mutex::new(SealReport::default());
    std::thread::scope(|sc| {
        let sealer = run_sealer(sc, &store, rt_cfg(), &stop, &acc);
        write_pieces(&store, f, &data, &order, Duration::from_millis(3));
        wait_sealed(&store, f, Duration::from_secs(10));
        stop.store(true, SeqCst);
        store.notify_commit(f);
        sealer.join().unwrap();
    });
    let rep = acc.lock().unwrap().clone();
    eprintln!("{rep:?}");
    assert!(rep.checkpoints >= 1, "{rep:?}");
    assert!(read_all(&store, f) == data, "content differs");
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// (c) Deterministic interleaving with explicit passes: an overwrite below the last checkpoint
/// (copy-on-write of a published range), one between checkpoint and cursor (rewind), appends to
/// the streaming tail, a truncate below the checkpoint while streaming, regrowth.
#[test]
fn overwrites_and_truncates_during_streaming() {
    let _s = serial();
    let base = tmpdir("rewind");
    let store = open_store(&base.join("store"), true);
    let cfg = rt_cfg();
    let mut model = text_like(80 << 20, 3);
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let put = |model: &mut Vec<u8>, off: usize, d: &[u8]| {
        if model.len() < off + d.len() {
            model.resize(off + d.len(), 0);
        }
        model[off..off + d.len()].copy_from_slice(d);
    };
    write_pieces(&store, f, &model, &(0..80).collect::<Vec<_>>(), Duration::ZERO);
    let r = store.seal_pass(&cfg).unwrap();
    assert!(r.checkpoints >= 2 && r.streamed_bytes >= 70 << 20, "{r:?}");
    let i = store.stat(f).unwrap();
    assert!(i.cow && !i.hot, "{i:?}");
    let tail = *store.layout(f).unwrap().overlay.last().unwrap();
    assert_eq!(tail.0 + tail.1, 80 << 20, "the tail reaches EOF: {tail:?}");
    assert!(read_all(&store, f) == model);
    // below the last checkpoint: a sealed range → copy-on-write
    store.write_at(f, 10 << 20, b"PATCHED-BELOW-CHECKPOINT").unwrap();
    put(&mut model, 10 << 20, b"PATCHED-BELOW-CHECKPOINT");
    // between checkpoint and cursor: inside the tail → rewind of pending chunks
    let mid = tail.0 + (tail.1 / 2);
    store.write_at(f, mid, b"PATCHED-PENDING").unwrap();
    put(&mut model, mid as usize, b"PATCHED-PENDING");
    // appends to the tail (fast path) with a small gap, then more streaming
    let more = text_like(40 << 20, 4);
    store.write_at(f, (80 << 20) + 4096, &more[..1 << 20]).unwrap();
    put(&mut model, (80 << 20) + 4096, &more[..1 << 20]);
    for k in 1..40usize {
        let off = (80 << 20) + 4096 + (k << 20);
        store.write_at(f, off as u64, &more[k << 20..(k + 1) << 20]).unwrap();
        put(&mut model, off, &more[k << 20..(k + 1) << 20]);
    }
    let r = store.seal_pass(&cfg).unwrap();
    assert!(r.checkpoints >= 1, "{r:?}");
    assert!(read_all(&store, f) == model, "after rewind + appends");
    assert_clean(&store);
    // truncate below the last checkpoint while the stream has pending chunks, then regrow
    let cut = (tail.0 - (3 << 20)) as usize;
    store.truncate(f, cut as u64).unwrap();
    model.truncate(cut);
    assert!(read_all(&store, f) == model, "after truncate");
    let regrow = text_like(30 << 20, 5);
    for k in 0..30usize {
        store.write_at(f, (cut + (k << 20)) as u64, &regrow[k << 20..(k + 1) << 20]).unwrap();
    }
    put(&mut model, cut, &regrow);
    store.seal_pass(&cfg).unwrap();
    assert!(read_all(&store, f) == model, "after regrowth");
    assert_clean(&store);
    // a hot file truncated below its cursor while streaming
    let (g, _) = store.create_file(ROOT_INO, b"g", 0o644, true).unwrap();
    let gd = text_like(40 << 20, 6);
    write_pieces(&store, g, &gd, &(0..40).collect::<Vec<_>>(), Duration::ZERO);
    let big = SealConfig { checkpoint_bytes: 1 << 30, ..cfg.clone() };
    let r = store.seal_pass(&big).unwrap();
    assert!(r.streamed_bytes > 30 << 20 && r.checkpoints == 0, "{r:?}");
    store.truncate(g, 5 << 20).unwrap();
    store.write_at(g, 5 << 20, b"END").unwrap();
    let mut gm = gd[..5 << 20].to_vec();
    gm.extend_from_slice(b"END");
    let r = store.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    assert!(sealed(&store, f) && sealed(&store, g), "{r:?}");
    assert!(read_all(&store, f) == model, "final f");
    assert!(read_all(&store, g) == gm, "final g");
    assert_clean(&store);
    drop(store);
    let store = open_store(&base.join("store"), false);
    assert!(read_all(&store, f) == model && read_all(&store, g) == gm);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// (d) Readers running during streaming (hot reads, checkpoints flipping the file to
/// copy-on-write, punches, the final seal) see exactly the written bytes.
#[test]
fn concurrent_reads_during_streaming_see_written_bytes() {
    let _s = serial();
    let base = tmpdir("readers");
    let store = open_store(&base.join("store"), true);
    let data = text_like(128 << 20, 8);
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let written = AtomicU64::new(0);
    let stop = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    let acc = Mutex::new(SealReport::default());
    let reads = AtomicU64::new(0);
    std::thread::scope(|sc| {
        let sealer = run_sealer(sc, &store, rt_cfg(), &stop, &acc);
        let readers: Vec<_> = (0..3u64).map(|t| {
            let (st, data, written, done, reads) = (&store, &data, &written, &done, &reads);
            sc.spawn(move || {
                let mut r = 0x9E37_79B9u64 + t;
                let mut buf = vec![0u8; 3 << 20];
                while !done.load(SeqCst) {
                    let w = written.load(SeqCst);
                    if w < 1 << 20 {
                        std::thread::yield_now();
                        continue;
                    }
                    r ^= r << 13;
                    r ^= r >> 7;
                    r ^= r << 17;
                    let off = r % w;
                    let len = ((r >> 20) as usize % buf.len()).min((w - off) as usize).max(1);
                    let n = st.read_at(f, off, &mut buf[..len]).unwrap();
                    assert_eq!(n, len, "short read at {off}+{len} (written {w})");
                    assert!(buf[..n] == data[off as usize..off as usize + n], "reader {t}: wrong bytes at {off}+{len} (written {w})");
                    reads.fetch_add(1, Relaxed);
                }
            })
        }).collect();
        for (k, piece) in data.chunks(1 << 20).enumerate() {
            store.write_at(f, (k as u64) << 20, piece).unwrap();
            written.store(((k as u64) << 20) + piece.len() as u64, SeqCst);
            std::thread::sleep(Duration::from_millis(2));
        }
        wait_sealed(&store, f, Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
        done.store(true, SeqCst);
        for h in readers {
            h.join().unwrap();
        }
        stop.store(true, SeqCst);
        store.notify_commit(f);
        sealer.join().unwrap();
    });
    let rep = acc.lock().unwrap().clone();
    eprintln!("{} verified reads; {rep:?}", reads.load(Relaxed));
    assert!(rep.checkpoints >= 2, "{rep:?}");
    assert!(read_all(&store, f) == data);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// (e1) Crash (metadata reverts to the last durable commit, the intent log loses its unsynced
/// tail) after checkpoints, fsynced and unsynced appends to the streaming tail: every committed
/// byte is back, fsck/scrub are clean, and the file seals to the same content.
#[test]
fn crash_after_checkpoints_keeps_committed_bytes() {
    let _s = serial();
    let base = tmpdir("crash");
    let store = open_store(&base.join("store"), true);
    store.set_commit_config(kraken_core::store::CommitConfig { interval: Duration::from_secs(3600), checkpoint: Duration::from_secs(3600), ..Default::default() });
    std::thread::sleep(Duration::from_millis(100));
    let cfg = rt_cfg();
    let data = text_like(110 << 20, 9);
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    write_pieces(&store, f, &data, &(0..70).collect::<Vec<_>>(), Duration::ZERO);
    let r = store.seal_pass(&cfg).unwrap();
    assert!(r.checkpoints >= 2, "{r:?}");
    // appends to the tail: committed up to 90 MiB, then more that are not
    write_pieces(&store, f, &data, &(70..90).collect::<Vec<_>>(), Duration::ZERO);
    store.fsync(f).unwrap();
    let committed = 90usize << 20;
    // pending chunks past the last checkpoint, then uncommitted appends
    store.seal_pass(&SealConfig { checkpoint_bytes: 1 << 30, ..cfg.clone() }).unwrap();
    write_pieces(&store, f, &data, &(90..110).collect::<Vec<_>>(), Duration::ZERO);
    store.simulate_crash();

    let store = open_store(&base.join("store"), false);
    assert_clean(&store);
    let i = store.stat(f).unwrap();
    assert!(i.size as usize >= committed, "{i:?}");
    let got = read_all(&store, f);
    assert!(got[..committed] == data[..committed], "committed bytes differ after the crash");
    let r = store.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty() && sealed(&store, f), "{r:?}");
    let got2 = read_all(&store, f);
    assert!(got2 == got, "sealing changed the recovered content");
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// Child side of the kill test (runs only when spawned by `killed_writer_loses_no_committed_byte`).
#[test]
#[ignore]
fn realtime_child_writer() {
    use std::io::Write;
    let Ok(dir) = std::env::var("KRAKEN_RT_CHILD") else { return };
    let store = open_store(Path::new(&dir), true);
    store.start_sealer(SealConfig { interval: Duration::from_millis(20), stream_min_bytes: 8 << 20, stream_lag_bytes: 1 << 20, checkpoint_bytes: 12 << 20, ..SealConfig::realtime() });
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    let data = text_like(160 << 20, 5);
    let mut out = std::io::stdout();
    for (k, piece) in data.chunks(1 << 20).enumerate() {
        store.write_at(f, (k as u64) << 20, piece).unwrap();
        if (k + 1) % 4 == 0 {
            store.fsync(f).unwrap();
            writeln!(out, "COMMITTED {}", (k + 1) << 20).unwrap();
            out.flush().unwrap();
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    store.notify_commit(f);
    writeln!(out, "DONE").unwrap();
    out.flush().unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// (e2) kill -9 of a process writing + streaming + checkpointing at arbitrary moments: the
/// reopened store has every committed byte, is fsck/scrub clean, and seals to the same content.
#[test]
fn killed_writer_loses_no_committed_byte() {
    use std::io::{BufRead, BufReader};
    let _s = serial();
    let base = tmpdir("kill");
    let exe = std::env::current_exe().unwrap();
    let data = text_like(160 << 20, 5);
    for (round, delay) in [150u64, 420, 700, 1000, 1400, 2600].into_iter().enumerate() {
        let dir = base.join(format!("r{round}"));
        let mut child = std::process::Command::new(&exe)
            .args(["--exact", "realtime_child_writer", "--ignored", "--nocapture", "--test-threads", "1"])
            .env("KRAKEN_RT_CHILD", &dir)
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
        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "round {round} (kill after {delay} ms): fsck {problems:?}");
        let (_, _, errors) = st.scrub().unwrap();
        assert!(errors.is_empty(), "round {round}: scrub {errors:?}");
        let Some(f) = st.lookup("/f").unwrap() else {
            assert_eq!(c, 0, "round {round}: committed file missing");
            continue;
        };
        let i = st.stat(f).unwrap();
        assert!(i.size as usize >= c, "round {round}: size {} < committed {c}", i.size);
        let got = read_all(&st, f);
        assert!(got[..c] == data[..c], "round {round}: committed bytes differ");
        let hot_before = st.stats().unwrap();
        let r = st.seal_pass(&seal_now()).unwrap();
        assert!(r.failed.is_empty() && sealed(&st, f), "round {round}: {r:?}");
        assert!(read_all(&st, f) == got, "round {round}: sealing changed content");
        assert_clean(&st);
        eprintln!("round {round}: kill after {delay} ms, committed {:.0} MB, size {:.0} MB, cow {} hot {}, unindexed {:.1} MB",
            c as f64 / 1e6, i.size as f64 / 1e6, i.cow, i.hot, hot_before.unindexed_bytes as f64 / 1e6);
        drop(st);
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// (f) `notify_commit` (NFS COMMIT at close) seals ~`commit_grace` after the commit instead of
/// `seal_after`; a write after the commit cancels the shortcut.
#[test]
fn commit_seals_within_the_grace_period() {
    let _s = serial();
    let base = tmpdir("commit");
    let store = open_store(&base.join("store"), true);
    store.start_sealer(SealConfig { seal_after: Duration::from_secs(5), ..rt_cfg() });
    let mut lat = vec![];
    for (k, len) in [(0u64, 3usize << 20), (1, 40 << 20), (2, 200_000)] {
        let (f, _) = store.create_file(ROOT_INO, format!("f{k}").as_bytes(), 0o644, true).unwrap();
        let d = text_like(len, 20 + k);
        for (j, piece) in d.chunks(1 << 20).enumerate() {
            store.write_at(f, (j as u64) << 20, piece).unwrap();
        }
        store.fsync(f).unwrap();
        let t0 = Instant::now();
        store.notify_commit(f);
        let t = wait_sealed(&store, f, Duration::from_secs(3));
        lat.push(t);
        assert!(t0.elapsed() >= Duration::from_millis(95), "not before the grace period");
        assert!(read_all(&store, f) == d);
    }
    eprintln!("commit → sealed: {lat:?}");
    for t in &lat {
        assert!(*t < Duration::from_millis(400), "{lat:?}");
    }
    // a write after the commit: back to quiescence (5 s here)
    let (g, _) = store.create_file(ROOT_INO, b"g", 0o644, true).unwrap();
    store.write_at(g, 0, b"first").unwrap();
    store.notify_commit(g);
    store.write_at(g, 5, b" second").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(!sealed(&store, g), "written after its commit: must wait for quiescence");
    store.notify_commit(g);
    wait_sealed(&store, g, Duration::from_millis(600));
    assert_eq!(read_all(&store, g), b"first second");
    assert_clean(&store);
    drop(store);
    fs::remove_dir_all(&base).unwrap();
}

/// (g) Adaptive back-off: rewritten right after each seal, the quiescence doubles; the commit
/// shortcut is off while backed off.
#[test]
fn rewrites_right_after_sealing_back_off() {
    let _s = serial();
    let base = tmpdir("backoff");
    let store = open_store(&base.join("store"), true);
    let cfg = SealConfig { seal_after: Duration::from_millis(200), interval: Duration::from_millis(20), ..rt_cfg() };
    store.start_sealer(cfg);
    let (f, _) = store.create_file(ROOT_INO, b"db", 0o644, true).unwrap();
    let mut t = vec![];
    for round in 0..4u64 {
        store.write_at(f, round * 10, format!("round {round}").as_bytes()).unwrap();
        let t0 = Instant::now();
        wait_sealed(&store, f, Duration::from_secs(5));
        t.push(t0.elapsed());
    }
    eprintln!("quiescence per round: {t:?}");
    for (k, d) in t.iter().enumerate() {
        let want = Duration::from_millis(200 << k);
        assert!(*d >= want - Duration::from_millis(30) && *d < want + Duration::from_millis(400), "round {k}: {d:?} (want ~{want:?}) {t:?}");
    }
    // backed off: a commit does not shortcut
    store.write_at(f, 0, b"R").unwrap();
    store.notify_commit(f);
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!sealed(&store, f), "a backed-off file ignores the commit shortcut");
    wait_sealed(&store, f, Duration::from_secs(5));
    assert_clean(&store);
    drop(store);
    fs::remove_dir_all(&base).unwrap();
}

/// (h) Switching profiles live (pool, codec, cache budget) while a writer streams and readers
/// read: nothing is lost, the switch takes effect at once.
#[test]
fn live_profile_switch_under_writes_and_reads() {
    let _s = serial();
    let base = tmpdir("profile");
    let store = open_store(&base.join("store"), true);
    let files: Vec<(u64, Vec<u8>)> = (0..3u64).map(|k| (store.create_file(ROOT_INO, format!("f{k}").as_bytes(), 0o644, true).unwrap().0, text_like(40 << 20, 30 + k))).collect();
    let stop = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    let acc = Mutex::new(SealReport::default());
    std::thread::scope(|sc| {
        let sealer = run_sealer(sc, &store, rt_cfg(), &stop, &acc);
        let (st, files_r, done_r) = (&store, &files, &done);
        let writer = sc.spawn(move || {
            for (f, d) in files_r {
                write_pieces(st, *f, d, &(0..40).collect::<Vec<_>>(), Duration::from_millis(2));
                st.notify_commit(*f);
            }
        });
        let reader = sc.spawn(move || {
            let mut rounds = 0;
            while !done_r.load(SeqCst) {
                for (f, d) in files_r {
                    let size = st.stat(*f).unwrap().size as usize;
                    let mut buf = vec![0u8; size.min(4 << 20)];
                    let off = size.saturating_sub(buf.len()) / 2;
                    let n = st.read_at(*f, off as u64, &mut buf).unwrap();
                    assert!(buf[..n] == d[off..off + n], "reader saw wrong bytes");
                }
                rounds += 1;
            }
            rounds
        });
        for p in [Profile::Max, Profile::Eco, Profile::Balanced, Profile::Eco, Profile::Max, Profile::Balanced] {
            store.set_live_profile(p).unwrap();
            let want = p.settings();
            assert_eq!(store.live_profile(), p);
            let live = store.live_settings();
            assert_eq!((live.codec, live.threads, live.cache_bytes), (want.codec, want.threads, want.cache_bytes));
            assert_eq!(store.pool().current_num_threads(), want.threads);
            std::thread::sleep(Duration::from_millis(80));
        }
        writer.join().unwrap();
        for (f, _) in &files {
            wait_sealed(&store, *f, Duration::from_secs(10));
        }
        done.store(true, SeqCst);
        let rounds = reader.join().unwrap();
        stop.store(true, SeqCst);
        store.notify_commit(files[0].0);
        sealer.join().unwrap();
        eprintln!("reader rounds {rounds}");
    });
    assert_eq!(store.settings.profile, Profile::Balanced, "`settings` stays the open-time value");
    for (f, d) in &files {
        assert!(read_all(&store, *f) == *d);
    }
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// Compaction running while a stream holds unpublished records (they look like unindexed
/// segment bytes) must leave their segments alone (`pending_segment_floor`).
#[test]
fn compaction_leaves_segments_of_a_running_stream_alone() {
    let _s = serial();
    let base = tmpdir("floor");
    let store = open_store(&base.join("store"), true);
    // garbage to compact: a sealed file that is deleted
    let (g, _) = store.create_file(ROOT_INO, b"garbage", 0o644, true).unwrap();
    store.write_at(g, 0, &text_like(8 << 20, 40)).unwrap();
    store.seal_pass(&seal_now()).unwrap();
    store.unlink(ROOT_INO, b"garbage").unwrap();
    // a stream with pending (unpublished) records in the open segment
    // Incompressible, so the pending records (≈ the data) are far larger than the segment
    // writer's buffer and on disk, where the space accounting sees them as unindexed.
    let data = pseudo_random(48 << 20, 41);
    let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
    write_pieces(&store, f, &data, &(0..48).collect::<Vec<_>>(), Duration::ZERO);
    let no_ckpt = SealConfig { checkpoint_bytes: 1 << 30, ..rt_cfg() };
    let r = store.seal_pass(&no_ckpt).unwrap();
    assert!(r.streamed_bytes > 40 << 20 && r.checkpoints == 0, "{r:?}");
    let before = store.stats().unwrap();
    assert!(before.unindexed_bytes > 5 << 20, "pending records look unindexed: {before:?}");
    let c = store.compact(&CompactPolicy { min_garbage_fraction: 0.0, min_unindexed_bytes: 1, ..Default::default() }).unwrap();
    eprintln!("compaction during the stream: {c:?}");
    assert!(c.skipped.is_empty(), "{:?}", c.skipped);
    assert_eq!(c.segments_compacted, 0, "the only candidate segment holds the stream's records");
    // the stream publishes records compaction must not have touched
    let r = store.seal_pass(&seal_now()).unwrap();
    assert!(r.failed.is_empty() && sealed(&store, f), "{r:?}");
    assert!(read_all(&store, f) == data);
    assert_clean(&store);
    // with the stream published, the garbage goes
    let c = store.compact(&CompactPolicy { min_garbage_fraction: 0.0, min_unindexed_bytes: 1, ..Default::default() }).unwrap();
    assert!(c.segments_compacted >= 1 && c.skipped.is_empty(), "{c:?}");
    assert!(read_all(&store, f) == data);
    assert_clean(&store);
    fs::remove_dir_all(&base).unwrap();
}

/// Store-level write path (run manually: `cargo test --release --test realtime bench_write_path --
/// --ignored --nocapture`): 1 MiB sequential write_at to a hot file vs appends to the streaming
/// tail of a copy-on-write file (`CowAppend`), no sealer running.
#[test]
#[ignore]
fn bench_write_path_hot_vs_cow_tail() {
    let _s = serial();
    let base = tmpdir("bench-write");
    let block = text_like(1 << 20, 50);
    const N: u64 = 512;
    let gbps = |t: Duration| (N as f64 / 1024.0) * 1.073741824 / t.as_secs_f64();
    for round in 0..3 {
        let store = open_store(&base.join(format!("s{round}")), true);
        let (h, _) = store.create_file(ROOT_INO, b"hot", 0o644, true).unwrap();
        let t0 = Instant::now();
        for k in 0..N {
            store.write_at(h, k << 20, &block).unwrap();
        }
        let t_hot = t0.elapsed();
        // a copy-on-write file with a streaming tail: stream + checkpoint 32 MiB, then append
        let (c, _) = store.create_file(ROOT_INO, b"cow", 0o644, true).unwrap();
        for k in 0..40u64 {
            store.write_at(c, k << 20, &block).unwrap();
        }
        store.seal_pass(&rt_cfg()).unwrap();
        assert!(store.stat(c).unwrap().cow);
        let start = store.stat(c).unwrap().size;
        let t0 = Instant::now();
        for k in 0..N {
            store.write_at(c, start + (k << 20), &block).unwrap();
        }
        let t_cow = t0.elapsed();
        let l = store.layout(c).unwrap();
        assert_eq!(l.overlay.len(), 1, "appends extend one tail range: {:?}", l.overlay);
        eprintln!("round {round}: hot {:.2} GB/s, cow tail {:.2} GB/s ({:.0}%)", gbps(t_hot), gbps(t_cow), 100.0 * t_hot.as_secs_f64() / t_cow.as_secs_f64());
        drop(store);
        fs::remove_dir_all(base.join(format!("s{round}"))).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

/// Write throughput of one sequential writer (1 MiB pieces, like NFS WRITEs) with and without the
/// real-time sealer streaming the same file: `cargo test --release --test realtime
/// bench_writer_vs_streaming -- --ignored --nocapture`.
#[test]
#[ignore]
fn bench_writer_vs_streaming() {
    let _s = serial();
    let base = tmpdir("bench-stream");
    const N: u64 = 2048;
    // KRAKEN_BENCH_RANDOM=1: unique incompressible blocks (every chunk is new and appended Raw).
    let random = std::env::var("KRAKEN_BENCH_RANDOM").is_ok();
    let blocks: Vec<Vec<u8>> = (0..if random { N } else { 8 }).map(|k| if random { pseudo_random(1 << 20, 60 + k) } else { text_like(1 << 20, 60 + k) }).collect();
    for round in 0..2 {
        for streaming in [false, true] {
            let store = open_store(&base.join(format!("s{round}{streaming}")), true);
            if streaming {
                store.start_sealer(SealConfig::realtime());
            }
            let (f, _) = store.create_file(ROOT_INO, b"f", 0o644, true).unwrap();
            let t0 = Instant::now();
            for k in 0..N {
                store.write_at(f, k << 20, &blocks[(k % blocks.len() as u64) as usize]).unwrap();
            }
            store.fsync(f).unwrap();
            let t = t0.elapsed();
            store.notify_commit(f);
            let t_seal = if streaming { wait_sealed(&store, f, Duration::from_secs(60)) } else { Duration::ZERO };
            eprintln!("round {round} streaming={streaming}: write {:.2} GB/s ({:.2}s), sealed {:.2}s after", (N as f64) * 1.048576e-3 / t.as_secs_f64(), t.as_secs_f64(), t_seal.as_secs_f64());
            drop(store);
            fs::remove_dir_all(base.join(format!("s{round}{streaming}"))).unwrap();
        }
    }
    fs::remove_dir_all(&base).unwrap();
}
