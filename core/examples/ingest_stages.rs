//! Per-stage throughput of the ingest pipeline on one file (read → CDC → BLAKE3 → compress):
//!   cargo run --release --example ingest_stages -- <file> [max_mb]
use kraken_core::codec::{self, Codec, Hint};
use rayon::prelude::*;
use std::io::Read;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = &args[1];
    let max = args.get(2).and_then(|s| s.parse::<usize>().ok()).unwrap_or(2048) << 20;
    let mut data = Vec::new();
    std::fs::File::open(path).unwrap().take(max as u64).read_to_end(&mut data).unwrap();
    let mb = data.len() as f64 / 1e6;
    let rate = |t: Instant| format!("{:7.0} MB/s", mb / t.elapsed().as_secs_f64());

    let t = Instant::now();
    let chunks: Vec<(usize, usize)> = fastcdc::v2020::FastCDC::new(&data, 16 << 10, 64 << 10, 256 << 10).map(|c| (c.offset, c.length)).collect();
    println!("{} MB, {} chunks", mb as u64, chunks.len());
    println!("CDC (1 thread)               {}", rate(t));

    let t = Instant::now();
    let _: Vec<[u8; 32]> = chunks.iter().map(|&(o, l)| *blake3::hash(&data[o..o + l]).as_bytes()).collect();
    println!("BLAKE3 (1 thread)            {}", rate(t));
    let t = Instant::now();
    let _: Vec<[u8; 32]> = chunks.par_iter().map(|&(o, l)| *blake3::hash(&data[o..o + l]).as_bytes()).collect();
    println!("BLAKE3 (all threads)         {}", rate(t));

    if std::env::var("NUC").is_ok() { nuc_variants(&data, &chunks); return; }
    for c in [Codec::Zstd(1), Codec::Zstd(3), Codec::Lz4] {
        let t = Instant::now();
        let out: usize = chunks.iter().take(chunks.len().min(400)).map(|&(o, l)| codec::compress_smart(c, &data[o..o + l], None, Hint::Auto).1.len()).sum();
        let raw: usize = chunks.iter().take(chunks.len().min(400)).map(|&(_, l)| l).sum();
        println!("compress_smart {:?} (1 thread, first 400 chunks) {:7.0} MB/s ratio {:.2}", c, raw as f64 / 1e6 / t.elapsed().as_secs_f64(), raw as f64 / out as f64);
        let t = Instant::now();
        let out: usize = chunks.par_iter().map(|&(o, l)| codec::compress_smart(c, &data[o..o + l], None, Hint::Auto).1.len()).sum();
        println!("compress_smart {:?} (all threads)  {}  ratio {:.2}", c, rate(t), data.len() as f64 / out as f64);
    }
}

#[allow(dead_code)]
pub fn nuc_variants(data: &[u8], chunks: &[(usize, usize)]) {
    use kraken_core::transform;
    let t = Instant::now();
    let (mut nuc_only, mut plain_only, mut best, mut raw, mut dna_chunks) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let res: Vec<(usize, usize, usize, f64)> = chunks.par_iter().map(|&(o, l)| {
        let d = &data[o..o + l];
        let plain = zstd::bulk::compress(d, 1).unwrap().len();
        let probe = transform::nuc_probe(d);
        let nuc = if probe >= 0.9 { zstd::bulk::compress(&transform::nuc_encode(d), 1).unwrap().len() } else { usize::MAX };
        (l, plain, nuc, probe)
    }).collect();
    for (l, p, n, probe) in &res {
        raw += l; plain_only += p; if *n != usize::MAX { dna_chunks += 1; nuc_only += n; best += (*n).min(*p); } else { nuc_only += p; best += p; }
        let _ = probe;
    }
    println!("DNA chunks {dna_chunks}/{}: plain zstd-1 {:.3}x, nuc-only {:.3}x, best-of-both {:.3}x ({:.0} ms)", res.len(), raw as f64 / plain_only as f64, raw as f64 / nuc_only as f64, raw as f64 / best as f64, t.elapsed().as_millis());
    let mut hist = [0usize; 5];
    for (_, p, n, _) in &res { if *n != usize::MAX { let r = *p as f64 / *n as f64; hist[if r < 0.9 {0} else if r < 1.0 {1} else if r < 1.1 {2} else if r < 1.3 {3} else {4}] += 1; } }
    println!("plain/nuc size ratio histogram (<0.9 plain much better, 0.9-1, 1-1.1, 1.1-1.3, >1.3 nuc much better): {:?}", hist);
}
