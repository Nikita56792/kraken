//! Distribution of packed-nucleotide size (zstd-1, % of input) per CDC chunk, and how often plain
//! zstd would win: `cargo run --release --example nuc_accept -- <fasta>`.
use kraken_core::transform::{nuc_encode, nuc_gate};
use rayon::prelude::*;

fn main() {
    let data = std::fs::read(std::env::args().nth(1).unwrap()).unwrap();
    let chunks: Vec<(usize, usize)> = fastcdc::v2020::FastCDC::new(&data, 16 << 10, 64 << 10, 256 << 10).map(|c| (c.offset, c.length)).collect();
    let res: Vec<(usize, usize, usize)> = chunks.par_iter().filter(|&&(o, l)| nuc_gate(&data[o..o + l])).map(|&(o, l)| {
        let d = &data[o..o + l];
        (l, zstd::bulk::compress(&nuc_encode(d), 1).unwrap().len(), zstd::bulk::compress(d, 1).unwrap().len())
    }).collect();
    let mut hist = [0usize; 8];
    let (mut plain_wins, mut above28, mut loss_if_packed) = (0, 0, 0i64);
    for &(l, n, p) in &res {
        let pct = n * 100 / l;
        hist[(pct / 5).saturating_sub(3).min(7)] += 1;
        if pct > 28 { above28 += 1; }
        if p < n { plain_wins += 1; loss_if_packed += (n - p) as i64; }
    }
    println!("{} gated chunks; packed % buckets <20,20-25,25-30,30-35,35-40,40-45,45-50,>=50: {:?}", res.len(), hist);
    println!("above 28 %: {above28}; plain smaller: {plain_wins} (packed-only would cost {} bytes of {} stored)", loss_if_packed, res.iter().map(|r| r.1).sum::<usize>());
}
