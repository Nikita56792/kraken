//! Content-aware transforms: round-trip tests through the public codec API, plus `#[ignore]`
//! benchmarks on real corpora.
//!
//! ```text
//! cargo test --release --test transform                               # round-trip tests
//! KRAKEN_CT_CORPUS=<dir> cargo test --release --test transform -- --ignored --nocapture --test-threads 1
//! ```
//! The corpus directory is prepared by hand (see docs): `word_arm64.bin` (arm64 slice of
//! Microsoft Word), `word_fat.bin`, `xcode_dylibs/*.bin`, `unity.dwarf`, tensor slices
//! `fp16_*.bin` / `bf16_*.bin` / `fp32_*.bin` / `u32q8_*.bin` cut from safetensors files, and
//! `game_archive.bin` as a negative control. Missing files are skipped.

use kraken_core::codec::{self, compress, compress_smart, decompress, dict, Codec, Hint};
use kraken_core::transform;
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

fn xorshift(n: usize, mut s: u64) -> Vec<u8> {
    (0..n).map(|_| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s as u8 }).collect()
}

fn roundtrip(name: &str, data: &[u8], off: Option<u64>, hint: Hint) -> Codec {
    let (used, enc) = compress_smart(Codec::Zstd(3), data, off, hint);
    let mut out = vec![0xA5u8; data.len()];
    decompress(used, &enc, &mut out).unwrap_or_else(|e| panic!("{name}: {used:?} failed to decode: {e:#}"));
    assert!(out == data, "{name}: {used:?} did not round-trip");
    // The record layer stores (tag, level, flags): the codec must survive that encoding.
    let (t, l) = used.tag();
    assert_eq!(Codec::from_tag_flags(t, l, used.flags()).unwrap(), used);
    assert!(off.is_some() || used.flags() == 0, "{name}: flags set without a file offset");
    if used != Codec::Raw {
        assert!(enc.len() < data.len(), "{name}: {used:?} stored {} ≥ raw {}", enc.len(), data.len());
    }
    used
}

/// Gaussian-ish fp16 tensor (sum of uniforms), std ≈ 0.02 — the shape of trained weights.
fn synthetic_fp16(n_elems: usize, seed: u64) -> Vec<u8> {
    let mut s = seed | 1;
    let mut next = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; (s >> 11) as f64 / (1u64 << 53) as f64 };
    let mut out = Vec::with_capacity(n_elems * 2);
    for _ in 0..n_elems {
        let g = (next() + next() + next() + next() - 2.0) * 0.035;
        out.extend_from_slice(&f32_to_f16(g as f32).to_le_bytes());
    }
    out
}

fn f32_to_f16(v: f32) -> u16 {
    let b = v.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xFF) as i32 - 127 + 15;
    let man = b & 0x00FF_FFFF;
    if exp <= 0 {
        return sign;
    }
    if exp >= 31 {
        return sign | 0x7C00;
    }
    sign | ((exp as u16) << 10) | ((man >> 13) as u16)
}

/// Code-like words (prologues, BL/ADRP, loads) — enough for the probe to call it AArch64.
fn synthetic_code(n: usize, seed: u64) -> Vec<u8> {
    let mut v = vec![0u8; n];
    let noise = xorshift(n, seed);
    for (i, w) in v.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let r = u32::from_le_bytes(noise[i * 4..i * 4 + 4].try_into().unwrap());
        let word = match i % 12 {
            0 => 0xA9BF_7BFD,
            1 => 0x9100_03FD,
            2 => 0x9400_0000 | (r & 0x03FF_FFFF),
            3 => 0x9000_0000 | ((r & 0x7FFF) << 5) | (r >> 28),
            4 => 0xF940_0000 | (r & 0x3FF),
            10 => 0xA8C1_7BFD,
            11 => 0xD65F_03C0,
            _ => 0xAA00_03E0 | (r & 0x001F_001F),
        };
        *w = word.to_le_bytes();
    }
    v
}

#[test]
fn adversarial_roundtrips() {
    let code = synthetic_code(200_003, 5);
    let fp16 = synthetic_fp16(70_001, 9);
    let mut cases: Vec<(String, Vec<u8>)> = vec![
        ("empty".into(), vec![]),
        ("1 byte".into(), vec![0x94]),
        ("3 bytes".into(), vec![0x00, 0x00, 0x94]),
        ("63 bytes BL".into(), [0x9400_0001u32.to_le_bytes(); 16].concat()[..63].to_vec()),
        ("zeros 64K+1".into(), vec![0; 65_537]),
        ("0xFF 4097".into(), vec![0xFF; 4097]),
        ("noise 64K".into(), xorshift(65_536, 1)),
        ("noise odd".into(), xorshift(65_539, 2)),
        // Every word is a BL / an ADRP (worst case for the filter, incl. wrap-around targets).
        ("all BL".into(), (0..40_000u32).flat_map(|i| (0x9400_0000 | (i.wrapping_mul(0x9E37_79B9) & 0x03FF_FFFF)).to_le_bytes()).collect()),
        ("all ADRP".into(), (0..40_000u32).flat_map(|i| (0x9000_0000 | i.wrapping_mul(0x9E37_79B9) & 0xEFFF_FFFF).to_le_bytes()).collect()),
        ("text".into(), b"fn main() { println!(\"hello\"); }\n".repeat(3000)),
    ];
    let bf16: Vec<u8> = xorshift(140_002, 11).as_chunks::<2>().0.iter().flat_map(|e| {
        let v = ((e[1] as u16 >> 7) << 15) | ((0x78 + e[0] as u16 % 6) << 7) | (u16::from_le_bytes(*e) & 0x7F);
        v.to_le_bytes()
    }).collect();
    for cut in [0usize, 1, 2, 3] {
        cases.push((format!("bf16 skip {cut}"), bf16[cut..bf16.len() - (3 - cut)].to_vec()));
        cases.push((format!("code skip {cut}"), code[cut..].to_vec()));
        cases.push((format!("code tail -{cut}"), code[..code.len() - cut].to_vec()));
        cases.push((format!("fp16 skip {cut}"), fp16[cut..].to_vec()));
    }
    // Code with a noise prefix and suffix (a CDC chunk straddling __TEXT boundaries).
    cases.push(("code in noise".into(), [xorshift(10_001, 3), code[..100_000].to_vec(), xorshift(7, 4)].concat()));
    let hints = [Hint::Auto, Hint::Plain, Hint::Code, Hint::Tensor { elem: 2 }, Hint::Tensor { elem: 4 }, Hint::Ext("js")];
    let mut seen: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (name, data) in &cases {
        for off in [None, Some(0), Some(1), Some(4095), Some(4096 * 1000 + 3), Some(u64::MAX - 70_000)] {
            for hint in hints {
                let c = roundtrip(name, data, off, hint);
                *seen.entry(match c {
                    Codec::Bcj64 { page: 0, .. } => "bcj-pi",
                    Codec::Bcj64 { .. } => "bcj-pos",
                    Codec::Planes { rot: 0, .. } => "planes",
                    Codec::Planes { .. } => "planes-rot",
                    Codec::Zstd(_) => "zstd",
                    Codec::Raw => "raw",
                    _ => "other",
                }).or_default() += 1;
            }
        }
    }
    // Every transform path was actually exercised.
    for k in ["bcj-pi", "bcj-pos", "planes", "planes-rot", "zstd", "raw"] {
        assert!(seen.get(k).copied().unwrap_or(0) > 0, "path {k} never taken: {seen:?}");
    }
    // Detection verdicts on unambiguous inputs.
    assert!(matches!(compress_smart(Codec::Zstd(3), &code, None, Hint::Auto).0, Codec::Bcj64 { .. }));
    assert!(matches!(compress_smart(Codec::Zstd(3), &fp16, None, Hint::Auto).0, Codec::Planes { stride: 2, .. }));
    assert_eq!(compress_smart(Codec::Zstd(3), &xorshift(65_536, 8), None, Hint::Auto).0, Codec::Raw);
    assert_eq!(compress_smart(Codec::Zstd(3), &cases[10].1, None, Hint::Auto).0, Codec::Zstd(3));
}

#[test]
fn transforms_are_bijections_on_random_words() {
    for seed in 0..64u64 {
        let len = 1 + (seed as usize * 7919) % 70_000;
        let orig = xorshift(len, seed + 1000);
        let mut b = orig.clone();
        let phase = (seed % 4) as u8;
        transform::bcj64_encode(&mut b, phase);
        transform::bcj64_decode(&mut b, phase);
        assert_eq!(b, orig);
        transform::bcj64_at(&mut b, phase as usize, (seed * 4093) as u32, true);
        transform::bcj64_at(&mut b, phase as usize, (seed * 4093) as u32, false);
        assert_eq!(b, orig);
        for stride in [2, 4] {
            let mut s = vec![0; len];
            let mut j = vec![0; len];
            transform::planes_split(&orig, stride, &mut s);
            transform::planes_join(&s, stride, &mut j);
            assert_eq!(j, orig);
        }
    }
}

#[test]
fn corrupt_payloads_fail_cleanly() {
    let fp16 = synthetic_fp16(40_000, 3);
    let (c, enc) = compress_smart(Codec::Zstd(3), &fp16, None, Hint::Tensor { elem: 2 });
    assert!(matches!(c, Codec::Planes { .. }));
    let mut out = vec![0u8; fp16.len()];
    // Truncated (last plane frame missing), wrong length, and wrong stride must error, not panic.
    assert!(decompress(c, &enc[..enc.len() / 2], &mut out).is_err());
    assert!(decompress(c, &enc, &mut out[1..]).is_err());
    assert!(decompress(Codec::Planes { stride: 4, phase: 0, rot: 0, level: 3 }, &enc, &mut out).is_err());
    // (Decoding it as plain `Zstd` succeeds with the split bytes: the tag is the only record of
    // the transform, which is why it lives in the checksummed record header.)
    let code = synthetic_code(50_000, 1);
    let (c, enc) = compress_smart(Codec::Zstd(3), &code, None, Hint::Auto);
    let mut out = vec![0u8; code.len()];
    assert!(decompress(c, &enc, &mut out[..49_999]).is_err());
}

#[test]
fn dictionary_store_dir_roundtrip() {
    // Serialised with the other dictionary test through a lock: the registry is process-wide.
    let _g = DICT_LOCK.lock().unwrap();
    let dir = std::env::temp_dir().join(format!("kraken-dict-test-{}", std::process::id()));
    let src = dir.join("tree");
    std::fs::create_dir_all(src.join("a")).unwrap();
    for i in 0..300 {
        let json = format!("{{\"id\":{i},\"title\":\"Document {i}\",\"locale\":\"en-US\",\"flags\":[\"readonly\",\"hidden\"],\"size\":{}}}\n", i * 131 % 977);
        std::fs::write(src.join("a").join(format!("{i}.json")), json).unwrap();
        let text = format!("# Package {i}\n\nThis module exports helpers for parsing configuration files.\nVersion {i}.{}.0\n", i % 7);
        std::fs::write(src.join(format!("{i}.md")), text).unwrap();
    }
    let dicts = dir.join("dicts");
    let report = dict::train_tree(&src, &dicts, 1000, 8 << 10).unwrap();
    assert!(report.iter().any(|r| r.0 == dict::Class::Json) && report.iter().any(|r| r.0 == dict::Class::Text), "{report:?}");
    // Write-once: a second training run over the same dir leaves the files untouched.
    let before = std::fs::read(dicts.join("2.zdict")).unwrap();
    assert!(dict::train_tree(&src, &dicts, 10, 8 << 10).unwrap().is_empty());
    assert_eq!(std::fs::read(dicts.join("2.zdict")).unwrap(), before);
    dict::clear();
    assert_eq!(dict::load_dir(&dicts).unwrap(), report.len());
    let doc = b"{\"id\":123456,\"title\":\"Document X\",\"locale\":\"de-DE\",\"flags\":[\"hidden\"],\"size\":5}\n";
    let (c, enc) = compress_smart(Codec::Zstd(3), doc, None, Hint::Auto);
    assert_eq!(c, Codec::ZstdDict(dict::Class::Json.id()));
    let mut out = vec![0u8; doc.len()];
    decompress(c, &enc, &mut out).unwrap();
    assert_eq!(&out, doc);
    // A foreign dictionary file with a mismatched header id is refused at load time.
    std::fs::write(dicts.join("9.zdict"), std::fs::read(dicts.join("2.zdict")).unwrap()).unwrap();
    assert!(dict::load_dir(&dicts).is_err());
    dict::clear();
    assert!(decompress(c, &enc, &mut out).is_err(), "missing dictionary must fail loudly");
    std::fs::remove_dir_all(&dir).ok();
}

static DICT_LOCK: Mutex<()> = Mutex::new(());

// ------------------------------------------------------------------------------------------
// Benchmarks
// ------------------------------------------------------------------------------------------

fn corpus_dir() -> PathBuf {
    std::env::var_os("KRAKEN_CT_CORPUS").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/private/tmp/kraken-ct-corpus"))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// `codec::compress(Zstd(3))`.
    Plain,
    /// `compress` with the pre-fix even-stride entropy gate (tensor chunks went raw).
    PlainOldGate,
    /// `compress_smart(Zstd(3), None, Auto)` — the position-independent default.
    SmartPi,
    /// `compress_smart(Zstd(3), Some(file_offset), Auto)` — needs record flags.
    SmartPos,
    /// `compress_smart` with a tensor hint (skips detection; still verified per chunk).
    Tensor(u8),
    /// BCJ applied to every chunk regardless of the probe (shows what detection protects).
    ForcedBcj,
}

#[derive(Default, Clone)]
struct Stat {
    raw: u64,
    stored: u64,
    enc_ns: u64,
    dec_ns: u64,
    /// Bytes lost on chunks where the chosen codec stored more than plain zstd-3 would have.
    regret: u64,
    variants: BTreeMap<String, u64>,
}

fn old_gate_entropy(data: &[u8]) -> f64 {
    let mut hist = [0u32; 256];
    let step = (data.len() / 16384).max(1);
    let mut n = 0u32;
    for b in data.iter().step_by(step) {
        hist[*b as usize] += 1;
        n += 1;
    }
    let n = n as f64;
    hist.iter().filter(|&&c| c > 0).map(|&c| { let p = c as f64 / n; -p * p.log2() }).sum()
}

fn variant_name(c: Codec) -> String {
    match c {
        Codec::Bcj64 { page: 0, .. } => "bcj".into(),
        Codec::Bcj64 { .. } => "bcj+pos".into(),
        Codec::Planes { stride, rot: 0, .. } => format!("planes{stride}"),
        Codec::Planes { stride, .. } => format!("planes{stride}+rot"),
        Codec::Zstd(_) => "zstd".into(),
        Codec::Raw => "raw".into(),
        Codec::ZstdDict(_) => "dict".into(),
        Codec::Lz4 => "lz4".into(),
        Codec::Nuc(_) => "nuc".into(),
        Codec::Audio { .. } => "audio".into(),
    }
}

fn bench_files(files: &[PathBuf], mode: Mode) -> Stat {
    let total = Mutex::new(Stat::default());
    for f in files {
        let data = std::fs::read(f).unwrap();
        let chunks: Vec<(usize, usize)> = fastcdc::v2020::FastCDC::new(&data, 16 << 10, 64 << 10, 256 << 10).map(|c| (c.offset, c.length)).collect();
        let part: Vec<Stat> = chunks.par_chunks(64).map(|group| {
            let mut st = Stat::default();
            let mut out = Vec::new();
            for &(off, len) in group {
                let c = &data[off..off + len];
                let t = Instant::now();
                let (used, enc) = match mode {
                    Mode::Plain => compress(Codec::Zstd(3), c),
                    Mode::PlainOldGate => {
                        if old_gate_entropy(c) > 7.8 { (Codec::Raw, c.to_vec()) } else { compress(Codec::Zstd(3), c) }
                    }
                    Mode::SmartPi => compress_smart(Codec::Zstd(3), c, None, Hint::Auto),
                    Mode::SmartPos => compress_smart(Codec::Zstd(3), c, Some(off as u64), Hint::Auto),
                    Mode::Tensor(e) => compress_smart(Codec::Zstd(3), c, None, Hint::Tensor { elem: e }),
                    Mode::ForcedBcj => {
                        let p = transform::bcj64_probe(c);
                        let mut b = c.to_vec();
                        transform::bcj64_encode(&mut b, p.phase);
                        match compress(Codec::Zstd(3), &b) {
                            (Codec::Zstd(l), e) => (Codec::Bcj64 { phase: p.phase, page: 0, level: l }, e),
                            _ => (Codec::Raw, c.to_vec()),
                        }
                    }
                };
                st.enc_ns += t.elapsed().as_nanos() as u64;
                out.clear();
                out.resize(len, 0);
                let t = Instant::now();
                decompress(used, &enc, &mut out).unwrap();
                st.dec_ns += t.elapsed().as_nanos() as u64;
                assert!(out == c, "{} chunk @{off}: {used:?} did not round-trip", f.display());
                st.raw += len as u64;
                st.stored += enc.len() as u64;
                if mode != Mode::Plain {
                    st.regret += (enc.len() as u64).saturating_sub(compress(Codec::Zstd(3), c).1.len() as u64);
                }
                *st.variants.entry(variant_name(used)).or_default() += len as u64;
            }
            st
        }).collect();
        let mut t = total.lock().unwrap();
        for p in part {
            t.raw += p.raw;
            t.stored += p.stored;
            t.enc_ns += p.enc_ns;
            t.dec_ns += p.dec_ns;
            t.regret += p.regret;
            for (k, v) in p.variants {
                *t.variants.entry(k).or_default() += v;
            }
        }
    }
    total.into_inner().unwrap()
}

fn mbps(bytes: u64, ns: u64) -> f64 {
    bytes as f64 / (1 << 20) as f64 / (ns as f64 / 1e9)
}

fn print_row(corpus: &str, mode: &str, st: &Stat, base: Option<&Stat>) {
    let delta = base.map(|b| format!("{:+.1}%", (st.stored as f64 / b.stored as f64 - 1.0) * 100.0)).unwrap_or_else(|| "—".into());
    let mix: Vec<String> = st.variants.iter().map(|(k, v)| format!("{k} {:.0}%", *v as f64 * 100.0 / st.raw as f64)).collect();
    println!(
        "| {corpus} | {mode} | {:.1} | {:.3}× | {delta} | {:.2}% | {:.0} | {:.0} | {} |",
        st.raw as f64 / 1e6,
        st.raw as f64 / st.stored as f64,
        st.regret as f64 * 100.0 / st.stored as f64,
        mbps(st.raw, st.enc_ns),
        mbps(st.raw, st.dec_ns),
        mix.join(", ")
    );
}

fn header() {
    println!("| corpus | mode | MB | ratio | stored Δ vs zstd-3 | regret | enc MB/s/core | dec MB/s/core | chunk mix (by bytes) |");
    println!("|---|---|---|---|---|---|---|---|---|");
}

fn existing(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
    let mut v = vec![];
    for n in names {
        let p = dir.join(n);
        if p.is_dir() {
            let mut fs: Vec<PathBuf> = std::fs::read_dir(&p).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
            fs.sort();
            v.extend(fs);
        } else if p.exists() {
            v.push(p);
        }
    }
    v
}

fn pool() -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new().num_threads(12).build().unwrap()
}

#[test]
#[ignore]
fn bench_bcj() {
    let dir = corpus_dir();
    header();
    pool().install(|| {
        for (name, files, forced) in [
            ("Word arm64 slice", existing(&dir, &["word_arm64.bin"]), false),
            ("Word universal (x86_64+arm64)", existing(&dir, &["word_fat.bin"]), false),
            ("Xcode Frameworks top-8 dylibs", existing(&dir, &["xcode_dylibs"]), false),
            ("UnityPlayer DWARF", existing(&dir, &["unity.dwarf"]), true),
        ] {
            if files.is_empty() {
                continue;
            }
            let base = bench_files(&files, Mode::Plain);
            print_row(name, "zstd-3", &base, None);
            print_row(name, "zstd-3 + BCJ (probe, pos-indep.)", &bench_files(&files, Mode::SmartPi), Some(&base));
            print_row(name, "zstd-3 + BCJ (probe, file offset)", &bench_files(&files, Mode::SmartPos), Some(&base));
            if forced {
                print_row(name, "zstd-3 + BCJ forced on all chunks", &bench_files(&files, Mode::ForcedBcj), Some(&base));
            }
        }
    });
}

#[test]
#[ignore]
fn bench_planes() {
    let dir = corpus_dir();
    header();
    pool().install(|| {
        for (name, pattern, elem) in [
            ("fp16 ControlNet (SD1.5)", "fp16_controlnet.bin", 2u8),
            ("fp16 Sortformer", "fp16_sortformer.bin", 2),
            ("fp16 HTDemucs", "fp16_htdemucs.bin", 2),
            ("bf16 Qwen3-TTS", "bf16_qwen3tts.bin", 2),
            ("fp32 BLIP-large", "fp32_blip.bin", 4),
            ("u32 packed q8 Qwen3-TTS", "u32q8_qwen3tts.bin", 4),
            ("Sortformer whole .safetensors", "sortformer_full.safetensors", 2),
            ("game archive (negative control)", "game_archive.bin", 2),
            ("Word arm64 (negative control)", "word_arm64.bin", 2),
        ] {
            let files = existing(&dir, &[pattern]);
            if files.is_empty() {
                continue;
            }
            let base = bench_files(&files, Mode::Plain);
            print_row(name, "zstd-3 (old even-stride gate)", &bench_files(&files, Mode::PlainOldGate), Some(&base));
            print_row(name, "zstd-3", &base, None);
            print_row(name, "zstd-3 + smart (auto-detect)", &bench_files(&files, Mode::SmartPi), Some(&base));
            print_row(name, &format!("zstd-3 + planes{elem} (hint)"), &bench_files(&files, Mode::Tensor(elem)), Some(&base));
        }
        // Synthetic Gaussian fp16 (clearly labelled: not a real model).
        let tmp = std::env::temp_dir().join("kraken-synthetic-fp16.bin");
        std::fs::write(&tmp, synthetic_fp16(32 << 20, 77)).unwrap();
        let files = vec![tmp.clone()];
        let base = bench_files(&files, Mode::Plain);
        print_row("SYNTHETIC Gaussian fp16 σ≈0.02", "zstd-3", &base, None);
        print_row("SYNTHETIC Gaussian fp16 σ≈0.02", "zstd-3 + smart (auto-detect)", &bench_files(&files, Mode::SmartPi), Some(&base));
        std::fs::remove_file(tmp).ok();
    });
}

/// Pure transform speed (no entropy coding), single thread.
#[test]
#[ignore]
fn bench_transform_kernels() {
    let dir = corpus_dir();
    let data = std::fs::read(dir.join("word_arm64.bin")).unwrap_or_else(|_| synthetic_code(64 << 20, 1));
    let mut b = data.clone();
    let t = Instant::now();
    transform::bcj64_decode(&mut b, 0);
    let dec = t.elapsed();
    let t = Instant::now();
    let mut probes = 0;
    for c in data.chunks(64 << 10) {
        probes += transform::bcj64_probe(c).is_code() as usize;
    }
    let probe = t.elapsed();
    let mut s = vec![0u8; data.len()];
    let t = Instant::now();
    transform::planes_split(&data, 2, &mut s);
    let split2 = t.elapsed();
    let t = Instant::now();
    transform::planes_join(&s, 2, &mut b);
    let join2 = t.elapsed();
    let t = Instant::now();
    transform::planes_join(&s, 4, &mut b);
    let join4 = t.elapsed();
    let mb = data.len() as f64 / (1 << 20) as f64;
    println!(
        "kernels on {mb:.0} MB: bcj64 inverse {:.0} MB/s, probe {:.0} MB/s ({probes} code chunks), planes split2 {:.0} MB/s, join2 {:.0} MB/s, join4 {:.0} MB/s",
        mb / dec.as_secs_f64(), mb / probe.as_secs_f64(), mb / split2.as_secs_f64(), mb / join2.as_secs_f64(), mb / join4.as_secs_f64()
    );
}

// ---- dictionaries ----

struct SmallFile {
    path: PathBuf,
    data: Vec<u8>,
}

fn collect_small(root: &Path, max_len: usize, limit: usize) -> Vec<SmallFile> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() && md.len() > 0 && md.len() as usize <= max_len {
                if let Ok(data) = std::fs::read(e.path()) {
                    out.push(SmallFile { path: e.path(), data });
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn is_train(p: &Path) -> bool {
    xxhash_rust::xxh3::xxh3_64(p.as_os_str().as_encoded_bytes()) % 2 == 0
}

fn ext_of(p: &Path) -> Option<&str> {
    p.extension().and_then(|s| s.to_str())
}

/// Trains one dictionary per class on `train` and installs them; returns total dict bytes.
fn train_install(train: &[&SmallFile], use_ext: bool, dict_size: usize) -> (usize, Vec<String>) {
    dict::clear();
    let mut buckets: BTreeMap<u8, Vec<&[u8]>> = BTreeMap::new();
    let mut budget: BTreeMap<u8, usize> = BTreeMap::new();
    for f in train {
        if let Some(id) = dict::classify(&f.data, if use_ext { ext_of(&f.path) } else { None }) {
            let b = budget.entry(id).or_default();
            if *b < 16 << 20 {
                *b += f.data.len();
                buckets.entry(id).or_default().push(&f.data);
            }
        }
    }
    let mut total = 0;
    let mut notes = vec![];
    for (id, samples) in buckets {
        if samples.len() < 64 {
            continue;
        }
        let d = dict::train(id, &samples, dict_size).unwrap();
        total += d.len();
        notes.push(format!("{}:{}×/{}KB", dict::Class::ALL[id as usize - 1].name(), samples.len(), d.len() / 1024));
        dict::install(id, &d).unwrap();
    }
    (total, notes)
}

fn bench_dict_set(label: &str, test: &[&SmallFile], use_ext: bool) {
    #[derive(Default)]
    struct Acc { n: u64, raw: u64, plain: u64, dict: u64, used: u64, dec_plain_ns: u64, dec_dict_ns: u64 }
    let acc: Vec<(Option<u8>, Acc)> = test.par_iter().map(|f| {
        let cls = dict::classify(&f.data, if use_ext { ext_of(&f.path) } else { None });
        let (pc, pe) = compress(Codec::Zstd(3), &f.data);
        let hint = if use_ext { ext_of(&f.path).map(Hint::Ext).unwrap_or(Hint::Auto) } else { Hint::Auto };
        let (dc, de) = compress_smart(Codec::Zstd(3), &f.data, None, hint);
        let mut out = vec![0u8; f.data.len()];
        let t = Instant::now();
        decompress(pc, &pe, &mut out).unwrap();
        let dp = t.elapsed().as_nanos() as u64;
        let t = Instant::now();
        decompress(dc, &de, &mut out).unwrap();
        let dd = t.elapsed().as_nanos() as u64;
        assert!(out == f.data, "{}: {dc:?} did not round-trip", f.path.display());
        // Inline records carry 2 tag bytes; segment records a 64-byte header — equal for both.
        (cls, Acc { n: 1, raw: f.data.len() as u64, plain: pe.len() as u64, dict: de.len() as u64, used: matches!(dc, Codec::ZstdDict(_)) as u64, dec_plain_ns: dp, dec_dict_ns: dd })
    }).collect();
    let mut by: BTreeMap<String, Acc> = BTreeMap::new();
    for (cls, a) in acc {
        for key in [cls.map(|c| dict::Class::ALL[c as usize - 1].name().to_string()).unwrap_or_else(|| "(unclassified)".into()), "ALL".into()] {
            let e = by.entry(key).or_default();
            e.n += a.n; e.raw += a.raw; e.plain += a.plain; e.dict += a.dict; e.used += a.used; e.dec_plain_ns += a.dec_plain_ns; e.dec_dict_ns += a.dec_dict_ns;
        }
    }
    for (k, a) in by {
        println!(
            "| {label} | {k} | {} | {:.2} | {:.3}× | {:.3}× | {:+.1}% | {:.0}% | {:.0} | {:.0} |",
            a.n, a.raw as f64 / 1e6, a.raw as f64 / a.plain as f64, a.raw as f64 / a.dict as f64,
            (a.dict as f64 / a.plain as f64 - 1.0) * 100.0, a.used as f64 * 100.0 / a.n as f64,
            mbps(a.raw, a.dec_plain_ns), mbps(a.raw, a.dec_dict_ns),
        );
    }
}

#[test]
#[ignore]
fn bench_dictionaries() {
    let _g = DICT_LOCK.lock().unwrap();
    let word = PathBuf::from(std::env::var("KRAKEN_CT_WORD").unwrap_or_else(|_| "/Applications/Microsoft Word.app".into()));
    let excel = PathBuf::from("/Applications/Microsoft Excel.app");
    let nm = std::env::var("KRAKEN_CT_NODE_MODULES").ok().map(PathBuf::from);
    let nm2 = std::env::var("KRAKEN_CT_NODE_MODULES2").ok().map(PathBuf::from);
    let max = codec::DICT_MAX_LEN;
    println!("| test set | class | files | MB | zstd-3 | zstd-3+dict | stored Δ | dict used | dec MB/s plain | dec MB/s dict |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    pool().install(|| {
        if word.exists() {
            let files = collect_small(&word, max, 200_000);
            let train: Vec<&SmallFile> = files.iter().filter(|f| is_train(&f.path)).collect();
            let test: Vec<&SmallFile> = files.iter().filter(|f| !is_train(&f.path)).collect();
            for (use_ext, size) in [(false, 112 << 10), (true, 112 << 10), (false, 32 << 10)] {
                let t = Instant::now();
                let (bytes, notes) = train_install(&train, use_ext, size);
                println!("<!-- Word dicts (ext={use_ext}, max {}KB): {} KB total, trained in {:.1}s: {} -->", size >> 10, bytes >> 10, t.elapsed().as_secs_f64(), notes.join(" "));
                bench_dict_set(&format!("Word.app ≤32K held-out half, {} dict {}K", if use_ext { "ext+sniff" } else { "sniff" }, size >> 10), &test, use_ext);
            }
            // Store-global dictionaries: trained on Word, applied to another app.
            if excel.exists() {
                let (_, _) = train_install(&files.iter().collect::<Vec<_>>(), false, 112 << 10);
                let ex = collect_small(&excel, max, 200_000);
                bench_dict_set("Excel.app ≤32K (dicts trained on Word)", &ex.iter().collect::<Vec<_>>(), false);
            }
        }
        if let Some(nm) = nm.filter(|p| p.exists()) {
            let files = collect_small(&nm, max, 200_000);
            let train: Vec<&SmallFile> = files.iter().filter(|f| is_train(&f.path)).collect();
            let test: Vec<&SmallFile> = files.iter().filter(|f| !is_train(&f.path)).collect();
            for use_ext in [false, true] {
                let t = Instant::now();
                let (bytes, notes) = train_install(&train, use_ext, 112 << 10);
                println!("<!-- node_modules dicts (ext={use_ext}): {} KB, {:.1}s: {} -->", bytes >> 10, t.elapsed().as_secs_f64(), notes.join(" "));
                bench_dict_set(&format!("node_modules ≤32K held-out half, {}", if use_ext { "ext+sniff" } else { "sniff" }), &test, use_ext);
            }
            if let Some(nm2) = nm2.filter(|p| p.exists()) {
                train_install(&files.iter().collect::<Vec<_>>(), false, 112 << 10);
                let other = collect_small(&nm2, max, 60_000);
                bench_dict_set("other project's node_modules (dicts from first)", &other.iter().collect::<Vec<_>>(), false);
            }
        }
    });
    dict::clear();
}

/// Whole-bundle effect with store semantics: files ≤ 4 KB inline (whole file), larger files
/// CDC 16/64/256 K with BLAKE3 dedup across the bundle; only unique chunks are compressed.
/// Dictionaries are trained on a *different* bundle (`KRAKEN_CT_DICT_FROM`, default Excel).
#[test]
#[ignore]
fn bench_bundle() {
    let _g = DICT_LOCK.lock().unwrap();
    let root = PathBuf::from(std::env::var("KRAKEN_CT_BUNDLE").unwrap_or_else(|_| "/Applications/Microsoft Word.app".into()));
    let dict_from = PathBuf::from(std::env::var("KRAKEN_CT_DICT_FROM").unwrap_or_else(|_| "/Applications/Microsoft Excel.app".into()));
    if !root.exists() {
        return;
    }
    let mut files = vec![];
    let mut stack = vec![root.clone()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.path().symlink_metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                files.push((e.path(), md.len()));
            }
        }
    }
    // Unique chunks (first occurrence keeps its file offset) and inline files.
    let seen = Mutex::new(std::collections::HashSet::<[u8; 32]>::new());
    let units: Vec<Vec<(Vec<u8>, u64, bool, Option<String>)>> = pool().install(|| files.par_iter().map(|(p, len)| {
        let Ok(data) = std::fs::read(p) else { return vec![] };
        let ext = ext_of(p).map(str::to_string);
        if *len <= 4096 {
            return vec![(data, 0, true, ext)];
        }
        let mut v = vec![];
        for c in fastcdc::v2020::FastCDC::new(&data, 16 << 10, 64 << 10, 256 << 10) {
            let chunk = &data[c.offset..c.offset + c.length];
            if seen.lock().unwrap().insert(*blake3::hash(chunk).as_bytes()) {
                v.push((chunk.to_vec(), c.offset as u64, false, ext.clone()));
            }
        }
        v
    }).collect());
    let units: Vec<_> = units.into_iter().flatten().collect();
    let logical: u64 = files.iter().map(|f| f.1).sum();
    let unique: u64 = units.iter().map(|u| u.0.len() as u64).sum();
    println!("bundle {}: {} files, logical {:.0} MB, after dedup {:.0} MB, {} units", root.display(), files.len(), logical as f64 / 1e6, unique as f64 / 1e6, units.len());
    println!("| mode | stored MB | ratio (logical/stored) | Δ vs zstd-3 | enc MB/s/core | dec MB/s/core | mix |");
    println!("|---|---|---|---|---|---|---|");
    let run = |name: &str, f: &(dyn Fn(&[u8], u64, bool, Option<&str>) -> (Codec, Vec<u8>) + Sync), base: Option<u64>| -> u64 {
        let parts: Vec<Stat> = pool().install(|| units.par_chunks(256).map(|g| {
            let mut st = Stat::default();
            let mut out = vec![];
            for (d, off, inline, ext) in g {
                let t = Instant::now();
                let (c, e) = f(d, *off, *inline, ext.as_deref());
                st.enc_ns += t.elapsed().as_nanos() as u64;
                out.clear();
                out.resize(d.len(), 0);
                let t = Instant::now();
                decompress(c, &e, &mut out).unwrap();
                st.dec_ns += t.elapsed().as_nanos() as u64;
                assert!(&out == d);
                st.raw += d.len() as u64;
                st.stored += e.len() as u64 + if *inline { 2 } else { 64 };
                *st.variants.entry(variant_name(c)).or_default() += d.len() as u64;
            }
            st
        }).collect());
        let mut t = Stat::default();
        for p in parts {
            t.raw += p.raw; t.stored += p.stored; t.enc_ns += p.enc_ns; t.dec_ns += p.dec_ns;
            for (k, v) in p.variants { *t.variants.entry(k).or_default() += v; }
        }
        let mix: Vec<String> = t.variants.iter().map(|(k, v)| format!("{k} {:.1}%", *v as f64 * 100.0 / t.raw as f64)).collect();
        println!("| {name} | {:.1} | {:.3}× | {} | {:.0} | {:.0} | {} |", t.stored as f64 / 1e6, logical as f64 / t.stored as f64,
            base.map(|b| format!("{:+.1}%", (t.stored as f64 / b as f64 - 1.0) * 100.0)).unwrap_or_else(|| "—".into()),
            mbps(t.raw, t.enc_ns), mbps(t.raw, t.dec_ns), mix.join(", "));
        t.stored
    };
    dict::clear();
    let base = run("zstd-3 (store today)", &|d, _, _, _| compress(Codec::Zstd(3), d), None);
    run("+ BCJ/planes (pos-indep., no flags)", &|d, _, _, _| compress_smart(Codec::Zstd(3), d, None, Hint::Auto), Some(base));
    run("+ BCJ/planes (file offset, needs flags)", &|d, off, inline, _| compress_smart(Codec::Zstd(3), d, if inline { None } else { Some(off) }, Hint::Auto), Some(base));
    if dict_from.exists() {
        let other = collect_small(&dict_from, codec::DICT_MAX_LEN, 200_000);
        let (bytes, notes) = train_install(&other.iter().collect::<Vec<_>>(), false, 112 << 10);
        println!("<!-- dicts from {}: {} KB: {} -->", dict_from.display(), bytes >> 10, notes.join(" "));
        run("+ BCJ/planes + dicts (sniff, pos-indep.)", &|d, _, _, _| compress_smart(Codec::Zstd(3), d, None, Hint::Auto), Some(base));
        run("+ BCJ/planes + dicts (ext hint, pos-indep.)", &|d, _, _, ext| compress_smart(Codec::Zstd(3), d, None, ext.map(Hint::Ext).unwrap_or(Hint::Auto)), Some(base));
    }
    dict::clear();
}

/// Every codec path of `compress_smart` / `compress` on random mixtures of content (random
/// bytes → entropy verdict, the 7.5..7.8 entropy band, text, AArch64-like code, fp16, DNA with
/// N gaps, zeros), random lengths and levels, interleaved so that the reused thread-local zstd
/// context switches level between calls: every output must decode, and plain zstd output must
/// be byte-identical to a fresh `zstd::bulk::compress` (context reuse changes nothing on disk).
#[test]
fn codec_paths_fuzz_round_trip() {
    let mut s = 0x1234_5678_9ABC_DEFu64;
    let mut rnd = |n: u64| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s % n.max(1) };
    let code = synthetic_code(400_000, 11);
    let fp16 = synthetic_fp16(200_000, 12);
    let noise = xorshift(400_000, 13);
    let band: Vec<u8> = noise.iter().map(|&b| b % 200).collect(); // ≈ 7.64 bits/byte
    let text: Vec<u8> = (0..400_000).map(|i| b"the quick brown fox jumps over the lazy dog\n"[(i * 7 + i / 44) % 44]).collect();
    let dna: Vec<u8> = (0..400_000).map(|i| if (i / 5000) % 5 == 4 { b'N' } else if i % 61 == 60 { b'\n' } else { b"ACGTacgt"[((i * 2654435761usize) >> 7) % 8] }).collect();
    let sources: [&[u8]; 6] = [&code, &fp16, &noise, &band, &text, &dna];
    for iter in 0..600 {
        let len = match rnd(4) { 0 => rnd(128) as usize, 1 => rnd(5000) as usize, _ => rnd(300_000) as usize };
        let mut data = Vec::with_capacity(len);
        while data.len() < len {
            let src = sources[rnd(sources.len() as u64) as usize];
            let piece = (rnd(80_000) as usize + 1).min(len - data.len());
            let at = rnd((src.len() - piece) as u64 + 1) as usize;
            data.extend_from_slice(&src[at..at + piece]);
            if rnd(10) == 0 { data.extend(std::iter::repeat_n(0u8, rnd(4000) as usize)); }
        }
        data.truncate(len);
        let codec = [Codec::Zstd(1), Codec::Zstd(3), Codec::Zstd(9), Codec::Zstd(19), Codec::Lz4, Codec::Raw][iter % 6];
        let hint = [Hint::Auto, Hint::Plain, Hint::Code, Hint::Tensor { elem: 2 }, Hint::Ext("rs")][rnd(5) as usize];
        for (used, enc) in [compress_smart(codec, &data, None, hint), compress(codec, &data)] {
            let mut out = vec![0x5Au8; data.len()];
            decompress(used, &enc, &mut out).unwrap_or_else(|e| panic!("iter {iter}: {used:?} failed: {e:#}"));
            assert!(out == data, "iter {iter}: {used:?} did not round-trip ({} bytes)", data.len());
            assert!(used == Codec::Raw || enc.len() < data.len(), "iter {iter}: {used:?} not smaller");
            if let Codec::Zstd(l) = used {
                assert!(enc == zstd::bulk::compress(&data, l as i32).unwrap(), "iter {iter}: reused context output differs at level {l}");
            }
        }
    }
}
