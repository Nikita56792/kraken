//! Resource profiles. The engine is CPU-only by design (see docs/ARCHITECTURE.md §GPU): on
//! this SoC the SSD × ratio product, not decode speed, is the bound, so profiles trade CPU
//! threads, QoS class and cache RAM — never GPU time that games/ML workloads need.
//!
//! Every profile compresses and deduplicates in real time with a zstd base codec, so the
//! content-aware transforms (BCJ, byte planes, nucleotides, dictionaries — zstd-only) and the
//! ratio are the same in every mode; profiles differ in threads, QoS, cache and zstd level only.
//! Idle-time recompression ([`Profile::recompress_level`]) later lifts fast-level records.
//!
//! Codec choice, measured with `examples/codec_corpus` (compress_smart incl. transforms, M4 Max,
//! wall GB/s on the profile's thread count; ratio over VS Code.app + Excel.app + 512 MB FASTA):
//!
//! | threads / QoS            | zstd-1      | zstd-2      | zstd-3      | lz4         |
//! |--------------------------|-------------|-------------|-------------|-------------|
//! | 4 utility (eco)          | 1.76 / 1.59 / 2.86 | 1.65 / 1.33 / 2.82 | 1.31 / 1.02 / 2.67 | 2.65 / 2.69 / 1.62 |
//! | 4 background (E-cores)   | 0.33 / – / 0.62 | 0.29 / – / 0.68 | 0.25 / – / 0.61 | 0.70 / – / 0.54 |
//! | 6 user-init. (balanced)  | 2.94 / 2.77 / 5.23 | 2.57 / 2.48 / 5.16 | 2.30 / 2.18 / 4.86 | 4.85 / 5.34 / 3.17 |
//! | 16 user-init. (max)      | 6.71 / 6.25 / 11.0 | 5.88 / 5.56 / 10.8 | 5.12 / 4.71 / 9.35 | 10.1 / 12.2 / 7.08 |
//! | ratio (all three sets)   | 2.394       | 2.454       | 2.491       | 1.734       |
//! | CPU-s per GB (VS Code)   | 2.0–2.3     | 2.3–2.7     | 2.6–3.1     | 1.2–1.5     |
//!
//! (GB/s: VS Code / Excel / FASTA.) Since the nucleotide gate accepts N gaps and the SWAR packer,
//! the FASTA column on 4 utility threads is 5.16 GB/s at 4.23× for zstd-1 vs 2.06 GB/s at 1.73×
//! for LZ4 (`after_eco_matrix` in NOTES.md). Incompressible data (HEVC, gzip, m4a) never reaches a
//! codec: the entropy verdict stores it Raw at ~13 GB/s per thread for every codec (JPEG scans at
//! 7.8–7.95 bits/byte get one zstd -1 trial, kept at ≥ 1 %; PCM audio has its own codec). LZ4 was the
//! eco codec: 28 % less space saved (1.73× vs 2.39×) for 25–35 % less CPU per GB, and it is
//! SLOWER than zstd on DNA (the nucleotide transform needs zstd). zstd-1 on 4 utility threads
//! runs 1.6–2.9 GB/s, in the range of NFS big-file writes (2–4.6 GB/s); when the E-cores alone
//! carry it (P-cores busy) every codec falls behind a fast copy anyway and the streaming ingest
//! trails the writer. So eco = zstd-1 (same ratio as balanced), balanced = zstd-1 on 6 threads
//! (2.8–5.2 GB/s), max = zstd-3 on all cores (4.7–9.4 GB/s ≥ the 4.6 GB/s NFS peak; +4 % ratio).

use crate::codec::Codec;
use anyhow::{bail, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// All cores at user-initiated QoS, large decompressed-chunk cache.
    Max,
    /// Half the P-cores, moderate cache. Default.
    Balanced,
    /// Few threads at utility QoS (E-core leaning), small cache; zstd-1 like balanced (the
    /// same real-time ratio), never idle recompression.
    Eco,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub profile: Profile,
    pub threads: usize,
    pub cache_bytes: u64,
    pub codec: Codec,
    pub cdc_min: u32,
    pub cdc_avg: u32,
    pub cdc_max: u32,
    /// Files up to this size are stored inline in the metadata B-tree (one lookup, no segment I/O).
    pub inline_max: usize,
    /// Bypass the kernel page cache for segment I/O (the engine caches decompressed data).
    pub direct_io: bool,
    pub qos: libc::qos_class_t,
    /// Reed–Solomon parity stripes per group written for every sealed segment (self-healing
    /// against bit rot): 0 disables, 1 (default, 0.4 % of segment space) … 4. Persisted per
    /// store at creation; afterwards the store's own value wins.
    pub parity: u32,
    /// Data stripes per parity group (256 × 64 KiB = one parity stripe per 16 MiB).
    pub parity_k: u32,
    /// Parity stripe size in bytes (a multiple of 64).
    pub parity_stripe: u32,
}

pub struct Hardware {
    pub p_cores: usize,
    pub e_cores: usize,
    pub ram_bytes: u64,
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let rc = unsafe { libc::sysctlbyname(cname.as_ptr(), &mut v as *mut u64 as *mut _, &mut len, std::ptr::null_mut(), 0) };
    (rc == 0).then_some(if len == 4 { v & 0xffff_ffff } else { v })
}

pub fn hardware() -> Hardware {
    let total = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
    let p = sysctl_u64("hw.perflevel0.physicalcpu").map(|v| v as usize).unwrap_or(total);
    let e = sysctl_u64("hw.perflevel1.physicalcpu").map(|v| v as usize).unwrap_or(0);
    Hardware { p_cores: p, e_cores: e, ram_bytes: sysctl_u64("hw.memsize").unwrap_or(16 << 30) }
}

impl Profile {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "max" => Profile::Max,
            "balanced" => Profile::Balanced,
            "eco" => Profile::Eco,
            _ => bail!("unknown profile {s} (max | balanced | eco)"),
        })
    }

    pub fn settings(self) -> Settings {
        let hw = hardware();
        let base = Settings {
            profile: self,
            threads: hw.p_cores + hw.e_cores,
            // Decoded chunks: macOS's own file cache keeps what was read through the disk, and
            // sequential reads are served by the daemon's prefetch; this cache only has to spare
            // re-decoding chunks read piecewise or shared by several files.
            cache_bytes: (hw.ram_bytes / 64).min(512 << 20),
            codec: Codec::Zstd(3),
            cdc_min: 16 << 10,
            cdc_avg: 64 << 10,
            cdc_max: 256 << 10,
            inline_max: 4096,
            direct_io: true,
            qos: libc::qos_class_t::QOS_CLASS_USER_INITIATED,
            parity: 1,
            parity_k: crate::store::parity::DEFAULT_K,
            parity_stripe: crate::store::parity::DEFAULT_STRIPE,
        };
        match self {
            Profile::Max => base,
            Profile::Balanced => Settings { threads: (hw.p_cores / 2).max(2), cache_bytes: (hw.ram_bytes / 128).min(256 << 20), codec: Codec::Zstd(1), ..base },
            Profile::Eco => Settings {
                threads: hw.e_cores.max(2),
                cache_bytes: (hw.ram_bytes / 256).min(128 << 20),
                codec: Codec::Zstd(1),
                qos: libc::qos_class_t::QOS_CLASS_UTILITY,
                ..base
            },
        }
    }
}

impl Profile {
    /// zstd level that idle-time recompression (`StoreInner::recompress`) lifts fast-level
    /// records to, or `None` if the profile must not spend CPU on it (eco: battery / heat).
    /// Level 9, measured on a VS Code.app store written at zstd-1 (1.35 GB unique, 0.549 GB of
    /// segments): −10.9 % segment bytes at 92 MB/s per thread (3.4 s on 6 utility threads),
    /// single-thread decode 1419 vs 1483 MB/s (unchanged). 12: −11.1 % for 2.2× the CPU. 19:
    /// −16.4 % but 11× the CPU of 9 and decode drops to 1097 MB/s, so it is not the default.
    pub fn recompress_level(self) -> Option<i8> {
        match self {
            Profile::Max | Profile::Balanced => Some(9),
            Profile::Eco => None,
        }
    }
}

impl Settings {
    pub fn parity_config(&self) -> crate::store::parity::ParityConfig {
        crate::store::parity::ParityConfig { stripe: self.parity_stripe, k: self.parity_k, p: self.parity }
    }

    pub fn thread_pool(&self) -> Result<rayon::ThreadPool> {
        let qos = self.qos;
        Ok(rayon::ThreadPoolBuilder::new()
            .num_threads(self.threads)
            .thread_name(|i| format!("kraken-io-{i}"))
            .start_handler(move |_| unsafe {
                libc::pthread_set_qos_class_self_np(qos, 0);
            })
            .build()?)
    }
}
