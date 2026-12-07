use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use kraken_core::codec::Codec;
use kraken_core::meta::Kind;
use kraken_core::profile::{Profile, Settings};
use kraken_core::store::Store;
use rayon::prelude::*;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

#[derive(Parser)]
#[command(name = "kraken", version, about = "Compressed + deduplicated verified store (engine CLI)")]
struct Cli {
    /// Resource profile: max | balanced | eco (default balanced); `disk` commands also take auto
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Write codec override: raw | lz4 | zstd-N
    #[arg(long, global = true)]
    codec: Option<String>,
    /// Decompressed chunk cache size override (MB); 0 disables
    #[arg(long, global = true)]
    cache_mb: Option<u64>,
    /// Worker threads override
    #[arg(long, global = true)]
    threads: Option<usize>,
    /// Reed–Solomon parity stripes per 256-stripe group for new stores (0 = off, 1 = default
    /// 0.4 %, up to 4); an existing store keeps the geometry it was created with
    #[arg(long, global = true, value_name = "P")]
    parity: Option<u32>,
    /// Config file: Tier 1 service (default ~/Library/Application Support/Kraken/tier1.toml) or,
    /// for `disk`, the disk config (default ~/Library/Application Support/Kraken/disk.toml)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// One incremental run over the configured paths (what the LaunchAgent executes)
    RunOnce {
        /// Report what would change; touch neither files nor state
        #[arg(long)] dry_run: bool,
        /// Ignore the power / thermal / memory policy for this run
        #[arg(long)] force: bool,
        /// Print nothing but errors (the JSON summary still goes to the log)
        #[arg(long)] quiet: bool,
    },
    /// Write ~/Library/LaunchAgents/<label>.plist and load it (launchctl bootstrap)
    Install {
        #[arg(long, default_value = kraken_core::service::DEFAULT_LABEL)] label: String,
    },
    /// Unload the agent (launchctl bootout) and remove its plist; config, state and log stay
    Uninstall {
        #[arg(long, default_value = kraken_core::service::DEFAULT_LABEL)] label: String,
    },
    /// Last run, cumulative savings, next run, whether the agent is loaded, current conditions
    Status {
        #[arg(long, default_value = kraken_core::service::DEFAULT_LABEL)] label: String,
    },
    /// Show the config path (default), or --init to write a commented default config
    Config {
        /// Write a default config with an empty path list (refuses to overwrite)
        #[arg(long)] init: bool,
        /// Print the config file
        #[arg(long)] show: bool,
    },
}

#[derive(Subcommand)]
enum DiskCmd {
    /// Create (or update) the disk: store, config, LaunchAgent; waits until it is mounted.
    /// Re-running updates the config and restarts the agent. Takes --profile auto|max|balanced|eco
    Setup {
        /// Store directory (default ~/Library/Kraken/Disk)
        #[arg(long)] store: Option<PathBuf>,
        /// Where the volume appears (default ~/<name>; Finder shows this folder's name)
        #[arg(long)] mountpoint: Option<PathBuf>,
        /// Volume name (default "Kraken Disk")
        #[arg(long)] name: Option<String>,
        /// Loopback NFS port (default 11111)
        #[arg(long)] port: Option<u16>,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        /// Seconds to wait for the mount
        #[arg(long, default_value_t = 120)] wait: u64,
    },
    /// Run the supervisor in the foreground (what the LaunchAgent executes): server + mount
    Serve,
    /// Mounted?, space, savings, pending, health, last scrub, pids
    Status {
        #[arg(long)] json: bool,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        /// Target macOS user (when running as root / for a boot LaunchDaemon)
        #[arg(long)] user: Option<String>,
    },
    /// Change the resource profile: auto | max | balanced | eco (applied live where possible)
    SetProfile {
        profile: String,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
    /// Choose the front-end: auto (kext when loaded, else NFS) | kext | nfs. A running disk served
    /// by the other one is remounted at the same place (refused while files on it are open)
    SetFrontend {
        frontend: String,
        /// Remount even while programs have files on the volume open
        #[arg(long)] force: bool,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
        #[arg(long, default_value_t = 120)] wait: u64,
    },
    /// Set an option: `jpeg-xl on|off`, `fast-unpack on|off|auto`, or `kext-<feature> on|off`
    SetOption {
        name: String,
        value: String,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
    /// What storing photos as JPEG XL would free (option off: a sample of the photos is encoded
    /// for real) or cost (option on: exact)
    EstimateJpegXl {
        #[arg(long)] json: bool,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
    /// Rename the disk (the name Finder shows); its path stays, so links into it keep working.
    /// Renaming it in Finder does the same
    Rename {
        name: String,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
    /// Unmount and stop; stays stopped (also across logins) until `start`
    Stop {
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
        /// Refuse (exit 1, nothing stopped) while programs use files on the disk (the installer,
        /// before it replaces the kext)
        #[arg(long)] if_idle: bool,
    },
    /// Start and mount again
    Start {
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
        #[arg(long, default_value_t = 120)] wait: u64,
    },
    /// Update an installed disk to this build's binaries: the running supervisor hands the mounted
    /// volume over to them in a few seconds (no unmount; open files keep working). What the
    /// installer runs. With the kext front-end the disk is restarted instead (refused while files
    /// on it are open unless --force)
    Upgrade {
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
        #[arg(long, default_value_t = 120)] wait: u64,
        #[arg(long)] force: bool,
    },
    /// Space map: size, bytes on the SSD and compression of every folder (large files listed on
    /// their own, the other files of a folder as one entry)
    Usage {
        /// Folder on the disk (default: the whole disk)
        #[arg(default_value = "/")] path: String,
        /// Levels of subfolders to show
        #[arg(long, default_value_t = 1)] depth: u32,
        /// Largest entries per folder (the rest summed)
        #[arg(long, default_value_t = 30)] limit: usize,
        /// Sort entries by logical size or on-SSD stored bytes: logical | stored
        #[arg(long, value_name = "KEY")] sort: Option<String>,
        /// Force the running server to rebuild the space map
        #[arg(long)] refresh: bool,
        /// Emit live progress lines ("progress: <pct> <stage>") on stderr while building the map
        #[arg(long)] progress: bool,
        #[arg(long)] json: bool,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
    /// Find (and with --apply, delete) obsolete format-upgrade and snapshot backup files in the store
    CleanBackups {
        /// Delete the obsolete backup files (dry run by default)
        #[arg(long)] apply: bool,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
    /// Offline compaction of kraken.redb (reclaims free DB pages; disk must be stopped)
    CompactDb {
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
    /// Boot-time LaunchDaemon (/Library/LaunchDaemons): mounts the disk before user login
    BootDaemon {
        #[command(subcommand)]
        cmd: BootDaemonCmd,
    },
    /// Remove the LaunchAgent and its binary copies; the store, config and logs stay
    Uninstall {
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        #[arg(long)] user: Option<String>,
    },
}

#[derive(Subcommand)]
enum BootDaemonCmd {
    /// Print the /Library/LaunchDaemons plist to stdout without installing it
    Render {
        /// macOS username the daemon runs as (default: invoking user)
        #[arg(long)] user: Option<String>,
        /// macOS group name (default: user's primary group)
        #[arg(long)] group: Option<String>,
    },
    /// Show whether the boot LaunchDaemon is installed and loaded
    Status {
        /// macOS username (default: invoking user)
        #[arg(long)] user: Option<String>,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
    },
    /// Install /Library/LaunchDaemons/com.kraken.disk.<user>.plist (requires sudo; disables
    /// the per-user LaunchAgent so both never run at once)
    Install {
        /// macOS username the daemon runs as (default: invoking user)
        #[arg(long)] user: Option<String>,
        /// macOS group name (default: user's primary group)
        #[arg(long)] group: Option<String>,
        #[arg(long, default_value = kraken_core::disk::DEFAULT_LABEL)] label: String,
        /// Seconds to wait for the mount
        #[arg(long, default_value_t = 120)] wait: u64,
        /// Restart even while programs have files on a live kext volume open
        #[arg(long)] force: bool,
    },
    /// Unload and remove /Library/LaunchDaemons/com.kraken.disk.<user>.plist (requires sudo)
    Uninstall {
        /// macOS username (default: invoking user)
        #[arg(long)] user: Option<String>,
    },
}

#[derive(Subcommand)]
enum FastCmd {
    /// Compress apps/folders in-place on local APFS via kernel decmpfs (instant transparent read,
    /// zero kext required; applies by default unless --dry-run)
    Compress {
        #[arg(required = true)] paths: Vec<PathBuf>,
        /// decmpfs codec: lzfse (default, safest) | lzbitmap | auto
        #[arg(long, default_value = "lzfse")] codec: String,
        /// Skip APFS clone deduplication
        #[arg(long)] no_dedup: bool,
        /// Apply in place (default; accepted for compatibility)
        #[arg(long)] apply: bool,
        /// Preview savings without modifying any files
        #[arg(long)] dry_run: bool,
        /// Emit live newline-delimited JSON progress and final summary
        #[arg(long)] json: bool,
    },
    /// Immediately unpack APFS-compressed files back to raw uncompressed APFS
    Decompress {
        #[arg(required = true)] paths: Vec<PathBuf>,
        /// Preview what would be unpacked without modifying any files
        #[arg(long)] dry_run: bool,
        /// Emit live newline-delimited JSON progress and final summary
        #[arg(long)] json: bool,
    },
    /// Report compressed vs uncompressed files, logical vs on-SSD bytes, and ratio on local APFS
    Status {
        #[arg(required = true)] paths: Vec<PathBuf>,
        /// Output JSON
        #[arg(long)] json: bool,
    },
}

#[derive(Subcommand)]
enum ParityCmd {
    /// Write <store>/parity/NNNNNNNN.par for every sealed segment that lacks a current one
    Build {
        store: PathBuf,
        /// Segments encoded in parallel (default: worker threads)
        #[arg(long)] jobs: Option<usize>,
        /// Change the store's geometry first: parity stripes per group (0 disables, max 4)
        #[arg(long, value_name = "P")] parity: Option<u32>,
        /// Change the store's geometry first: data stripes per group
        #[arg(long, value_name = "K")] stripes_per_group: Option<u32>,
        /// Rebuild every sidecar even if it is current
        #[arg(long)] force: bool,
    },
    /// Coverage and overhead of the parity sidecars
    Status { store: PathBuf },
    /// Verify every 64 KiB stripe of every sealed segment against its sidecar (no decoding:
    /// one sequential read); --repair reconstructs damaged stripes and rewrites them in place
    Verify {
        store: PathBuf,
        #[arg(long)] repair: bool,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an empty store
    Init { store: PathBuf },
    /// Import a directory tree as /<name>
    Import { store: PathBuf, src: PathBuf, #[arg(long)] name: Option<String> },
    /// List a directory
    Ls { store: PathBuf, #[arg(default_value = "/")] path: String },
    /// Write a file's contents to stdout
    Cat { store: PathBuf, path: String },
    /// Byte-for-byte comparison of the store against the original tree
    Check { store: PathBuf, src: PathBuf, #[arg(long)] name: Option<String> },
    /// Verify every chunk: record checksums, BLAKE3 content hash, refcounts. With --repair,
    /// damaged stripes are first reconstructed from parity and rewritten in place (after every
    /// touched record re-verified: payload xxh3 and BLAKE3 chunk id); what cannot be repaired
    /// is reported with the files it belongs to
    Scrub {
        store: PathBuf,
        #[arg(long)] repair: bool,
    },
    /// Space accounting (segments + hot tier + metadata); --json uses the field names of
    /// `kraken disk status --json`
    Stats { store: PathBuf, #[arg(long)] json: bool },
    /// Seal every hot file now (compress + dedup into the store); use after bulk writes
    Seal { store: PathBuf, #[arg(long, default_value_t = 0.05)] min_gain: f64 },
    /// Namespace consistency check (every dirent → inode, extent → chunk, refcounts) + optional scrub
    Fsck { store: PathBuf, #[arg(long)] no_scrub: bool },
    /// Rebuild the chunk table from segment headers (recovery after metadata damage)
    RebuildIndex { store: PathBuf },
    /// Train per-class zstd dictionaries for small files from a sample tree into <store>/dicts
    /// (write-once; back up dicts/ together with segments/). New writes use them.
    TrainDicts { store: PathBuf, sample_tree: PathBuf },
    /// Reclaim segment space: rewrite segments dominated by garbage (unreferenced chunks) or
    /// unindexed bytes (crash leftovers), keeping only live records
    Compact {
        store: PathBuf,
        /// Compact a segment once this fraction of its bytes is garbage or unindexed
        #[arg(long, default_value_t = 0.5)] min_garbage_fraction: f64,
        /// Show what would be compacted; change nothing
        #[arg(long)] dry_run: bool,
        /// Test hook: print stage markers and pause this long at each stage
        #[arg(long, hide = true, default_value_t = 0)] stage_pause_ms: u64,
    },
    /// Offline redb compaction for a stopped store (reclaims free pages in kraken.redb)
    CompactDb { store: PathBuf },
    /// Deep-recompress records written at a fast level (zstd-1/3, lz4) at a high zstd level,
    /// keeping the content transforms; crash-safe, resumable (persistent cursor), bounded per call
    Recompress {
        store: PathBuf,
        /// Target zstd level
        #[arg(long, default_value_t = 9)] level: i8,
        /// Examine at most this many GB of segments in this run (the next run resumes)
        #[arg(long, default_value_t = 1024.0)] max_gb: f64,
        /// Rewrite a segment only if this share of its live bytes is saved
        #[arg(long, default_value_t = 0.03)] min_saving: f64,
        /// Report what would be saved; change nothing
        #[arg(long)] dry_run: bool,
        /// Test hook: print stage markers and pause this long at each stage
        #[arg(long, hide = true, default_value_t = 0)] stage_pause_ms: u64,
    },
    /// Instant copy-on-write snapshot of the metadata DB
    Snapshot { store: PathBuf },
    /// Turn the AppleDouble `._name` files the macOS NFS client writes into native extended
    /// attributes of `name` (for the kext front-end, which reads them natively); malformed ones
    /// and those without a `name` stay. Asks the running server if there is one, else opens the store
    AbsorbAppledouble {
        store: PathBuf,
        /// Count what would be absorbed; change nothing
        #[arg(long)] dry_run: bool,
        /// Also while the running server serves NFS (its clients cannot see absorbed attributes)
        #[arg(long)] force: bool,
        #[arg(long)] json: bool,
    },
    /// Benchmark helper: evict the given files (or every file of the given directories) from
    /// the kernel page cache
    #[command(hide = true)]
    Evict { paths: Vec<PathBuf> },
    /// Parallel read throughput of all files (optionally vs. the original tree)
    BenchRead { store: PathBuf, #[arg(long)] source: Option<PathBuf>, #[arg(long, default_value_t = 1)] rounds: u32 },
    /// Tier 1 (native APFS): dedup identical files as clones + kernel transparent compression.
    /// Dry run unless --apply.
    ApfsOptimize {
        dir: PathBuf,
        #[arg(long)] apply: bool,
        /// decmpfs codec: auto (LZFSE) | lzfse | lzbitmap
        #[arg(long, default_value = "auto")] dc_codec: String,
        #[arg(long)] no_dedup: bool,
        #[arg(long)] no_compress: bool,
        /// Minimum fraction of allocated space a file must save to be rewritten
        #[arg(long, default_value_t = 0.10)] min_gain: f64,
        /// Skip files whose mtime/ctime is younger than this (still being written); 0 = no limit
        #[arg(long, default_value_t = 10, value_name = "MINUTES")] min_age: u64,
        /// fnmatch glob tested against the full path and the entry name; matching files are
        /// skipped and matching directories pruned (repeatable, e.g. "*.sqlite*", "*/Caches/*")
        #[arg(long, value_name = "GLOB")] exclude: Vec<String>,
        /// Also rewrite files that another process currently has open
        #[arg(long)] no_open_check: bool,
    },
    /// Undo Tier 1: rewrite compressed files under DIR as plain files. Dry run unless --apply.
    ApfsDecompress { dir: PathBuf, #[arg(long)] apply: bool },
    /// Parallel cold read of every file under DIR (pages evicted first)
    ApfsBench { dir: PathBuf },
    /// Single large file: sequential and parallel read vs. the original file (all cold)
    BenchFile { store: PathBuf, path: String, #[arg(long)] source: PathBuf },
    /// Tier 1 as a background service: config file, incremental runs, LaunchAgent
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Reed–Solomon parity sidecars of the sealed segments (self-healing against bit rot)
    Parity {
        #[command(subcommand)]
        cmd: ParityCmd,
    },
    /// Find what on this Mac would shrink on Kraken Disk: size, estimated ratio and saving of
    /// every large folder and program, and whether moving it is safe
    Scan {
        /// Only items at least this large (MB)
        #[arg(long, default_value_t = 300)] min_mb: u64,
        /// One JSON line per event (progress / item / done)
        #[arg(long)] json: bool,
        /// Scan the items of this folder instead (e.g. an external drive's root); repeatable
        #[arg(long = "root")] roots: Vec<PathBuf>,
    },
    /// Move folders, programs or files onto Kraken Disk, verified byte by byte, and leave a
    /// link at each old place so that everything keeps working from there
    Move {
        #[arg(required = true)] paths: Vec<PathBuf>,
        #[arg(long)] json: bool,
        /// Move even while programs have files in it open (they keep using their open copy: what
        /// they write into it after it was copied is lost), unlock Finder-locked items, and leave
        /// what cannot be removed (another user's folders) in place, moving everything else;
        /// every file is still verified
        #[arg(long)] force: bool,
        /// Leave no link behind (items of another drive, e.g. an external SSD: it may be used on
        /// another Mac): each item is copied, verified and deleted
        #[arg(long)] no_link: bool,
    },
    /// Make a link that every program and script follows as the original (a symbolic link to its
    /// absolute path): next to it as "<name> link[.ext]", or in --in DIR under the original name.
    /// The link can then be moved anywhere. What Finder ▸ Services ▸ "Kraken: Create Link" runs
    Link {
        #[arg(required = true)] paths: Vec<PathBuf>,
        /// Create the links in this folder, under the original names
        #[arg(long = "in")] dir: Option<PathBuf>,
        /// One JSON object: {"links": [{target, link}], "errors": [{path, error}]}
        #[arg(long)] json: bool,
    },
    /// High-speed in-place APFS compression via kernel decmpfs (compress, decompress, status)
    Fast {
        #[command(subcommand)]
        cmd: FastCmd,
    },
    /// Kraken Disk: a self-maintaining volume (setup, status, profile, start/stop)
    Disk {
        #[command(subcommand)]
        cmd: DiskCmd,
    },
}

fn settings(cli: &Cli, parse_store_codec: bool) -> Result<Settings> {
    let mut s = Profile::parse(cli.profile.as_deref().unwrap_or("balanced"))?.settings();
    if parse_store_codec {
        if let Some(c) = &cli.codec {
            s.codec = Codec::parse(c)?;
        }
    }
    if let Some(mb) = cli.cache_mb {
        s.cache_bytes = mb << 20;
    }
    if let Some(t) = cli.threads {
        s.threads = t;
    }
    if let Some(p) = cli.parity {
        s.parity = p;
    }
    Ok(s)
}

fn print_media(m: &kraken_core::store::MediaReport, repair: bool) {
    println!(
        "parity: {} sealed segments ({:.3} GB), {} with a current sidecar, {} without, {} stale; {} damaged stripes, {} repaired, {} beyond repair{}",
        m.segments, gb(m.segment_bytes), m.with_parity, m.missing_parity.len(), m.stale_parity.len(), m.damaged_stripes, m.repaired_stripes, m.unrepairable_stripes,
        if repair && m.records_verified > 0 { format!(" ({} records re-verified before writing)", m.records_verified) } else { String::new() }
    );
    for (sid, why) in m.stale_parity.iter().take(10) { println!("  segment {sid}: sidecar ignored: {why}"); }
    if !m.missing_parity.is_empty() { println!("  no sidecar for segment(s) {:?}{}; run `kraken parity build`", m.missing_parity.iter().take(20).collect::<Vec<_>>(), if m.missing_parity.len() > 20 { " ..." } else { "" }); }
    for e in m.errors.iter().take(20) { println!("  {e}"); }
}

fn print_scrub(r: &kraken_core::store::ScrubReport, secs: f64) {
    println!("scrubbed {} chunks, {:.2} GB in {secs:.1}s: {} errors", r.chunks, gb(r.bytes), r.errors.len());
    for e in r.errors.iter().take(20) { println!("  {e}"); }
    for l in &r.lost {
        println!("  LOST chunk {} at seg {} off {} ({}): {}", kraken_core::store::hex(&l.id[..8]), l.loc.segment, l.loc.offset, l.reason,
            if l.files.is_empty() { "referenced by no file (garbage; compaction will drop it)".to_string() } else { format!("affects {} file(s):", l.files.len()) });
        for f in l.files.iter().take(20) { println!("      {f}"); }
        if l.files.len() > 20 { println!("      ... {} more", l.files.len() - 20); }
    }
}

fn gb(b: u64) -> f64 {
    b as f64 / 1e9
}

fn default_name(src: &Path) -> String {
    src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "import".into())
}

/// Fraction of a file's pages currently resident in the kernel page cache.
fn resident_fraction(path: &Path) -> f64 {
    let Ok(f) = std::fs::File::open(path) else { return 0.0 };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0) as usize;
    if len == 0 {
        return 0.0;
    }
    unsafe {
        let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, f.as_raw_fd(), 0);
        if p == libc::MAP_FAILED {
            return 0.0;
        }
        let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let mut vec = vec![0 as libc::c_char; len.div_ceil(page)];
        let rc = libc::mincore(p, len, vec.as_mut_ptr());
        libc::munmap(p, len);
        if rc != 0 {
            return 0.0;
        }
        vec.iter().filter(|&&v| v & 1 != 0).count() as f64 / vec.len() as f64
    }
}

fn evict_all(paths: &[PathBuf]) -> Result<()> {
    paths.par_iter().try_for_each(|p| kraken_core::segment::evict_from_page_cache(p))
}

fn walk_source(src: &Path, out: &mut Vec<PathBuf>, with_symlinks: bool) {
    let Ok(md) = std::fs::symlink_metadata(src) else { return };
    if md.is_dir() {
        if let Ok(rd) = std::fs::read_dir(src) {
            for e in rd.flatten() {
                walk_source(&e.path(), out, with_symlinks);
            }
        }
    } else if md.is_file() || (with_symlinks && md.file_type().is_symlink()) {
        out.push(src.to_path_buf());
    }
}

fn service_cmd(cli: &Cli, cmd: &ServiceCmd) -> Result<()> {
    use kraken_core::service::{self, Config, RunOptions, ServicePaths};
    let config_path = match &cli.config { Some(p) => p.clone(), None => ServicePaths::default_config()? };
    match cmd {
        ServiceCmd::Config { init, show } => {
            let paths = ServicePaths::new(&config_path, None)?;
            if *init {
                if paths.config.exists() {
                    bail!("{} already exists; edit it or remove it first", paths.config.display());
                }
                if let Some(d) = paths.config.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&paths.config, service::DEFAULT_CONFIG_TEXT)?;
                println!("wrote {}", paths.config.display());
                println!("Add one [[path]] table per directory to optimize, then `kraken service run-once --dry-run` and `kraken service install`.");
            } else if *show {
                print!("{}", std::fs::read_to_string(&paths.config).with_context(|| format!("read {}", paths.config.display()))?);
            } else {
                println!("config: {} ({})", paths.config.display(), if paths.config.exists() { "exists" } else { "missing; create with --init" });
                println!("state:  {}", paths.state.display());
                println!("log:    {}", paths.log.display());
            }
        }
        ServiceCmd::RunOnce { dry_run, force, quiet } => {
            let cfg = Config::load(&config_path)?;
            let paths = ServicePaths::new(&config_path, Some(&cfg))?;
            service::install_signal_handlers();
            if cfg.resources.background_priority {
                service::apply_background_policy()?;
            }
            let progress = |m: &str| if !*quiet { eprintln!("  {m}") };
            let ro = RunOptions { dry_run: *dry_run, force: *force, threads: cli.threads, stop: &service::STOP, progress: &progress };
            let sum = service::run_once(&paths, &cfg, &ro)?;
            if !*quiet {
                let tag = if *dry_run { "DRY RUN" } else { "RUN" };
                println!("{tag} {}: {}{} in {:.1}s", sum.ts, sum.status, sum.reason.as_ref().map(|r| format!(" ({r})")).unwrap_or_default(), sum.duration_s);
                for p in &sum.paths {
                    match &p.fatal {
                        Some(e) => println!("  {}: NOT PROCESSED: {e}", p.path),
                        None => {
                            println!("  {}: {} files, {} unchanged, {} compressed, {} cloned, {} saved, {} errors", p.path, p.files, p.unchanged, p.compressed, p.cloned, service::human_bytes(p.bytes_saved), p.errors);
                            for (why, n) in &p.skipped {
                                println!("      skipped {n:>7}  {why}");
                            }
                            for e in &p.error_samples {
                                println!("      ERROR {e}");
                            }
                        }
                    }
                }
                if sum.paused_s > 0.0 {
                    println!("  paused {:.0}s waiting for resources", sum.paused_s);
                }
                println!("  log: {}", paths.log.display());
            }
            if sum.status == "stopped" || sum.paths.iter().any(|p| p.fatal.is_some()) {
                std::process::exit(2);
            }
        }
        ServiceCmd::Install { label } => {
            let cfg = Config::load(&config_path)?;
            let paths = ServicePaths::new(&config_path, Some(&cfg))?;
            if cfg.paths.is_empty() {
                eprintln!("note: no [[path]] configured in {}; the agent will idle until you add one", paths.config.display());
            }
            let info = service::install(&paths, &cfg, label, &std::env::current_exe()?)?;
            println!("{} {} -> {}", if info.replaced { "replaced" } else { "installed" }, label, info.plist.display());
            println!("  program:  {}", info.program.display());
            println!("  config:   {}", paths.config.display());
            println!("  interval: every {} (StartInterval {}s)", service::human_duration(info.interval.as_secs()), info.interval.as_secs());
            println!("  log:      {}", info.log.display());
            println!("  loaded:   launchctl print {}/{label}", service::gui_domain());
        }
        ServiceCmd::Uninstall { label } => {
            let paths = ServicePaths::new(&config_path, None)?;
            let info = service::uninstall(&paths, label)?;
            println!("{label}: {}, plist {}, program copy {}", if info.was_loaded { "unloaded" } else { "was not loaded" },
                info.removed_plist.map(|p| format!("removed ({})", p.display())).unwrap_or_else(|| "not present".into()),
                info.removed_program.map(|p| format!("removed ({})", p.display())).unwrap_or_else(|| "not present".into()));
            println!("  kept: {} and {}", paths.config.display(), paths.state.display());
        }
        ServiceCmd::Status { label } => {
            let cfg = Config::load(&config_path).ok();
            let paths = ServicePaths::new(&config_path, cfg.as_ref())?;
            print!("{}", service::status(&paths, label)?);
        }
    }
    Ok(())
}

fn resolve_disk_paths(cli: &Cli, label: &str, user: Option<&str>) -> Result<kraken_core::disk::DiskPaths> {
    use kraken_core::disk::{self, DiskPaths};
    let rec = disk::resolve_target_user(user, label, cli.config.as_deref())?;
    let use_target_home = user.is_some()
        || (unsafe { libc::geteuid() } == 0 && rec.uid != 0)
        || (label.starts_with(&format!("{}.", disk::DEFAULT_LABEL)) && rec.uid != 0);
    let home = if use_target_home { rec.home } else { kraken_core::service::home_dir()? };
    let config_path = match &cli.config {
        Some(p) => p.clone(),
        None => DiskPaths::default_config_for_home(&home),
    };
    let target_user = (user.is_some() || (use_target_home && rec.uid != 0)).then_some(rec.name);
    Ok(DiskPaths::new_for_home(&config_path, &home)?.with_target_user(target_user))
}

fn disk_cmd(cli: &Cli, cmd: &DiskCmd) -> Result<()> {
    use kraken_core::disk::{self, DiskPaths, DiskProfile};
    if let DiskCmd::BootDaemon { cmd } = cmd {
        let boot_paths = |home: &Path, uname: &str| -> Result<DiskPaths> {
            let paths = match &cli.config {
                Some(p) => DiskPaths::new_for_home(p, home)?,
                None => DiskPaths::new_for_home(&DiskPaths::default_config_for_home(home), home)?,
            };
            Ok(paths.with_target_user(Some(uname.to_string())))
        };
        match cmd {
            BootDaemonCmd::Render { user, group } => {
                let rec = disk::resolve_target_user(user.as_deref(), disk::DEFAULT_LABEL, cli.config.as_deref())?;
                anyhow::ensure!(rec.uid != 0, "refusing to run boot LaunchDaemon as root (pass --user <username>)");
                let g = group.as_deref().unwrap_or(&rec.group);
                disk::validate_group(g)?;
                let paths = boot_paths(&rec.home, &rec.name)?;
                let label = disk::boot_daemon_label(&rec.name)?;
                let program = paths.agent_bin_dir(&label).join("kraken");
                let config = std::fs::canonicalize(&paths.config).unwrap_or_else(|_| paths.config.clone());
                print!("{}", disk::render_boot_daemon_plist(&label, &rec.name, g, &rec.home, &program, &config, &paths.log));
            }
            BootDaemonCmd::Status { user, label } => {
                let rec = disk::resolve_target_user(user.as_deref(), disk::DEFAULT_LABEL, cli.config.as_deref())?;
                anyhow::ensure!(rec.uid != 0, "refusing to manage boot LaunchDaemon for root (pass --user <username>)");
                let paths = boot_paths(&rec.home, &rec.name)?;
                print!("{}", disk::boot_daemon_status(&paths, &rec.name, label)?);
            }
            BootDaemonCmd::Install { user, group, label, wait, force } => {
                let rec = disk::resolve_target_user(user.as_deref(), disk::DEFAULT_LABEL, cli.config.as_deref())?;
                anyhow::ensure!(rec.uid != 0, "refusing to run boot LaunchDaemon as root (pass --user <username>)");
                let g = group.as_deref().unwrap_or(&rec.group);
                disk::validate_group(g)?;
                let paths = boot_paths(&rec.home, &rec.name)?;
                println!("{}", disk::boot_daemon_install(&paths, &rec.name, g, label, &std::env::current_exe()?, std::time::Duration::from_secs(*wait), *force)?);
            }
            BootDaemonCmd::Uninstall { user } => {
                let rec = disk::resolve_target_user(user.as_deref(), disk::DEFAULT_LABEL, cli.config.as_deref())?;
                anyhow::ensure!(rec.uid != 0, "refusing to manage boot LaunchDaemon for root (pass --user <username>)");
                let paths = boot_paths(&rec.home, &rec.name)?;
                println!("{}", disk::boot_daemon_uninstall(&paths, &rec.name)?);
            }
        }
        return Ok(());
    }
    match cmd {
        DiskCmd::Setup { store, mountpoint, name, port, label, wait } => {
            let paths = resolve_disk_paths(cli, label, None)?;
            let opts = disk::SetupOptions { store: store.clone(), mountpoint: mountpoint.clone(), name: name.clone(), profile: cli.profile.clone(), port: *port };
            let progress = |stage: &str| println!("progress: {stage}");
            let r = disk::setup(&paths, label, &opts, &std::env::current_exe()?, std::time::Duration::from_secs(*wait), &progress)?;
            println!("{} {} ({})", if r.replaced_agent { "updated" } else { "set up" }, r.config.name, if r.created_store { "new store" } else { "existing store" });
            println!("  store:      {}", r.config.store);
            println!("  profile:    {}", r.config.profile);
            println!("  port:       {}", r.config.port);
            println!("  config:     {}", paths.config.display());
            println!("  agent:      {label} -> {}", r.plist.display());
            println!("  program:    {}", r.program.display());
            println!("  log:        {}", paths.log.display());
            println!("mounted at:");
            println!("{}", r.config.mountpoint);
        }
        DiskCmd::Serve => {
            let paths = resolve_disk_paths(cli, disk::DEFAULT_LABEL, None)?;
            disk::serve(&paths)?;
        }
        DiskCmd::Status { json, label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            let st = disk::status(&paths, label)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                disk::print_status(&st);
            }
        }
        DiskCmd::SetProfile { profile, label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            println!("{}", disk::set_profile(&paths, DiskProfile::parse(profile)?)?);
        }
        DiskCmd::SetOption { name, value, label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            println!("{}", disk::set_option(&paths, name, value)?);
        }
        DiskCmd::Rename { name, label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            println!("{}", disk::rename(&paths, name)?);
        }
        DiskCmd::EstimateJpegXl { json, label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            let e = disk::jpeg_xl_estimate(&paths)?;
            if *json {
                println!("{}", serde_json::to_string(&e)?);
            } else {
                let h = kraken_core::service::human_bytes;
                println!("{} photos ({}); stored as JPEG XL: {}, saving {} — what turning the option off would take back", e.jpeg_files, h(e.jpeg_bytes), e.converted_files, h(e.converted_saved_bytes));
                let pct = if e.sampled_bytes > 0 { 100.0 * e.sampled_stored_bytes.saturating_sub(e.sampled_jxl_bytes) as f64 / e.sampled_bytes as f64 } else { 0.0 };
                println!("not converted: {} photos ({}); converting them would free about {} (measured on {} photos: {pct:.1} %) — {:.1} s",
                    e.pending_files, h(e.pending_bytes), h(e.est_saving_bytes), e.sampled_files, e.secs);
            }
        }
        DiskCmd::Stop { label, user, if_idle } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            if *if_idle {
                disk::ensure_idle(&paths)?;
            }
            println!("{}", disk::stop(&paths, label)?);
        }
        DiskCmd::Start { label, user, wait } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            let progress = |stage: &str| println!("progress: {stage}");
            println!("{}", disk::start(&paths, label, &std::env::current_exe()?, std::time::Duration::from_secs(*wait), &progress)?);
        }
        DiskCmd::Upgrade { label, user, wait, force } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            let progress = |stage: &str| println!("progress: {stage}");
            println!("{}", disk::upgrade(&paths, label, &std::env::current_exe()?, std::time::Duration::from_secs(*wait), *force, &progress)?);
        }
        DiskCmd::SetFrontend { frontend, force, label, user, wait } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            let progress = |stage: &str| println!("progress: {stage}");
            let fe = disk::Frontend::parse(frontend)?;
            println!("{}", disk::set_frontend(&paths, label, fe, &std::env::current_exe()?, std::time::Duration::from_secs(*wait), *force, &progress)?);
        }
        DiskCmd::Usage { path, depth, limit, sort, refresh, progress, json, label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            if let Some(s) = sort {
                anyhow::ensure!(matches!(s.as_str(), "logical" | "stored"), "unknown --sort {s:?} (logical | stored)");
            }
            let emit = |stage: &str, pct: u8| {
                use std::io::Write;
                let _ = writeln!(std::io::stderr(), "progress: {pct} {stage}");
                let _ = std::io::stderr().flush();
            };
            let v = disk::usage_with_progress(&paths, path, *depth, *limit, sort.as_deref(), *refresh, if *progress { Some(&emit) } else { None })?;
            if *json {
                println!("{}", serde_json::to_string(&v)?);
            } else {
                disk::print_usage(&v);
            }
        }
        DiskCmd::CleanBackups { apply, label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            let cfg = paths.load_config().context("not set up (run `kraken disk setup`)")?;
            let store = paths.store_path(&cfg)?;
            let r = disk::clean_backups(&store, *apply)?;
            if r.files.is_empty() {
                println!("no obsolete backup files found in {}", store.display());
            } else {
                for (p, sz) in &r.files {
                    println!("  {:>8.3} GB  {}", gb(*sz), p.display());
                }
                if r.applied {
                    println!("removed {} backup file(s), freed {:.3} GB", r.removed, gb(r.total_bytes));
                } else {
                    println!("{} obsolete backup file(s), {:.3} GB reclaimable (pass --apply to delete)", r.files.len(), gb(r.total_bytes));
                }
            }
        }
        DiskCmd::CompactDb { label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            let t0 = Instant::now();
            let r = disk::disk_compact_db(&paths)?;
            let freed = r.bytes_before.saturating_sub(r.bytes_after);
            println!(
                "compacted kraken.redb: {:.3} GB -> {:.3} GB (freed {:.3} GB, changed={}, {:.1}s)",
                gb(r.bytes_before), gb(r.bytes_after), gb(freed), r.compacted, t0.elapsed().as_secs_f64()
            );
        }
        DiskCmd::BootDaemon { .. } => unreachable!(),
        DiskCmd::Uninstall { label, user } => {
            let paths = resolve_disk_paths(cli, label, user.as_deref())?;
            println!("{}", disk::uninstall(&paths, label)?);
        }
    }
    Ok(())
}

fn fast_cmd(cli: &Cli, cmd: &FastCmd) -> Result<()> {
    use kraken_core::apfs::{self, DcCodec, DecompressOptions, Hooks, Options};
    use kraken_core::service;
    use std::sync::{Arc, Mutex};
    // Do not parse `cli.codec` as a store Codec (`raw|lz4|zstd-N`): `fast compress --codec`
    // uses APFS decmpfs codecs (`lzfse|lzbitmap|auto`) and shares the `--codec` flag name.
    let s = settings(cli, false)?;
    let pool = s.thread_pool()?;
    service::STOP.store(false, Relaxed);
    service::install_signal_handlers();
    let gate = || service::STOP.load(Relaxed);
    match cmd {
        FastCmd::Compress { paths, codec, no_dedup, apply, dry_run, json } => {
            anyhow::ensure!(!(*apply && *dry_run), "cannot pass both --apply and --dry-run");
            let do_apply = !*dry_run;
            let dc_codec = DcCodec::parse(codec)?;
            let exclude: Vec<String> = service::BUILTIN_EXCLUDES.iter().map(|s| s.to_string()).collect();
            let opt = Options {
                codec: dc_codec,
                apply: do_apply,
                dedup: !*no_dedup,
                compress: true,
                min_gain: 0.10,
                min_age: std::time::Duration::ZERO,
                exclude,
                skip_open: true,
            };
            let t0 = Instant::now();
            let out = Arc::new(Mutex::new(std::io::stdout()));
            let last_emit: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(Instant::now().checked_sub(std::time::Duration::from_secs(1))));
            let path_count = paths.len();
            let mut done_offset = 0u64;
            let mut total_offset = 0u64;
            let mut total_files = 0u64;
            let mut total_bytes = 0u64;
            let mut total_alloc_before = 0u64;
            let mut total_compressed = 0u64;
            let mut total_dups = 0u64;
            let mut total_skipped = 0u64;
            let mut total_saved = 0u64;
            let mut all_errors: Vec<String> = vec![];
            let mut fatal_errors: Vec<String> = vec![];
            let mut results: Vec<serde_json::Value> = Vec::with_capacity(paths.len());
            let mut stopped = false;
            for (path_index, p) in paths.iter().enumerate() {
                if gate() {
                    stopped = true;
                    break;
                }
                let saved_offset = total_saved;
                let cur_done_offset = done_offset;
                let cur_total_offset = total_offset;
                let path_done = Arc::new(AtomicU64::new(0));
                let path_total = Arc::new(AtomicU64::new(0));
                let cb: Option<apfs::ProgressCallback> = if *json {
                    let out = out.clone();
                    let last = last_emit.clone();
                    let path_done = path_done.clone();
                    let path_total = path_total.clone();
                    Some(Arc::new(move |prog: &apfs::Progress| {
                        let p_done = path_done.fetch_max(prog.done_files, Relaxed).max(prog.done_files);
                        let p_total = path_total.fetch_max(prog.total_files, Relaxed).max(prog.total_files);
                        let mut l = last.lock().unwrap();
                        let due = l.is_none_or(|prev| prev.elapsed().as_millis() >= 200);
                        if due || p_done >= p_total {
                            *l = Some(Instant::now());
                            let mut w = out.lock().unwrap();
                            let _ = writeln!(
                                w,
                                "{}",
                                serde_json::json!({
                                    "event": "progress",
                                    "stage": prog.stage,
                                    "path_index": path_index,
                                    "path_count": path_count,
                                    "path_done_files": p_done,
                                    "path_total_files": p_total,
                                    "done_files": cur_done_offset.saturating_add(p_done),
                                    "total_files": cur_total_offset.saturating_add(p_total),
                                    "saved_bytes": saved_offset.saturating_add(prog.saved_bytes),
                                    "path": prog.path,
                                })
                            );
                            let _ = w.flush();
                        }
                    }))
                } else {
                    None
                };
                let hooks = Hooks { gate: Some(&gate), on_progress: cb, ..Default::default() };
                match apfs::optimize_with(p, &opt, &pool, &|stage| {
                    if !*json {
                        eprintln!("  {}: {stage}...", p.display());
                    }
                }, &hooks) {
                    Ok(r) => {
                        let p_done = path_done.load(Relaxed);
                        let p_total = path_total.load(Relaxed).max(p_done);
                        done_offset = done_offset.saturating_add(p_done);
                        total_offset = total_offset.saturating_add(p_total);
                        let saved = r.compress_saved.saturating_add(r.dup_saved);
                        let r_skipped: u64 = r.skipped.values().copied().sum();
                        total_files = total_files.saturating_add(r.files);
                        total_bytes = total_bytes.saturating_add(r.bytes);
                        total_alloc_before = total_alloc_before.saturating_add(r.alloc_before);
                        total_compressed = total_compressed.saturating_add(r.compressed_files);
                        total_dups = total_dups.saturating_add(r.dup_files);
                        total_skipped = total_skipped.saturating_add(r_skipped);
                        total_saved = total_saved.saturating_add(saved);
                        all_errors.extend(r.errors.iter().cloned());
                        results.push(serde_json::json!({
                            "path": p.to_string_lossy(),
                            "files": r.files,
                            "compressed_files": r.compressed_files,
                            "dup_files": r.dup_files,
                            "decompressed_files": 0u64,
                            "skipped_files": r_skipped,
                            "saved_bytes": saved,
                            "errors": r.errors,
                        }));
                        if !*json {
                            let tag = if do_apply { "COMPRESSED" } else { "DRY RUN" };
                            let alloc_after = r.alloc_before.saturating_sub(saved);
                            println!(
                                "{tag} {}: {} files, {:.3} GB -> {:.3} GB ({:.2}x), {} compressed, {} cloned, {:.3} GB saved",
                                p.display(), r.files, gb(r.alloc_before), gb(alloc_after),
                                r.alloc_before as f64 / alloc_after.max(1) as f64,
                                r.compressed_files, r.dup_files, gb(saved)
                            );
                            for e in r.errors.iter().take(10) {
                                println!("  ERROR {e}");
                            }
                        }
                        if r.stopped || gate() {
                            stopped = true;
                            break;
                        }
                    }
                    Err(e) => {
                        let err_msg = format!("{}: {e:#}", p.display());
                        all_errors.push(err_msg.clone());
                        fatal_errors.push(err_msg.clone());
                        results.push(serde_json::json!({
                            "path": p.to_string_lossy(),
                            "files": 0u64,
                            "compressed_files": 0u64,
                            "dup_files": 0u64,
                            "decompressed_files": 0u64,
                            "skipped_files": 0u64,
                            "saved_bytes": 0u64,
                            "errors": [err_msg],
                        }));
                        if !*json {
                            eprintln!("  ERROR {}", fatal_errors.last().unwrap());
                        }
                    }
                }
            }
            let el = t0.elapsed().as_secs_f64();
            if *json {
                let mut w = out.lock().unwrap();
                let _ = writeln!(
                    w,
                    "{}",
                    serde_json::json!({
                        "event": "done",
                        "applied": do_apply,
                        "codec": dc_codec.name(),
                        "files": total_files,
                        "logical_bytes": total_bytes,
                        "alloc_before": total_alloc_before,
                        "compressed_files": total_compressed,
                        "dup_files": total_dups,
                        "decompressed_files": 0u64,
                        "skipped_files": total_skipped,
                        "saved_bytes": total_saved,
                        "stopped": stopped,
                        "errors": all_errors,
                        "results": results,
                        "secs": (el * 10.0).round() / 10.0,
                    })
                );
                let _ = w.flush();
            } else if paths.len() > 1 {
                println!(
                    "total ({:.1}s): {} files, {} compressed, {} cloned, {:.3} GB saved, {} error(s){}",
                    el, total_files, total_compressed, total_dups, gb(total_saved), all_errors.len(),
                    if stopped { " (stopped)" } else { "" }
                );
            }
            if stopped {
                std::process::exit(130);
            }
            if !*json && !fatal_errors.is_empty() {
                bail!("{}", fatal_errors.join("; "));
            }
        }
        FastCmd::Decompress { paths, dry_run, json } => {
            let do_apply = !*dry_run;
            let opt = DecompressOptions {
                apply: do_apply,
                skip_open: true,
                min_age: std::time::Duration::ZERO,
                exclude: vec![],
                respect_excludes: true,
            };
            let t0 = Instant::now();
            let out = Arc::new(Mutex::new(std::io::stdout()));
            let last_emit: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(Instant::now().checked_sub(std::time::Duration::from_secs(1))));
            let path_count = paths.len();
            let mut done_offset = 0u64;
            let mut total_offset = 0u64;
            let mut total_files = 0u64;
            let mut total_decompressed = 0u64;
            let mut total_skipped = 0u64;
            let mut all_errors: Vec<String> = vec![];
            let mut fatal_errors: Vec<String> = vec![];
            let mut results: Vec<serde_json::Value> = Vec::with_capacity(paths.len());
            let mut stopped = false;
            for (path_index, p) in paths.iter().enumerate() {
                if gate() {
                    stopped = true;
                    break;
                }
                let cur_done_offset = done_offset;
                let cur_total_offset = total_offset;
                let path_done = Arc::new(AtomicU64::new(0));
                let path_total = Arc::new(AtomicU64::new(0));
                let cb: Option<apfs::ProgressCallback> = if *json {
                    let out = out.clone();
                    let last = last_emit.clone();
                    let path_done = path_done.clone();
                    let path_total = path_total.clone();
                    Some(Arc::new(move |prog: &apfs::Progress| {
                        let p_done = path_done.fetch_max(prog.done_files, Relaxed).max(prog.done_files);
                        let p_total = path_total.fetch_max(prog.total_files, Relaxed).max(prog.total_files);
                        let mut l = last.lock().unwrap();
                        let due = l.is_none_or(|prev| prev.elapsed().as_millis() >= 200);
                        if due || p_done >= p_total {
                            *l = Some(Instant::now());
                            let mut w = out.lock().unwrap();
                            let _ = writeln!(
                                w,
                                "{}",
                                serde_json::json!({
                                    "event": "progress",
                                    "stage": prog.stage,
                                    "path_index": path_index,
                                    "path_count": path_count,
                                    "path_done_files": p_done,
                                    "path_total_files": p_total,
                                    "done_files": cur_done_offset.saturating_add(p_done),
                                    "total_files": cur_total_offset.saturating_add(p_total),
                                    "saved_bytes": 0,
                                    "path": prog.path,
                                })
                            );
                            let _ = w.flush();
                        }
                    }))
                } else {
                    None
                };
                let hooks = Hooks { gate: Some(&gate), on_progress: cb, ..Default::default() };
                match apfs::decompress_with_hooks(p, &opt, &pool, &hooks) {
                    Ok(r) => {
                        let p_done = path_done.load(Relaxed);
                        let p_total = path_total.load(Relaxed).max(p_done);
                        done_offset = done_offset.saturating_add(p_done);
                        total_offset = total_offset.saturating_add(p_total);
                        let r_skipped: u64 = r.skipped.values().copied().sum();
                        total_files = total_files.saturating_add(r.files);
                        total_decompressed = total_decompressed.saturating_add(r.decompressed_files);
                        total_skipped = total_skipped.saturating_add(r_skipped);
                        all_errors.extend(r.errors.iter().cloned());
                        results.push(serde_json::json!({
                            "path": p.to_string_lossy(),
                            "files": r.files,
                            "compressed_files": 0u64,
                            "dup_files": 0u64,
                            "decompressed_files": r.decompressed_files,
                            "skipped_files": r_skipped,
                            "saved_bytes": 0u64,
                            "errors": r.errors,
                        }));
                        if !*json {
                            println!(
                                "{} {}: {} compressed file(s); {} error(s)",
                                if do_apply { "decompressed" } else { "would decompress" },
                                p.display(), r.decompressed_files, r.errors.len()
                            );
                            for e in r.errors.iter().take(10) {
                                println!("  ERROR {e}");
                            }
                        }
                        if r.stopped || gate() {
                            stopped = true;
                            break;
                        }
                    }
                    Err(e) => {
                        let err_msg = format!("{}: {e:#}", p.display());
                        all_errors.push(err_msg.clone());
                        fatal_errors.push(err_msg.clone());
                        results.push(serde_json::json!({
                            "path": p.to_string_lossy(),
                            "files": 0u64,
                            "compressed_files": 0u64,
                            "dup_files": 0u64,
                            "decompressed_files": 0u64,
                            "skipped_files": 0u64,
                            "saved_bytes": 0u64,
                            "errors": [err_msg],
                        }));
                        if !*json {
                            eprintln!("  ERROR {}", fatal_errors.last().unwrap());
                        }
                    }
                }
            }
            let el = t0.elapsed().as_secs_f64();
            if *json {
                let mut w = out.lock().unwrap();
                let _ = writeln!(
                    w,
                    "{}",
                    serde_json::json!({
                        "event": "done",
                        "applied": do_apply,
                        "files": total_files,
                        "compressed_files": 0u64,
                        "dup_files": 0u64,
                        "decompressed_files": total_decompressed,
                        "skipped_files": total_skipped,
                        "saved_bytes": 0u64,
                        "stopped": stopped,
                        "errors": all_errors,
                        "results": results,
                        "secs": (el * 10.0).round() / 10.0,
                    })
                );
                let _ = w.flush();
            }
            if stopped {
                std::process::exit(130);
            }
            if !*json && !fatal_errors.is_empty() {
                bail!("{}", fatal_errors.join("; "));
            }
        }
        FastCmd::Status { paths, json } => {
            let mut reports = Vec::with_capacity(paths.len());
            let mut files = 0u64;
            let mut compressed_files = 0u64;
            let mut uncompressed_files = 0u64;
            let mut logical_bytes = 0u64;
            let mut on_ssd_bytes = 0u64;
            let mut errors: Vec<String> = vec![];
            for p in paths {
                let r = apfs::status(p, &[])?;
                files = files.saturating_add(r.files);
                compressed_files = compressed_files.saturating_add(r.compressed_files);
                uncompressed_files = uncompressed_files.saturating_add(r.uncompressed_files);
                logical_bytes = logical_bytes.saturating_add(r.logical_bytes);
                on_ssd_bytes = on_ssd_bytes.saturating_add(r.on_ssd_bytes);
                errors.extend(r.errors.iter().cloned());
                if !*json {
                    println!(
                        "{}: {} files ({} compressed, {} uncompressed), {:.3} GB logical -> {:.3} GB on SSD ({:.2}x, {:.3} GB saved)",
                        r.path, r.files, r.compressed_files, r.uncompressed_files,
                        gb(r.logical_bytes), gb(r.on_ssd_bytes), r.ratio, gb(r.saved_bytes)
                    );
                }
                reports.push(r);
            }
            let saved_bytes = logical_bytes.saturating_sub(on_ssd_bytes);
            let ratio = if logical_bytes == 0 || on_ssd_bytes == 0 {
                1.0
            } else {
                ((logical_bytes as f64 / on_ssd_bytes as f64) * 100.0).round() / 100.0
            };
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "files": files,
                        "compressed_files": compressed_files,
                        "uncompressed_files": uncompressed_files,
                        "logical_bytes": logical_bytes,
                        "on_ssd_bytes": on_ssd_bytes,
                        "saved_bytes": saved_bytes,
                        "ratio": ratio,
                        "errors": errors,
                        "paths": reports,
                    }))?
                );
            } else if paths.len() > 1 {
                println!(
                    "total: {} files ({} compressed, {} uncompressed), {:.3} GB logical -> {:.3} GB on SSD ({:.2}x, {:.3} GB saved)",
                    files, compressed_files, uncompressed_files, gb(logical_bytes), gb(on_ssd_bytes), ratio, gb(saved_bytes)
                );
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Cmd::Scan { min_mb, json, roots } = &cli.cmd {
        return scan_cmd(&cli, *min_mb, *json, roots);
    }
    if let Cmd::Move { paths, json, force, no_link } = &cli.cmd {
        return move_cmd(&cli, paths, *json, *force, *no_link);
    }
    if let Cmd::Link { paths, dir, json } = &cli.cmd {
        return link_cmd(paths, dir.as_deref(), *json);
    }
    if let Cmd::Service { cmd } = &cli.cmd {
        return service_cmd(&cli, cmd);
    }
    if let Cmd::Fast { cmd } = &cli.cmd {
        return fast_cmd(&cli, cmd);
    }
    if let Cmd::Disk { cmd } = &cli.cmd {
        return disk_cmd(&cli, cmd);
    }
    let needs_store_codec = !matches!(
        &cli.cmd,
        Cmd::ApfsOptimize { .. } | Cmd::ApfsDecompress { .. } | Cmd::ApfsBench { .. }
    );
    let s = settings(&cli, needs_store_codec)?;
    match &cli.cmd {
        Cmd::Service { .. } | Cmd::Fast { .. } | Cmd::Disk { .. } | Cmd::Scan { .. } | Cmd::Move { .. } | Cmd::Link { .. } => unreachable!(),
        Cmd::Init { store } => {
            Store::create(store, s)?;
            println!("created store at {}", store.display());
        }
        Cmd::Import { store, src, name } => {
            let st = Store::open(store, s)?;
            let name = name.clone().unwrap_or_else(|| default_name(src));
            println!("import {} -> /{name}  profile={:?} codec={:?} threads={}", src.display(), st.settings.profile, st.settings.codec, st.settings.threads);
            let t0 = Instant::now();
            let r = st.import_tree(src, &name, |p| {
                eprint!("\r  {} files, {:.2} GB logical, {:.2} GB stored ", p.files, gb(p.logical_bytes), gb(p.stored_bytes));
            })?;
            let el = t0.elapsed().as_secs_f64();
            eprintln!();
            println!("files {} (inline {}), dirs {}, symlinks {}", r.files, r.inline_files, r.dirs, r.symlinks);
            println!("logical {:.3} GB -> unique {:.3} GB -> stored {:.3} GB", gb(r.logical_bytes), gb(r.unique_raw_bytes), gb(r.stored_bytes));
            if r.stored_bytes > 0 {
                println!("dedup {:.2}x, total {:.2}x, {:.0} MB/s ingest", r.logical_bytes as f64 / r.unique_raw_bytes.max(1) as f64,
                    r.logical_bytes as f64 / r.stored_bytes as f64, r.logical_bytes as f64 / 1048576.0 / el);
            }
            for (p, e) in r.skipped.iter().take(10) {
                println!("skipped {}: {e}", p.display());
            }
            if r.skipped.len() > 10 {
                println!("... {} more skipped", r.skipped.len() - 10);
            }
        }
        Cmd::Ls { store, path } => {
            let st = Store::open(store, s)?;
            let ino = st.lookup(path)?.context("not found")?;
            for (name, child) in st.read_dir(ino)? {
                let i = st.stat(child)?;
                let k = match i.kind { Kind::Dir => 'd', Kind::File => '-', Kind::Symlink => 'l' };
                println!("{k} {:o} {:>12} {}", i.mode & 0o7777, i.size, String::from_utf8_lossy(&name));
            }
        }
        Cmd::Cat { store, path } => {
            let st = Store::open(store, s)?;
            let ino = st.lookup(path)?.context("not found")?;
            std::io::stdout().write_all(&st.read_file(ino)?)?;
        }
        Cmd::Check { store, src, name } => {
            let st = Store::open(store, s)?;
            let name = name.clone().unwrap_or_else(|| default_name(src));
            let mut paths = vec![];
            walk_source(src, &mut paths, true);
            let bad = AtomicU64::new(0);
            let bytes = AtomicU64::new(0);
            let t0 = Instant::now();
            st.pool().install(|| {
                paths.par_iter().for_each(|p| {
                    let rel = p.strip_prefix(src).unwrap();
                    let spath = format!("/{name}/{}", String::from_utf8_lossy(rel.as_os_str().as_bytes()));
                    let res = (|| -> Result<()> {
                        let ino = st.lookup(&spath)?.context("missing in store")?;
                        let md = std::fs::symlink_metadata(p)?;
                        let i = st.stat(ino)?;
                        if md.file_type().is_symlink() {
                            if st.readlink(ino)? != std::fs::read_link(p)?.as_os_str().as_bytes() { bail!("symlink target differs"); }
                            return Ok(());
                        }
                        let mut orig = Vec::new();
                        std::fs::File::open(p)?.read_to_end(&mut orig)?;
                        let got = st.read_file(ino)?;
                        if got != orig { bail!("content differs ({} vs {} bytes)", got.len(), orig.len()); }
                        // exercise the positional read path too (chunk boundaries, tails)
                        if orig.len() > 3 {
                            let off = orig.len() / 3;
                            let mut buf = vec![0u8; (orig.len() - off).min(300_000)];
                            let n = st.read_at(ino, off as u64, &mut buf)?;
                            if buf[..n] != orig[off..off + n] { bail!("read_at differs at offset {off}"); }
                        }
                        if i.mode != md.permissions().mode_bits() { bail!("mode differs"); }
                        bytes.fetch_add(orig.len() as u64, Relaxed);
                        Ok(())
                    })();
                    if let Err(e) = res {
                        if bad.fetch_add(1, Relaxed) < 20 { println!("MISMATCH {spath}: {e:#}"); }
                    }
                })
            });
            println!("checked {} entries, {:.2} GB in {:.1}s: {} mismatches", paths.len(), gb(bytes.load(Relaxed)), t0.elapsed().as_secs_f64(), bad.load(Relaxed));
            if bad.load(Relaxed) > 0 { std::process::exit(1); }
        }
        Cmd::Scrub { store, repair } => {
            let st = Store::open(store, s)?;
            let t0 = Instant::now();
            let r = st.scrub_repair(*repair)?;
            if st.parity_config().enabled() {
                print_media(&r.media, *repair);
            }
            print_scrub(&r, t0.elapsed().as_secs_f64());
            if !r.errors.is_empty() || !r.media.errors.is_empty() || (!*repair && r.media.damaged_stripes > 0) { std::process::exit(1); }
        }
        Cmd::Parity { cmd } => {
            let st = Store::open(match cmd { ParityCmd::Build { store, .. } | ParityCmd::Status { store } | ParityCmd::Verify { store, .. } => store }, s)?;
            match cmd {
                ParityCmd::Build { jobs, parity, stripes_per_group, force, .. } => {
                    if parity.is_some() || stripes_per_group.is_some() {
                        let mut cfg = st.parity_config();
                        if let Some(p) = parity { cfg.p = *p; }
                        if let Some(k) = stripes_per_group { cfg.k = *k; }
                        st.set_parity_config(cfg)?;
                        println!("parity geometry set to p={} k={} stripe={} KiB ({:.2}% overhead)", cfg.p, cfg.k, cfg.stripe >> 10, cfg.overhead() * 100.0);
                    }
                    let cfg = st.parity_config();
                    if !cfg.enabled() {
                        println!("parity is disabled for this store; nothing to build (enable with --parity 1)");
                        return Ok(());
                    }
                    let t0 = Instant::now();
                    let r = st.parity_build(jobs.unwrap_or(st.settings.threads), *force)?;
                    let el = t0.elapsed().as_secs_f64();
                    println!("parity build: {} sidecars written, {} already current; {:.3} GB protected, {:.1} MB of parity ({:.2}%), p={} k={} stripe={} KiB; {:.2}s{}",
                        r.built, r.up_to_date, gb(r.bytes_protected), r.parity_bytes as f64 / 1048576.0, 100.0 * r.parity_bytes as f64 / r.bytes_protected.max(1) as f64,
                        cfg.p, cfg.k, cfg.stripe >> 10, el, if r.built > 0 { format!(" ({:.2} GB/s)", gb(r.bytes_protected) / el) } else { String::new() });
                    for e in r.errors.iter().take(20) { println!("  {e}"); }
                    if !r.errors.is_empty() { std::process::exit(1); }
                }
                ParityCmd::Status { .. } => {
                    let x = st.parity_status()?;
                    println!("parity geometry: p={} k={} stripe={} KiB → {:.2}% of segment space{}", x.cfg.p, x.cfg.k, x.cfg.stripe >> 10, x.cfg.overhead() * 100.0, if x.cfg.enabled() { "" } else { " (DISABLED)" });
                    println!("sealed segments: {} ({:.3} GB); covered by a current sidecar: {} ({:.3} GB); missing {}; stale {}; parity on disk {:.1} MB ({:.2}%)",
                        x.segments, gb(x.segment_bytes), x.covered, gb(x.covered_bytes), x.missing.len(), x.stale.len(), x.parity_bytes as f64 / 1048576.0, 100.0 * x.parity_bytes as f64 / x.segment_bytes.max(1) as f64);
                    if !x.missing.is_empty() { println!("  missing: {:?}", x.missing.iter().take(30).collect::<Vec<_>>()); }
                    for (sid, why) in x.stale.iter().take(10) { println!("  stale segment {sid}: {why}"); }
                    if x.cfg.enabled() && (x.covered < x.segments) { std::process::exit(1); }
                }
                ParityCmd::Verify { repair, .. } => {
                    let t0 = Instant::now();
                    let m = st.parity_verify(*repair)?;
                    let el = t0.elapsed().as_secs_f64();
                    print_media(&m, *repair);
                    println!("  {:.2}s ({:.2} GB/s)", el, gb(m.segment_bytes) / el.max(1e-9));
                    if !m.errors.is_empty() || (!*repair && m.damaged_stripes > 0) { std::process::exit(1); }
                }
            }
        }
        Cmd::RebuildIndex { store } => {
            let st = Store::open(store, s)?;
            let t0 = Instant::now();
            let (n, referenced, rejected) = st.rebuild_chunk_index()?;
            println!("rebuilt chunk index: {n} chunks ({referenced} referenced, {} unreferenced/garbage), {rejected} corrupt records ignored, {:.1}s", n.saturating_sub(referenced), t0.elapsed().as_secs_f64());
        }
        Cmd::Snapshot { store } => {
            let st = Store::open(store, s)?;
            println!("snapshot: {}", st.snapshot_metadata()?.display());
        }
        Cmd::AbsorbAppledouble { store, dry_run, force, json } => {
            let (r, via) = kraken_core::disk::absorb_appledouble(store, *dry_run, *force)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print_absorb(&r, via);
            }
        }
        Cmd::Evict { paths } => {
            let mut files = vec![];
            for p in paths {
                walk_source(p, &mut files, false);
            }
            evict_all(&files)?;
            println!("evicted {} files", files.len());
        }
        Cmd::Stats { store, json } => {
            if *json {
                use kraken_core::disk::{ServerStatus, SpaceStats};
                // A running server holds the store lock: report its published numbers instead.
                let space = match Store::open(store, s) {
                    Ok(st) => SpaceStats::of_store(&st)?,
                    Err(e) => match ServerStatus::load(store).filter(|x| x.server_alive_for(store)) {
                        Some(x) => x.space,
                        None => return Err(e),
                    },
                };
                println!("{}", serde_json::to_string_pretty(&space)?);
                return Ok(());
            }
            let st = Store::open(store, s)?;
            let x = st.stats()?;
            let on_disk = x.segment_bytes + x.parity_bytes + x.metadata_bytes + x.hot_disk_bytes;
            println!("files {} (inodes {}), logical {:.3} GB", x.files, x.inodes, gb(x.logical_bytes));
            println!("unique chunks {}: raw {:.3} GB, compressed {:.3} GB", x.unique_chunks, gb(x.unique_raw_bytes), gb(x.stored_chunk_bytes));
            println!("hot tier: {} files, {:.3} GB logical, {:.3} GB on disk ({} declined: gain < threshold, kept plain); {} copy-on-write files with {:.3} GB of overlay ranges", x.hot_files, gb(x.hot_bytes), gb(x.hot_disk_bytes), x.hot_declined, x.cow_files, gb(x.cow_bytes));
            println!("on disk: segments {:.3} GB + parity {:.3} GB + hot {:.3} GB + metadata {:.3} GB = {:.3} GB", gb(x.segment_bytes), gb(x.parity_bytes), gb(x.hot_disk_bytes), gb(x.metadata_bytes), gb(on_disk));
            println!("space saving {:.2}x ({:.1}% of original)", x.logical_bytes as f64 / on_disk.max(1) as f64, 100.0 * on_disk as f64 / x.logical_bytes.max(1) as f64);
            if x.garbage_bytes + x.unindexed_bytes > 0 {
                println!("reclaimable by compaction: garbage {} chunks {:.3} GB, unindexed segment bytes {:.3} GB", x.garbage_chunks, gb(x.garbage_bytes), gb(x.unindexed_bytes));
            }
            let pc = st.parity_config();
            println!("parity: p={} k={} stripe={} KiB ({:.2}% of segments){}; chunks referenced >= 64 times: {} ({:.1} MB stored = cost of a second copy)",
                pc.p, pc.k, pc.stripe >> 10, 100.0 * x.parity_bytes as f64 / x.segment_bytes.max(1) as f64, if pc.enabled() { "" } else { " DISABLED" }, x.hot_chunks, x.hot_chunk_bytes as f64 / 1048576.0);
            for (name, n, bytes) in st.table_sizes()? {
                println!("  table {name:<8} {n:>9} entries {:>8.1} MB  ({:.0} B/entry)", bytes as f64 / 1048576.0, if n > 0 { bytes as f64 / n as f64 } else { 0.0 });
            }
        }
        Cmd::Seal { store, min_gain } => {
            let st = Store::open(store, s)?;
            let t0 = Instant::now();
            let r = st.seal_pass(&kraken_core::store::SealConfig { seal_after: std::time::Duration::ZERO, min_gain: *min_gain, ..Default::default() })?;
            println!("sealed {} files ({} copy-on-write re-seals; {:.3} GB, {} inline), declined {} (gain < {:.0}%), raced {}, vanished {}, failed {}; {} new chunks, {:.3} GB stored; {:.1}s",
                r.sealed, r.cow_sealed, gb(r.sealed_bytes), r.inline, r.declined, min_gain * 100.0, r.raced, r.vanished, r.failed.len(), r.chunks_new, gb(r.stored_bytes), t0.elapsed().as_secs_f64());
            for f in r.failed.iter().take(10) { println!("  failed: {f:?}"); }
        }
        Cmd::TrainDicts { store, sample_tree } => {
            // Opening takes the store's lock: nothing else may be using it.
            let st = Store::open(store, s)?;
            let t0 = Instant::now();
            let made = kraken_core::codec::dict::train_tree(sample_tree, &st.root.join("dicts"), 20_000, 112 << 10)?;
            for (class, samples, bytes) in &made {
                println!("  dictionary {class:?}: {samples} samples → {bytes} bytes");
            }
            println!("trained {} new dictionaries into {} in {:.1}s (existing ones are never replaced)", made.len(), st.root.join("dicts").display(), t0.elapsed().as_secs_f64());
        }
        Cmd::Compact { store, min_garbage_fraction, dry_run, stage_pause_ms } => {
            let st = Store::open(store, s)?;
            let space = |label: &str, x: &kraken_core::store::Stats| {
                let live_chunks = x.unique_chunks.saturating_sub(x.garbage_chunks);
                let live_stored = x.stored_chunk_bytes.saturating_add(x.unique_chunks.saturating_mul(64)).saturating_sub(x.garbage_bytes);
                println!("{label}: segments {:.3} GB, live chunks {} ({:.3} GB stored), garbage {} chunks {:.3} GB, unindexed {:.3} GB",
                    gb(x.segment_bytes), live_chunks, gb(live_stored), x.garbage_chunks, gb(x.garbage_bytes), gb(x.unindexed_bytes));
            };
            space("before", &st.stats()?);
            let t0 = Instant::now();
            let policy = kraken_core::store::CompactPolicy {
                min_garbage_fraction: *min_garbage_fraction,
                dry_run: *dry_run,
                stage_pause: std::time::Duration::from_millis(*stage_pause_ms),
                ..Default::default()
            };
            let r = st.compact(&policy)?;
            println!("{} of {} segments selected (garbage or unindexed >= {:.0}%, or >= 1 MiB unindexed)", r.candidates.len(), r.segments_scanned, min_garbage_fraction * 100.0);
            for u in r.candidates.iter().take(20) {
                println!("  segment {:>8}: {:>8.1} MB, live {:>7} rec {:>8.1} MB, garbage {:>7} rec {:>8.1} MB, unindexed {:>8.1} MB ({:.0}% dead)",
                    u.id, u.file_bytes as f64 / 1048576.0, u.live_records, u.live_bytes as f64 / 1048576.0, u.garbage_records, u.garbage_bytes as f64 / 1048576.0, u.unindexed_bytes as f64 / 1048576.0, u.dead_fraction() * 100.0);
            }
            if !*dry_run {
                println!("compacted {} segments: copied {} live records ({:.3} GB), dropped {} garbage records, removed {:.3} GB → reclaimed {:.3} GB in {:.1}s",
                    r.segments_compacted, r.records_copied, gb(r.bytes_copied), r.garbage_records_dropped, gb(r.bytes_removed), r.bytes_reclaimed() as f64 / 1e9, t0.elapsed().as_secs_f64());
                space("after", &st.stats()?);
            }
            for (ids, why) in &r.skipped { println!("  skipped segments {ids:?}: {why}"); }
            if !r.skipped.is_empty() { std::process::exit(1); }
        }
        Cmd::CompactDb { store } => {
            let t0 = Instant::now();
            let r = kraken_core::disk::compact_db(store)?;
            let freed = r.bytes_before.saturating_sub(r.bytes_after);
            println!(
                "compacted kraken.redb: {:.3} GB -> {:.3} GB (freed {:.3} GB, changed={}, {:.1}s)",
                gb(r.bytes_before), gb(r.bytes_after), gb(freed), r.compacted, t0.elapsed().as_secs_f64()
            );
        }
        Cmd::Recompress { store, level, max_gb, min_saving, dry_run, stage_pause_ms } => {
            anyhow::ensure!((1..=22).contains(level), "--level must be between 1 and 22 (got {level})");
            anyhow::ensure!(max_gb.is_finite() && *max_gb > 0.0, "--max-gb must be a finite positive number (got {max_gb})");
            anyhow::ensure!(min_saving.is_finite() && (0.0..1.0).contains(min_saving), "--min-saving must be finite and in [0.0, 1.0)");
            let st = Store::open(store, s)?;
            let before = st.stats()?;
            let max_bytes = (*max_gb * 1e9).min(u64::MAX as f64) as u64;
            let policy = kraken_core::store::RecompressPolicy { target_level: *level, min_saving: *min_saving, max_bytes, dry_run: *dry_run };
            let r = st.recompress_staged(&policy, std::time::Duration::from_millis(*stage_pause_ms))?;
            let read_gb = r.bytes_before as f64 / 1e9;
            println!("{} {} of {} examined segments ({} live chunks, {} re-encoded at zstd-{level}): {:.3} GB → {:.3} GB ({:+.1}%) in {:.1}s{}",
                if *dry_run { "would rewrite" } else { "rewrote" }, r.segments_retired, r.segments_examined, r.chunks_examined, r.chunks_recompressed,
                read_gb, gb(r.bytes_after), if r.bytes_before > 0 { (r.bytes_after as f64 / r.bytes_before as f64 - 1.0) * 100.0 } else { 0.0 }, r.secs,
                if r.done { "; nothing left" } else { "; run again to continue" });
            if !*dry_run {
                let after = st.stats()?;
                println!("segments {:.3} GB → {:.3} GB", gb(before.segment_bytes), gb(after.segment_bytes));
            }
            for (sid, why) in &r.skipped { println!("  skipped segment {sid}: {why}"); }
            if !r.skipped.is_empty() { std::process::exit(1); }
        }
        Cmd::Fsck { store, no_scrub } => {
            let st = Store::open(store, s)?;
            let t0 = Instant::now();
            let (problems, inodes, dirents, extents) = st.fsck()?;
            println!("fsck: {inodes} inodes, {dirents} dirents, {extents} extents, {} problems ({:.2}s)", problems.len(), t0.elapsed().as_secs_f64());
            for p in problems.iter().take(30) { println!("  {p}"); }
            let mut bad = !problems.is_empty();
            if !no_scrub {
                let t0 = Instant::now();
                let (n, bytes, errors) = st.scrub()?;
                println!("scrub: {n} chunks, {:.2} GB in {:.1}s: {} errors", gb(bytes), t0.elapsed().as_secs_f64(), errors.len());
                for e in errors.iter().take(20) { println!("  {e}"); }
                bad |= !errors.is_empty();
            }
            if bad { std::process::exit(1); }
        }
        Cmd::BenchRead { store, source, rounds } => {
            let st = Store::open(store, s)?;
            st.watch_memory_pressure();
            let files = st.walk_files()?;
            let total: u64 = files.iter().map(|f| f.2).sum();
            let segdir = store.join("segments");
            let segs: Vec<_> = std::fs::read_dir(&segdir)?.flatten().map(|e| e.path()).collect();
            evict_all(&segs)?;
            let res = segs.iter().map(|p| resident_fraction(p)).sum::<f64>() / segs.len().max(1) as f64;
            println!("{} files, {:.2} GB logical; segment pages in kernel cache: {:.1}%; threads {} cache {} MB",
                files.len(), gb(total), res * 100.0, st.settings.threads, st.settings.cache_bytes >> 20);
            for round in 1..=*rounds {
                if round > 1 {
                    evict_all(&segs)?;
                }
                let t0 = Instant::now();
                let got: u64 = st.pool().install(|| files.par_iter().map(|(_, ino, _)| st.read_file(*ino).map(|v| v.len() as u64)).sum::<Result<u64>>())?;
                let el = t0.elapsed().as_secs_f64();
                println!("kraken round {round}: {:.2} GB in {:.2}s = {:.0} MB/s ({:.0} files/s)", gb(got), el, got as f64 / 1048576.0 / el, files.len() as f64 / el);
            }
            if let Some(src) = source {
                let mut paths: Vec<PathBuf> = vec![];
                walk_source(src, &mut paths, false);
                evict_all(&paths)?;
                let sample: Vec<_> = paths.iter().filter(|p| p.metadata().map(|m| m.len() > 1 << 20).unwrap_or(false)).take(200).collect();
                let res = sample.iter().map(|p| resident_fraction(p)).sum::<f64>() / sample.len().max(1) as f64;
                let t0 = Instant::now();
                let got: u64 = st.pool().install(|| paths.par_iter().map(|p| {
                    let Ok(mut f) = std::fs::File::open(p) else { return 0 };
                    unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) };
                    let mut v = Vec::new();
                    f.read_to_end(&mut v).map(|n| n as u64).unwrap_or(0)
                }).sum());
                let el = t0.elapsed().as_secs_f64();
                println!("original tree (APFS, F_NOCACHE; {:.0}% of sampled pages were cached): {:.2} GB in {:.2}s = {:.0} MB/s ({:.0} files/s)",
                    res * 100.0, gb(got), el, got as f64 / 1048576.0 / el, paths.len() as f64 / el);
            }
        }
        Cmd::ApfsOptimize { dir, apply, dc_codec, no_dedup, no_compress, min_gain, min_age, exclude, no_open_check } => {
            anyhow::ensure!(min_gain.is_finite() && (0.0..1.0).contains(min_gain), "--min-gain must be finite and in [0.0, 1.0)");
            let effective_dc_codec = if dc_codec == "auto" {
                cli.codec.as_deref().unwrap_or(dc_codec.as_str())
            } else {
                dc_codec.as_str()
            };
            let opt = kraken_core::apfs::Options {
                codec: kraken_core::apfs::DcCodec::parse(effective_dc_codec)?,
                apply: *apply, dedup: !no_dedup, compress: !no_compress, min_gain: *min_gain,
                min_age: std::time::Duration::from_secs(min_age.saturating_mul(60)), exclude: exclude.clone(), skip_open: !no_open_check,
            };
            let pool = s.thread_pool()?;
            let t0 = Instant::now();
            let r = kraken_core::apfs::optimize(dir, &opt, &pool, &|p| eprintln!("  {p}..."))?;
            let el = t0.elapsed().as_secs_f64();
            println!("{} {}: {} files, {:.3} GB logical, {:.3} GB allocated  ({:.1}s)", if *apply { "APPLIED" } else { "DRY RUN" }, dir.display(), r.files, gb(r.bytes), gb(r.alloc_before), el);
            println!("  dedup (clones):  {} files, {:.3} GB", r.dup_files, gb(r.dup_saved));
            let per_codec: Vec<String> = r.codec_files.iter().map(|(c, n)| format!("{n} {c}")).collect();
            println!("  compression:     {} files, {:.3} GB  (codec {effective_dc_codec}: {})", r.compressed_files, gb(r.compress_saved), per_codec.join(", "));
            let total = r.dup_saved + r.compress_saved;
            println!("  total saving:    {:.3} GB -> allocated {:.3} GB ({:.2}x)", gb(total), gb(r.alloc_before - total.min(r.alloc_before)), r.alloc_before as f64 / (r.alloc_before - total.min(r.alloc_before)).max(1) as f64);
            if let Some(d) = r.volume_free_delta { println!("  volume free space change (statfs): {:+.3} GB", d as f64 / 1e9); }
            for (why, n) in &r.skipped { println!("  skipped {n:>7}  {why}"); }
            if r.skipped.get("modified less than --min-age ago").is_some_and(|n| *n > 0) {
                println!("  (files modified within the last {min_age} min are left alone; pass --min-age 0 to include them)");
            }
            for e in r.errors.iter().take(20) { println!("  ERROR {e}"); }
            if !r.errors.is_empty() { println!("  {} errors (originals left untouched)", r.errors.len()); }
        }
        Cmd::ApfsDecompress { dir, apply } => {
            let pool = s.thread_pool()?;
            let (n, errors) = kraken_core::apfs::decompress(dir, *apply, &pool)?;
            println!("{} {n} compressed files; {} errors", if *apply { "decompressed" } else { "would decompress" }, errors.len());
            for e in errors.iter().take(20) { println!("  {e}"); }
        }
        Cmd::ApfsBench { dir } => {
            let mut paths = vec![];
            walk_source(dir, &mut paths, false);
            evict_all(&paths)?;
            let pool = s.thread_pool()?;
            let t0 = Instant::now();
            let got: u64 = pool.install(|| paths.par_iter().map(|p| {
                let Ok(mut f) = std::fs::File::open(p) else { return 0 };
                let mut buf = vec![0u8; 8 << 20];
                let mut n = 0u64;
                while let Ok(r) = f.read(&mut buf) { if r == 0 { break; } n += r as u64; }
                n
            }).sum());
            let el = t0.elapsed().as_secs_f64();
            println!("{}: {} files, {:.2} GB in {:.2}s = {:.0} MB/s ({:.0} files/s, {} threads)", dir.display(), paths.len(), gb(got), el, got as f64 / 1048576.0 / el, paths.len() as f64 / el, s.threads);
        }
        Cmd::BenchFile { store, path, source } => {
            let st = Store::open(store, s)?;
            let ino = st.lookup(path)?.context("not found in store")?;
            let size = st.stat(ino)?.size;
            let mb = |b: u64, t: f64| b as f64 / 1048576.0 / t;
            let segs: Vec<PathBuf> = std::fs::read_dir(store.join("segments"))?.flatten().map(|e| e.path()).collect();
            let seg_res = |segs: &[PathBuf]| segs.iter().map(|p| resident_fraction(p)).sum::<f64>() / segs.len().max(1) as f64 * 100.0;
            kraken_core::segment::evict_from_page_cache(source)?;
            evict_all(&segs)?;
            let (_, stored) = st.footprint_or_zero(ino);
            println!("{path}: {:.2} GB, stored {:.2} GB (ratio {:.2}), source cached {:.1}% after evict", gb(size), gb(stored), size as f64 / stored.max(1) as f64, resident_fraction(source) * 100.0);
            // original, sequential 8 MB reads, page cache bypassed
            let mut f = std::fs::File::open(source)?;
            unsafe { libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1) };
            let mut buf = vec![0u8; 8 << 20];
            let t0 = Instant::now();
            let mut n = 0u64;
            loop { let r = f.read(&mut buf)?; if r == 0 { break; } n += r as u64; }
            println!("  APFS original, sequential 8MB:        {:>6.0} MB/s", mb(n, t0.elapsed().as_secs_f64()));
            // engine, whole-file batched parallel decode (cold: engine cache empty)
            st.clear_cache();
            evict_all(&segs)?;
            print!("  (segments cached before: {:.1}%)", seg_res(&segs));
            let t0 = Instant::now();
            let v = st.read_file(ino)?;
            println!("\n  kraken read_file, batched ({} thr):     {:>6.0} MB/s   (segments cached after: {:.1}%)", st.settings.threads, mb(v.len() as u64, t0.elapsed().as_secs_f64()), seg_res(&segs));
            drop(v);
            evict_all(&segs)?;
            // engine, sequential 8 MB positional reads like an app would issue (readahead)
            st.clear_cache();
            let t0 = Instant::now();
            let mut off = 0u64;
            while off < size { let r = st.read_at(ino, off, &mut buf)?; if r == 0 { break; } off += r as u64; }
            println!("  kraken read_at, sequential 8MB:         {:>6.0} MB/s   (segments cached after: {:.1}%)", mb(off, t0.elapsed().as_secs_f64()), seg_res(&segs));
        }
    }
    Ok(())
}

trait Footprint {
    fn footprint_or_zero(&self, ino: u64) -> (u64, u64);
}
impl Footprint for Store {
    fn footprint_or_zero(&self, ino: u64) -> (u64, u64) {
        self.file_footprint(ino).unwrap_or((0, 0))
    }
}

trait ModeBits {
    fn mode_bits(&self) -> u32;
}
impl ModeBits for std::fs::Permissions {
    fn mode_bits(&self) -> u32 {
        std::os::unix::fs::PermissionsExt::mode(self)
    }
}

fn print_absorb(r: &kraken_core::store::AbsorbStats, via: &str) {
    let verb = if r.dry_run { "would absorb" } else { "absorbed" };
    println!("{verb} {} of {} AppleDouble file(s) ({via}, {:.1}s): {} attribute(s) added (Finder Info {}, resource forks {}), {} empty, {:.1} MB of ._ files removed",
        r.absorbed, r.candidates, r.secs, r.xattrs_added, r.finder_info, r.resource_forks, r.empty, r.bytes_removed as f64 / 1e6);
    if r.xattrs_kept > 0 {
        println!("  {} attribute(s) the file already had: {} identical, {} replaced by the ._ file's value (counted as added)",
            r.xattrs_kept, r.xattrs_kept.saturating_sub(r.conflicts), r.conflicts);
    }
    if r.left() > 0 {
        println!("  left in place: {} without companion, {} malformed, {} foreign (not written by the NFS client), {} not a file, {} too large, {} changed meanwhile, {} failed",
            r.no_companion, r.malformed, r.foreign, r.not_a_file, r.too_large, r.changed, r.failed);
        for e in &r.examples {
            println!("    {e}");
        }
    }
}

fn disk_mountpoint(cli: &Cli) -> Result<PathBuf> {
    use kraken_core::disk::{DiskConfig, DiskPaths};
    let config = match &cli.config { Some(p) => p.clone(), None => DiskPaths::default_config()? };
    DiskConfig::load(&config).context("Kraken Disk is not set up")?.mountpoint_path()
}

fn scan_cmd(cli: &Cli, min_mb: u64, json: bool, roots: &[PathBuf]) -> Result<()> {
    let mnt = disk_mountpoint(cli).ok();
    let out = std::sync::Mutex::new(std::io::stdout());
    let emit = |v: serde_json::Value| {
        use std::io::Write;
        let mut o = out.lock().unwrap();
        let _ = writeln!(o, "{v}");
        let _ = o.flush();
    };
    let last: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(std::time::Instant::now().checked_sub(std::time::Duration::from_secs(1)));
    let t0 = std::time::Instant::now();
    let (items, denied) = kraken_core::scan::scan_roots(
        min_mb << 20,
        mnt.as_deref(),
        roots,
        &|done, total, p| {
            let mut l = last.lock().unwrap();
            let due = l.is_none_or(|prev| prev.elapsed().as_millis() >= 200);
            if json && (due || done == total) {
                *l = Some(std::time::Instant::now());
                emit(serde_json::json!({"event": "progress", "done": done, "total": total, "path": p}));
            }
        },
        &|item| {
            if json {
                emit(serde_json::json!({"event": "item", "item": item}));
            }
        },
    );
    let saving: u64 = items.iter().filter(|i| i.verdict == "recommended").map(|i| i.saving).sum();
    if json {
        emit(serde_json::json!({"event": "done", "items": items.len(), "recommended_saving": saving, "unreadable": denied, "secs": t0.elapsed().as_secs()}));
    } else {
        let mut items = items;
        items.sort_by(|a, b| b.saving.cmp(&a.saving));
        for i in &items {
            println!("{:>9.2} GB {:>5.2}x  save {:>7.2} GB  {:<12} {}  ({})", i.on_ssd as f64 / 1e9, i.ratio, i.saving as f64 / 1e9, i.verdict, i.path, i.reason);
        }
        println!("recommended items would free about {:.1} GB ({} s)", saving as f64 / 1e9, t0.elapsed().as_secs());
        for d in &denied {
            println!("not scanned (macOS did not allow reading it): {}", d.display());
        }
    }
    Ok(())
}

extern "C" fn on_interrupt(_: libc::c_int) {
    kraken_core::relocate::STOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn link_cmd(paths: &[PathBuf], dir: Option<&Path>, json: bool) -> Result<()> {
    let (mut links, mut errors) = (vec![], vec![]);
    for p in paths {
        match kraken_core::link::create(p, dir) {
            Ok(m) => {
                if !json {
                    println!("{} -> {}", m.link.display(), m.target.display());
                }
                links.push(m);
            }
            Err(e) => {
                if !json {
                    eprintln!("kraken link: {e:#}");
                }
                errors.push(serde_json::json!({"path": p.to_string_lossy(), "error": format!("{e:#}")}));
            }
        }
    }
    if json {
        let links: Vec<_> = links.iter().map(|m| serde_json::json!({"target": m.target.to_string_lossy(), "link": m.link.to_string_lossy()})).collect();
        println!("{}", serde_json::json!({"links": links, "errors": errors}));
    }
    if !errors.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

fn move_cmd(cli: &Cli, paths: &[PathBuf], json: bool, force: bool, no_link: bool) -> Result<()> {
    use kraken_core::disk::{DiskConfig, DiskPaths};
    let config = match &cli.config { Some(p) => p.clone(), None => DiskPaths::default_config()? };
    let cfg = DiskConfig::load(&config).context("Kraken Disk is not set up")?;
    let (mnt, store) = (cfg.mountpoint_path()?, cfg.store_path()?);
    // Ctrl-C / SIGINT and SIGTERM: stop at the next safe point instead of dying mid-copy.
    kraken_core::relocate::STOP.store(false, std::sync::atomic::Ordering::Relaxed);
    unsafe {
        libc::signal(libc::SIGINT, on_interrupt as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_interrupt as *const () as libc::sighandler_t);
    }
    anyhow::ensure!(kraken_core::disk::disk_mounted_at(&mnt), "Kraken Disk is not mounted at {} (open it from the menu first)", mnt.display());
    let emit = |v: serde_json::Value| {
        use std::io::Write;
        if json {
            println!("{v}");
        } else if v["event"] == "unit" {
            println!("  {} moved ({:.2} GB)", v["unit"].as_str().unwrap_or(""), v["bytes"].as_f64().unwrap_or(0.0) / 1e9);
        } else if v["event"] == "done" {
            println!("moved {} -> {} ({:.2} GB, {} files verified)", v["path"].as_str().unwrap_or(""), v["dst"].as_str().unwrap_or(""), v["bytes"].as_f64().unwrap_or(0.0) / 1e9, v["files"]);
            for l in v["left"].as_array().into_iter().flatten() {
                println!("  left in place (cannot be removed): {}", l.as_str().unwrap_or(""));
            }
        }
        let _ = std::io::stdout().flush();
    };
    let mut failed = 0;
    for p in paths {
        let abs = std::path::absolute(p)?;
        let p = match (abs.parent(), abs.file_name()) {
            (Some(par), Some(name)) => std::fs::canonicalize(par).map(|c| c.join(name)).unwrap_or(abs),
            _ if abs == Path::new("/") => abs,
            _ => std::fs::canonicalize(&abs).unwrap_or(abs),
        };
        emit(serde_json::json!({"event": "start", "path": p}));
        if kraken_core::relocate::STOP.load(std::sync::atomic::Ordering::Relaxed) {
            emit(serde_json::json!({"event": "error", "path": p, "error": "stopped before it started"}));
            failed += 1;
            continue;
        }
        let moved = kraken_core::relocate::relocate_flags(&p, &mnt, &store, force, no_link, &emit);
        if let Err(e) = moved {
            failed += 1;
            // forceable: `--force` (the app's "Move Anyway") would move it.
            // needs_admin: folders of another user inside — made the user's (by an administrator)
            // they move too.
            emit(serde_json::json!({"event": "error", "path": p, "error": format!("{e:#}"), "forceable": kraken_core::relocate::is_forceable(&e), "needs_admin": kraken_core::relocate::needs_admin(&e)}));
            if !json {
                eprintln!("{}: {e:#}", p.display());
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} item(s) not moved");
    Ok(())
}
