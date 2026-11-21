//! Reed–Solomon parity sidecars: damage injected with pwrite / `dd` into a scratch store, then
//! repaired on read (in memory) and by `scrub --repair` (in place), or reported cleanly when it
//! is beyond repair. Every repair must reproduce the BLAKE3 chunk id; a stale sidecar must be
//! ignored; healthy stores must not be touched.

use kraken_core::codec::Codec;
use kraken_core::profile::Profile;
use kraken_core::store::parity::{self, DEFAULT_STRIPE};
use kraken_core::store::{CompactPolicy, Store};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const STRIPE: u64 = DEFAULT_STRIPE as u64;

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-parity-{name}-{}", std::process::id()));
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

fn settings(parity: u32, codec: Codec) -> kraken_core::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.codec = codec;
    s.cache_bytes = 64 << 20;
    s.threads = 4;
    s.parity = parity;
    s
}

fn create(dir: &Path, parity: u32, codec: Codec) -> Store {
    Store::create(dir, settings(parity, codec)).unwrap()
}

fn open(dir: &Path) -> Store {
    Store::open(dir, settings(1, Codec::Zstd(3))).unwrap()
}

/// A tree of a few MB: compressible text (zstd records), incompressible noise (raw records
/// served by the direct read path), and a shared chunk.
fn build_tree(root: &Path) {
    fs::create_dir_all(root.join("d")).unwrap();
    fs::write(root.join("text.txt"), text_like(3_000_000, 1)).unwrap();
    fs::write(root.join("noise.bin"), pseudo_random(2_000_000, 7)).unwrap();
    let mut shared = text_like(500_000, 3);
    shared.extend_from_slice(&pseudo_random(300_000, 4));
    fs::write(root.join("d/shared-a.dat"), &shared).unwrap();
    let mut b = b"prefix".to_vec();
    b.extend_from_slice(&shared);
    fs::write(root.join("d/shared-b.dat"), &b).unwrap();
}

fn segments(store: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(store.join("segments")).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "krs")).collect();
    v.sort();
    v
}

fn parity_files(store: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(store.join("parity")).map(|rd| rd.map(|e| e.unwrap().path()).collect()).unwrap_or_default();
    v.sort();
    v
}

/// (size, mtime, blake3) of every file under segments/ and parity/.
fn fingerprint(store: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime, [u8; 32])> {
    let mut out = BTreeMap::new();
    for p in segments(store).into_iter().chain(parity_files(store)) {
        let md = fs::metadata(&p).unwrap();
        out.insert(p.clone(), (md.len(), md.modified().unwrap(), *blake3::hash(&fs::read(&p).unwrap()).as_bytes()));
    }
    out
}

fn flip_byte(path: &Path, off: u64) {
    let f = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, off).unwrap();
    f.write_all_at(&[b[0] ^ 0x5a], off).unwrap();
}

fn smash(path: &Path, off: u64, len: u64) {
    let f = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    let file_len = f.metadata().unwrap().len();
    let n = (file_len.saturating_sub(off)).min(len) as usize;
    f.write_all_at(&pseudo_random(n, off ^ 0xdead_beef), off).unwrap();
}

/// Byte equality without dumping megabytes into the panic message.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && blake3::hash(a) == blake3::hash(b)
}

fn read_all(st: &Store, path: &str) -> Vec<u8> {
    st.read_file(st.lookup(path).unwrap().unwrap()).unwrap()
}

/// Reads through `read_at` in 1 MiB steps (the readahead / batched / raw-direct paths).
fn read_at_all(st: &Store, path: &str) -> anyhow::Result<Vec<u8>> {
    let ino = st.lookup(path).unwrap().unwrap();
    let size = st.stat(ino).unwrap().size;
    let mut out = vec![0u8; size as usize];
    let mut off = 0usize;
    while off < out.len() {
        let end = (off + (1 << 20)).min(out.len());
        let n = st.read_at(ino, off as u64, &mut out[off..end])?;
        assert!(n > 0);
        off += n;
    }
    Ok(out)
}

/// Imports the tree, closes the store (which seals the open segment and writes its sidecar),
/// and returns the pristine bytes of every segment.
fn prepare(base: &Path, parity: u32) -> (PathBuf, BTreeMap<PathBuf, Vec<u8>>) {
    let src = base.join("src");
    build_tree(&src);
    let store = base.join("store");
    let st = create(&store, parity, Codec::Zstd(3));
    st.import_tree(&src, "t", |_| {}).unwrap();
    drop(st);
    let pristine = segments(&store).into_iter().map(|p| (p.clone(), fs::read(&p).unwrap())).collect();
    (store, pristine)
}

#[test]
fn one_byte_flip_repaired_on_read_and_by_scrub() {
    let base = tmpdir("flip");
    let (store, pristine) = prepare(&base, 1);
    let segs = segments(&store);
    assert_eq!(segs.len(), 1, "small tree → one segment: {segs:?}");
    let seg = &segs[0];
    let st = open(&store);
    let status = st.parity_status().unwrap();
    assert_eq!((status.segments, status.covered, status.missing.len(), status.stale.len()), (1, 1, 0, 0), "{status:?}");
    // One group (43 stripes): one 64 KiB parity stripe + 8 B per stripe + 64 B header.
    let n_stripes = status.segment_bytes.div_ceil(STRIPE);
    assert_eq!(status.parity_bytes, 64 + 8 * n_stripes + 8 + STRIPE, "{status:?}");
    drop(st);

    let src = base.join("src");
    let originals: Vec<(&str, Vec<u8>)> = vec![
        ("/t/text.txt", fs::read(src.join("text.txt")).unwrap()),
        ("/t/noise.bin", fs::read(src.join("noise.bin")).unwrap()),
        ("/t/d/shared-a.dat", fs::read(src.join("d/shared-a.dat")).unwrap()),
        ("/t/d/shared-b.dat", fs::read(src.join("d/shared-b.dat")).unwrap()),
    ];
    let len = fs::metadata(seg).unwrap().len();
    let st = open(&store);
    // One flipped byte at a time (the 2.7 MB segment is a single parity group, P = 1): in zstd
    // records and in raw ones, so both read paths see damage.
    for off in [len / 3, len / 2, len - 100, 5000] {
        flip_byte(seg, off);
        assert!(!same(&fs::read(seg).unwrap(), &pristine[seg]));
        // A plain scrub reports the damage (never hides it behind the repair path).
        let (_, _, errors) = st.scrub().unwrap();
        assert_eq!(errors.len(), 1, "scrub must see exactly the damaged chunk: {errors:?}");
        assert!(errors[0].contains("checksum mismatch"), "{errors:?}");
        // User reads succeed through the in-memory repair, on every read path.
        for (path, orig) in &originals {
            assert!(same(&read_all(&st, path), orig), "read_file {path} after flip at {off}");
            assert!(same(&read_at_all(&st, path).unwrap(), orig), "read_at {path} after flip at {off}");
        }
        // The media is still damaged (reads never write).
        assert!(!same(&fs::read(seg).unwrap(), &pristine[seg]));
        // scrub --repair heals it and the result is byte-identical to the pristine segment.
        let r = st.scrub_repair(true).unwrap();
        assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes, r.media.unrepairable_stripes), (1, 1, 0), "{:?}", r.media);
        assert!(r.media.records_verified >= 1);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert!(r.lost.is_empty());
        assert!(same(&fs::read(seg).unwrap(), &pristine[seg]), "repaired segment must equal the pristine one");
        let (_, _, errors) = st.scrub().unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }
    // Nothing more to do: another repair pass changes nothing.
    let before = fingerprint(&store);
    let r = st.scrub_repair(true).unwrap();
    assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes), (0, 0));
    assert_eq!(fingerprint(&store), before);
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn whole_stripe_smashed_is_repaired() {
    let base = tmpdir("stripe");
    let (store, pristine) = prepare(&base, 1);
    let seg = &segments(&store)[0];
    let len = fs::metadata(seg).unwrap().len();
    assert!(len > 4 * STRIPE, "need a few stripes: {len}");
    let st = open(&store);
    let orig_text = fs::read(base.join("src/text.txt")).unwrap();
    let orig_noise = fs::read(base.join("src/noise.bin")).unwrap();
    // The whole third stripe, then (separately: one group, P = 1) the partial last stripe.
    for off in [2 * STRIPE, len / STRIPE * STRIPE] {
        smash(seg, off, STRIPE);
        assert!(!same(&fs::read(seg).unwrap(), &pristine[seg]));
        assert!(same(&read_all(&st, "/t/text.txt"), &orig_text));
        assert!(same(&read_at_all(&st, "/t/noise.bin").unwrap(), &orig_noise));
        let r = st.scrub_repair(true).unwrap();
        assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes), (1, 1), "{:?}", r.media);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert!(same(&fs::read(seg).unwrap(), &pristine[seg]));
    }
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn truncated_tail_is_restored() {
    let base = tmpdir("trunc");
    let (store, pristine) = prepare(&base, 1);
    let seg = &segments(&store)[0];
    let len = fs::metadata(seg).unwrap().len();
    // Lose the last 10 bytes (media loss at the tail; the sidecar remembers the length).
    fs::OpenOptions::new().write(true).open(seg).unwrap().set_len(len - 10).unwrap();
    let st = open(&store);
    let status = st.parity_status().unwrap();
    assert_eq!(status.covered, 1, "a shorter segment is damage, not staleness: {status:?}");
    let r = st.scrub_repair(true).unwrap();
    assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes), (1, 1), "{:?}", r.media);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert!(same(&fs::read(seg).unwrap(), &pristine[seg]));
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn two_stripes_in_one_group_are_beyond_repair_and_reported_with_files() {
    let base = tmpdir("twostripes");
    let (store, pristine) = prepare(&base, 1);
    let seg = &segments(&store)[0];
    let len = fs::metadata(seg).unwrap().len();
    assert!(len > 6 * STRIPE);
    // Two stripes of the same (only) group, P = 1: unrepairable.
    smash(seg, 3 * STRIPE, STRIPE);
    smash(seg, 5 * STRIPE, STRIPE);
    let damaged = fs::read(seg).unwrap();
    let st = open(&store);
    // Which file lives there? Whatever it is, its read must fail cleanly (no panic, no garbage).
    let mut failed_paths = vec![];
    for p in ["/t/text.txt", "/t/noise.bin", "/t/d/shared-a.dat", "/t/d/shared-b.dat"] {
        let orig = fs::read(base.join("src").join(&p[3..])).unwrap();
        match st.read_file(st.lookup(p).unwrap().unwrap()) {
            Ok(v) => assert!(same(&v, &orig), "a successful read must be exact: {p}"),
            Err(e) => {
                let msg = format!("{e:#}");
                assert!(msg.contains("beyond repair") || msg.contains("parity repair failed"), "{p}: {msg}");
                failed_paths.push(p.to_string());
            }
        }
        if let Ok(v) = read_at_all(&st, p) {
            assert!(same(&v, &orig));
        }
    }
    assert!(!failed_paths.is_empty(), "two smashed stripes must break at least one file");
    // Without --repair: damage counted, nothing written.
    let r = st.scrub_repair(false).unwrap();
    assert_eq!(r.media.damaged_stripes, 2, "{:?}", r.media);
    assert_eq!(r.media.repaired_stripes, 0);
    assert_eq!(r.media.unrepairable_stripes, 2, "{:?}", r.media);
    assert!(!r.errors.is_empty());
    assert!(same(&fs::read(seg).unwrap(), &damaged), "scrub without --repair must not write");
    // With --repair: still nothing written; the lost chunks are listed with their files.
    let r = st.scrub_repair(true).unwrap();
    assert_eq!(r.media.repaired_stripes, 0, "{:?}", r.media);
    assert_eq!(r.media.unrepairable_stripes, 2, "{:?}", r.media);
    assert!(r.media.errors.iter().any(|e| e.contains("beyond repair")), "{:?}", r.media.errors);
    assert!(!r.lost.is_empty(), "lost chunks must be reported");
    for l in &r.lost {
        assert!(!l.files.is_empty(), "each lost chunk must name its files: {l:?}");
        for f in &l.files {
            assert!(failed_paths.contains(f), "lost chunk names {f}, but reads of it succeeded? failed: {failed_paths:?}");
        }
    }
    let named: std::collections::HashSet<&String> = r.lost.iter().flat_map(|l| l.files.iter()).collect();
    for p in &failed_paths {
        assert!(named.contains(p), "{p} failed to read but is not in the lost-file report {named:?}");
    }
    assert!(same(&fs::read(seg).unwrap(), &damaged), "an unrepairable segment must not be touched");
    assert!(!same(&fs::read(seg).unwrap(), &pristine[seg]));
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn p2_survives_two_stripes_per_group() {
    let base = tmpdir("p2");
    let (store, pristine) = prepare(&base, 2);
    let seg = &segments(&store)[0];
    let len = fs::metadata(seg).unwrap().len();
    smash(seg, 3 * STRIPE, STRIPE);
    smash(seg, 5 * STRIPE, STRIPE);
    let st = open(&store);
    assert_eq!(st.parity_config().p, 2);
    for p in ["/t/text.txt", "/t/noise.bin", "/t/d/shared-a.dat", "/t/d/shared-b.dat"] {
        assert!(same(&read_all(&st, p), &fs::read(base.join("src").join(&p[3..])).unwrap()), "{p}");
    }
    let r = st.scrub_repair(true).unwrap();
    assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes, r.media.unrepairable_stripes), (2, 2, 0), "{:?}", r.media);
    assert!(same(&fs::read(seg).unwrap(), &pristine[seg]));
    // Three is one too many.
    smash(seg, 1 * STRIPE, STRIPE);
    smash(seg, 3 * STRIPE, STRIPE);
    smash(seg, 5 * STRIPE, STRIPE);
    let _ = len;
    let r = st.scrub_repair(true).unwrap();
    assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes, r.media.unrepairable_stripes), (3, 0, 3), "{:?}", r.media);
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn stale_sidecars_are_ignored_never_used() {
    // (a) segment longer than the sidecar says → stale, ignored, reported.
    {
        let base = tmpdir("stale-longer");
        let (store, _) = prepare(&base, 1);
        let seg = &segments(&store)[0];
        let par = &parity_files(&store)[0];
        let before = fs::read(par).unwrap();
        fs::OpenOptions::new().append(true).open(seg).unwrap().set_len(fs::metadata(seg).unwrap().len() + 64).unwrap();
        flip_byte(seg, 1000);
        let st = open(&store);
        let status = st.parity_status().unwrap();
        assert_eq!(status.stale.len(), 1, "{status:?}");
        assert!(status.stale[0].1.contains("now"), "{status:?}");
        let mut failures = vec![];
        for p in ["/t/text.txt", "/t/noise.bin", "/t/d/shared-a.dat", "/t/d/shared-b.dat"] {
            if let Err(e) = st.read_file(st.lookup(p).unwrap().unwrap()) {
                failures.push(format!("{e:#}"));
            }
        }
        assert_eq!(failures.len(), 1, "exactly the file owning the flipped byte fails: {failures:?}");
        assert!(failures[0].contains("stale"), "{failures:?}");
        let r = st.scrub_repair(true).unwrap();
        assert_eq!(r.media.stale_parity.len(), 1);
        assert_eq!(r.media.repaired_stripes, 0);
        assert!(!r.errors.is_empty());
        // The repair pass tries to rebuild the stale sidecar, but `build_for` refuses over a
        // record that fails its checksum: it is left in place.
        assert_eq!(fs::read(par).unwrap(), before, "no sidecar may be built over damaged records");
        // `parity build` would replace it — but it refuses to build parity over a segment whose
        // records fail their checksums (that would protect the damage): the stale sidecar is
        // left in place, the error names the problem, scrub lists the file.
        let b = st.parity_build(2, false).unwrap();
        assert_eq!((b.built, b.up_to_date, b.errors.len()), (0, 0, 1), "{b:?}");
        assert!(b.errors[0].contains("refusing to build parity over damaged data"), "{b:?}");
        assert_eq!(fs::read(par).unwrap(), before);
        let r = st.scrub_repair(true).unwrap();
        assert_eq!(r.media.stale_parity.len(), 1);
        assert!(!r.errors.is_empty(), "the flipped byte is still a content error");
        assert!(!r.lost.is_empty() && r.lost.iter().all(|l| !l.files.is_empty()), "{:?}", r.lost);
        // Undo the damage (the appended bytes are harmless: unindexed tail) → build succeeds.
        flip_byte(seg, 1000);
        let b = st.parity_build(2, false).unwrap();
        assert_eq!((b.built, b.errors.len()), (1, 0), "{b:?}");
        assert!(st.scrub_repair(true).unwrap().errors.is_empty());
        drop(st);
        fs::remove_dir_all(&base).unwrap();
    }
    // (b) tampered checksum vector → fingerprint mismatch → stale.
    {
        let base = tmpdir("stale-fp");
        let (store, pristine) = prepare(&base, 1);
        let seg = &segments(&store)[0];
        let par = &parity_files(&store)[0];
        flip_byte(par, parity::HEADER_LEN as u64 + 3);
        flip_byte(seg, 70_000);
        let st = open(&store);
        let status = st.parity_status().unwrap();
        assert_eq!(status.stale.len(), 1, "{status:?}");
        assert!(status.stale[0].1.contains("fingerprint"), "{status:?}");
        let r = st.scrub_repair(true).unwrap();
        assert_eq!(r.media.repaired_stripes, 0);
        assert!(!same(&fs::read(seg).unwrap(), &pristine[seg]), "nothing may be written with a stale sidecar");
        drop(st);
        fs::remove_dir_all(&base).unwrap();
    }
    // (c) a sidecar filed under the wrong segment id → stale.
    {
        let base = tmpdir("stale-id");
        let (store, _) = prepare(&base, 1);
        let par = &parity_files(&store)[0];
        let mut hdr = fs::read(par).unwrap();
        // header: segment id at 20..24, then re-seal the header checksum so only the id is wrong
        hdr[20..24].copy_from_slice(&7u32.to_le_bytes());
        let x = xxhash_rust::xxh3::xxh3_64(&hdr[..56]);
        hdr[56..64].copy_from_slice(&x.to_le_bytes());
        fs::write(par, &hdr).unwrap();
        let st = open(&store);
        let status = st.parity_status().unwrap();
        assert_eq!(status.stale.len(), 1, "{status:?}");
        assert!(status.stale[0].1.contains("names segment 7"), "{status:?}");
        drop(st);
        fs::remove_dir_all(&base).unwrap();
    }
}

/// Sidecars are fsynced plainly (no F_FULLFSYNC): a power loss may leave one torn or empty
/// behind its rename. Such a sidecar is stale — ignored, reported — and the next repair pass
/// rebuilds it from its (verified) segment; after that it repairs as before.
#[test]
fn torn_sidecar_is_rebuilt_by_a_repair_pass() {
    for torn in ["zeroed", "half"] {
        let base = tmpdir(&format!("torn-{torn}"));
        let (store, pristine) = prepare(&base, 1);
        let par = parity_files(&store)[0].clone();
        let len = fs::metadata(&par).unwrap().len();
        match torn {
            "zeroed" => fs::write(&par, vec![0u8; len as usize]).unwrap(),
            _ => fs::OpenOptions::new().write(true).open(&par).unwrap().set_len(len / 2).unwrap(),
        }
        let st = open(&store);
        assert_eq!(st.parity_status().unwrap().stale.len(), 1, "{torn}");
        let m = st.parity_verify(false).unwrap();
        assert_eq!((m.stale_parity.len(), m.rebuilt_parity), (1, 0), "{torn}: a check alone changes nothing");
        let m = st.parity_verify(true).unwrap();
        assert_eq!(m.rebuilt_parity, 1, "{torn}: {m:?}");
        assert!(m.healthy(), "{torn}: {m:?}");
        assert_eq!(fs::metadata(&par).unwrap().len(), len, "{torn}");
        let status = st.parity_status().unwrap();
        assert!(status.stale.is_empty() && status.missing.is_empty(), "{torn}: {status:?}");
        drop(st);
        // The rebuilt sidecar repairs damage like the original.
        let seg = &segments(&store)[0];
        flip_byte(seg, 5000);
        let st = open(&store);
        let r = st.scrub_repair(true).unwrap();
        assert!(r.errors.is_empty() && r.media.repaired_stripes == 1, "{torn}: {r:?}");
        drop(st);
        assert!(same(&fs::read(seg).unwrap(), &pristine[seg]), "{torn}: segment restored");
        fs::remove_dir_all(&base).unwrap();
    }
}

/// A sidecar that is internally consistent but describes OTHER content of the same length
/// (two raw-codec stores whose only segment has the same size). Reconstruction from it yields
/// the other store's bytes, which pass the sidecar's own stripe checksum but not the BLAKE3
/// chunk id — the repair must be refused, on the read path and by scrub --repair.
#[test]
fn repair_that_does_not_reproduce_the_chunk_id_is_refused() {
    let base = tmpdir("wrong-content");
    let mk = |name: &str, seed: u64| -> PathBuf {
        let src = base.join(format!("src-{name}"));
        fs::create_dir_all(&src).unwrap();
        // One chunk, one stripe: exactly the case where RS can "reconstruct" from parity alone.
        fs::write(src.join("f.bin"), pseudo_random(40_000, seed)).unwrap();
        let store = base.join(format!("store-{name}"));
        let st = create(&store, 1, Codec::Raw);
        st.import_tree(&src, "t", |_| {}).unwrap();
        drop(st);
        store
    };
    let (a, b) = (mk("a", 11), mk("b", 22));
    let (seg_a, seg_b) = (&segments(&a)[0], &segments(&b)[0]);
    assert_eq!(fs::metadata(seg_a).unwrap().len(), fs::metadata(seg_b).unwrap().len(), "raw codec → same segment length");
    assert_eq!(fs::metadata(seg_a).unwrap().len().div_ceil(STRIPE), 1);
    let damaged_a = {
        // b's sidecar over a's: same id, same length, valid fingerprint → loads as Ready.
        fs::copy(&parity_files(&b)[0], &parity_files(&a)[0]).unwrap();
        flip_byte(seg_a, 200);
        fs::read(seg_a).unwrap()
    };
    let st = open(&a);
    assert_eq!(st.parity_status().unwrap().covered, 1, "the wrong sidecar is not detectable by its header alone");
    let ino = st.lookup("/t/f.bin").unwrap().unwrap();
    let e = st.read_file(ino).unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("parity repair failed"), "{msg}");
    assert!(msg.contains("does not match chunk index") || msg.contains("chunk id"), "the refusal must be about the id: {msg}");
    let r = st.scrub_repair(true).unwrap();
    assert_eq!(r.media.repaired_stripes, 0, "{:?}", r.media);
    assert!(r.media.errors.iter().any(|e| e.contains("REFUSED")), "{:?}", r.media.errors);
    assert!(same(&fs::read(seg_a).unwrap(), &damaged_a), "nothing may be written");
    assert!(!r.lost.is_empty() && r.lost[0].files == vec!["/t/f.bin".to_string()], "{:?}", r.lost);
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// The parity stripe itself is garbage but its checksum and the fingerprint were "fixed" to
/// match: the reconstructed data stripe then fails its own recorded checksum. Refused.
#[test]
fn reconstruction_failing_the_stripe_checksum_is_refused() {
    let base = tmpdir("bad-parity");
    let (store, pristine) = prepare(&base, 1);
    let seg = &segments(&store)[0];
    let par = &parity_files(&store)[0];
    let mut f = fs::read(par).unwrap();
    let n_stripes = u64::from_le_bytes(f[32..40].try_into().unwrap());
    let n_groups = n_stripes.div_ceil(256);
    let psums_off = parity::HEADER_LEN + 8 * n_stripes as usize;
    let data_off = psums_off + 8 * n_groups as usize;
    // Replace the first parity stripe with noise, fix its checksum, fix the fingerprint.
    let noise = pseudo_random(STRIPE as usize, 99);
    f[data_off..data_off + STRIPE as usize].copy_from_slice(&noise);
    f[psums_off..psums_off + 8].copy_from_slice(&xxhash_rust::xxh3::xxh3_64(&noise).to_le_bytes());
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(&f[parity::HEADER_LEN..data_off]);
    f[40..48].copy_from_slice(&h.digest().to_le_bytes());
    let x = xxhash_rust::xxh3::xxh3_64(&f[..56]);
    f[56..64].copy_from_slice(&x.to_le_bytes());
    fs::write(par, &f).unwrap();
    flip_byte(seg, 3 * STRIPE + 17);
    let damaged = fs::read(seg).unwrap();
    let st = open(&store);
    assert_eq!(st.parity_status().unwrap().covered, 1);
    let r = st.scrub_repair(true).unwrap();
    assert_eq!(r.media.repaired_stripes, 0, "{:?}", r.media);
    assert!(r.media.errors.iter().any(|e| e.contains("recorded checksum")), "{:?}", r.media.errors);
    assert!(same(&fs::read(seg).unwrap(), &damaged));
    assert!(!same(&damaged, &pristine[seg]));
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn parity_build_is_idempotent_and_covers_old_stores() {
    let base = tmpdir("build");
    // A store written without parity (as every store before this feature).
    let src = base.join("src");
    build_tree(&src);
    let store = base.join("store");
    let st = create(&store, 0, Codec::Zstd(3));
    st.import_tree(&src, "t", |_| {}).unwrap();
    drop(st);
    assert!(parity_files(&store).is_empty());
    // Opening with parity settings does not change a store that was created with parity = 0.
    let st = open(&store);
    assert_eq!(st.parity_config().p, 0);
    assert!(st.parity_build(2, false).is_err(), "disabled → build refuses");
    // Enable, build, build again.
    let mut cfg = st.parity_config();
    cfg.p = 1;
    st.set_parity_config(cfg).unwrap();
    let r1 = st.parity_build(2, false).unwrap();
    assert_eq!((r1.built, r1.up_to_date), (1, 0), "{r1:?}");
    assert!(r1.errors.is_empty());
    let fp1 = fingerprint(&store);
    let r2 = st.parity_build(2, false).unwrap();
    assert_eq!((r2.built, r2.up_to_date), (0, 1), "{r2:?}");
    assert_eq!(fingerprint(&store), fp1, "a second build must not touch any file");
    let body_before: Vec<Vec<u8>> = parity_files(&store).iter().map(|p| fs::read(p).unwrap()[parity::HEADER_LEN..].to_vec()).collect();
    let r3 = st.parity_build(2, true).unwrap();
    assert_eq!(r3.built, 1);
    let fp3 = fingerprint(&store);
    let body_after: Vec<Vec<u8>> = parity_files(&store).iter().map(|p| fs::read(p).unwrap()[parity::HEADER_LEN..].to_vec()).collect();
    assert!(body_before.iter().zip(&body_after).all(|(a, b)| same(a, b)), "forced rebuild must produce identical parity (only the header timestamp may differ)");
    assert_eq!(fp3.keys().collect::<Vec<_>>(), fp1.keys().collect::<Vec<_>>());
    for (p, (len, _, _)) in &fp1 {
        assert_eq!(*len, fp3[p].0, "{p:?}");
    }
    drop(st);
    // The persisted geometry survives reopen; a changed geometry makes the sidecar "not current".
    let st = open(&store);
    assert_eq!(st.parity_config().p, 1);
    let mut cfg = st.parity_config();
    cfg.p = 2;
    st.set_parity_config(cfg).unwrap();
    let r = st.parity_build(2, false).unwrap();
    assert_eq!((r.built, r.up_to_date), (1, 0), "{r:?}");
    assert!(r.parity_bytes > r1.parity_bytes);
    // Now damage two stripes in one group: p = 2 repairs it.
    let seg = &segments(&store)[0];
    smash(seg, 0, STRIPE);
    smash(seg, 2 * STRIPE, STRIPE);
    let r = st.scrub_repair(true).unwrap();
    assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes), (2, 2), "{:?}", r.media);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn compaction_keeps_parity_consistent() {
    let base = tmpdir("compact");
    let src = base.join("src");
    build_tree(&src);
    let store = base.join("store");
    let st = create(&store, 1, Codec::Zstd(3));
    st.import_tree(&src, "a", |_| {}).unwrap();
    // Force a rotation so that the second import lands in its own segment (the sidecar of the
    // sealed one is written by the background worker or by the build, whichever comes first).
    let b = st.parity_build(2, false).unwrap();
    assert_eq!(b.built + b.up_to_date, 1, "{b:?}");
    assert_eq!(parity_files(&store).len(), 1);
    let src2 = base.join("src2");
    fs::create_dir_all(&src2).unwrap();
    fs::write(src2.join("x.txt"), text_like(2_500_000, 42)).unwrap();
    fs::write(src2.join("y.bin"), pseudo_random(1_000_000, 43)).unwrap();
    st.import_tree(&src2, "b", |_| {}).unwrap();
    st.checkpoint().unwrap();
    // Make /a garbage, compact: segment 1 is retired, its live records (none) copied.
    for name in ["text.txt", "noise.bin", "d/shared-a.dat", "d/shared-b.dat"] {
        let (dir, file) = match name.rsplit_once('/') { Some((d, f)) => (st.lookup(&format!("/a/{d}")).unwrap().unwrap(), f), None => (st.lookup("/a").unwrap().unwrap(), name) };
        st.remove(dir, file.as_bytes()).unwrap();
    }
    // Remove one of the b files too so segment 2 is partially live and gets rewritten.
    let b = st.lookup("/b").unwrap().unwrap();
    st.remove(b, b"y.bin").unwrap();
    st.checkpoint().unwrap();
    let before_segs = segments(&store);
    let r = st.compact(&CompactPolicy { min_garbage_fraction: 0.1, ..Default::default() }).unwrap();
    assert!(r.segments_compacted >= 1, "{r:?}");
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
    let after_segs = segments(&store);
    assert_ne!(before_segs, after_segs);
    // Every sealed segment now has a current sidecar; retired ones have none.
    let status = st.parity_status().unwrap();
    assert_eq!((status.missing.len(), status.stale.len()), (0, 0), "{status:?}");
    assert_eq!(status.covered, status.segments);
    let par_ids: Vec<String> = parity_files(&store).iter().map(|p| p.file_stem().unwrap().to_string_lossy().into_owned()).collect();
    let seg_ids: Vec<String> = after_segs.iter().map(|p| p.file_stem().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(par_ids, seg_ids, "sidecars must mirror the segments exactly");
    // A healthy store: repair changes nothing.
    let fp = fingerprint(&store);
    let r = st.scrub_repair(true).unwrap();
    assert!(r.errors.is_empty() && r.media.damaged_stripes == 0, "{r:?}");
    assert_eq!(fingerprint(&store), fp);
    // And the rewritten segment is really protected.
    let newest = after_segs.last().unwrap();
    smash(newest, 0, STRIPE);
    assert!(same(&read_all(&st, "/b/x.txt"), &fs::read(src2.join("x.txt")).unwrap()));
    let r = st.scrub_repair(true).unwrap();
    assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes), (1, 1), "{:?}", r.media);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn healthy_store_repair_changes_nothing() {
    let base = tmpdir("healthy");
    let (store, _) = prepare(&base, 1);
    let st = open(&store);
    let fp = fingerprint(&store);
    for _ in 0..2 {
        let r = st.scrub_repair(true).unwrap();
        assert!(r.errors.is_empty() && r.lost.is_empty(), "{r:?}");
        assert!(r.media.healthy(), "{:?}", r.media);
        assert_eq!((r.media.damaged_stripes, r.media.repaired_stripes, r.media.records_verified), (0, 0, 0));
        let m = st.parity_verify(true).unwrap();
        assert!(m.healthy());
    }
    assert_eq!(fingerprint(&store), fp, "no file may change (content, size or mtime)");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// The open (growing) segment never gets a sidecar; it gets one when it is sealed.
#[test]
fn open_segment_has_no_sidecar_until_sealed() {
    let base = tmpdir("open-seg");
    let src = base.join("src");
    build_tree(&src);
    let store = base.join("store");
    let st = create(&store, 1, Codec::Zstd(3));
    st.import_tree(&src, "t", |_| {}).unwrap();
    st.checkpoint().unwrap();
    assert_eq!(segments(&store).len(), 1);
    assert!(parity_files(&store).is_empty(), "the segment is still open");
    let status = st.parity_status().unwrap();
    // parity_status seals the open segment (it must know what is immutable), so from here on
    // the sidecar is queued; `parity_build` waits for it.
    assert_eq!(status.segments, 1);
    let r = st.parity_build(1, false).unwrap();
    assert_eq!(r.built + r.up_to_date, 1);
    assert_eq!(parity_files(&store).len(), 1);
    drop(st);
    // Clean shutdown of a store with an open segment writes its sidecar.
    let st = open(&store);
    let src2 = base.join("src2");
    fs::create_dir_all(&src2).unwrap();
    fs::write(src2.join("z.txt"), text_like(300_000, 5)).unwrap();
    st.import_tree(&src2, "z", |_| {}).unwrap();
    drop(st);
    assert_eq!(segments(&store).len(), 2);
    assert_eq!(parity_files(&store).len(), 2);
    let st = open(&store);
    let status = st.parity_status().unwrap();
    assert_eq!((status.segments, status.covered), (2, 2), "{status:?}");
    drop(st);
    fs::remove_dir_all(&base).unwrap();
}

/// End to end through the binary, with `dd` as the damage tool.
#[test]
fn cli_parity_build_status_and_scrub_repair() {
    let base = tmpdir("cli");
    let src = base.join("src");
    build_tree(&src);
    let store = base.join("store");
    let exe = env!("CARGO_BIN_EXE_kraken");
    let run = |args: &[&str]| -> (bool, String) {
        let o = std::process::Command::new(exe).args(args).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    let (s, t) = (store.to_str().unwrap(), src.to_str().unwrap());
    assert!(run(&["init", s]).0);
    let (ok, out) = run(&["import", s, t, "--name", "t"]);
    assert!(ok, "{out}");
    let (ok, out) = run(&["parity", "status", s]);
    assert!(ok, "{out}");
    assert!(out.contains("missing 0; stale 0"), "{out}");
    let (ok, out) = run(&["parity", "build", s, "--jobs", "2"]);
    assert!(ok && out.contains("0 sidecars written, 1 already current"), "{out}");
    let (ok, out) = run(&["stats", s]);
    assert!(ok && out.contains("+ parity "), "{out}");
    // dd 64 KiB of /dev/urandom over stripe 2 of the segment (conv=notrunc keeps the length).
    let seg = segments(&store)[0].clone();
    let dd = std::process::Command::new("dd")
        .args(["if=/dev/urandom", &format!("of={}", seg.display()), "bs=65536", "seek=2", "count=1", "conv=notrunc"])
        .output()
        .unwrap();
    assert!(dd.status.success(), "{}", String::from_utf8_lossy(&dd.stderr));
    let (ok, out) = run(&["parity", "verify", s]);
    assert!(!ok && out.contains("1 damaged stripes, 0 repaired"), "{out}");
    let (ok, out) = run(&["scrub", s]);
    assert!(!ok && out.contains("1 damaged stripes"), "{out}");
    // Reads still work (the repair is logged).
    let (ok, out) = run(&["check", s, t, "--name", "t"]);
    assert!(ok && out.contains(" 0 mismatches") && out.contains("repaired from parity in memory"), "{out}");
    let (ok, out) = run(&["scrub", s, "--repair"]);
    assert!(ok && out.contains("1 damaged stripes, 1 repaired, 0 beyond repair") && out.contains(": 0 errors"), "{out}");
    let (ok, out) = run(&["scrub", s]);
    assert!(ok && out.contains("0 damaged stripes") && out.contains(": 0 errors"), "{out}");
    // Beyond repair through the CLI: two stripes of one group, listed with the file.
    for seek in ["1", "3"] {
        let dd = std::process::Command::new("dd").args(["if=/dev/urandom", &format!("of={}", seg.display()), "bs=65536", &format!("seek={seek}"), "count=1", "conv=notrunc"]).output().unwrap();
        assert!(dd.status.success());
    }
    let (ok, out) = run(&["scrub", s, "--repair"]);
    assert!(!ok, "{out}");
    assert!(out.contains("beyond repair") && out.contains("LOST chunk") && out.contains("affects") && out.contains("/t/"), "{out}");
    let (ok, out) = run(&["fsck", s, "--no-scrub"]);
    assert!(ok, "fsck (namespace) must still pass: {out}");
    fs::remove_dir_all(&base).unwrap();
}
