//! How much would these folders shrink on Kraken Disk? Samples each set (a directory tree or a
//! file) by bytes — `--points` positions spread evenly over the concatenated file sizes, 1 MiB
//! read at each (a smaller file whole) — and runs the samples through the ingest pipeline
//! (FastCDC 16/64/256 KiB, BLAKE3 dedup across the sample, `compress_smart` zstd-3 with the
//! content transforms). Unbiased per byte; dedup across files is only seen within the sample, so
//! real results are at least as good for data with many duplicates.
//!   cargo run --release --example estimate -- [--points N] <set>...
//! Prints one JSON line per set: path, bytes, files, est_stored, ratio, raw_share, sample_mb, secs.
use kraken_core::codec::{self, Codec, Hint};
use rayon::prelude::*;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn walk(p: &Path, out: &mut Vec<(PathBuf, u64)>, deadline: Instant) {
    if Instant::now() > deadline {
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    if md.is_dir() {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            walk(&e.path(), out, deadline);
        }
    } else if md.is_file() && md.len() > 0 {
        out.push((p.to_path_buf(), md.len()));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut points = 64usize;
    let mut sets = vec![];
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--points" {
            points = args[i + 1].parse().unwrap();
            i += 2;
        } else {
            sets.push(PathBuf::from(&args[i]));
            i += 1;
        }
    }
    for set in sets {
        let t0 = Instant::now();
        let mut files = vec![];
        walk(&set, &mut files, t0 + std::time::Duration::from_secs(120));
        files.sort();
        let total: u64 = files.iter().map(|f| f.1).sum();
        if total == 0 {
            println!("{}", serde_json::json!({"path": set, "bytes": 0, "files": 0}));
            continue;
        }
        // Systematic sampling over cumulative bytes: point k at (k + 0.5) * total / points.
        let mut picks: Vec<(usize, u64)> = vec![];
        let (mut fi, mut base) = (0usize, 0u64);
        for k in 0..points {
            let at = ((k as f64 + 0.5) * total as f64 / points as f64) as u64;
            while fi < files.len() && base + files[fi].1 <= at {
                base += files[fi].1;
                fi += 1;
            }
            if fi < files.len() {
                picks.push((fi, at - base));
            }
        }
        const BLOCK: u64 = 1 << 20;
        let samples: Vec<Vec<u8>> = picks
            .par_iter()
            .filter_map(|&(fi, off)| {
                let (p, size) = &files[fi];
                let (start, len) = if *size <= BLOCK { (0, *size) } else { ((off / 4096 * 4096).min(size - BLOCK), BLOCK) };
                let mut f = std::fs::File::open(p).ok()?;
                f.seek(SeekFrom::Start(start)).ok()?;
                let mut buf = vec![0u8; len as usize];
                f.read_exact(&mut buf).ok()?;
                Some(buf)
            })
            .collect();
        // Each sampled byte stands for total / sampled bytes of the set.
        let sampled: u64 = samples.iter().map(|s| s.len() as u64).sum();
        let chunks: Vec<(blake3::Hash, &[u8])> = samples
            .iter()
            .flat_map(|s| {
                if s.len() <= 4096 {
                    vec![&s[..]]
                } else {
                    fastcdc::v2020::FastCDC::new(s, 16 << 10, 64 << 10, 256 << 10).map(|c| &s[c.offset..c.offset + c.length]).collect::<Vec<_>>()
                }
            })
            .map(|c| (blake3::hash(c), c))
            .collect();
        let mut seen = HashSet::new();
        let unique: Vec<&[u8]> = chunks.iter().filter(|(h, _)| seen.insert(*h.as_bytes())).map(|(_, c)| *c).collect();
        let (stored, raw): (u64, u64) = unique
            .par_iter()
            .map(|c| {
                let (codec, enc) = codec::compress_smart(Codec::Zstd(3), c, None, Hint::Auto);
                ((enc.len() + 64) as u64, if codec == Codec::Raw { c.len() as u64 } else { 0 })
            })
            .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let ratio = sampled as f64 / stored.max(1) as f64;
        println!(
            "{}",
            serde_json::json!({
                "path": set, "bytes": total, "files": files.len(),
                "est_stored": (total as f64 / ratio) as u64, "ratio": (ratio * 100.0).round() / 100.0,
                "raw_share": ((raw as f64 / sampled.max(1) as f64) * 1000.0).round() / 1000.0,
                "sample_mb": sampled / 1_000_000, "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            })
        );
    }
}
