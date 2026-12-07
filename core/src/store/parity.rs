//! Reed–Solomon parity sidecars: self-healing segments (docs/VOLUME-DESIGN.md §5.2).
//!
//! Every record already carries an xxh3 of its payload and the BLAKE3 id of its content, so bit
//! rot is always *detected*. This module adds the redundancy that lets it be *repaired*.
//!
//! A sealed (rotated, immutable) segment gets a sidecar `<store>/parity/NNNNNNNN.par`. The
//! segment is cut into stripes of `stripe` bytes (64 KiB); every group of `k` consecutive
//! stripes (256) gets `p` Reed–Solomon parity stripes (1 by default, up to 4). The sidecar also
//! stores an xxh3 per data stripe and per parity stripe, so a damaged stripe is *located*
//! exactly — this is erasure decoding with known positions, and `p` parity stripes therefore
//! recover up to `p` lost stripes per group (data or parity).
//!
//! ```text
//!  .par layout                                    default sizes for a 256 MiB segment
//!  0   header, 64 bytes (own xxh3)                64 B
//!  64  data stripe checksums,   8 B × n_stripes   32 KiB   (4096 stripes)
//!      parity stripe checksums, 8 B × n_groups·p  128 B    (16 groups × 1)
//!      parity stripes,          stripe × n_groups·p  1 MiB
//!                                               => 1.031 MiB = 0.403 % of the segment
//! ```
//!
//! Staleness: the header carries the segment id, the segment length at build time and an xxh3
//! over the whole checksum vector (the "fingerprint"). A sidecar whose fingerprint or length
//! does not match is *ignored*, never used — a stale parity file must never be able to
//! "repair" good data. Segment ids are never reused and a sealed segment never grows, so a
//! length mismatch means either a stale sidecar (segment longer) or media loss at the tail
//! (segment shorter; those stripes are then treated as erasures and rewritten).
//!
//! Repair is never trusted on the parity's word alone: a reconstructed stripe must match its
//! stored checksum, and every record it touches must decode and re-hash to its BLAKE3 chunk id
//! before a single byte is written back.

use super::*;
use crate::segment::{decode_record, seg_path, ChunkId, Loc, RecordHeader, HEADER_LEN as REC_HDR};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use xxhash_rust::xxh3::{xxh3_64, Xxh3};

pub const MAGIC: u32 = u32::from_le_bytes(*b"KRP1");
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 64;
/// 64 KiB: the CDC target chunk size, so one damaged stripe usually touches one or two records.
pub const DEFAULT_STRIPE: u32 = 64 << 10;
/// 256 data stripes per group → 1 parity stripe per 16 MiB = 0.4 % with the checksum vector.
pub const DEFAULT_K: u32 = 256;
pub const MAX_P: u32 = 4;

/// Reed–Solomon geometry of a store's parity sidecars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParityConfig {
    pub stripe: u32,
    /// Data stripes per group.
    pub k: u32,
    /// Parity stripes per group; 0 disables parity entirely.
    pub p: u32,
}

impl Default for ParityConfig {
    fn default() -> Self {
        Self { stripe: DEFAULT_STRIPE, k: DEFAULT_K, p: 1 }
    }
}

impl ParityConfig {
    pub fn enabled(&self) -> bool {
        self.p > 0
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.p <= MAX_P, "parity must be 0..={MAX_P} stripes per group (got {})", self.p);
        ensure!(self.k >= 1, "parity group must hold at least one data stripe");
        // reed-solomon-simd works over GF(2^16): at most 65536 shards, 64-byte granularity.
        ensure!(self.k as u64 + self.p as u64 <= 65536, "parity group too large ({} + {})", self.k, self.p);
        ensure!(self.stripe >= 64 && self.stripe.is_multiple_of(64), "parity stripe size must be a positive multiple of 64 bytes (got {})", self.stripe);
        Ok(())
    }

    /// Space cost as a fraction of the protected segment (parity stripes + checksum vectors).
    pub fn overhead(&self) -> f64 {
        if !self.enabled() {
            return 0.0;
        }
        let per_group = (self.k as f64 + self.p as f64) * 8.0 + self.p as f64 * self.stripe as f64;
        per_group / (self.k as f64 * self.stripe as f64)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ParityHeader {
    pub stripe: u32,
    pub k: u32,
    pub p: u32,
    pub segment: u32,
    /// Segment length when the sidecar was built.
    pub segment_len: u64,
    pub n_stripes: u64,
    /// xxh3 over the data- and parity-stripe checksum vectors (the staleness fingerprint).
    pub sums_xxh3: u64,
    pub built_ns: i64,
}

impl ParityHeader {
    pub fn config(&self) -> ParityConfig {
        ParityConfig { stripe: self.stripe, k: self.k, p: self.p }
    }

    pub fn n_groups(&self) -> u64 {
        self.n_stripes.div_ceil(self.k as u64)
    }

    pub fn n_parity(&self) -> u64 {
        self.n_groups() * self.p as u64
    }

    /// File offsets of the three sections after the header.
    fn sections(&self) -> (u64, u64, u64) {
        let sums = HEADER_LEN as u64;
        let psums = sums + 8 * self.n_stripes;
        let data = psums + 8 * self.n_parity();
        (sums, psums, data)
    }

    pub fn file_len(&self) -> u64 {
        self.sections().2 + self.n_parity() * self.stripe as u64
    }

    fn encode(&self) -> [u8; HEADER_LEN] {
        let mut h = [0u8; HEADER_LEN];
        h[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        h[4..6].copy_from_slice(&VERSION.to_le_bytes());
        h[8..12].copy_from_slice(&self.stripe.to_le_bytes());
        h[12..16].copy_from_slice(&self.k.to_le_bytes());
        h[16..20].copy_from_slice(&self.p.to_le_bytes());
        h[20..24].copy_from_slice(&self.segment.to_le_bytes());
        h[24..32].copy_from_slice(&self.segment_len.to_le_bytes());
        h[32..40].copy_from_slice(&self.n_stripes.to_le_bytes());
        h[40..48].copy_from_slice(&self.sums_xxh3.to_le_bytes());
        h[48..56].copy_from_slice(&self.built_ns.to_le_bytes());
        let x = xxh3_64(&h[..56]);
        h[56..64].copy_from_slice(&x.to_le_bytes());
        h
    }

    fn decode(h: &[u8]) -> Result<Self> {
        ensure!(h.len() >= HEADER_LEN, "short parity header");
        ensure!(u32::from_le_bytes(h[0..4].try_into()?) == MAGIC, "bad parity magic");
        ensure!(u16::from_le_bytes(h[4..6].try_into()?) == VERSION, "unsupported parity format version {}", u16::from_le_bytes(h[4..6].try_into()?));
        ensure!(u64::from_le_bytes(h[56..64].try_into()?) == xxh3_64(&h[..56]), "parity header checksum mismatch");
        let me = Self {
            stripe: u32::from_le_bytes(h[8..12].try_into()?),
            k: u32::from_le_bytes(h[12..16].try_into()?),
            p: u32::from_le_bytes(h[16..20].try_into()?),
            segment: u32::from_le_bytes(h[20..24].try_into()?),
            segment_len: u64::from_le_bytes(h[24..32].try_into()?),
            n_stripes: u64::from_le_bytes(h[32..40].try_into()?),
            sums_xxh3: u64::from_le_bytes(h[40..48].try_into()?),
            built_ns: i64::from_le_bytes(h[48..56].try_into()?),
        };
        me.config().validate().context("parity header describes an impossible geometry")?;
        ensure!(me.p >= 1, "parity header describes zero parity stripes");
        ensure!(me.n_stripes == me.segment_len.div_ceil(me.stripe as u64), "parity header stripe count does not match its segment length");
        Ok(me)
    }
}

pub fn parity_path(dir: &Path, sid: u32) -> PathBuf {
    dir.join(format!("{sid:08}.par"))
}

fn fingerprint(sums: &[u64], psums: &[u64]) -> u64 {
    let mut h = Xxh3::new();
    for v in sums.iter().chain(psums.iter()) {
        h.update(&v.to_le_bytes());
    }
    h.digest()
}

/// Reads `len` bytes at `off`, zero-filling everything past the end of the file. Stripes are
/// always checksummed and encoded at their full padded width.
fn read_padded(f: &File, off: u64, len: usize, file_len: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    if off < file_len {
        let n = ((file_len - off) as usize).min(len);
        f.read_exact_at(&mut buf[..n], off)?;
    }
    Ok(buf)
}

// --------------------------------------------------------------------------------- building

pub struct BuildInfo {
    pub segment: u32,
    pub segment_len: u64,
    pub parity_bytes: u64,
}

/// Walks the records of a segment as its bytes stream past (group by group) and counts the
/// complete records whose payload fails its xxh3. A header that does not decode ends the walk:
/// there is no framing to resync on, and a torn tail after a crash looks exactly like that.
#[derive(Default)]
struct RecordWalk {
    carry: Vec<u8>,
    corrupt: u64,
    stopped: bool,
    zero_tail: bool,
}

impl RecordWalk {
    fn feed(&mut self, bytes: &[u8]) {
        if self.stopped {
            if self.zero_tail && bytes.iter().any(|&b| b != 0) {
                // Non-zero bytes after an all-zero header: damaged header inside the segment,
                // not a harmless zero-padded tail.
                self.corrupt += 1;
                self.zero_tail = false;
            }
            return;
        }
        let buf: std::borrow::Cow<[u8]> = if self.carry.is_empty() { bytes.into() } else {
            let mut v = std::mem::take(&mut self.carry);
            v.extend_from_slice(bytes);
            v.into()
        };
        let mut pos = 0usize;
        while pos + REC_HDR <= buf.len() {
            let Ok(h) = RecordHeader::decode(&buf[pos..pos + REC_HDR]) else {
                self.stopped = true;
                if buf[pos..].iter().all(|&b| b == 0) {
                    self.zero_tail = true;
                } else {
                    self.corrupt += 1;
                }
                return;
            };
            let end = pos + REC_HDR + h.stored_len as usize;
            if end > buf.len() {
                break;
            }
            if xxh3_64(&buf[pos + REC_HDR..end]) != h.payload_xxh3 {
                self.corrupt += 1;
            }
            pos = end;
        }
        self.carry = buf[pos..].to_vec();
    }
}

/// Builds (or replaces) the sidecar of one sealed segment. Written to a temporary file,
/// fsynced and renamed. A plain fsync (not F_FULLFSYNC, whose drive-cache flush stalls every
/// writer): a sidecar is never trusted unchecked, so one that a power loss left torn or empty
/// behind its rename (header checksum, length, checksum-vector fingerprint; each parity stripe
/// has its own checksum) is `Stale` — ignored for repair and rebuilt by the next repair pass
/// (`parity_verify(true)`, the automatic scrub) or `parity build`; one whose rename was lost is
/// `Missing`, as after any interrupted build. A process or kernel crash keeps fsynced data.
///
/// The records are checksum-verified as they stream past: parity is never built over bytes
/// that are already damaged (it would protect the damage). The caller must guarantee the
/// segment is sealed: parity for a growing segment would be stale the moment the next record
/// lands.
pub fn build_for(seg: &Path, par_dir: &Path, sid: u32, cfg: ParityConfig) -> Result<BuildInfo> {
    build_for_inner(seg, par_dir, sid, cfg, None)
}

fn build_for_inner(seg: &Path, par_dir: &Path, sid: u32, cfg: ParityConfig, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<BuildInfo> {
    cfg.validate()?;
    ensure!(cfg.enabled(), "parity is disabled");
    if cancel.is_some_and(|c| c.load(Relaxed)) {
        bail!("shutdown requested");
    }
    std::fs::create_dir_all(par_dir)?;
    let f = File::open(seg).with_context(|| format!("open segment {sid} for parity"))?;
    let seg_len = f.metadata()?.len();
    let s = cfg.stripe as usize;
    let n_stripes = seg_len.div_ceil(cfg.stripe as u64);
    let n_groups = n_stripes.div_ceil(cfg.k as u64);
    let mut sums: Vec<u64> = Vec::with_capacity(n_stripes as usize);
    let mut psums: Vec<u64> = Vec::with_capacity((n_groups * cfg.p as u64) as usize);
    let mut pdata: Vec<u8> = Vec::with_capacity((n_groups * cfg.p as u64) as usize * s);
    let mut shards: Vec<Vec<u8>> = Vec::with_capacity(cfg.k as usize);
    let mut walk = RecordWalk::default();
    for g in 0..n_groups {
        let first = g * cfg.k as u64;
        let k_act = (n_stripes - first).min(cfg.k as u64) as usize;
        shards.clear();
        for i in 0..k_act {
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                bail!("shutdown requested");
            }
            let off = (first + i as u64) * cfg.stripe as u64;
            let b = read_padded(&f, off, s, seg_len)?;
            walk.feed(&b[..seg_len.saturating_sub(off).min(s as u64) as usize]);
            sums.push(xxh3_64(&b));
            shards.push(b);
        }
        for r in encode_group(k_act, cfg.p as usize, &shards)? {
            psums.push(xxh3_64(&r));
            pdata.extend_from_slice(&r);
        }
    }
    ensure!(
        walk.corrupt == 0,
        "{} record(s) fail their payload checksum: refusing to build parity over damaged data (run `kraken scrub` to see which files are affected)",
        walk.corrupt
    );
    let header = ParityHeader {
        stripe: cfg.stripe,
        k: cfg.k,
        p: cfg.p,
        segment: sid,
        segment_len: seg_len,
        n_stripes,
        sums_xxh3: fingerprint(&sums, &psums),
        built_ns: now_ns(),
    };
    let mut out = Vec::with_capacity(header.file_len() as usize);
    out.extend_from_slice(&header.encode());
    for v in sums.iter().chain(psums.iter()) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&pdata);
    debug_assert_eq!(out.len() as u64, header.file_len());
    let tmp = par_dir.join(format!("{sid:08}.par.tmp"));
    let dst = parity_path(par_dir, sid);
    {
        let mut w = File::create(&tmp)?;
        std::io::Write::write_all(&mut w, &out)?;
        let t0 = ioprof::start();
        sync_fd(std::os::unix::io::AsRawFd::as_raw_fd(&w), SyncMode::Plain)?;
        ioprof::flush(ioprof::Site::Parity, SyncMode::Plain, t0);
    }
    std::fs::rename(&tmp, &dst)?;
    Ok(BuildInfo { segment: sid, segment_len: seg_len, parity_bytes: out.len() as u64 })
}

fn encode_group(k: usize, p: usize, shards: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
    reed_solomon_simd::encode(k, p, shards).map_err(|e| anyhow::anyhow!("Reed-Solomon encode (k={k}, p={p}): {e}"))
}

// --------------------------------------------------------------------------------- loading

/// What a segment's sidecar can be. `Stale` carries the reason so scrub can report it; a stale
/// sidecar is never used for repair.
pub enum Parity {
    Missing,
    Stale(String),
    Ready(Box<ParitySet>),
}

impl Parity {
    pub fn ready(self) -> Option<Box<ParitySet>> {
        match self {
            Parity::Ready(p) => Some(p),
            _ => None,
        }
    }
}

/// An open, validated sidecar.
pub struct ParitySet {
    h: ParityHeader,
    /// Checksums of the data stripes and (after them) of the parity stripes.
    sums: Vec<u64>,
    psums: Vec<u64>,
    file: File,
    /// Bytes the segment is missing relative to the sidecar (media loss at the tail).
    pub truncated_by: u64,
}

/// Opens the sidecar of `sid` and checks it against a segment of `seg_len` bytes.
pub fn load(par_dir: &Path, sid: u32, seg_len: u64) -> Parity {
    match load_inner(par_dir, sid, seg_len) {
        Ok(p) => p,
        Err(e) => Parity::Stale(format!("{e:#}")),
    }
}

fn load_inner(par_dir: &Path, sid: u32, seg_len: u64) -> Result<Parity> {
    let path = parity_path(par_dir, sid);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Parity::Missing),
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    let mut hb = [0u8; HEADER_LEN];
    file.read_exact_at(&mut hb, 0).context("read parity header")?;
    let h = ParityHeader::decode(&hb)?;
    if h.segment != sid {
        return Ok(Parity::Stale(format!("sidecar names segment {} but is filed under {sid}", h.segment)));
    }
    if file.metadata()?.len() != h.file_len() {
        return Ok(Parity::Stale(format!("sidecar is {} bytes, header describes {}", file.metadata()?.len(), h.file_len())));
    }
    if seg_len > h.segment_len {
        return Ok(Parity::Stale(format!("built for a {}-byte segment, the segment is now {seg_len} bytes", h.segment_len)));
    }
    let (sums_off, psums_off, _) = h.sections();
    let mut raw = vec![0u8; (8 * h.n_stripes) as usize];
    file.read_exact_at(&mut raw, sums_off).context("read stripe checksums")?;
    let sums: Vec<u64> = raw.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
    let mut raw = vec![0u8; (8 * h.n_parity()) as usize];
    file.read_exact_at(&mut raw, psums_off).context("read parity checksums")?;
    let psums: Vec<u64> = raw.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
    if fingerprint(&sums, &psums) != h.sums_xxh3 {
        return Ok(Parity::Stale("checksum vector does not match the header fingerprint".into()));
    }
    Ok(Parity::Ready(Box::new(ParitySet { h, sums, psums, file, truncated_by: h.segment_len - seg_len })))
}

/// One group's reconstruction attempt.
pub struct GroupRepair {
    pub group: u64,
    /// Indices (segment-wide) of the damaged data stripes.
    pub damaged: Vec<u64>,
    /// Indices within the group of the damaged parity stripes.
    pub damaged_parity: Vec<usize>,
    /// Reconstructed data stripes, verified against their stored checksums.
    pub restored: Vec<(u64, Vec<u8>)>,
}

impl ParitySet {
    pub fn header(&self) -> &ParityHeader {
        &self.h
    }

    pub fn stripe(&self) -> u64 {
        self.h.stripe as u64
    }

    pub fn n_stripes(&self) -> u64 {
        self.h.n_stripes
    }

    pub fn group_of(&self, stripe: u64) -> u64 {
        stripe / self.h.k as u64
    }

    /// Data stripes of group `g`: `[first, end)`.
    pub fn group_range(&self, g: u64) -> (u64, u64) {
        let first = g * self.h.k as u64;
        (first, (first + self.h.k as u64).min(self.h.n_stripes))
    }

    /// Indices of the stripes in `[from, to)` whose contents do not match their checksums.
    /// Stripes past the (possibly truncated) end of the segment always count as damaged.
    pub fn check_stripes(&self, seg: &File, seg_len: u64, from: u64, to: u64) -> Result<Vec<u64>> {
        self.check_stripes_inner(seg, seg_len, from, to, None)
    }

    /// Like [`Self::check_stripes`], aborting cooperatively when `cancel` becomes true.
    pub fn check_stripes_cancellable(&self, seg: &File, seg_len: u64, from: u64, to: u64, cancel: &std::sync::atomic::AtomicBool) -> Result<Vec<u64>> {
        self.check_stripes_inner(seg, seg_len, from, to, Some(cancel))
    }

    fn check_stripes_inner(&self, seg: &File, seg_len: u64, from: u64, to: u64, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<Vec<u64>> {
        let mut bad = vec![];
        let s = self.stripe();
        for i in from..to.min(self.h.n_stripes) {
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                bail!("shutdown requested");
            }
            let b = read_padded(seg, i * s, s as usize, seg_len)?;
            if xxh3_64(&b) != self.sums[i as usize] {
                bad.push(i);
            }
        }
        Ok(bad)
    }

    /// Every damaged data stripe of the segment (one sequential pass).
    pub fn check_all(&self, seg: &File, seg_len: u64) -> Result<Vec<u64>> {
        self.check_stripes(seg, seg_len, 0, self.h.n_stripes)
    }

    /// Like [`Self::check_all`], aborting cooperatively when `cancel` becomes true.
    pub fn check_all_cancellable(&self, seg: &File, seg_len: u64, cancel: &std::sync::atomic::AtomicBool) -> Result<Vec<u64>> {
        self.check_stripes_cancellable(seg, seg_len, 0, self.h.n_stripes, cancel)
    }

    fn parity_stripe(&self, g: u64, j: usize) -> Result<Option<Vec<u8>>> {
        let (_, _, data_off) = self.h.sections();
        let idx = g * self.h.p as u64 + j as u64;
        let mut b = vec![0u8; self.h.stripe as usize];
        self.file.read_exact_at(&mut b, data_off + idx * self.h.stripe as u64)?;
        Ok((xxh3_64(&b) == self.psums[idx as usize]).then_some(b))
    }

    /// Reconstructs every damaged stripe of group `g`. All of the group's stripes are checked
    /// first: feeding a silently damaged stripe into the decoder would produce plausible
    /// garbage. Fails (without writing anything) when the group lost more than `p` stripes.
    pub fn repair_group(&self, seg: &File, seg_len: u64, g: u64) -> Result<GroupRepair> {
        let (first, end) = self.group_range(g);
        let k_act = (end - first) as usize;
        let s = self.h.stripe as usize;
        let mut originals: Vec<(usize, Vec<u8>)> = Vec::with_capacity(k_act);
        let mut damaged: Vec<u64> = vec![];
        for i in 0..k_act {
            let idx = first + i as u64;
            let b = read_padded(seg, idx * self.stripe(), s, seg_len)?;
            if xxh3_64(&b) == self.sums[idx as usize] {
                originals.push((i, b));
            } else {
                damaged.push(idx);
            }
        }
        let mut recovery: Vec<(usize, Vec<u8>)> = Vec::with_capacity(self.h.p as usize);
        let mut damaged_parity = vec![];
        for j in 0..self.h.p as usize {
            match self.parity_stripe(g, j)? {
                Some(b) => recovery.push((j, b)),
                None => damaged_parity.push(j),
            }
        }
        if damaged.is_empty() {
            return Ok(GroupRepair { group: g, damaged, damaged_parity, restored: vec![] });
        }
        ensure!(
            originals.len() + recovery.len() >= k_act,
            "segment {} group {g}: {} data stripe(s) and {} parity stripe(s) are damaged, which is more than the {} parity stripe(s) this store keeps — beyond repair",
            self.h.segment, damaged.len(), damaged_parity.len(), self.h.p
        );
        let restored_map = reed_solomon_simd::decode(
            k_act,
            self.h.p as usize,
            originals.iter().map(|(i, b)| (*i, b.as_slice())),
            recovery.iter().map(|(j, b)| (*j, b.as_slice())),
        )
        .map_err(|e| anyhow::anyhow!("Reed-Solomon decode of segment {} group {g} (k={k_act}, p={}): {e}", self.h.segment, self.h.p))?;
        let mut restored = Vec::with_capacity(damaged.len());
        for &idx in &damaged {
            let i = (idx - first) as usize;
            let b = restored_map.get(&i).with_context(|| format!("segment {} stripe {idx}: the decoder returned nothing", self.h.segment))?;
            ensure!(
                xxh3_64(b) == self.sums[idx as usize],
                "segment {} stripe {idx}: the reconstructed stripe does not match its recorded checksum (the sidecar does not belong to this segment)",
                self.h.segment
            );
            restored.push((idx, b.clone()));
        }
        Ok(GroupRepair { group: g, damaged, damaged_parity, restored })
    }

    /// Bytes of `[off, off + len)` with `patched` stripes substituted for what is on disk.
    pub fn assemble(&self, seg: &File, seg_len: u64, patched: &BTreeMap<u64, Vec<u8>>, off: u64, len: u64) -> Result<Vec<u8>> {
        let s = self.stripe();
        let mut out = vec![0u8; len as usize];
        let (first, last) = (off / s, (off + len - 1) / s);
        for i in first..=last {
            let owned;
            let stripe: &[u8] = match patched.get(&i) {
                Some(b) => b,
                None => {
                    owned = read_padded(seg, i * s, s as usize, seg_len)?;
                    &owned
                }
            };
            let (lo, hi) = ((i * s).max(off), ((i + 1) * s).min(off + len));
            if lo < hi {
                out[(lo - off) as usize..(hi - off) as usize].copy_from_slice(&stripe[(lo - i * s) as usize..(hi - i * s) as usize]);
            }
        }
        Ok(out)
    }
}

// --------------------------------------------------------------------------------- reporting

#[derive(Debug, Clone, Default)]
pub struct ParityStatus {
    pub cfg: ParityConfig,
    pub segments: u64,
    pub segment_bytes: u64,
    pub covered: u64,
    pub covered_bytes: u64,
    pub parity_bytes: u64,
    pub missing: Vec<u32>,
    pub stale: Vec<(u32, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct ParityBuildReport {
    pub built: u64,
    pub up_to_date: u64,
    pub bytes_protected: u64,
    pub parity_bytes: u64,
    pub errors: Vec<String>,
}

/// A stripe-level pass over the segments ("media scrub"): no decoding, one sequential read.
#[derive(Debug, Clone, Default)]
pub struct MediaReport {
    pub segments: u64,
    pub segment_bytes: u64,
    pub with_parity: u64,
    pub missing_parity: Vec<u32>,
    pub stale_parity: Vec<(u32, String)>,
    /// Stale sidecars a repair pass rebuilt from their (verified) segments.
    pub rebuilt_parity: u64,
    pub damaged_stripes: u64,
    pub repaired_stripes: u64,
    /// Stripes that are damaged but cannot be reconstructed (too many losses in their group).
    pub unrepairable_stripes: u64,
    /// Records re-verified (payload xxh3 + BLAKE3 chunk id) before a repair was written.
    pub records_verified: u64,
    pub errors: Vec<String>,
}

impl MediaReport {
    pub fn healthy(&self) -> bool {
        self.damaged_stripes == 0 && self.stale_parity.is_empty() && self.errors.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct LostChunk {
    pub id: ChunkId,
    pub loc: Loc,
    pub reason: String,
    /// Paths of the files that reference this chunk (from EXTENTS).
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ScrubReport {
    pub chunks: u64,
    pub bytes: u64,
    pub errors: Vec<String>,
    /// The stripe-level pass that ran first (empty when parity is disabled).
    pub media: MediaReport,
    /// Chunks that still fail after any repair, with the files that reference them.
    pub lost: Vec<LostChunk>,
}

// --------------------------------------------------------------------------------- store API

impl StoreInner {
    pub fn parity_config(&self) -> ParityConfig {
        self.segs.parity()
    }

    pub fn parity_dir(&self) -> PathBuf {
        self.root.join("parity")
    }

    /// Bytes held by the parity sidecars.
    pub(crate) fn parity_disk_usage(&self) -> u64 {
        let Ok(rd) = std::fs::read_dir(self.parity_dir()) else { return 0 };
        rd.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()
    }

    /// Seals the open segment and waits for every queued sidecar to be written. Called on the
    /// paths where the store must be left consistent on disk: clean shutdown, `parity build`,
    /// after compaction.
    pub(crate) fn seal_open_segment(&self) -> Result<()> {
        self.segs.rotate()?;
        for e in self.segs.drain_parity() {
            eprintln!("kraken: parity sidecar could not be written in {}: {e}", self.root.display());
        }
        Ok(())
    }

    /// Ids of the immutable segments (everything below the rotation boundary, minus the ones a
    /// compaction retired), with their current lengths. Sidecars still queued for the
    /// background builder are written first, so the answer is settled.
    fn sealed_segments(&self) -> Result<Vec<(u32, u64)>> {
        let boundary = {
            let _ingest = self.ingest_lock.lock().unwrap();
            self.segs.rotate()?
        };
        for e in self.segs.drain_parity() {
            eprintln!("kraken: parity sidecar could not be written in {}: {e}", self.root.display());
        }
        let retired = self.retired_segments()?;
        let mut out = vec![];
        for sid in self.segs.list_ids()? {
            if sid >= boundary || retired.contains(&sid) {
                continue;
            }
            out.push((sid, self.segs.file_len(sid)?));
        }
        Ok(out)
    }

    /// Persists a new parity geometry for this store (used by `kraken parity build --parity`).
    /// Takes effect for sidecars written from now on; existing ones keep their own geometry
    /// until they are rebuilt.
    pub fn set_parity_config(&self, cfg: ParityConfig) -> Result<()> {
        cfg.validate()?;
        self.durable_txn(
            |tx| {
                let mut sup = tx.open_table(SUPER)?;
                sup.insert("parity_p", cfg.p as u64)?;
                sup.insert("parity_k", cfg.k as u64)?;
                sup.insert("parity_stripe", cfg.stripe as u64)?;
                Ok(())
            },
            || {},
        )?;
        self.segs.set_parity(cfg);
        Ok(())
    }

    /// Coverage of the sealed segments by up-to-date sidecars.
    pub fn parity_status(&self) -> Result<ParityStatus> {
        let cfg = self.parity_config();
        let dir = self.parity_dir();
        let mut st = ParityStatus { cfg, parity_bytes: self.parity_disk_usage(), ..Default::default() };
        for (sid, len) in self.sealed_segments()? {
            st.segments += 1;
            st.segment_bytes += len;
            match load(&dir, sid, len) {
                Parity::Ready(_) => {
                    st.covered += 1;
                    st.covered_bytes += len;
                }
                Parity::Missing => st.missing.push(sid),
                Parity::Stale(why) => st.stale.push((sid, why)),
            }
        }
        Ok(st)
    }

    /// Writes a sidecar for every sealed segment that lacks an up-to-date one. Idempotent: a
    /// second run rebuilds nothing (and touches no file) unless `force` is set or the store's
    /// geometry changed.
    pub fn parity_build(&self, jobs: usize, force: bool) -> Result<ParityBuildReport> {
        let cfg = self.parity_config();
        ensure!(cfg.enabled(), "parity is disabled for this store (parity = 0); enable it with `kraken parity build --parity 1`");
        cfg.validate()?;
        self.seal_open_segment()?;
        let dir = self.parity_dir();
        std::fs::create_dir_all(&dir)?;
        let mut todo = vec![];
        let mut report = ParityBuildReport::default();
        for (sid, len) in self.sealed_segments()? {
            report.bytes_protected += len;
            let fresh = !force && matches!(&load(&dir, sid, len), Parity::Ready(p) if p.header().config() == cfg && p.truncated_by == 0);
            if fresh {
                report.up_to_date += 1;
            } else {
                todo.push(sid);
            }
        }
        let seg_dir = self.root.join("segments");
        let built = Mutex::new((0u64, 0u64, Vec::<String>::new()));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs.clamp(1, 64)).build()?;
        pool.install(|| {
            todo.par_iter().for_each(|&sid| match build_for(&seg_path(&seg_dir, sid), &dir, sid, cfg) {
                Ok(info) => {
                    let mut b = built.lock().unwrap();
                    b.0 += 1;
                    b.1 += info.parity_bytes;
                }
                Err(e) => built.lock().unwrap().2.push(format!("segment {sid}: {e:#}")),
            })
        });
        let (n, bytes, errors) = built.into_inner().unwrap();
        report.built = n;
        report.errors = errors;
        let _ = bytes;
        report.parity_bytes = self.parity_disk_usage();
        Ok(report)
    }

    /// Stripe-level verification of every sealed segment against its sidecar, optionally
    /// repairing what is damaged. Much cheaper than `scrub` (one sequential read + xxh3, no
    /// decompression), and it also covers bytes no live chunk describes.
    pub fn parity_verify(&self, repair: bool) -> Result<MediaReport> {
        if self.j.shutdown.load(Relaxed) {
            bail!("shutdown requested");
        }
        let cfg = self.parity_config();
        let mut rep = MediaReport::default();
        if !cfg.enabled() {
            return Ok(rep);
        }
        self.seal_open_segment()?;
        let dir = self.parity_dir();
        let seg_dir = self.root.join("segments");
        // Chunk rows grouped by segment: what a repaired stripe must re-verify against.
        let mut by_seg: HashMap<u32, Vec<(ChunkId, Loc)>> = HashMap::new();
        {
            let tx = self.j.db.begin_read()?;
            for (idx, r) in tx.open_table(CHUNKS)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let (k, v) = r?;
                let (loc, _) = decode_chunk(v.value());
                by_seg.entry(loc.segment).or_default().push((*k.value(), loc));
            }
        }
        for (sid, len) in self.sealed_segments()? {
            if self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            rep.segments += 1;
            rep.segment_bytes += len;
            let ps = match load(&dir, sid, len) {
                Parity::Ready(p) => p,
                Parity::Missing => {
                    rep.missing_parity.push(sid);
                    continue;
                }
                Parity::Stale(why) => {
                    // Torn by a power loss after its plain fsync (see `build_for`), or damaged:
                    // a repair pass rebuilds it from the segment — `build_for` refuses over
                    // records that fail their checksums, so damage is never baked in.
                    if repair {
                        match build_for_inner(&seg_path(&seg_dir, sid), &dir, sid, cfg, Some(&self.j.shutdown)) {
                            Ok(_) => {
                                eprintln!("kraken: rebuilt the stale parity sidecar of segment {sid} ({why})");
                                rep.rebuilt_parity += 1;
                                continue;
                            }
                            Err(e) if self.j.shutdown.load(Relaxed) => return Err(e),
                            Err(e) => rep.errors.push(format!("segment {sid}: stale parity sidecar ({why}) not rebuilt: {e:#}")),
                        }
                    }
                    rep.stale_parity.push((sid, why));
                    continue;
                }
            };
            rep.with_parity += 1;
            let seg_path = seg_path(&seg_dir, sid);
            let f = File::open(&seg_path).with_context(|| format!("open segment {sid}"))?;
            let bad = ps.check_all_cancellable(&f, len, &self.j.shutdown)?;
            if bad.is_empty() {
                continue;
            }
            rep.damaged_stripes += bad.len() as u64;
            if !repair {
                let p = ps.header().p as usize;
                let groups: HashSet<u64> = bad.iter().map(|&i| ps.group_of(i)).collect();
                for g in groups {
                    let n = bad.iter().filter(|&&i| ps.group_of(i) == g).count();
                    if n > p {
                        rep.unrepairable_stripes += n as u64;
                        rep.errors.push(format!("segment {sid} group {g}: {n} damaged stripes, more than the {p} parity stripe(s) kept — beyond repair"));
                    }
                }
                continue;
            }
            match self.repair_segment(&ps, &seg_path, &f, sid, len, &bad, by_seg.get(&sid).map(|v| &v[..]).unwrap_or(&[]), &mut rep) {
                Ok(n) => rep.repaired_stripes += n,
                Err(e) if self.j.shutdown.load(Relaxed) => return Err(e),
                Err(e) => rep.errors.push(format!("segment {sid}: {e:#}")),
            }
        }
        Ok(rep)
    }

    /// Reconstructs `bad` in memory, re-verifies every record they touch (payload xxh3 AND the
    /// BLAKE3 chunk id — a repair that does not reproduce the id is refused), then writes the
    /// stripes back in place and F_FULLFSYNCs. Returns the number of stripes written.
    #[allow(clippy::too_many_arguments)]
    fn repair_segment(
        &self,
        ps: &ParitySet,
        seg_path: &Path,
        f: &File,
        sid: u32,
        len: u64,
        bad: &[u64],
        rows: &[(ChunkId, Loc)],
        rep: &mut MediaReport,
    ) -> Result<u64> {
        let s = ps.stripe();
        let mut patched: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut groups: Vec<u64> = bad.iter().map(|&i| ps.group_of(i)).collect();
        groups.sort_unstable();
        groups.dedup();
        for g in groups {
            if self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            match ps.repair_group(f, len, g) {
                Ok(r) => patched.extend(r.restored),
                Err(e) => {
                    let n = bad.iter().filter(|&&i| ps.group_of(i) == g).count() as u64;
                    rep.unrepairable_stripes += n;
                    rep.errors.push(format!("{e:#}"));
                }
            }
        }
        if patched.is_empty() {
            return Ok(0);
        }
        // Every record that overlaps a reconstructed stripe must decode and re-hash to its id.
        let touched = |loc: &Loc| {
            let (a, b) = (loc.offset / s, (loc.offset + REC_HDR as u64 + loc.stored_len as u64 - 1) / s);
            (a..=b).any(|i| patched.contains_key(&i))
        };
        let mut refused = vec![];
        for (id, loc) in rows.iter().filter(|(_, l)| touched(l)) {
            let total = REC_HDR as u64 + loc.stored_len as u64;
            let rec = ps.assemble(f, len, &patched, loc.offset, total)?;
            let mut out = vec![0u8; loc.raw_len as usize];
            let res = decode_record(id, *loc, &rec, &mut out).and_then(|()| {
                ensure!(blake3::hash(&out).as_bytes() == id, "the repaired record does not reproduce its BLAKE3 chunk id");
                Ok(())
            });
            match res {
                Ok(()) => rep.records_verified += 1,
                Err(e) => refused.push(format!("chunk {} at seg {sid} off {}: {e:#}", hex(&id[..8]), loc.offset)),
            }
        }
        if !refused.is_empty() {
            rep.unrepairable_stripes += patched.len() as u64;
            rep.errors.push(format!("segment {sid}: repair REFUSED, nothing written — {} record(s) still do not verify after reconstruction: {}", refused.len(), refused.join("; ")));
            return Ok(0);
        }
        let w = OpenOptions::new().read(true).write(true).open(seg_path).with_context(|| format!("open segment {sid} for repair"))?;
        let mut written = 0;
        for (&i, data) in &patched {
            // The last stripe of the segment is only partially backed by the file: write the
            // bytes the segment actually has (or, after a truncation, restore its full width).
            let end = ((i + 1) * s).min(ps.header().segment_len);
            let n = (end - i * s) as usize;
            w.write_all_at(&data[..n], i * s).with_context(|| format!("rewrite stripe {i} of segment {sid}"))?;
            written += 1;
        }
        // Referenced records rewritten in place: durable before this returns.
        let t0 = ioprof::start();
        sync_fd(std::os::unix::io::AsRawFd::as_raw_fd(&w), SyncMode::Full)?;
        ioprof::flush(ioprof::Site::Parity, SyncMode::Full, t0);
        self.segs.forget_reader(sid);
        eprintln!("kraken: repaired {written} stripe(s) of segment {sid} from parity ({} record(s) re-verified)", rep.records_verified);
        Ok(written)
    }

    /// Full scrub with an optional repair pass. `repair` first heals the media from parity
    /// (stripe level), then every chunk is read, verified and re-hashed as usual.
    pub fn scrub_repair(&self, repair: bool) -> Result<ScrubReport> {
        let media = if self.parity_config().enabled() { self.parity_verify(repair)? } else { MediaReport::default() };
        let (chunks, bytes, errors, failed) = self.scrub_chunks()?;
        let lost = if failed.is_empty() { vec![] } else { self.files_of_chunks(&failed)? };
        Ok(ScrubReport { chunks, bytes, errors, media, lost })
    }

    /// Paths of the files that reference each of `failed` (walks EXTENTS once).
    fn files_of_chunks(&self, failed: &[(ChunkId, Loc, String)]) -> Result<Vec<LostChunk>> {
        let want: HashMap<ChunkId, usize> = failed.iter().enumerate().map(|(i, f)| (f.0, i)).collect();
        let mut inos: HashMap<u64, Vec<usize>> = HashMap::new();
        {
            let tx = self.j.db.begin_read()?;
            for (idx, r) in tx.open_table(EXTENTS)?.iter()?.enumerate() {
                if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                    bail!("shutdown requested");
                }
                let (k, v) = r?;
                if let Some(&i) = want.get(&decode_extent(v.value()).0) {
                    let e = inos.entry(k.value().0).or_default();
                    if !e.contains(&i) {
                        e.push(i);
                    }
                }
            }
        }
        let mut files: Vec<Vec<String>> = vec![vec![]; failed.len()];
        if !inos.is_empty() {
            for (path, ino, _) in self.walk_files()? {
                if let Some(idx) = inos.get(&ino) {
                    for &i in idx {
                        files[i].push(path.clone());
                    }
                }
            }
        }
        Ok(failed
            .iter()
            .zip(files)
            .map(|((id, loc, reason), mut f)| {
                f.sort();
                LostChunk { id: *id, loc: *loc, reason: reason.clone(), files: f }
            })
            .collect())
    }
}
