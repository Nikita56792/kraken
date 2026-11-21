//! Media codec measurements: `cargo run --release --example media_bench -- audio <files…>` (PCM
//! codec ratio and per-core / all-core encode and decode speed over store-sized CDC chunks) or
//! `… -- zstd <files…>` (what zstd levels gain on already-compressed media, and how fast).
use kraken_core::codec::{self, Codec, Hint};
use kraken_core::media::audio;
use rayon::prelude::*;
use std::time::Instant;

fn chunks(data: &[u8]) -> Vec<(usize, usize)> {
    fastcdc::v2020::FastCDC::new(data, 16 << 10, 64 << 10, 256 << 10).map(|c| (c.offset, c.length)).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args[0].as_str();
    if mode == "jxl" {
        jxl(&args[1..]);
        return;
    }
    for path in &args[1..] {
        let data = std::fs::read(path).unwrap();
        let cuts = chunks(&data);
        match mode {
            "audio" => {
                let Some(region) = audio::sniff(&data[..data.len().min(1 << 16)], data.len() as u64) else {
                    println!("{path}: not PCM audio");
                    continue;
                };
                let hint = |off: usize, len: usize| match region.chunk(off as u64, len) {
                    Some((phase, start, end)) => Hint::Audio { fmt: region.fmt, phase, start, end },
                    None => Hint::Auto,
                };
                let enc = |&(off, len): &(usize, usize)| codec::compress_smart(Codec::Zstd(3), &data[off..off + len], None, hint(off, len));
                for _ in 0..std::env::var("ENC_REPS").ok().and_then(|v| v.parse().ok()).unwrap_or(0) {
                    let _: Vec<(Codec, Vec<u8>)> = cuts.iter().map(enc).collect();
                }
                let t = Instant::now();
                let encoded: Vec<(Codec, Vec<u8>)> = cuts.iter().map(enc).collect();
                let enc1 = t.elapsed().as_secs_f64();
                let t = Instant::now();
                let _: Vec<_> = cuts.par_iter().map(enc).collect();
                let encn = t.elapsed().as_secs_f64();
                let stored: usize = encoded.iter().map(|e| e.1.len()).sum();
                let n_audio = encoded.iter().filter(|e| matches!(e.0, Codec::Audio { .. })).count();
                let zstd: usize = cuts.iter().map(|&(o, l)| codec::compress_smart(Codec::Zstd(3), &data[o..o + l], None, Hint::Auto).1.len()).sum();
                let mut out = vec![0u8; data.len()];
                let dec = |out: &mut [u8], (i, &(off, len)): (usize, &(usize, usize))| codec::decompress(encoded[i].0, &encoded[i].1, &mut out[off..off + len]).unwrap();
                // Warm, then best of 5 single-thread passes.
                let mut dec1 = f64::MAX;
                let reps = std::env::var("REPS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
                for _ in 0..reps {
                    let t = Instant::now();
                    for x in cuts.iter().enumerate() {
                        dec(&mut out, x);
                    }
                    dec1 = dec1.min(t.elapsed().as_secs_f64());
                }
                assert!(out == data, "{path}: round trip mismatch");
                let mut decn = f64::MAX;
                for _ in 0..5 {
                    let t = Instant::now();
                    let outs: Vec<Vec<u8>> = cuts.par_iter().enumerate().map(|(i, &(_, len))| {
                        let mut o = vec![0u8; len];
                        codec::decompress(encoded[i].0, &encoded[i].1, &mut o).unwrap();
                        o
                    }).collect();
                    decn = decn.min(t.elapsed().as_secs_f64());
                    drop(outs);
                }
                let mb = data.len() as f64 / 1e6;
                println!(
                    "{path}: {:?} {} chunks ({} audio): saving {:.1}% (zstd-3 smart {:.1}%) | encode {:.0} MB/s/core, {:.0} MB/s all | decode {:.0} MB/s/core, {:.0} MB/s all",
                    region.fmt, cuts.len(), n_audio, 100.0 * (1.0 - stored as f64 / data.len() as f64), 100.0 * (1.0 - zstd as f64 / data.len() as f64),
                    mb / enc1, mb / encn, mb / dec1, mb / decn
                );
            }
            "zstd" => {
                for level in [-1i8, 1, 3] {
                    let t = Instant::now();
                    let outs: Vec<usize> = cuts.iter().map(|&(o, l)| zstd::bulk::compress(&data[o..o + l], level as i32).unwrap().len().min(l)).collect();
                    let secs = t.elapsed().as_secs_f64();
                    let total: usize = outs.iter().sum();
                    let ge1 = cuts.iter().zip(&outs).filter(|(c, o)| **o * 100 <= c.1 * 99).count();
                    println!("{path}: zstd{level}: gain {:.2}% ({ge1}/{} chunks >= 1%), {:.0} MB/s/core", 100.0 * (1.0 - total as f64 / data.len() as f64), cuts.len(), data.len() as f64 / 1e6 / secs);
                }
                let t = Instant::now();
                let enc: Vec<(Codec, Vec<u8>)> = cuts.iter().map(|&(o, l)| codec::compress_smart(Codec::Zstd(3), &data[o..o + l], None, Hint::Auto)).collect();
                let secs = t.elapsed().as_secs_f64();
                let total: usize = enc.iter().map(|e| e.1.len()).sum();
                let nz = enc.iter().filter(|e| e.0 != Codec::Raw).count();
                let mut out = vec![0u8; 256 << 10];
                let t = Instant::now();
                for (i, &(_, l)) in cuts.iter().enumerate() {
                    codec::decompress(enc[i].0, &enc[i].1, &mut out[..l]).unwrap();
                }
                let dsecs = t.elapsed().as_secs_f64();
                println!("{path}: compress_smart(zstd-3): gain {:.2}%, {nz}/{} chunks compressed, {:.0} MB/s/core write, {:.0} MB/s/core read", 100.0 * (1.0 - total as f64 / data.len() as f64), cuts.len(), data.len() as f64 / 1e6 / secs, data.len() as f64 / 1e6 / dsecs);
            }
            "entropy" => {
                // Gain of zstd -1 by sampled-entropy band (the store's prefilter statistic).
                let mut bands = std::collections::BTreeMap::<i32, (usize, usize, usize, usize)>::new();
                for &(o, l) in &cuts {
                    let c = &data[o..o + l];
                    let h = sampled_entropy(c);
                    let z = zstd::bulk::compress(c, -1).unwrap().len().min(l);
                    let e = bands.entry((h * 100.0) as i32 / 2 * 2).or_default();
                    e.0 += 1;
                    e.1 += l;
                    e.2 += l - z;
                    e.3 += (z * 100 <= l * 99) as usize;
                }
                for (b, (n, raw, saved, ge1)) in bands {
                    println!("{path}: H {:.2}: {n} chunks, gain {:.2}%, {ge1} >= 1%", b as f64 / 100.0, 100.0 * saved as f64 / raw as f64);
                }
            }
            _ => panic!("mode: audio | zstd | entropy"),
        }
    }
}

fn sampled_entropy(data: &[u8]) -> f64 {
    let mut hist = [0u32; 256];
    let step = (data.len() / 16384) | 1;
    let mut n = 0u32;
    let mut i = 0;
    while i < data.len() {
        hist[data[i] as usize] += 1;
        i += step;
        n += 1;
    }
    let n = n as f64;
    hist.iter().filter(|&&c| c > 0).map(|&c| { let p = c as f64 / n; -p * p.log2() }).sum()
}

/// JPEG → JPEG XL over a set of files: ratio, encode/decode per core (1-thread pool), latency of
/// one decode on a 16-thread pool (what a read waits for), and all-core throughput (one file per
/// worker, as the background job and folder prefetch run).
#[cfg(feature = "jxl")]
fn jxl(files: &[String]) {
    use kraken_core::media::jpegxl;
    let one = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let all = rayon::ThreadPoolBuilder::new().num_threads(16).build().unwrap();
    let data: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
    let total: usize = data.iter().map(|d| d.len()).sum();
    let t = Instant::now();
    let enc: Vec<Option<Vec<u8>>> = data.iter().map(|d| jpegxl::encode_jpeg(d, kraken_core::store::JXL_EFFORT, &one).ok()).collect();
    let enc1 = t.elapsed().as_secs_f64();
    let ok: Vec<usize> = (0..data.len()).filter(|&i| enc[i].is_some()).collect();
    let orig: usize = ok.iter().map(|&i| data[i].len()).sum();
    let jxl: usize = ok.iter().map(|&i| enc[i].as_ref().unwrap().len()).sum();
    let t = Instant::now();
    for &i in &ok {
        let back = jpegxl::decode_jpeg(enc[i].as_ref().unwrap(), data[i].len(), &one).unwrap();
        assert!(back == data[i], "{}: not bit-exact", files[i]);
    }
    let dec1 = t.elapsed().as_secs_f64();
    let mut lat = vec![];
    for &i in &ok {
        let t = Instant::now();
        let _ = jpegxl::decode_jpeg(enc[i].as_ref().unwrap(), data[i].len(), &all).unwrap();
        lat.push((t.elapsed().as_secs_f64() * 1e3, data[i].len()));
    }
    let t = Instant::now();
    all.install(|| ok.par_iter().for_each(|&i| { let _ = jpegxl::decode_jpeg(enc[i].as_ref().unwrap(), data[i].len(), &all).unwrap(); }));
    let decn = t.elapsed().as_secs_f64();
    let t = Instant::now();
    all.install(|| ok.par_iter().for_each(|&i| { let _ = jpegxl::transcode_verified(&data[i], kraken_core::store::JXL_EFFORT, &all); }));
    let convn = t.elapsed().as_secs_f64();
    let mb = orig as f64 / 1e6;
    let per_mb: f64 = lat.iter().map(|l| l.0).sum::<f64>() / (lat.iter().map(|l| l.1).sum::<usize>() as f64 / 1e6);
    println!("{} files, {} converted ({:.1} MB of {:.1} MB): saving {:.1}%", data.len(), ok.len(), mb, total as f64 / 1e6, 100.0 * (1.0 - jxl as f64 / orig as f64));
    println!("encode {:.1} MB/s/core; decode {:.1} MB/s/core; all cores: decode {:.0} MB/s, convert incl. verify {:.0} MB/s", mb / enc1, mb / dec1, mb / decn, mb / convn);
    println!("one decode on 16 threads: {:.1} ms per MB (median file {:.1} ms)", per_mb, { let mut v: Vec<f64> = lat.iter().map(|l| l.0).collect(); v.sort_by(f64::total_cmp); v[v.len() / 2] });
}
#[cfg(not(feature = "jxl"))]
fn jxl(_: &[String]) {}
