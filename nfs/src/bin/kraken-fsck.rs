//! Namespace consistency check + scrub for a Kraken store (the CLI in core/ is owned elsewhere;
//! this exposes `Store::fsck` until it grows a `kraken fsck` subcommand).
//!   kraken-fsck <store> [--no-scrub] [--seal]   (--seal: run one sealer pass first, seal_after=0)
use kraken_core::profile::Profile;
use kraken_core::store::{SealConfig, Store};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: kraken-fsck <store> [--no-scrub] [--seal]");
        std::process::exit(2);
    }
    let mut s = Profile::Balanced.settings();
    s.cache_bytes = 64 << 20;
    let st = Store::open(std::path::Path::new(&args[1]), s)?;
    if args.iter().any(|a| a == "--seal") {
        let t0 = std::time::Instant::now();
        let r = st.seal_pass(&SealConfig { seal_after: std::time::Duration::ZERO, ..Default::default() })?;
        println!("seal pass: {} sealed ({:.3} GB, {} inline), {} declined, {} raced, {} vanished, {} failed, {} new chunks, {:.3} GB stored, {:.1}s",
            r.sealed, r.sealed_bytes as f64 / 1e9, r.inline, r.declined, r.raced, r.vanished, r.failed.len(), r.chunks_new, r.stored_bytes as f64 / 1e9, t0.elapsed().as_secs_f64());
    }
    let t0 = std::time::Instant::now();
    let (problems, inodes, dirents, extents) = st.fsck()?;
    println!("fsck: {inodes} inodes, {dirents} dirents, {extents} extents, {} problems ({:.2}s)", problems.len(), t0.elapsed().as_secs_f64());
    for p in problems.iter().take(30) {
        println!("  {p}");
    }
    let x = st.stats()?;
    println!("hot: {} files, {:.3} GB logical, {:.3} GB on disk, {} declined; copy-on-write: {} files, {:.3} GB overlay ranges; garbage: {} chunks, {:.3} GB; unindexed segment bytes {:.3} GB",
        x.hot_files, x.hot_bytes as f64 / 1e9, x.hot_disk_bytes as f64 / 1e9, x.hot_declined, x.cow_files, x.cow_bytes as f64 / 1e9, x.garbage_chunks, x.garbage_bytes as f64 / 1e9, x.unindexed_bytes as f64 / 1e9);
    let on_disk = x.segment_bytes + x.metadata_bytes + x.hot_disk_bytes;
    println!("space: logical {:.3} GB -> on disk {:.3} GB (segments {:.3} + hot {:.3} + metadata {:.3}) = {:.2}x",
        x.logical_bytes as f64 / 1e9, on_disk as f64 / 1e9, x.segment_bytes as f64 / 1e9, x.hot_disk_bytes as f64 / 1e9, x.metadata_bytes as f64 / 1e9, x.logical_bytes as f64 / on_disk.max(1) as f64);
    let mut bad = !problems.is_empty();
    if !args.iter().any(|a| a == "--no-scrub") {
        let t0 = std::time::Instant::now();
        let (n, bytes, errors) = st.scrub()?;
        println!("scrub: {n} chunks, {:.2} GB in {:.1}s: {} errors", bytes as f64 / 1e9, t0.elapsed().as_secs_f64(), errors.len());
        for e in errors.iter().take(20) {
            println!("  {e}");
        }
        bad |= !errors.is_empty();
    }
    if bad {
        std::process::exit(1);
    }
    Ok(())
}
