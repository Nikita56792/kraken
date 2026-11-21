use kraken_core::codec::Codec;
use kraken_core::profile::Profile;
use kraken_core::store::Store;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-test-{name}-{}", std::process::id()));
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

/// Tree with the cases that matter: duplicates (whole files and shifted content), tiny inline
/// files, empty files, incompressible data, symlinks, hard links, nested dirs.
fn build_tree(root: &Path) {
    fs::create_dir_all(root.join("a/b/c")).unwrap();
    let big = text_like(3_000_000, 1);
    fs::write(root.join("a/big.txt"), &big).unwrap();
    fs::write(root.join("a/b/big-copy.txt"), &big).unwrap();
    let mut shifted = b"INSERTED PREFIX".to_vec();
    shifted.extend_from_slice(&big);
    fs::write(root.join("a/b/c/big-shifted.txt"), &shifted).unwrap();
    fs::write(root.join("noise.bin"), pseudo_random(1_500_000, 7)).unwrap();
    // incompressible content repeated inside one file: the same raw chunk at several offsets
    let block = pseudo_random(700_000, 11);
    let mut rep = block.clone();
    rep.extend_from_slice(&pseudo_random(90_000, 12));
    rep.extend_from_slice(&block);
    rep.extend_from_slice(&block);
    fs::write(root.join("a/repeated-noise.bin"), &rep).unwrap();
    fs::write(root.join("tiny.json"), b"{\"hello\": \"world\"}").unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    fs::write(root.join("a/b/exact4096"), text_like(4096, 3)).unwrap();
    fs::write(root.join("a/b/c/4097"), text_like(4097, 4)).unwrap();
    std::os::unix::fs::symlink("a/big.txt", root.join("link-to-big")).unwrap();
    fs::hard_link(root.join("noise.bin"), root.join("a/noise-hardlink.bin")).unwrap();
}

fn all_files(root: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(root).unwrap() {
        let p = e.unwrap().path();
        let md = fs::symlink_metadata(&p).unwrap();
        if md.is_dir() {
            all_files(&p, out);
        } else if md.is_file() {
            out.push(p);
        }
    }
}

fn open_store(dir: &Path, create: bool) -> Store {
    open_store_parity(dir, create, 1)
}

/// `parity`: Reed–Solomon stripes per group (0 = no sidecars, so damage stays unrepairable).
fn open_store_parity(dir: &Path, create: bool, parity: u32) -> Store {
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(3);
    s.cache_bytes = 64 << 20;
    s.threads = 4;
    s.parity = parity;
    if create { Store::create(dir, s).unwrap() } else { Store::open(dir, s).unwrap() }
}

#[test]
fn import_roundtrip_dedup_and_positional_reads() {
    let base = tmpdir("roundtrip");
    let src = base.join("src");
    build_tree(&src);
    let store = open_store(&base.join("store"), true);
    let stats = store.import_tree(&src, "tree", |_| {}).unwrap();
    assert!(stats.skipped.is_empty(), "{:?}", stats.skipped);
    // big.txt, its copy and the shifted copy must share almost all chunks
    assert!(stats.unique_raw_bytes < 3_000_000 + 1_500_000 + 790_000 + 400_000, "dedup ineffective: {}", stats.unique_raw_bytes);

    // Reopen from disk to make sure everything needed was committed.
    drop(store);
    let store = open_store(&base.join("store"), false);
    let mut files = vec![];
    all_files(&src, &mut files);
    for p in &files {
        let rel = p.strip_prefix(&src).unwrap().to_string_lossy().into_owned();
        let ino = store.lookup(&format!("/tree/{rel}")).unwrap().unwrap_or_else(|| panic!("missing {rel}"));
        let orig = fs::read(p).unwrap();
        assert_eq!(store.read_file(ino).unwrap(), orig, "read_file {rel}");
        // positional reads straddling chunk boundaries, tails and EOF
        for &(off, len) in &[(0usize, 1usize), (1, 70_000), (65_535, 3), (orig.len().saturating_sub(5), 100), (orig.len(), 10)] {
            let mut buf = vec![0u8; len];
            let n = store.read_at(ino, off as u64, &mut buf).unwrap();
            let expect = &orig[off.min(orig.len())..(off + len).min(orig.len())];
            assert_eq!(&buf[..n], expect, "read_at {rel} off {off} len {len}");
        }
        // sequential 1 MiB and 8 MiB reads (readahead; batched raw direct reads)
        for bs in [8usize << 20, 300_000] {
            let mut got = vec![];
            let mut buf = vec![0u8; bs];
            loop {
                let n = store.read_at(ino, got.len() as u64, &mut buf).unwrap();
                if n == 0 { break; }
                got.extend_from_slice(&buf[..n]);
            }
            assert_eq!(got, orig, "sequential read_at {rel} bs {bs}");
        }
        let mut got = vec![];
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = store.read_at(ino, got.len() as u64, &mut buf).unwrap();
            if n == 0 { break; }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, orig, "sequential read_at {rel}");
    }
    let link = store.lookup("/tree/link-to-big").unwrap().unwrap();
    assert_eq!(store.readlink(link).unwrap(), b"a/big.txt");
    let h1 = store.lookup("/tree/noise.bin").unwrap().unwrap();
    let h2 = store.lookup("/tree/a/noise-hardlink.bin").unwrap().unwrap();
    assert_eq!(h1, h2, "hard links must share an inode");
    assert_eq!(store.stat(h1).unwrap().nlink, 2);

    let (_, _, errors) = store.scrub().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(store.import_tree(&src, "tree", |_| {}).is_err(), "re-import over existing name must fail");
    fs::remove_dir_all(&base).unwrap();
}

/// Without parity sidecars (parity = 0) damage can only be detected. The repair paths are
/// covered by tests/parity.rs.
#[test]
fn on_disk_corruption_is_detected_never_returned() {
    let base = tmpdir("corrupt");
    let src = base.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("data.txt"), text_like(2_000_000, 9)).unwrap();
    let store = open_store_parity(&base.join("store"), true, 0);
    store.import_tree(&src, "d", |_| {}).unwrap();
    drop(store);

    // Flip one byte in the middle of the first segment's payload area.
    let seg = fs::read_dir(base.join("store/segments")).unwrap().next().unwrap().unwrap().path();
    let mut f = fs::OpenOptions::new().read(true).write(true).open(&seg).unwrap();
    let len = f.metadata().unwrap().len();
    f.seek(SeekFrom::Start(len / 2)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(len / 2)).unwrap();
    f.write_all(&[b[0] ^ 0x40]).unwrap();
    drop(f);

    let store = open_store_parity(&base.join("store"), false, 0);
    let ino = store.lookup("/d/data.txt").unwrap().unwrap();
    assert!(store.read_file(ino).is_err(), "corrupted data must not be returned");
    let (_, _, errors) = store.scrub().unwrap();
    assert_eq!(errors.len(), 1, "scrub must pinpoint exactly the damaged chunk: {errors:?}");
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn chunk_index_can_be_rebuilt_from_segments() {
    let base = tmpdir("rebuild");
    let src = base.join("src");
    build_tree(&src);
    let store = open_store(&base.join("store"), true);
    store.import_tree(&src, "t", |_| {}).unwrap();
    let snap = store.snapshot_metadata().unwrap();
    assert!(snap.exists());
    // Simulate metadata damage: wipe the chunk table entirely (redb holds an exclusive
    // lock, so the store must be closed first).
    let (n_before, _, _) = store.scrub().unwrap();
    drop(store);
    let db = redb::Database::open(base.join("store/kraken.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    tx.open_table(kraken_core::meta::CHUNKS).unwrap().retain(|_, _| false).unwrap();
    tx.commit().unwrap();
    drop(db);
    let store = open_store(&base.join("store"), false);
    let ino = store.lookup("/t/a/big.txt").unwrap().unwrap();
    assert!(store.read_file(ino).is_err(), "reads must fail while the index is missing");
    let (n, referenced, rejected) = store.rebuild_chunk_index().unwrap();
    assert_eq!((n, rejected), (n_before, 0));
    assert_eq!(referenced, n_before);
    assert_eq!(store.read_file(ino).unwrap(), fs::read(src.join("a/big.txt")).unwrap());
    let (_, _, errors) = store.scrub().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    fs::remove_dir_all(&base).unwrap();
}

/// Prepares real-data stores for the compaction measurement (run manually):
///   KRAKEN_BENCH_DIR=<scratch> cargo test --release --test engine prepare_office_gc_stores -- --ignored --nocapture
/// copies/: Word imported 3x, two copies removed. apps/: Word + Excel + PowerPoint, Excel and
/// PowerPoint removed. word/: Word only (the size compaction should approach).
#[test]
#[ignore]
fn prepare_office_gc_stores() {
    let dir = PathBuf::from(std::env::var("KRAKEN_BENCH_DIR").expect("KRAKEN_BENCH_DIR"));
    let apps = ["/Applications/Microsoft Word.app", "/Applications/Microsoft Excel.app", "/Applications/Microsoft PowerPoint.app"];
    let settings = || Profile::Balanced.settings();
    let show = |label: &str, st: &Store| {
        let s = st.stats().unwrap();
        eprintln!("{label}: files {} logical {:.3} GB | segments {:.3} GB, unique chunks {}, garbage {} chunks {:.3} GB, unindexed {:.3} GB",
            s.files, s.logical_bytes as f64 / 1e9, s.segment_bytes as f64 / 1e9, s.unique_chunks, s.garbage_chunks, s.garbage_bytes as f64 / 1e9, s.unindexed_bytes as f64 / 1e9);
    };
    fn remove_tree(st: &Store, parent: u64, name: &[u8]) {
        let ino = st.lookup_child(parent, name).unwrap().unwrap();
        if st.stat(ino).unwrap().kind == kraken_core::meta::Kind::Dir {
            for (child, _) in st.read_dir(ino).unwrap() {
                remove_tree(st, ino, &child);
            }
        }
        st.remove(parent, name).unwrap();
    }
    let import = |st: &Store, src: &str, name: &str| {
        let t0 = std::time::Instant::now();
        let r = st.import_tree(Path::new(src), name, |_| {}).unwrap();
        eprintln!("  import {src} as /{name}: {:.3} GB in {:.1}s, {} new chunks, skipped {}", r.logical_bytes as f64 / 1e9, t0.elapsed().as_secs_f64(), r.chunks_new, r.skipped.len());
    };
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    {
        let st = Store::create(&dir.join("copies"), settings()).unwrap();
        for n in ["w1", "w2", "w3"] { import(&st, apps[0], n); }
        show("copies: 3x Word", &st);
        remove_tree(&st, kraken_core::meta::ROOT_INO, b"w2");
        remove_tree(&st, kraken_core::meta::ROOT_INO, b"w3");
        show("copies: after removing 2 copies", &st);
    }
    {
        let st = Store::create(&dir.join("apps"), settings()).unwrap();
        for (a, n) in apps.iter().zip(["word", "excel", "powerpoint"]) { import(&st, a, n); }
        show("apps: Word + Excel + PowerPoint", &st);
        remove_tree(&st, kraken_core::meta::ROOT_INO, b"excel");
        remove_tree(&st, kraken_core::meta::ROOT_INO, b"powerpoint");
        show("apps: after removing Excel and PowerPoint", &st);
    }
    {
        let st = Store::create(&dir.join("word"), settings()).unwrap();
        import(&st, apps[0], "word");
        show("word: Word only", &st);
    }
}

/// Class dictionaries end to end through the CLI (a separate process per step: the dictionary
/// registry is process-wide, and this test binary's stores must not see them).
#[test]
fn dictionaries_are_used_and_required() {
    let base = tmpdir("dicts");
    let tree = base.join("tree");
    fs::create_dir_all(tree.join("cfg")).unwrap();
    for i in 0..1500u64 {
        let r = pseudo_random(64, i);
        let body = format!(
            "{{\n  \"id\": {i},\n  \"name\": \"component-{}\",\n  \"enabled\": {},\n  \"version\": \"{}.{}.{}\",\n  \"dependencies\": [\"core\", \"ui-{}\", \"net\"],\n  \"settings\": {{\"timeout_ms\": {}, \"retries\": {}, \"mode\": \"{}\"}}\n}}\n",
            r[0], r[1] % 2 == 0, r[2] % 9, r[3] % 20, r[4], r[5] % 7, r[6] as u32 * 10, r[7] % 5, ["fast", "safe", "eco"][r[8] as usize % 3]
        );
        fs::write(tree.join("cfg").join(format!("c{i}.json")), body.repeat(1 + (i % 3) as usize)).unwrap();
    }
    let exe = env!("CARGO_BIN_EXE_kraken");
    let run = |args: &[&str]| -> (bool, String) {
        let o = std::process::Command::new(exe).args(args).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    let (with, plain) = (base.join("with"), base.join("plain"));
    let (w, t, p) = (with.to_str().unwrap(), tree.to_str().unwrap(), plain.to_str().unwrap());
    assert!(run(&["init", w]).0 && run(&["init", p]).0);
    let (ok, out) = run(&["train-dicts", w, t]);
    assert!(ok, "{out}");
    assert!(fs::read_dir(with.join("dicts")).unwrap().count() >= 1, "{out}");
    let (ok, out) = run(&["import", w, t, "--name", "t"]);
    assert!(ok, "{out}");
    assert!(run(&["import", p, t, "--name", "t"]).0);
    let (ok, out) = run(&["fsck", w]);
    assert!(ok, "{out}");
    let (ok, out) = run(&["check", w, t, "--name", "t"]);
    assert!(ok && out.contains(" 0 mismatches"), "{out}");
    let stored = |dir: &Path| fs::metadata(dir.join("kraken.redb")).unwrap().len();
    let _ = stored;
    let meta = |s: &str| {
        let (_, out) = run(&["stats", s]);
        out.lines().find(|l| l.contains("table inline")).map(|l| l.to_string()).unwrap_or_default()
    };
    eprintln!("with dictionaries: {}\nwithout:           {}", meta(w), meta(p));
    // inline rows got smaller with dictionaries
    let inline_mb = |line: String| -> f64 { line.split("entries").nth(1).unwrap().split("MB").next().unwrap().trim().parse().unwrap() };
    assert!(inline_mb(meta(w)) < inline_mb(meta(p)), "dictionaries must shrink small files");
    // the dictionaries are required: without them fsck fails and reads fail (never garbage)
    fs::rename(with.join("dicts"), base.join("dicts-away")).unwrap();
    let (ok, out) = run(&["fsck", w, "--no-scrub"]);
    assert!(!ok && out.contains("dictionary"), "fsck must report the missing dictionaries: {out}");
    let (ok, out) = run(&["cat", w, "/t/cfg/c7.json"]);
    assert!(!ok && out.contains("dictionary"), "a read must fail loudly: {out}");
    fs::rename(base.join("dicts-away"), with.join("dicts")).unwrap();
    let (ok, out) = run(&["check", w, t, "--name", "t"]);
    assert!(ok && out.contains(" 0 mismatches"), "{out}");
    fs::remove_dir_all(&base).unwrap();
}
