//! Nucleotide codec speed on a FASTA file or a synthetic genome:
//!   cargo run --release --example nuc_bench -- [<fasta> | --synthetic MB] [--write <out.fa>]
//! The synthetic genome imitates an assembly: 60-column lines, one header per "chromosome", ~45 %
//! soft-masked (lower-case) interspersed repeats that are mutated copies of a repeat library,
//! a GC-skewed Markov background, and N gaps (telomere caps + scaffold gaps of 100 b .. 50 kb).
use kraken_core::codec::{self, Codec, Hint};
use kraken_core::transform::{nuc_decode, nuc_encode, nuc_probe};
use rayon::prelude::*;
use std::time::Instant;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
    fn below(&mut self, n: u64) -> u64 { self.next() % n.max(1) }
}

pub fn synthetic_genome(bytes: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    // repeat library: 300 families of 100 b .. 6 kb (Alu ~300 b, L1 fragments up to 6 kb)
    let lib: Vec<Vec<u8>> = (0..300).map(|i| {
        let len = if i % 5 == 0 { 1000 + r.below(5000) } else { 100 + r.below(400) } as usize;
        (0..len).map(|_| b"ACGT"[r.below(4) as usize]).collect()
    }).collect();
    let mut seq = Vec::with_capacity(bytes);
    let mut prev = 0usize;
    let target = bytes * 60 / 61;
    let mut chrom_left = 0usize;
    let mut chroms = Vec::new();
    while seq.len() < target {
        if chrom_left == 0 {
            chroms.push(seq.len());
            chrom_left = (target / 24).max(1 << 20);
            seq.extend(std::iter::repeat_n(b'N', 10_000));
        }
        let before = seq.len();
        match r.below(100) {
            0..=44 => {
                // soft-masked repeat: mutated (5-20 %) fragment of a library element
                let e = &lib[r.below(lib.len() as u64) as usize];
                let a = r.below(e.len() as u64 / 2) as usize;
                let b = a + 50 + r.below((e.len() - a).saturating_sub(50) as u64 + 1) as usize;
                let div = 5 + r.below(16);
                for &c in &e[a..b.min(e.len())] {
                    let c = if r.below(100) < div { b"ACGT"[r.below(4) as usize] } else { c };
                    seq.push(c.to_ascii_lowercase());
                }
            }
            45 => {
                let n = if r.below(10) == 0 { 10_000 + r.below(40_000) } else { 100 + r.below(900) } as usize;
                seq.extend(std::iter::repeat_n(b'N', n));
            }
            _ => {
                // unique sequence: order-1 Markov background, ~41 % GC, CpG depleted
                for _ in 0..(200 + r.below(2000)) {
                    let x = r.below(1000);
                    let c = match (prev, x) {
                        (1, 0..=309) => 0, (1, 310..=519) => 1, (1, 520..=559) => 2, (1, _) => 3,
                        (_, 0..=294) => 0, (_, 295..=499) => 1, (_, 500..=704) => 2, _ => 3,
                    };
                    prev = c;
                    seq.push(b"ACGT"[c]);
                }
            }
        }
        chrom_left = chrom_left.saturating_sub(seq.len() - before);
    }
    seq.truncate(target);
    let mut out = Vec::with_capacity(bytes + 1024);
    let mut ci = 0;
    for (i, line) in seq.chunks(60).enumerate() {
        if ci < chroms.len() && chroms[ci] <= i * 60 {
            out.extend_from_slice(format!(">chr{} synthetic assembly\n", ci + 1).as_bytes());
            ci += 1;
        }
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let data = if args.get(1).map(String::as_str) == Some("--synthetic") {
        let mb: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(256);
        synthetic_genome(mb << 20, 0x5EED)
    } else {
        std::fs::read(&args[1]).unwrap()
    };
    if let Some(i) = args.iter().position(|a| a == "--write") {
        std::fs::write(&args[i + 1], &data).unwrap();
        println!("wrote {} bytes to {}", data.len(), args[i + 1]);
        return;
    }
    let chunks: Vec<(usize, usize)> = fastcdc::v2020::FastCDC::new(&data, 16 << 10, 64 << 10, 256 << 10).map(|c| (c.offset, c.length)).collect();
    let mb = data.len() as f64 / 1e6;
    let dna: Vec<&[u8]> = chunks.iter().map(|&(o, l)| &data[o..o + l]).filter(|c| nuc_probe(c) >= 0.9).collect();
    let dna_mb = dna.iter().map(|c| c.len()).sum::<usize>() as f64 / 1e6;
    println!("{:.0} MB, {} chunks, {} nucleotide chunks ({:.0} MB)", mb, chunks.len(), dna.len(), dna_mb);
    let best = |f: &dyn Fn() -> f64| (0..3).map(|_| f()).fold(f64::MAX, f64::min);
    let enc: Vec<Vec<u8>> = dna.iter().map(|c| nuc_encode(c)).collect();
    let t = best(&|| { let t = Instant::now(); let n: usize = dna.iter().map(|c| nuc_encode(c).len()).sum(); std::hint::black_box(n); t.elapsed().as_secs_f64() });
    println!("nuc_encode (1 thread)          {:7.0} MB/s", dna_mb / t);
    let t = best(&|| {
        let t = Instant::now();
        let mut out = vec![0u8; 256 << 10];
        for (c, e) in dna.iter().zip(&enc) { nuc_decode(e, &mut out[..c.len()]).unwrap(); }
        std::hint::black_box(&out);
        t.elapsed().as_secs_f64()
    });
    println!("nuc_decode (1 thread)          {:7.0} MB/s", dna_mb / t);
    let t = Instant::now();
    let n: u32 = dna.iter().map(|c| kraken_core::transform::bcj64_probe(c).density).sum();
    std::hint::black_box(n);
    println!("  stage: bcj64_probe           {:7.0} MB/s", dna_mb / t.elapsed().as_secs_f64());
    for level in [1i32, 3] {
        let t = Instant::now();
        let n: usize = enc.iter().map(|e| zstd::bulk::compress(e, level).unwrap().len()).sum();
        println!("  stage: zstd-{level} on packed      {:7.0} MB/s of input bases ({:.3} bits/base)", dna_mb / t.elapsed().as_secs_f64(), n as f64 * 8.0 / (dna_mb * 1e6));
    }
    let t = Instant::now();
    let n: usize = dna.iter().map(|c| codec::compress_smart(Codec::Zstd(1), c, None, Hint::Auto).1.len()).sum();
    std::hint::black_box(n);
    println!("  stage: compress_smart zstd-1 on nucleotide chunks only {:7.0} MB/s", dna_mb / t.elapsed().as_secs_f64());
    let other: Vec<&[u8]> = chunks.iter().map(|&(o, l)| &data[o..o + l]).filter(|c| nuc_probe(c) < 0.9).collect();
    let other_mb = other.iter().map(|c| c.len()).sum::<usize>() as f64 / 1e6;
    let t = Instant::now();
    let n: usize = other.iter().map(|c| codec::compress_smart(Codec::Zstd(1), c, None, Hint::Auto).1.len()).sum();
    println!("  stage: compress_smart zstd-1 on the other {} chunks ({:.0} MB) {:7.0} MB/s ratio {:.2}", other.len(), other_mb, other_mb / t.elapsed().as_secs_f64(), other_mb * 1e6 / n as f64);
    for level in [1i8, 3] {
        let t = Instant::now();
        let enc: Vec<(Codec, Vec<u8>)> = chunks.iter().map(|&(o, l)| codec::compress_smart(Codec::Zstd(level), &data[o..o + l], None, Hint::Auto)).collect();
        let secs = t.elapsed().as_secs_f64();
        let stored: usize = enc.iter().map(|e| e.1.len()).sum();
        let nuc = enc.iter().filter(|e| matches!(e.0, Codec::Nuc(_))).count();
        let t = Instant::now();
        let mut out = vec![0u8; 256 << 10];
        for ((_, l), (c, e)) in chunks.iter().zip(&enc) { codec::decompress(*c, e, &mut out[..*l]).unwrap(); }
        let dsecs = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let _: usize = chunks.par_iter().map(|&(o, l)| codec::compress_smart(Codec::Zstd(level), &data[o..o + l], None, Hint::Auto).1.len()).sum();
        let psecs = t.elapsed().as_secs_f64();
        let plain: usize = chunks.par_iter().map(|&(o, l)| codec::compress(Codec::Zstd(level), &data[o..o + l]).1.len()).sum();
        println!("compress_smart zstd-{level}: 1 thread {:6.0} MB/s, all threads {:6.0} MB/s, decode 1 thread {:6.0} MB/s, ratio {:.3} ({} Nuc chunks; plain zstd-{level} {:.3})",
            mb / secs, mb / psecs, mb / dsecs, data.len() as f64 / stored as f64, nuc, data.len() as f64 / plain as f64);
    }
}
