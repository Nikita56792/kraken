//! Idle-time deep recompression (`StoreInner::recompress`): byte-identical round trips over every
//! codec path, idempotence and the persistent cursor, dedup refcounts, interplay with compaction
//! and a concurrent sealer / writer, and crash safety (the CLI killed with SIGKILL at every stage).

use kraken_core::codec::Codec;
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{CompactPolicy, RecompressPolicy, RecompressReport, SealConfig, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Tests that spawn children / F_FULLFSYNC a lot never overlap.
static DISK_HEAVY: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn heavy() -> std::sync::MutexGuard<'static, ()> {
    DISK_HEAVY.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-recomp-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
    fn below(&mut self, n: u64) -> u64 { self.next() % n.max(1) }
}

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    (0..len).map(|_| r.next() as u8).collect()
}

/// Source-code-like text with a vocabulary large enough that zstd-9 beats zstd-1 clearly.
fn text_like(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let words: Vec<Vec<u8>> = (0..2000).map(|i| format!("ident_{}_{} ", i * 7919 % 10007, ["fn", "let", "match", "impl", "return"][i % 5]).into_bytes()).collect();
    let mut out = Vec::with_capacity(len + 64);
    while out.len() < len {
        let w = &words[(r.below(2000) * r.below(2000) / 2000) as usize];
        out.extend_from_slice(w);
        if r.below(12) == 0 { out.extend_from_slice(b";\n    "); }
    }
    out.truncate(len);
    out
}

/// FASTA-like: 60-column lines, soft-masked lower-case stretches, N gaps (nucleotide codec).
fn dna_like(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let mut seq = Vec::with_capacity(len);
    let mut lower = false;
    while seq.len() < len * 60 / 61 {
        match r.below(2000) {
            0 => seq.extend(std::iter::repeat_n(b'N', 500 + r.below(3000) as usize)),
            1..=8 => lower = !lower,
            _ => { let b = b"ACGT"[r.below(4) as usize]; seq.push(if lower { b.to_ascii_lowercase() } else { b }); }
        }
    }
    let mut out = b">chrT synthetic\n".to_vec();
    for line in seq.chunks(60) {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.truncate(len);
    out
}

/// fp32 samples of a smooth signal (byte-plane codec).
fn floats_like(n: usize) -> Vec<u8> {
    (0..n).flat_map(|i| ((i as f32 * 0.001).sin() * 1000.0 + (i % 7) as f32 * 0.01).to_le_bytes()).collect()
}

fn build_tree(root: &Path) {
    fs::create_dir_all(root.join("keep/sub")).unwrap();
    fs::create_dir_all(root.join("gone")).unwrap();
    let text = text_like(6_000_000, 1);
    fs::write(root.join("keep/code.rs"), &text).unwrap();
    fs::write(root.join("keep/sub/code-copy.rs"), &text).unwrap(); // dedup: refcount 2
    fs::write(root.join("keep/genome.fa"), dna_like(4_000_000, 2)).unwrap();
    fs::write(root.join("keep/tensor.f32"), floats_like(800_000)).unwrap();
    fs::write(root.join("keep/noise.bin"), pseudo_random(1_500_000, 3)).unwrap(); // Raw records
    for i in 0..40 {
        fs::write(root.join(format!("keep/sub/small{i}.json")), format!("{{\"id\": {i}, \"name\": \"item {i}\", \"tags\": [\"a\", \"b\"]}}\n").repeat(50 + i)).unwrap();
    }
    // shares its first half with keep/code.rs; deleted in the compaction tests
    let mut half = text[..3_000_000].to_vec();
    half.extend_from_slice(&text_like(3_000_000, 4));
    fs::write(root.join("gone/half-shared.rs"), &half).unwrap();
    fs::write(root.join("gone/other.rs"), text_like(4_000_000, 5)).unwrap();
}

fn open_store(dir: &Path, create: bool) -> Store {
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(1);
    s.cache_bytes = 64 << 20;
    s.threads = 4;
    if create { Store::create(dir, s).unwrap() } else { Store::open(dir, s).unwrap() }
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

fn contents(st: &Store) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = st.walk_files().unwrap().into_iter().map(|(p, ino, _)| (p, read_all(st, ino))).collect();
    v.sort();
    v
}

fn assert_clean(st: &Store) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "fsck (incl. refcounts): {problems:?}");
    let (_, _, errors) = st.scrub().unwrap();
    assert!(errors.is_empty(), "scrub: {errors:?}");
}

fn segment_files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir.join("segments")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

/// Small budget so that the (single, tiny) test segment is rotated and processed.
fn policy(level: i8) -> RecompressPolicy {
    RecompressPolicy { target_level: level, max_bytes: 1 << 20, ..Default::default() }
}

/// Calls `recompress` until the cursor reaches the open segment; sums the reports.
fn recompress_all(st: &Store, p: &RecompressPolicy) -> RecompressReport {
    let mut total = RecompressReport::default();
    for _ in 0..50 {
        let r = st.recompress(p).unwrap();
        assert!(r.skipped.is_empty(), "{:?}", r.skipped);
        total.chunks_examined += r.chunks_examined;
        total.chunks_recompressed += r.chunks_recompressed;
        total.bytes_before += r.bytes_before;
        total.bytes_after += r.bytes_after;
        total.segments_retired += r.segments_retired;
        total.segments_examined += r.segments_examined;
        if r.done {
            total.done = true;
            return total;
        }
    }
    panic!("recompression did not converge: {total:?}");
}

#[test]
fn recompress_round_trips_every_codec_path_and_is_idempotent() {
    let _h = heavy();
    let base = tmpdir("roundtrip");
    let src = base.join("src");
    build_tree(&src);
    let dir = base.join("store");
    let store = open_store(&dir, true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let expect = contents(&store);
    let s0 = store.stats().unwrap();
    let segs0 = segment_files(&dir);

    let dry = recompress_all(&store, &RecompressPolicy { dry_run: true, ..policy(9) });
    assert!(dry.chunks_recompressed > 0 && dry.bytes_after < dry.bytes_before, "{dry:?}");
    assert_eq!(segment_files(&dir), segs0, "a dry run changes nothing");
    assert_eq!(store.stats().unwrap().segment_bytes, s0.segment_bytes);

    let r = recompress_all(&store, &policy(9));
    eprintln!("level 9: {r:?}");
    assert!(r.segments_retired >= 1 && r.chunks_recompressed > 0, "{r:?}");
    assert_eq!(r.chunks_recompressed, dry.chunks_recompressed, "the dry run predicts the real pass");
    let s1 = store.stats().unwrap();
    eprintln!("segments {} → {} bytes; stored chunks {} → {}", s0.segment_bytes, s1.segment_bytes, s0.stored_chunk_bytes, s1.stored_chunk_bytes);
    assert!(s1.stored_chunk_bytes < s0.stored_chunk_bytes - s0.stored_chunk_bytes / 50, "≥ 2 % smaller: {s0:?} → {s1:?}");
    assert_eq!(s1.unique_chunks, s0.unique_chunks, "same chunks, same dedup");
    assert_eq!((s1.garbage_chunks, s1.unindexed_bytes), (0, 0), "{s1:?}");
    assert!(contents(&store) == expect, "content differs after recompression");
    assert_clean(&store);

    // idempotent: a second pass (after reopening: the cursor is persistent) re-encodes nothing
    drop(store);
    let store = open_store(&dir, false);
    let r2 = recompress_all(&store, &policy(9));
    assert_eq!((r2.chunks_recompressed, r2.segments_retired), (0, 0), "{r2:?}");
    assert_eq!(store.stats().unwrap().segment_bytes, s1.segment_bytes);
    // a higher target level restarts the cursor and lifts the level-9 records again (min_saving
    // 0: level 15 gains < 3 % over 9 on this data, which would leave the segment alone)
    let r3 = recompress_all(&store, &RecompressPolicy { min_saving: 0.0, ..policy(15) });
    assert!(r3.chunks_recompressed > 0, "{r3:?}");
    assert!(contents(&store) == expect);
    assert_clean(&store);
    drop(store);
    let store = open_store(&dir, false);
    assert!(contents(&store) == expect, "content after reopen");
    assert_clean(&store);
    drop(store);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn recompress_drops_garbage_and_interplays_with_compaction_sealer_and_writer() {
    let _h = heavy();
    let base = tmpdir("interplay");
    let src = base.join("src");
    build_tree(&src);
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let t = store.lookup("/t").unwrap().unwrap();
    let gone = store.lookup_child(t, b"gone").unwrap().unwrap();
    for (name, _) in store.read_dir(gone).unwrap() {
        store.remove(gone, &name).unwrap();
    }
    store.remove(t, b"gone").unwrap();
    let expect = contents(&store);
    let gone_text = fs::read(src.join("gone/other.rs")).unwrap();
    let s0 = store.stats().unwrap();
    assert!(s0.garbage_chunks > 0, "{s0:?}");

    // recompression while a sealer resurrects deleted content (dedup against garbage rows),
    // a writer creates new files and readers verify everything
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (r, resurrected, written) = std::thread::scope(|s| {
        let st = &store;
        let stop = &stop;
        let expect = &expect;
        let readers: Vec<_> = (0..2).map(|_| s.spawn(move || {
            let mut rounds = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) || rounds < 2 {
                for (p, data) in expect.iter() {
                    let ino = st.lookup(p).unwrap().unwrap();
                    assert!(read_all(st, ino) == *data, "reader saw wrong content of {p}");
                }
                rounds += 1;
            }
        })).collect();
        let gone_text = &gone_text;
        let sealer = s.spawn(move || {
            let (f, _) = st.create_file(ROOT_INO, b"resurrected.rs", 0o644, true).unwrap();
            st.write_at(f, 0, gone_text).unwrap();
            let mut passes = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) || passes < 2 {
                st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..Default::default() }).unwrap();
                passes += 1;
            }
            f
        });
        let writer = s.spawn(move || {
            let mut files = vec![];
            let mut k = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) || k < 3 {
                let data = text_like(300_000, 100 + k);
                let (f, _) = st.create_file(ROOT_INO, format!("new{k}.rs").as_bytes(), 0o644, true).unwrap();
                st.write_at(f, 0, &data).unwrap();
                files.push((f, data));
                k += 1;
            }
            files
        });
        std::thread::sleep(Duration::from_millis(20));
        let r = recompress_all(st, &policy(9));
        std::thread::sleep(Duration::from_millis(20));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for h in readers { h.join().unwrap(); }
        (r, sealer.join().unwrap(), writer.join().unwrap())
    });
    eprintln!("{r:?}");
    assert!(r.segments_retired >= 1 && r.chunks_recompressed > 0, "{r:?}");
    assert_eq!(read_all(&store, resurrected), gone_text);
    for (f, data) in &written { assert!(read_all(&store, *f) == *data); }
    for (p, data) in &expect {
        assert!(read_all(&store, store.lookup(p).unwrap().unwrap()) == *data, "{p}");
    }
    assert_clean(&store);

    // compaction afterwards finds nothing of the rewritten segment to do, and both together
    // leave no garbage of the original data
    store.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..Default::default() }).unwrap();
    let c = store.compact(&CompactPolicy { min_garbage_fraction: 0.0, min_unindexed_bytes: 1, ..Default::default() }).unwrap();
    assert!(c.skipped.is_empty(), "{:?}", c.skipped);
    let r2 = recompress_all(&store, &policy(9));
    eprintln!("after compaction: {c:?}\n{r2:?}");
    let s2 = store.stats().unwrap();
    assert_eq!(s2.unindexed_bytes, 0, "{s2:?}");
    assert_eq!(read_all(&store, resurrected), gone_text);
    for (p, data) in &expect {
        assert!(read_all(&store, store.lookup(p).unwrap().unwrap()) == *data, "{p}");
    }
    assert_clean(&store);
    drop(store);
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
fn recompression_killed_at_any_stage_leaves_a_consistent_store() {
    let _h = heavy();
    use std::io::{BufRead, BufReader};
    let base = tmpdir("kill");
    let src = base.join("src");
    build_tree(&src);
    let master = base.join("master");
    {
        let store = open_store(&master, true);
        store.import_tree(&src, "t", |_| {}).unwrap();
        // some garbage too, so that the commit also drops rows
        let t = store.lookup("/t").unwrap().unwrap();
        let gone = store.lookup_child(t, b"gone").unwrap().unwrap();
        store.remove(gone, b"other.rs").unwrap();
    }
    let expect = { let st = open_store(&master, false); contents(&st) };
    let master_segments = segment_files(&master);
    let master_stats = { let st = open_store(&master, false); st.stats().unwrap() };
    let exe = env!("CARGO_BIN_EXE_kraken");
    let stages = ["prepared", "copying", "copied", "synced", "committed", "old segment deleted"];
    let mut cases: Vec<(String, Option<&str>, u64)> = stages.iter().map(|s| (format!("stage {s}"), Some(*s), 0)).collect();
    for ms in [15u64, 40, 80] {
        cases.push((format!("kill after {ms} ms"), None, ms));
    }
    for (label, stage, delay) in cases {
        let dir = base.join("case");
        let _ = fs::remove_dir_all(&dir);
        copy_dir(&master, &dir);
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["--threads", "2", "--cache-mb", "16", "recompress", dir.to_str().unwrap(), "--max-gb", "0.001"]);
        if stage.is_some() {
            cmd.args(["--stage-pause-ms", "250"]);
        }
        let mut child = cmd.stderr(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        if let Some(stage) = stage {
            let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
            loop {
                let line = lines.next().expect("recompression ended before the stage").unwrap();
                if line.strip_prefix("kraken-recompress-stage: ").is_some_and(|l| l.starts_with(stage)) {
                    break;
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(delay));
        }
        child.kill().unwrap(); // SIGKILL
        let status = child.wait().unwrap();
        let st = open_store(&dir, false);
        assert_clean(&st);
        assert!(contents(&st) == expect, "{label} ({status}): content differs after the kill");
        let s = st.stats().unwrap();
        let old_present = master_segments.iter().all(|n| dir.join("segments").join(n).exists());
        eprintln!("{label} ({status}): segments {} garbage {} unindexed {} old present {old_present}", s.segment_bytes, s.garbage_bytes, s.unindexed_bytes);
        match stage {
            Some("prepared" | "copying" | "copied" | "synced") => {
                assert!(old_present && s.garbage_bytes == master_stats.garbage_bytes && s.stored_chunk_bytes == master_stats.stored_chunk_bytes,
                    "{label}: before the commit nothing may change: {s:?}");
            }
            Some("committed" | "old segment deleted") => {
                assert!(!old_present, "{label}: the retired segment must be gone after reopen");
                assert!(s.stored_chunk_bytes < master_stats.stored_chunk_bytes, "{label}: {s:?}");
                assert_eq!(s.garbage_chunks, 0, "{label}: {s:?}");
            }
            _ => {}
        }
        // a new pass finishes the job; compaction reclaims what the killed pass appended
        let r = recompress_all(&st, &policy(9));
        let c = st.compact(&CompactPolicy { min_garbage_fraction: 0.0, min_unindexed_bytes: 1, ..Default::default() }).unwrap();
        assert!(c.skipped.is_empty(), "{label}: {:?}", c.skipped);
        let s2 = st.stats().unwrap();
        assert!(s2.stored_chunk_bytes < master_stats.stored_chunk_bytes, "{label}: {r:?} {s2:?}");
        assert_eq!(s2.unindexed_bytes, 0, "{label}: {s2:?}");
        assert!(contents(&st) == expect, "{label}: content after the second pass");
        assert_clean(&st);
        drop(st);
    }
    fs::remove_dir_all(&base).unwrap();
}
