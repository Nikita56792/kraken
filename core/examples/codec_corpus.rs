//! Compression throughput / ratio of `compress_smart` per data set, as the ingest pipeline runs it
//! (per-file FastCDC 16/64/256 KiB, files ≤ 4 KiB whole like inline rows; no dedup):
//!   cargo run --release --example codec_corpus -- [--codecs zstd-1,lz4] [--threads N] [--qos utility]
//!       [--max-mb N] [--decode] <set>...
//! A set is a file, a directory tree, or a slice `file@<offset MB>+<len MB>`. Reported per codec:
//! stored ratio, share of chunks stored Raw, wall MB/s on N threads, MB/s per CPU-second (=
//! per-thread speed, from getrusage), and optionally single-thread decode MB/s.
use kraken_core::codec::{self, Codec, Hint};
use rayon::prelude::*;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn cpu_secs() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

fn walk(p: &Path, out: &mut Vec<PathBuf>) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    if md.is_dir() {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        v.sort();
        for c in v {
            walk(&c, out);
        }
    } else if md.is_file() {
        out.push(p.to_path_buf());
    }
}

/// Chunks of one set (owned buffers, one per chunk).
fn load(set: &str, max: u64) -> Vec<Vec<u8>> {
    let mut files: Vec<(PathBuf, u64, u64)> = vec![];
    if let Some((path, range)) = set.rsplit_once('@') {
        let (off, len) = range.split_once('+').unwrap();
        files.push((PathBuf::from(path), off.parse::<u64>().unwrap() << 20, len.parse::<u64>().unwrap() << 20));
    } else {
        let mut v = vec![];
        walk(Path::new(set), &mut v);
        files.extend(v.into_iter().map(|p| (p, 0, u64::MAX)));
    }
    let mut chunks = vec![];
    let mut total = 0u64;
    for (p, off, len) in files {
        if total >= max {
            break;
        }
        let Ok(mut f) = std::fs::File::open(&p) else { continue };
        f.seek(SeekFrom::Start(off)).unwrap();
        let mut data = vec![];
        let _ = f.take(len.min(max - total)).read_to_end(&mut data);
        total += data.len() as u64;
        if data.is_empty() {
            continue;
        }
        if data.len() <= 4096 {
            chunks.push(data);
            continue;
        }
        for c in fastcdc::v2020::FastCDC::new(&data, 16 << 10, 64 << 10, 256 << 10) {
            chunks.push(data[c.offset..c.offset + c.length].to_vec());
        }
    }
    chunks
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut codecs = vec![Codec::Zstd(1)];
    let mut threads = 0usize;
    let mut qos = libc::qos_class_t::QOS_CLASS_USER_INITIATED;
    let mut max = u64::MAX;
    let mut decode = false;
    let mut sets = vec![];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--codecs" => { i += 1; codecs = args[i].split(',').map(|c| match c.strip_prefix("zstd=") { Some(l) => Codec::Zstd(l.parse().unwrap()), None => Codec::parse(c).unwrap() }).collect(); }
            "--threads" => { i += 1; threads = args[i].parse().unwrap(); }
            "--qos" => { i += 1; qos = match args[i].as_str() { "utility" => libc::qos_class_t::QOS_CLASS_UTILITY, "background" => libc::qos_class_t::QOS_CLASS_BACKGROUND, _ => libc::qos_class_t::QOS_CLASS_USER_INITIATED }; }
            "--max-mb" => { i += 1; max = args[i].parse::<u64>().unwrap() << 20; }
            "--decode" => decode = true,
            s => sets.push(s.to_string()),
        }
        i += 1;
    }
    let threads = if threads == 0 { std::thread::available_parallelism().unwrap().get() } else { threads };
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).start_handler(move |_| unsafe { libc::pthread_set_qos_class_self_np(qos, 0); }).build().unwrap();
    println!("{:<34} {:>8} {:>9} {:>8} {:>6} {:>9} {:>11} {:>9}{}", "set", "codec", "MB", "ratio", "raw%", "wall MB/s", "MB/s/thread", "CPU-s/GB", if decode { "  decode MB/s (1 thr)" } else { "" });
    let mut totals: Vec<(u64, u64)> = vec![(0, 0); codecs.len()];
    for set in &sets {
        let chunks = load(set, max);
        let bytes: u64 = chunks.iter().map(|c| c.len() as u64).sum();
        let label: String = Path::new(set.split('@').next().unwrap()).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let label = if set.contains('@') { format!("{}@{}", label.chars().take(16).collect::<String>(), set.rsplit('@').next().unwrap()) } else { label };
        for (ci, &c) in codecs.iter().enumerate() {
            let (c0, t0) = (cpu_secs(), Instant::now());
            let enc: Vec<(Codec, Vec<u8>)> = pool.install(|| chunks.par_iter().map(|d| codec::compress_smart(c, d, None, Hint::Auto)).collect());
            let (wall, cpu) = (t0.elapsed().as_secs_f64(), cpu_secs() - c0);
            let stored: u64 = enc.iter().map(|e| e.1.len() as u64).sum();
            let raw: u64 = enc.iter().zip(&chunks).filter(|(e, _)| e.0 == Codec::Raw).map(|(_, d)| d.len() as u64).sum();
            totals[ci].0 += bytes;
            totals[ci].1 += stored;
            if std::env::var("ENTROPY_HIST").is_ok() {
                // outcome by full-chunk entropy bucket: (chunks, bytes, raw chunks, stored bytes)
                let mut h = [(0u64, 0u64, 0u64, 0u64); 9];
                for (e, d) in enc.iter().zip(&chunks) {
                    let b = (kraken_core::transform::entropy(d) * 10.0) as i64 - 72; // 7.2 .. 8.0 in 0.1 steps
                    let b = b.clamp(0, 8) as usize;
                    h[b].0 += 1; h[b].1 += d.len() as u64; h[b].2 += (e.0 == Codec::Raw) as u64; h[b].3 += e.1.len() as u64;
                }
                for (i, x) in h.iter().enumerate() {
                    if x.0 > 0 { println!("    H {}{:.1}: {:6} chunks {:8.1} MB, raw {:6}, gain {:5.2}%", if i == 0 { "<=" } else { "  " }, 7.2 + i as f64 / 10.0, x.0, x.1 as f64 / 1e6, x.2, 100.0 - x.3 as f64 * 100.0 / x.1 as f64); }
                }
            }
            let mb = bytes as f64 / 1e6;
            let mut dec = String::new();
            if decode {
                let t = Instant::now();
                let mut out = vec![0u8; 256 << 10];
                for ((cc, e), d) in enc.iter().zip(&chunks) {
                    codec::decompress(*cc, e, &mut out[..d.len()]).unwrap();
                }
                dec = format!("  {:9.0}", mb / t.elapsed().as_secs_f64());
            }
            println!("{:<34} {:>8} {:>9.1} {:>8.3} {:>5.1}% {:>9.0} {:>11.0} {:>9.2}{}", label.chars().take(34).collect::<String>(), format!("{c:?}").replace("Zstd(", "zstd-").replace(')', ""), mb, bytes as f64 / stored.max(1) as f64, raw as f64 * 100.0 / bytes.max(1) as f64, mb / wall, mb / cpu, cpu / (mb / 1000.0), dec);
        }
    }
    for (ci, c) in codecs.iter().enumerate() {
        println!("TOTAL {c:?}: {:.1} MB → {:.1} MB stored (ratio {:.4})", totals[ci].0 as f64 / 1e6, totals[ci].1 as f64 / 1e6, totals[ci].0 as f64 / totals[ci].1.max(1) as f64);
    }
}
