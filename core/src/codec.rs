//! Chunk codecs. Every stored record is tagged with its codec, so the policy can change
//! over time (e.g. background recompression of cold data) without a format migration.
//!
//! Besides the plain entropy codecs there are content-aware variants, chosen per chunk by
//! [`compress_smart`] and decoded transparently by [`decompress`]:
//!
//! * [`Codec::Bcj64`] — ARM64 branch filter ([`crate::transform::bcj64_encode`]) before zstd,
//!   for chunks that the cheap probe recognises as AArch64 code (Mach-O `__TEXT`).
//! * [`Codec::Planes`] — byte-plane transpose ([`crate::transform::planes_split`]) for fp16 /
//!   bf16 / fp32 tensors, each plane compressed as its own zstd frame so the sign+exponent
//!   plane gets its own Huffman table (one frame per chunk would mix the planes' statistics
//!   in a single literals block and lose nearly the whole gain).
//! * [`Codec::ZstdDict`] — zstd with a per-content-class dictionary ([`dict`]) for small
//!   chunks and inline files, where a 64 KB window has nothing to match against.
//! * [`Codec::Audio`] — FLAC-class lossless PCM coding ([`crate::media::audio`]) for chunks of
//!   WAV/AIFF sample data; the layout comes from the file header (`Hint::Audio`).
//!
//! Record encoding (`tag: u8`, `level: i8`, `flags: u16`): tag `0..=3` are the base codecs,
//! `0x10 | phase` is BCJ (phase = byte offset of the instruction grid), `0x40..=0x7F` are byte
//! planes: `0x40 | stride4 << 5 | phase << 3 | rot` (rot = bit rotation of each element before
//! the split, phase = element grid offset, both 0 when unused), `0x80..=0x9F` is audio:
//! `0x80 | big_endian << 4 | (bytes == 3) << 3 | (channels - 1)`. The level byte holds the zstd
//! level, the dictionary id for `ZstdDict`, or the frame phase of the audio region for `Audio`. Only the exact-position BCJ variant uses `flags` (see [`Codec::flags`]); every
//! other codec is fully described by `(tag, level)`.

use crate::media::audio::{self, PcmFormat};
use crate::transform::{self, CodeProbe};
use anyhow::{bail, ensure, Result};
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Raw,
    Lz4,
    Zstd(i8),
    /// zstd with the stored dictionary `id` (see [`dict`]); the record's level byte holds the id.
    ZstdDict(u8),
    /// ARM64 BCJ filter on the 4-byte grid starting at byte `phase`, then zstd(`level`).
    /// `page` is the in-page offset (`< 4096`) of the first word for exact ADRP page
    /// arithmetic; it is carried in the record's `flags`. `page == 0` is the position-
    /// independent form, which needs no flags and is what [`compress_smart`] emits unless the
    /// caller opts in with a file offset (worth ≈ 0.7–1 % on Mach-O, see docs/BENCHMARKS.md).
    Bcj64 { phase: u8, page: u16, level: i8 },
    /// Byte-plane transpose with `stride` bytes per element (2 or 4), one zstd(`level`) frame
    /// per plane, frames concatenated. With `rot != 0` every whole element (grid starting at
    /// byte `phase`) is first rotated left by `rot` bits; `rot == 0` implies `phase == 0`.
    Planes { stride: u8, phase: u8, rot: u8, level: i8 },
    /// Nucleotide text (FASTA/GenBank): 2-bit bases + case runs + exceptions, then zstd(`level`).
    Nuc(i8),
    /// Lossless PCM audio ([`crate::media::audio`]): the chunk's audio region starts `phase`
    /// bytes into a frame of layout `fmt`; the payload carries the non-audio bytes itself.
    Audio { fmt: PcmFormat, phase: u8 },
}

/// Chunks up to this size are candidates for dictionary compression (a dictionary only pays
/// while the chunk is smaller than the history it provides).
pub const DICT_MAX_LEN: usize = 32 << 10;

impl Codec {
    pub fn tag(self) -> (u8, i8) {
        match self {
            Codec::Raw => (0, 0),
            Codec::Lz4 => (1, 0),
            Codec::Zstd(l) => (2, l),
            Codec::ZstdDict(id) => (3, id as i8),
            Codec::Bcj64 { phase, level, .. } => (0x10 | (phase & 3), level),
            Codec::Planes { stride, phase, rot, level } => (0x40 | (((stride == 4) as u8) << 5) | ((phase & 3) << 3) | (rot & 7), level),
            Codec::Nuc(l) => (0x30, l),
            Codec::Audio { fmt, phase } => (0x80 | (fmt.big_endian as u8) << 4 | ((fmt.bytes == 3) as u8) << 3 | (fmt.channels - 1), phase as i8),
        }
    }

    /// Record flags (the `u16` at header bytes 6..8). Non-zero only for the exact-position
    /// BCJ variant; a writer that stores 0 must never be handed such a codec (see
    /// [`compress_smart`]'s `file_offset`).
    pub fn flags(self) -> u16 {
        match self {
            Codec::Bcj64 { page, .. } => page,
            _ => 0,
        }
    }

    /// Decodes `(tag, level)` for records whose writer stores `flags == 0`.
    pub fn from_tag(tag: u8, level: i8) -> Result<Self> {
        Self::from_tag_flags(tag, level, 0)
    }

    pub fn from_tag_flags(tag: u8, level: i8, flags: u16) -> Result<Self> {
        let c = match tag {
            0 => Codec::Raw,
            1 => Codec::Lz4,
            2 => Codec::Zstd(level),
            3 => Codec::ZstdDict(level as u8),
            0x10..=0x13 => {
                ensure!(flags < 4096, "bad BCJ page phase {flags}");
                Codec::Bcj64 { phase: tag & 3, page: flags, level }
            }
            0x40..=0x7F => {
                let (stride, phase, rot) = (if tag & 0x20 != 0 { 4 } else { 2 }, (tag >> 3) & 3, tag & 7);
                ensure!(phase < stride && (rot != 0 || phase == 0), "non-canonical planes tag {tag:#x}");
                Codec::Planes { stride, phase, rot, level }
            }
            0x30 => Codec::Nuc(level),
            0x80..=0x9F => {
                let fmt = PcmFormat::new((tag & 7) + 1, if tag & 8 != 0 { 3 } else { 2 }, tag & 0x10 != 0).expect("valid layout bits");
                ensure!((level as u8 as usize) < fmt.frame(), "audio phase {} outside a {}-byte frame", level as u8, fmt.frame());
                Codec::Audio { fmt, phase: level as u8 }
            }
            t => bail!("unknown codec tag {t}"),
        };
        ensure!(flags == 0 || matches!(c, Codec::Bcj64 { .. }), "codec tag {tag} does not use flags ({flags})");
        Ok(c)
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "raw" => Codec::Raw,
            "lz4" => Codec::Lz4,
            _ if s.starts_with("zstd") => Codec::Zstd(s.trim_start_matches("zstd").trim_start_matches(['-', ':']).parse().unwrap_or(3)),
            _ => bail!("unknown codec {s} (raw | lz4 | zstd-N)"),
        })
    }

    /// The zstd level this codec compresses with, if it is a zstd variant.
    pub fn zstd_level(self) -> Option<i8> {
        match self {
            Codec::Zstd(l) | Codec::Bcj64 { level: l, .. } | Codec::Planes { level: l, .. } | Codec::Nuc(l) => Some(l),
            _ => None,
        }
    }

    /// True for codecs that carry a content transform or dictionary (chosen per chunk).
    pub fn is_smart(self) -> bool {
        matches!(self, Codec::ZstdDict(_) | Codec::Bcj64 { .. } | Codec::Planes { .. } | Codec::Nuc(_) | Codec::Audio { .. })
    }
}

/// Shannon entropy estimate (bits/byte) over a sparse sample (~13 K bytes of a 64 KiB chunk).
/// Already-compressed media (JPEG, HEVC, zip/gzip, encrypted blobs) sits at ~7.9+; skipping
/// them saves CPU on write. Four interleaved histograms: a run of equal bytes would otherwise
/// serialize on one counter's store-to-load latency (≈ 2× faster on zeros / text).
fn sampled_entropy(data: &[u8]) -> f64 {
    let mut hist = [[0u32; 256]; 4];
    // Odd stride: an even one samples a single byte position of 2-/4-byte elements (e.g. only
    // the random low-mantissa byte of an fp16 tensor, ≈ 8 bits/byte), which used to send
    // compressible tensors down the stored-raw path.
    let step = (data.len() / 16384) | 1;
    let (mut i, mut n) = (0usize, 0u32);
    while i + 3 * step < data.len() {
        hist[0][data[i] as usize] += 1;
        hist[1][data[i + step] as usize] += 1;
        hist[2][data[i + 2 * step] as usize] += 1;
        hist[3][data[i + 3 * step] as usize] += 1;
        i += 4 * step;
        n += 4;
    }
    while i < data.len() {
        hist[0][data[i] as usize] += 1;
        i += step;
        n += 1;
    }
    let n = n as f64;
    (0..256).map(|i| hist[0][i] + hist[1][i] + hist[2][i] + hist[3][i]).filter(|&c| c > 0).map(|c| { let p = c as f64 / n; -p * p.log2() }).sum()
}

/// Sampled entropy above which a chunk is stored Raw without running any codec (the verdict runs
/// at ~10 GB/s/thread). Measured per 64 KiB CDC chunk with zstd -1 (examples/media_bench
/// `entropy`): HEVC/MP4, AAC/M4A, MP3 frames, HEIC and PNG sit at 7.92–7.98 and gain < 0.1 %;
/// JPEG scans spread over 7.8–7.96 and gain 3–8 % below 7.90, 0.3 % at 7.90–7.95, 0 above.
const RAW_ENTROPY: f64 = 7.95;
/// Between this and `RAW_ENTROPY` (entropy-coded media: JPEG, zip members, MP3/AAC side data) a
/// chunk only gets one zstd -1 trial: the gain there is Huffman coding of the literals, which -1
/// finds as well as -3 (JPEG 2.55 % vs 3.07 % overall) at ~7 GB/s/thread instead of ~1.2.
/// Idle recompression lifts such records to the deep level later.
const MEDIA_ENTROPY: f64 = 7.8;
/// zstd level of the media trial (negative levels above -1 stop Huffman-coding literals).
const MEDIA_LEVEL: i8 = -1;
/// Levels from here on are idle-time recompression: media chunks get the full level.
const DEEP_LEVEL: i8 = 5;
/// Packed nucleotide output at or below this share of the input is kept without a plain trial
/// (typical DNA: 24 %; plain zstd-1 on the same chunks: 32 %).
const NUC_ACCEPT_PERCENT: usize = 28;

/// Raw fallback rule shared by every path: a record is compressed only if it saves at least 1 %
/// (was 3 %: JPEG chunks gaining 1–3 % were stored Raw). Below that, Raw reads at memcpy speed.
fn worth_it(raw_len: usize, out_len: usize) -> bool {
    out_len + raw_len / 100 <= raw_len && out_len < raw_len
}

/// The cheap pre-codec verdict shared by `compress` and `compress_smart` (one entropy pass).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Incompressible (or tiny): stored as is.
    Raw,
    /// Entropy-coded media: one fast zstd trial (`MEDIA_LEVEL`).
    Media,
    /// Everything else: the requested codec and content transforms.
    Full,
}

fn verdict(data: &[u8]) -> Verdict {
    // Measured and rejected: a zstd-1 trial on 3 × 4 KiB samples for the 7.5..7.8 band (to skip
    // the full pass on chunks that end Raw anyway) lost 1.1 % on a scanned PDF and 1.2 % on
    // PNGs, because a 4 KiB sample underestimates the matches of the full chunk.
    if data.len() < 64 {
        return Verdict::Raw;
    }
    if data.len() < 4096 {
        return Verdict::Full;
    }
    match sampled_entropy(data) {
        h if h > RAW_ENTROPY => Verdict::Raw,
        h if h > MEDIA_ENTROPY => Verdict::Media,
        _ => Verdict::Full,
    }
}

thread_local! {
    /// Reused zstd compression context: creating one (and its match tables) costs more than
    /// compressing a small file — the per-call context capped small-file ingest at ~100 MB/s.
    static CCTX: RefCell<Option<zstd::bulk::Compressor<'static>>> = const { RefCell::new(None) };
}

/// Runs `f` with this thread's zstd compressor set to `level`. Output is byte-identical to a
/// fresh `zstd::bulk::compress` (ZSTD_compress2 starts a new frame with the sticky parameters).
fn with_cctx<R>(level: i8, f: impl FnOnce(&mut zstd::bulk::Compressor<'static>) -> Result<R>) -> Result<R> {
    CCTX.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_none() {
            *c = Some(zstd::bulk::Compressor::new(level as i32)?);
        }
        let c = c.as_mut().unwrap();
        c.set_compression_level(level as i32)?;
        f(c)
    })
}

/// zstd at `level` with the thread's reusable context.
pub fn zstd_compress(data: &[u8], level: i8) -> Result<Vec<u8>> {
    with_cctx(level, |c| Ok(c.compress(data)?))
}

/// The base codec without the entropy verdict (callers decided already).
fn compress_base(codec: Codec, data: &[u8]) -> (Codec, Vec<u8>) {
    let out = match codec {
        Codec::Raw => return (Codec::Raw, data.to_vec()),
        Codec::Lz4 => lz4_flex::block::compress(data),
        Codec::Zstd(level) => match zstd_compress(data, level) {
            Ok(v) => v,
            Err(_) => return (Codec::Raw, data.to_vec()),
        },
        // Smart variants are only chosen by `compress_smart`; a caller passing one here just
        // wants the same base codec.
        other => return compress_smart(other, data, None, Hint::Plain),
    };
    if worth_it(data.len(), out.len()) { (codec, out) } else { (Codec::Raw, data.to_vec()) }
}

/// Compresses `data` with `codec`, falling back to Raw when the gain is below 1 %.
/// Stored-raw chunks decode at memcpy speed, so incompressible data costs nothing on read.
pub fn compress(codec: Codec, data: &[u8]) -> (Codec, Vec<u8>) {
    if codec == Codec::Raw {
        return (Codec::Raw, data.to_vec());
    }
    match verdict(data) {
        Verdict::Raw => (Codec::Raw, data.to_vec()),
        Verdict::Media if codec == Codec::Lz4 => (Codec::Raw, data.to_vec()),
        Verdict::Media => compress_base(Codec::Zstd(MEDIA_LEVEL), data),
        Verdict::Full => compress_base(codec, data),
    }
}

/// What the caller already knows about a chunk; every hint only steers detection, and the
/// result is always verified (never worse than `compress` by more than the 3 % rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint<'a> {
    /// Run all detectors (the default for the sealer / import).
    Auto,
    /// No transforms and no dictionary — identical to [`compress`].
    Plain,
    /// The file is AArch64 code (Mach-O `__TEXT`): tensor detection is skipped.
    Code,
    /// The file is a tensor of `elem`-byte elements (2 = fp16/bf16, 4 = fp32): code detection
    /// and the entropy prefilter are skipped, byte planes of that stride are tried directly.
    Tensor { elem: u8 },
    /// File extension (without the dot) for dictionary class selection on small chunks;
    /// otherwise the class is sniffed from the content.
    Ext(&'a str),
    /// Bytes `[start, end)` of the chunk are PCM samples of layout `fmt`, the first of them
    /// `phase` bytes into a frame (from the file header, see `media::audio::sniff`); the rest of
    /// the chunk (file header, trailing chunks) is kept verbatim inside the audio record.
    Audio { fmt: PcmFormat, phase: u8, start: u32, end: u32 },
}

impl Hint<'_> {
    /// The hint that reproduces a previous decision for the next chunk of the same file
    /// (a cheap per-file cache for the sealer).
    pub fn from_codec(c: Codec) -> Self {
        match c {
            Codec::Bcj64 { .. } => Hint::Code,
            Codec::Planes { stride, .. } => Hint::Tensor { elem: stride },
            _ => Hint::Auto,
        }
    }
}

/// Content-aware compression: like [`compress`], but a chunk that looks like AArch64 code
/// gets the BCJ filter, one that looks like a float tensor gets byte planes, and a small
/// chunk gets the matching class dictionary if one is loaded. Only zstd base codecs get
/// transforms; `Lz4`/`Raw` behave exactly as [`compress`].
///
/// `file_offset` is the chunk's byte offset in its file. `Some` enables the exact-position
/// BCJ form, whose codec carries [`Codec::flags`] — pass it only if the record writer stores
/// flags; with `None` (or an inline/offset-0 chunk) the returned codec never needs flags.
pub fn compress_smart(codec: Codec, data: &[u8], file_offset: Option<u64>, hint: Hint) -> (Codec, Vec<u8>) {
    let level = match codec {
        Codec::Raw | Codec::Lz4 => return compress(codec, data),
        c => c.zstd_level().unwrap_or(3),
    };
    let plain = Codec::Zstd(level);
    if let Hint::Audio { fmt, phase, start, end } = hint {
        if let Some(r) = compress_audio(data, fmt, phase, start as usize, end as usize, level) {
            return r;
        }
    }
    match verdict(data) {
        Verdict::Raw => return (Codec::Raw, data.to_vec()),
        // Real-time levels take the fast media trial; a deep level (idle recompression) is
        // worth its time: it finds the rest of the Huffman gain (JPEG 2.55 % → 3.07 %).
        Verdict::Media => return compress_base(Codec::Zstd(if level >= DEEP_LEVEL { level } else { MEDIA_LEVEL }), data),
        Verdict::Full => {}
    }
    if hint == Hint::Plain {
        return compress_base(plain, data);
    }
    // Small chunk / inline file: a class dictionary, if loaded and if it beats no-dict.
    if data.len() <= DICT_MAX_LEN && dict::any_loaded() {
        let ext = if let Hint::Ext(e) = hint { Some(e) } else { None };
        if let Some(id) = dict::classify(data, ext).filter(|&id| dict::is_loaded(id)) {
            let (plain_c, plain_out) = compress_base(plain, data);
            return match dict::compress(id, level, data) {
                Ok(out) if worth_it(data.len(), out.len()) && out.len() < plain_out.len() => (Codec::ZstdDict(id), out),
                _ => (plain_c, plain_out),
            };
        }
    }

    // Nucleotide text: measured on the T2T-CHM13 genome 2.99× → 4.2× at zstd-3 (zip: 3.22×).
    // Probed before BCJ: the sampled gate costs ~nothing, and DNA is never AArch64 code, so a
    // sequence chunk skips the 4.8 GB/s code probe (compress_smart on DNA 1.13 → 1.4 GB/s).
    if matches!(hint, Hint::Auto | Hint::Ext(_)) && data.len() >= 1024 && transform::nuc_gate(data) {
        let packed = transform::nuc_encode(data);
        if let Ok(out) = zstd_compress(&packed, level) {
            // Plain zstd only wins in rare highly repetitive stretches: over the whole T2T genome
            // it beat the packed form in 32 of 38 420 chunks and best-of-both was no smaller than
            // packed-only (4.142×). So the (slow on DNA) plain trial runs only when the packed
            // result is not clearly good — ingest speed 139 → ~400 MB/s per core.
            if out.len() * 100 <= data.len() * NUC_ACCEPT_PERCENT {
                return (Codec::Nuc(level), out);
            }
            let plain_len = zstd_compress(data, level).map(|v| v.len()).unwrap_or(usize::MAX);
            if worth_it(data.len(), out.len()) && out.len() < plain_len - plain_len / 32 {
                return (Codec::Nuc(level), out);
            }
        }
    }

    // AArch64 code: BCJ filter, position-independent unless the caller stores flags.
    if matches!(hint, Hint::Auto | Hint::Code | Hint::Ext(_)) {
        let probe: CodeProbe = transform::bcj64_probe(data);
        if probe.is_code() {
            let mut buf = data.to_vec();
            // The grid comes from the content (it matches `offset % 4` in a Mach-O, but not for
            // code embedded at odd offsets, e.g. in `.a` archives); the offset only supplies the
            // in-page position of the first word for exact ADRP page arithmetic.
            let phase = probe.phase;
            let page = file_offset.map_or(0, |off| (off.wrapping_add(phase as u64) & 0xFFF) as u16);
            transform::bcj64_at(&mut buf, phase as usize, page as u32, true);
            return match zstd_compress(&buf, level) {
                Ok(out) if worth_it(data.len(), out.len()) => (Codec::Bcj64 { phase, page, level }, out),
                _ => compress_base(plain, data),
            };
        }
    }

    // Float tensors: byte planes, each plane its own frame. The entropy prefilter is ~free;
    // the 4 KB trial compression only runs when it predicts a gain.
    let stride = match hint {
        Hint::Tensor { elem } if (elem == 2 || elem == 4) && data.len() >= 256 => Some(elem as usize),
        Hint::Auto | Hint::Ext(_) if data.len() >= 4096 => {
            let sample = &planes_sample(data, 4)[..];
            let h0 = transform::entropy(sample);
            let h2 = transform::planes_entropy(sample, 2);
            let h4 = transform::planes_entropy(sample, 4);
            // Prefer the shorter stride unless 4 is clearly better (fp16 planes look the
            // same at stride 4, fp32 does not at stride 2).
            let (s, h) = if h4 < h2 - 0.1 { (4, h4) } else { (2, h2) };
            if h < h0 - 0.3 { Some(s) } else { None }
        }
        _ => None,
    };
    if let Some(stride) = stride {
        let sample = &planes_sample(data, stride)[..];
        let trial = |d: &[u8], phase: u8, rot: u8| planes_compress(d, stride, phase, rot, level).map(|v| v.len()).unwrap_or(usize::MAX);
        let trial_plain = zstd_compress(sample, level).map(|v| v.len()).unwrap_or(usize::MAX);
        let mut best = (0u8, 0u8, trial(sample, 0, 0));
        // Rotation candidate: exponent-aligned grid from plane entropies, verified on the sample.
        let phase = transform::planes_phase(sample, stride);
        let (rot, _) = transform::planes_best_rotation(sample, stride, phase as usize);
        if rot != 0 {
            let t = trial(sample, phase, rot);
            if t < best.2 {
                best = (phase, rot, t);
            }
        }
        if best.2 < trial_plain - trial_plain / 32 {
            let (phase, rot, _) = best;
            if let Ok(out) = planes_compress(data, stride, phase, rot, level) {
                if worth_it(data.len(), out.len()) {
                    return (Codec::Planes { stride: stride as u8, phase, rot, level }, out);
                }
            }
        }
    }
    compress_base(plain, data)
}

/// Audio chunks: the PCM codec, unless it is not smaller than what zstd makes of the chunk.
/// zstd only wins on exact repetition (synthetic loops, test tones, digital silence with clicks),
/// which a match finder at a negative level detects at several GB/s: only when that cheap probe
/// comes close is the real zstd pass run. None: the codec did not apply (no whole frame).
fn compress_audio(data: &[u8], fmt: PcmFormat, phase: u8, start: usize, end: usize, level: i8) -> Option<(Codec, Vec<u8>)> {
    let out = audio::encode(data, fmt, phase, start, end)?;
    if !worth_it(data.len(), out.len()) {
        return Some(compress_base(Codec::Zstd(level), data));
    }
    let probe = zstd_compress(data, -5).map(|v| v.len()).unwrap_or(usize::MAX);
    if probe < out.len() + out.len() / 4 {
        let (c, z) = compress_base(Codec::Zstd(level), data);
        if z.len() < out.len() {
            return Some((c, z));
        }
    }
    Some((Codec::Audio { fmt, phase }, out))
}

/// ≈ 4 KB trial sample for the plane decisions: three stride-aligned pieces from the start,
/// middle and end of the chunk, so a chunk that only *begins* with a table (mixed Mach-O /
/// DWARF data) is not judged by its first page. Offsets are multiples of `stride`, so the
/// element phase detected on the sample is the chunk's phase.
fn planes_sample(data: &[u8], stride: usize) -> std::borrow::Cow<'_, [u8]> {
    const PIECE: usize = 1368; // multiple of 2 and 4
    if data.len() < 4 * PIECE * 2 {
        return std::borrow::Cow::Borrowed(&data[..data.len().min(4096)]);
    }
    let align = |x: usize| x / stride * stride;
    let mut v = Vec::with_capacity(3 * PIECE);
    for start in [0, align(data.len() / 2 - PIECE / 2), align(data.len() - PIECE)] {
        v.extend_from_slice(&data[start..start + PIECE]);
    }
    std::borrow::Cow::Owned(v)
}

/// Splits `data` into byte planes and compresses each as a zstd frame; the frames are
/// concatenated (zstd decodes concatenated frames in one call).
fn planes_compress(data: &[u8], stride: usize, phase: u8, rot: u8, level: i8) -> Result<Vec<u8>> {
    let mut split = vec![0u8; data.len()];
    if rot == 0 {
        transform::planes_split(data, stride, &mut split);
    } else {
        let mut rotated = data.to_vec();
        transform::rotate_elems(&mut rotated, stride, phase as usize, rot as u32, true);
        transform::planes_split(&rotated, stride, &mut split);
    }
    let n = data.len();
    let mut out = vec![0u8; zstd::zstd_safe::compress_bound(n) + stride * 64];
    let (mut at, mut w) = (0usize, 0usize);
    with_cctx(level, |c| {
        for p in 0..stride.min(n) {
            let cnt = (n - p).div_ceil(stride);
            // A `[u8]` destination is written from its start, so hand out the unused tail.
            w += c.compress_to_buffer(&split[at..at + cnt], &mut out[w..])?;
            at += cnt;
        }
        Ok(())
    })?;
    out.truncate(w);
    Ok(out)
}

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static NUC_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static DCTX: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

/// Runs `f` with this thread's reusable zstd decompression context (creating a DCtx costs
/// more than decoding a 4 KB inline file).
pub(crate) fn with_dctx<R>(f: impl FnOnce(&mut zstd::bulk::Decompressor<'static>) -> Result<R>) -> Result<R> {
    DCTX.with(|d| {
        let mut d = d.borrow_mut();
        if d.is_none() {
            *d = Some(zstd::bulk::Decompressor::new()?);
        }
        f(d.as_mut().unwrap())
    })
}

/// Inverse of [`planes_compress`]: decodes the `stride` concatenated frames plane by plane
/// (each frame's decoded size must be exactly its plane's), then interleaves.
fn planes_decompress(input: &[u8], stride: usize, out: &mut [u8]) -> Result<usize> {
    let n = out.len();
    SCRATCH.with(|s| {
        let mut s = s.borrow_mut();
        if s.len() < n {
            s.resize(n, 0);
        }
        let split = &mut s[..n];
        with_dctx(|dc| {
            let (mut at, mut src) = (0usize, input);
            for p in 0..stride.min(n) {
                let cnt = (n - p).div_ceil(stride);
                let flen = zstd::zstd_safe::find_frame_compressed_size(src).map_err(|c| anyhow::anyhow!("planes: bad frame {p}: {}", zstd::zstd_safe::get_error_name(c)))?;
                let got = dc.decompress_to_buffer(&src[..flen], &mut split[at..at + cnt])?;
                ensure!(got == cnt, "planes: plane {p} decoded {got} bytes, expected {cnt}");
                src = &src[flen..];
                at += cnt;
            }
            ensure!(src.is_empty() && at == n, "planes: trailing data or short planes");
            Ok(())
        })?;
        transform::planes_join(split, stride, out);
        Ok(n)
    })
}

/// Decompresses into `out`, which must be exactly the original length.
pub fn decompress(codec: Codec, input: &[u8], out: &mut [u8]) -> Result<()> {
    let n = match codec {
        Codec::Raw => {
            if input.len() != out.len() {
                bail!("raw length mismatch");
            }
            out.copy_from_slice(input);
            out.len()
        }
        Codec::Lz4 => lz4_flex::block::decompress_into(input, out)?,
        Codec::Zstd(_) => with_dctx(|dc| Ok(dc.decompress_to_buffer(input, out)?))?,
        Codec::ZstdDict(id) => dict::decompress(id, input, out)?,
        Codec::Bcj64 { phase, page, .. } => {
            let n = with_dctx(|dc| Ok(dc.decompress_to_buffer(input, out)?))?;
            transform::bcj64_at(out, phase as usize, page as u32, false);
            n
        }
        Codec::Nuc(_) => {
            // The packed stream is sized from the frame header (zstd writes the content size):
            // a chunk that is mostly exceptions packs to up to ~2× its length, which the old
            // fixed 1.5× + 64 buffer could not hold.
            let cap = match zstd::zstd_safe::get_frame_content_size(input) {
                Ok(Some(n)) if n <= 4 * out.len() as u64 + 4096 => n as usize,
                _ => 2 * out.len() + 4096,
            };
            NUC_SCRATCH.with(|s| {
                let mut s = s.borrow_mut();
                if s.len() < cap {
                    s.resize(cap, 0);
                }
                let n = with_dctx(|dc| Ok(dc.decompress_to_buffer(input, &mut s[..cap])?))?;
                transform::nuc_decode(&s[..n], out)
            })?;
            out.len()
        }
        Codec::Audio { fmt, phase } => {
            audio::decode(input, fmt, phase, out)?;
            out.len()
        }
        Codec::Planes { stride, phase, rot, .. } => {
            let n = planes_decompress(input, stride as usize, out)?;
            if rot != 0 {
                transform::rotate_elems(out, stride as usize, phase as usize, rot as u32, false);
            }
            n
        }
    };
    if n != out.len() {
        bail!("decoded {n} bytes, expected {}", out.len());
    }
    Ok(())
}

/// Per-class zstd dictionaries for small chunks and inline files.
///
/// Dictionaries live in `<store>/dicts/<id>.zdict` (id 1..=255) and are loaded into a
/// process-wide registry by [`load_dir`] when the store opens; a record's `ZstdDict(id)`
/// refers to them by id, so a dictionary file must never change once a record uses it. The
/// zstd dictionary header carries the same id, and every frame written with it records that
/// id: decoding with a missing or wrong dictionary fails loudly instead of producing garbage.
pub mod dict {
    use anyhow::{bail, ensure, Context, Result};
    use std::cell::RefCell;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering::{Acquire, Relaxed, Release}};
    use std::sync::{Mutex, RwLock};
    use zstd::dict::{DecoderDictionary, EncoderDictionary};

    struct Loaded {
        bytes: Vec<u8>,
        /// Prepared encoder dictionaries by compression level (built on first use, leaked to
        /// `'static` like `Loaded` itself so thread-local compressors can reference them).
        cdicts: Mutex<Vec<(i8, &'static EncoderDictionary<'static>)>>,
        ddict: DecoderDictionary<'static>,
    }

    impl Loaded {
        fn cdict(&self, level: i8) -> &'static EncoderDictionary<'static> {
            let mut v = self.cdicts.lock().unwrap();
            if let Some((_, d)) = v.iter().find(|(l, _)| *l == level) {
                return *d;
            }
            let d: &'static EncoderDictionary<'static> = Box::leak(Box::new(EncoderDictionary::copy(&self.bytes, level as i32)));
            v.push((level, d));
            d
        }
    }

    /// Loaded dictionaries are immutable and few (≤ 255 × ≤ 112 KB), so they are leaked to
    /// `'static`: a thread-local decompression context may then reference them safely.
    static REGISTRY: RwLock<Vec<Option<&'static Loaded>>> = RwLock::new(Vec::new());
    /// Lock-free fast check for `any_loaded()` on every small chunk / inline file.
    static ANY_LOADED: AtomicBool = AtomicBool::new(false);

    /// Content classes with well-known ids. Training and lookup use the same [`classify`],
    /// so a store can carry any subset; ids are stable on disk and must never be renumbered.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Class {
        /// Prose / markup-free text: markdown, CSS, config, C/Swift/Python sources, licenses.
        Text = 1,
        /// JSON, `.resjson`, source maps.
        Json = 2,
        /// XML text: XML plists, HTML, SVG, XIB/storyboards.
        Xml = 3,
        /// Mach-O headers and small binaries (load commands, dyld info, code signatures).
        MachO = 4,
        /// UTF-16 text (BOM `FF FE` / `FE FF`), e.g. legacy `.strings`.
        Utf16 = 5,
        /// Binary property lists (`bplist00`): compiled `.strings`, `Info.plist`, `.car` sidecars.
        BPlist = 6,
        /// Compiled interface files (`NIBArchive`).
        Nib = 7,
        /// JavaScript / TypeScript (the bulk of node_modules).
        Js = 8,
    }

    impl Class {
        pub const ALL: [Class; 8] = [Class::Text, Class::Json, Class::Xml, Class::MachO, Class::Utf16, Class::BPlist, Class::Nib, Class::Js];
        pub fn id(self) -> u8 {
            self as u8
        }
        pub fn name(self) -> &'static str {
            match self {
                Class::Text => "text",
                Class::Json => "json",
                Class::Xml => "xml",
                Class::MachO => "macho",
                Class::Utf16 => "utf16",
                Class::BPlist => "bplist",
                Class::Nib => "nib",
                Class::Js => "js",
            }
        }
    }

    /// Picks the dictionary class id for `data`: unambiguous content magic first (a `.strings`
    /// file may be a binary plist, UTF-16 or UTF-8), then the extension when given, then a
    /// printable-text heuristic.
    pub fn classify(data: &[u8], ext: Option<&str>) -> Option<u8> {
        if let Some(c) = magic(data) {
            return Some(c.id());
        }
        if let Some(e) = ext {
            let c = match e.to_ascii_lowercase().as_str() {
                "json" | "resjson" | "map" | "webmanifest" | "jsonc" => Some(Class::Json),
                "plist" | "xml" | "xib" | "storyboard" | "svg" | "html" | "htm" | "xsd" | "xhtml" | "xcprivacy" => Some(Class::Xml),
                "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "jsx" | "tsx" => Some(Class::Js),
                "dylib" | "so" | "o" => Some(Class::MachO),
                "css" | "scss" | "less" | "md" | "markdown" | "txt" | "yml" | "yaml" | "toml" | "py" | "rb" | "sh" | "h" | "hpp" | "c" | "cc" | "cpp" | "m" | "mm" | "swift" | "rs" | "java" | "kt" | "go" | "ini" | "cfg" | "conf" | "csv" | "sql" | "strings" | "glo" | "flow" | "lock" => Some(Class::Text),
                _ => None,
            };
            // An extension never overrides content that is plainly not text (e.g. a `.js`
            // that is really a binary blob): the dictionary would only hurt it.
            if let Some(c) = c {
                if matches!(c, Class::MachO) || looks_text(data) {
                    return Some(c.id());
                }
                return None;
            }
        }
        sniff(data).map(Class::id)
    }

    fn magic(data: &[u8]) -> Option<Class> {
        if data.len() < 16 {
            return None;
        }
        let head = &data[..data.len().min(64)];
        if head.starts_with(b"bplist0") {
            return Some(Class::BPlist);
        }
        if head.starts_with(b"NIBArchive") {
            return Some(Class::Nib);
        }
        if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
            return Some(Class::Utf16);
        }
        let magic = u32::from_le_bytes(head[..4].try_into().unwrap());
        if matches!(magic, 0xFEED_FACF | 0xFEED_FACE | 0xBEBA_FECA | 0xCAFE_BABE | 0xCFFA_EDFE) {
            return Some(Class::MachO);
        }
        let body = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
        if body.starts_with(b"<?xml") || body.starts_with(b"<plist") || body.starts_with(b"<!DOCTYPE") || body.starts_with(b"<html") || body.starts_with(b"<svg") {
            return Some(Class::Xml);
        }
        None
    }

    /// Overwhelmingly printable / UTF-8 bytes and no NULs, over a sparse sample.
    fn looks_text(data: &[u8]) -> bool {
        let step = (data.len() / 2048) | 1;
        let (mut n, mut printable) = (0u32, 0u32);
        for &b in data.iter().step_by(step) {
            if b == 0 {
                return false;
            }
            n += 1;
            printable += (b >= 0x20 || b == b'\n' || b == b'\r' || b == b'\t') as u32;
        }
        n > 0 && printable * 100 >= n * 97
    }

    /// Content-only classification (no extension available, e.g. the sealer).
    pub fn sniff(data: &[u8]) -> Option<Class> {
        if let Some(c) = magic(data) {
            return Some(c);
        }
        if data.len() < 16 || !looks_text(data) {
            return None;
        }
        let first = data.iter().take(256).find(|b| !b.is_ascii_whitespace()).copied();
        if matches!(first, Some(b'{') | Some(b'[')) {
            return Some(Class::Json);
        }
        if first == Some(b'<') {
            return Some(Class::Xml);
        }
        let head = &data[..data.len().min(1024)];
        let js = [&b"use strict"[..], b"require(", b"module.exports", b"export ", b"import ", b"function", b"=> {", b"const ", b"var "];
        if js.iter().any(|k| head.windows(k.len()).any(|w| w == *k)) {
            return Some(Class::Js);
        }
        Some(Class::Text)
    }

    /// Installs dictionary `id` from its raw bytes (the file content of `<id>.zdict`).
    pub fn install(id: u8, bytes: &[u8]) -> Result<()> {
        ensure!(id != 0, "dictionary id 0 is reserved");
        ensure!(bytes.len() >= 8 && u32::from_le_bytes(bytes[..4].try_into()?) == 0xEC30_A437, "dictionary {id}: not a zstd dictionary");
        ensure!(u32::from_le_bytes(bytes[4..8].try_into()?) == id as u32, "dictionary {id}: header id mismatch");
        let loaded = Loaded { bytes: bytes.to_vec(), cdicts: Mutex::new(Vec::new()), ddict: DecoderDictionary::copy(bytes) };
        let mut reg = REGISTRY.write().unwrap();
        if reg.len() < 256 {
            reg.resize(256, None);
        }
        reg[id as usize] = Some(Box::leak(Box::new(loaded)));
        ANY_LOADED.store(true, Release);
        Ok(())
    }

    /// Loads every `<id>.zdict` in `dir` (missing dir = no dictionaries). Returns the count.
    pub fn load_dir(dir: &Path) -> Result<usize> {
        let Ok(rd) = std::fs::read_dir(dir) else { return Ok(0) };
        let mut n = 0;
        for e in rd {
            let p = e?.path();
            let Some(id) = p.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".zdict")).and_then(|s| s.parse::<u8>().ok()) else { continue };
            install(id, &std::fs::read(&p).with_context(|| format!("read {}", p.display()))?)?;
            n += 1;
        }
        Ok(n)
    }

    /// Unregisters all dictionaries (tests; the memory stays leaked).
    pub fn clear() {
        let mut reg = REGISTRY.write().unwrap();
        reg.clear();
        ANY_LOADED.store(false, Release);
    }

    pub fn is_loaded(id: u8) -> bool {
        REGISTRY.read().unwrap().get(id as usize).is_some_and(|d| d.is_some())
    }

    pub fn any_loaded() -> bool {
        ANY_LOADED.load(Acquire)
    }

    fn get(id: u8) -> Result<&'static Loaded> {
        match REGISTRY.read().unwrap().get(id as usize) {
            Some(Some(d)) => Ok(*d),
            _ => bail!("dictionary {id} is not loaded (store dicts/ directory missing or incomplete)"),
        }
    }

    thread_local! {
        /// Reused per-dictionary-and-level compressors, keyed by the `'static` `EncoderDictionary`
        /// pointer address (immune to `clear()` + `install()` reuse of the same id in tests).
        static DICT_CCTX: RefCell<Vec<(usize, zstd::bulk::Compressor<'static>)>> = const { RefCell::new(Vec::new()) };
    }

    pub fn compress(id: u8, level: i8, data: &[u8]) -> Result<Vec<u8>> {
        let d = get(id)?;
        let cd = d.cdict(level);
        let key = cd as *const EncoderDictionary<'static> as usize;
        DICT_CCTX.with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
                return Ok(cache[pos].1.compress(data)?);
            }
            let mut c = zstd::bulk::Compressor::with_prepared_dictionary(cd)?;
            let out = c.compress(data)?;
            if cache.len() >= 32 {
                cache.remove(0);
            }
            cache.push((key, c));
            Ok(out)
        })
    }

    pub fn decompress(id: u8, input: &[u8], out: &mut [u8]) -> Result<usize> {
        let d = get(id)?;
        super::with_dctx(|dc| {
            dc.set_prepared_dictionary(&d.ddict)?;
            let r = dc.decompress_to_buffer(input, out);
            // Never leave the shared context referencing a dictionary.
            dc.set_dictionary(&[])?;
            Ok(r?)
        })
    }

    /// Trains a dictionary of at most `max_size` bytes for class `id` from `samples` and
    /// stamps the class id into the zstd dictionary header (bytes 4..8) so frames and the
    /// registry cross-check each other.
    ///
    /// zstd's trainer degrades when `max_size` is large relative to the sample set: asked for
    /// 112 KB from ~300 files it can return a 4 KB dictionary that compresses far worse than
    /// a 32 KB one. So the target shrinks (÷4) until the trainer fills at least half of it.
    pub fn train<S: AsRef<[u8]>>(id: u8, samples: &[S], max_size: usize) -> Result<Vec<u8>> {
        train_inner(id, samples, max_size, None)
    }

    fn train_inner<S: AsRef<[u8]>>(id: u8, samples: &[S], max_size: usize, cancel: Option<&AtomicBool>) -> Result<Vec<u8>> {
        ensure!(id != 0, "dictionary id 0 is reserved");
        ensure!(samples.len() >= 8, "need at least 8 samples, got {}", samples.len());
        let mut best: Option<Vec<u8>> = None;
        let mut target = max_size;
        while target >= 4096 {
            if cancel.is_some_and(|c| c.load(Relaxed)) {
                bail!("shutdown requested");
            }
            if let Ok(d) = zstd::dict::from_samples(samples, target) {
                let filled = d.len() * 2 >= target;
                if best.as_ref().is_none_or(|b| d.len() > b.len()) {
                    best = Some(d);
                }
                if filled {
                    break;
                }
            }
            target /= 4;
        }
        let mut d = best.context("zstd dictionary training failed")?;
        ensure!(d.len() >= 8, "empty dictionary");
        d[4..8].copy_from_slice(&(id as u32).to_le_bytes());
        Ok(d)
    }

    /// Walks `root`, buckets files of at most [`super::DICT_MAX_LEN`] bytes by [`classify`]
    /// (extension first, then sniffing), trains one dictionary per class that has enough
    /// samples, and writes `<out_dir>/<id>.zdict`. `max_files_per_class` caps the training
    /// set (files are taken in directory order). Classes whose file already exists are skipped
    /// (dictionaries are immutable once written; files are fsynced before being linked into
    /// place). Returns `(class, samples, dictionary bytes)` for the newly written ones.
    pub fn train_tree(root: &Path, out_dir: &Path, max_files_per_class: usize, dict_size: usize) -> Result<Vec<(Class, usize, usize)>> {
        train_tree_inner(root, out_dir, max_files_per_class, dict_size, None)
    }

    /// Like [`train_tree`], aborting cooperatively when `cancel` becomes true.
    pub fn train_tree_cancellable(
        root: &Path,
        out_dir: &Path,
        max_files_per_class: usize,
        dict_size: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<(Class, usize, usize)>> {
        train_tree_inner(root, out_dir, max_files_per_class, dict_size, Some(cancel))
    }

    fn train_tree_inner(
        root: &Path,
        out_dir: &Path,
        max_files_per_class: usize,
        dict_size: usize,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<(Class, usize, usize)>> {
        let cancelled = || cancel.is_some_and(|c| c.load(Relaxed));
        let mut buckets: Vec<Vec<Vec<u8>>> = vec![Vec::new(); 256];
        let mut stack = vec![root.to_path_buf()];
        let mut seen = 0usize;
        while let Some(dir) = stack.pop() {
            if cancelled() {
                bail!("shutdown requested");
            }
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                seen += 1;
                if seen & 63 == 0 && cancelled() {
                    bail!("shutdown requested");
                }
                let p = e.path();
                let Ok(md) = e.metadata() else { continue };
                if md.is_dir() {
                    stack.push(p);
                } else if md.is_file() && md.len() >= 64 && md.len() as usize <= super::DICT_MAX_LEN {
                    let Ok(data) = std::fs::read(&p) else { continue };
                    let ext = p.extension().and_then(|s| s.to_str());
                    if let Some(id) = classify(&data, ext) {
                        if buckets[id as usize].len() < max_files_per_class {
                            buckets[id as usize].push(data);
                        }
                    }
                }
            }
        }
        std::fs::create_dir_all(out_dir)?;
        let mut report = vec![];
        for c in Class::ALL {
            if cancelled() {
                bail!("shutdown requested");
            }
            let samples = &buckets[c.id() as usize];
            let path = out_dir.join(format!("{}.zdict", c.id()));
            // Write-once: records reference a dictionary by id forever, so an existing file is
            // never replaced (retraining a class needs a new id scheme, not an overwrite).
            if samples.len() < 64 || path.exists() {
                continue;
            }
            let d = train_inner(c.id(), samples, dict_size, cancel)?;
            let tmp = out_dir.join(format!(".{}.zdict.tmp", c.id()));
            {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&d)?;
                f.sync_all()?;
            }
            std::fs::hard_link(&tmp, &path).with_context(|| format!("{} appeared concurrently", path.display()))?;
            std::fs::remove_file(&tmp)?;
            std::fs::File::open(out_dir)?.sync_all()?;
            report.push((c, samples.len(), d.len()));
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xorshift(n: usize, mut s: u64) -> Vec<u8> {
        (0..n).map(|_| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s as u8 }).collect()
    }

    #[test]
    fn roundtrip_all_codecs() {
        let text: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8 ^ (i / 1000) as u8).collect();
        let noise = xorshift(100_000, 0x12345678);
        for data in [&text[..], &noise[..], &b"tiny"[..]] {
            for c in [Codec::Raw, Codec::Lz4, Codec::Zstd(1), Codec::Zstd(19)] {
                let (used, enc) = compress(c, data);
                let mut out = vec![0u8; data.len()];
                decompress(used, &enc, &mut out).unwrap();
                assert_eq!(out, data);
            }
        }
        assert_eq!(compress(Codec::Zstd(3), &noise).0, Codec::Raw);
    }

    #[test]
    fn tag_roundtrip() {
        let all = [
            Codec::Raw, Codec::Lz4, Codec::Zstd(3), Codec::Zstd(-5), Codec::ZstdDict(1), Codec::ZstdDict(255),
            Codec::Bcj64 { phase: 0, page: 0, level: 3 }, Codec::Bcj64 { phase: 3, page: 4095, level: 1 },
            Codec::Planes { stride: 2, phase: 0, rot: 0, level: 3 }, Codec::Planes { stride: 4, phase: 3, rot: 7, level: 9 },
            Codec::Planes { stride: 2, phase: 1, rot: 4, level: -1 },
        ];
        for c in all {
            let (t, l) = c.tag();
            assert_eq!(Codec::from_tag_flags(t, l, c.flags()).unwrap(), c, "{c:?}");
            if c.flags() == 0 {
                assert_eq!(Codec::from_tag(t, l).unwrap(), c);
            }
        }
        assert!(Codec::from_tag(0x14, 0).is_err());
        assert!(Codec::from_tag_flags(2, 3, 1).is_err());
        assert!(Codec::from_tag_flags(0x10, 3, 4096).is_err());
        assert!(Codec::from_tag(0x40 | (2 << 3) | 1, 3).is_err(), "phase 2 with stride 2");
        assert!(Codec::from_tag(0x40 | (1 << 3), 3).is_err(), "phase without rotation");
    }

    #[test]
    fn smart_roundtrip_adversarial() {
        // Synthetic AArch64-like code, fp16-like tensor, text, zeros, noise, odd sizes.
        let mut code = vec![0u8; 100_003];
        for (i, w) in code.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let w32 = match i % 16 {
                0 => 0x9400_0000 | ((i as u32 * 7) & 0x3FF_FFFF),
                1 => 0x9000_0000 | (((i as u32 * 3) & 0x3FFFF) << 5) | 1,
                2 => 0xD65F_03C0,
                3 => 0xA9BF_7BFD,
                4 => 0x9100_03FD,
                _ => 0xF900_0000 | (i as u32 & 0xFFFF),
            };
            *w = w32.to_le_bytes();
        }
        let mut fp16 = Vec::with_capacity(131_075);
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        while fp16.len() < 131_075 {
            s ^= s << 13; s ^= s >> 7; s ^= s << 17;
            let v = ((s & 0x3FF) as u16) | ((0x30 + (s >> 40) % 8) as u16) << 10 | (((s >> 20) & 1) as u16) << 15;
            fp16.extend_from_slice(&v.to_le_bytes());
        }
        let text: Vec<u8> = b"the quick brown fox jumps over the lazy dog; ".iter().cycle().take(70_001).copied().collect();
        let zeros = vec![0u8; 65_537];
        let noise = xorshift(65_539, 7);
        let ones_odd = vec![0xFFu8; 4097];
        let cases: Vec<(&str, Vec<u8>, Option<Hint>)> = vec![
            ("code", code.clone(), None),
            ("code-hint", code[1..].to_vec(), Some(Hint::Code)),
            ("code-shifted", [&[0xEE, 0x11][..], &code[..]].concat(), None),
            ("fp16", fp16.clone(), None),
            ("fp16-hint", fp16[1..].to_vec(), Some(Hint::Tensor { elem: 2 })),
            ("fp16-odd", fp16[..65_537].to_vec(), None),
            ("text", text, None),
            ("zeros", zeros, None),
            ("noise", noise, None),
            ("ones", ones_odd, None),
            ("tiny", b"abc".to_vec(), None),
            ("empty", vec![], None),
        ];
        for (name, data, hint) in &cases {
            for off in [None, Some(0u64), Some(4093), Some(0x1_0000_0002)] {
                for base in [Codec::Zstd(3), Codec::Zstd(1), Codec::Lz4] {
                    let (used, enc) = compress_smart(base, data, off, hint.unwrap_or(Hint::Auto));
                    let mut out = vec![0u8; data.len()];
                    decompress(used, &enc, &mut out).unwrap_or_else(|e| panic!("{name} {used:?}: {e}"));
                    assert_eq!(&out, data, "{name} {used:?} off {off:?}");
                    if used.flags() != 0 {
                        assert!(off.is_some(), "{name}: flags without file offset");
                    }
                    // Never worse than the plain codec by more than the raw fallback allows.
                    let plain = compress(base, data).1.len();
                    assert!(enc.len() <= plain.max(data.len()), "{name} {used:?}: {} > {plain}", enc.len());
                }
            }
        }
        let (c, _) = compress_smart(Codec::Zstd(3), &code, None, Hint::Auto);
        assert!(matches!(c, Codec::Bcj64 { phase: 0, page: 0, .. }), "{c:?}");
        let (c, _) = compress_smart(Codec::Zstd(3), &code, Some(4094), Hint::Auto);
        assert!(matches!(c, Codec::Bcj64 { phase: 0, page: 4094, .. }), "{c:?}");
        let (c, _) = compress_smart(Codec::Zstd(3), &code, Some(8192), Hint::Auto);
        assert!(matches!(c, Codec::Bcj64 { phase: 0, page: 0, .. }), "{c:?}");
        let (c, _) = compress_smart(Codec::Zstd(3), &code, Some(100), Hint::Auto);
        assert!(matches!(c, Codec::Bcj64 { phase: 0, page: 100, .. }), "{c:?}");
        let (c, _) = compress_smart(Codec::Zstd(3), &fp16, None, Hint::Auto);
        assert!(matches!(c, Codec::Planes { stride: 2, .. }), "{c:?}");
        let (c, _) = compress_smart(Codec::Zstd(3), &code, None, Hint::Plain);
        assert_eq!(c, Codec::Zstd(3));
        assert_eq!(compress_smart(Codec::Lz4, &code, None, Hint::Auto).0, Codec::Lz4);
    }

    #[test]
    fn dictionaries() {
        dict::clear();
        let samples: Vec<Vec<u8>> = (0..200).map(|i| format!("{{\"name\":\"item{i}\",\"kind\":\"widget\",\"enabled\":true,\"tags\":[\"alpha\",\"beta\"],\"weight\":{}}}", i * 37 % 101).into_bytes()).collect();
        let d = dict::train(dict::Class::Json.id(), &samples, 16 << 10).unwrap();
        assert_eq!(&d[4..8], &2u32.to_le_bytes());
        assert!(dict::install(3, &d).is_err(), "id mismatch must be rejected");
        dict::install(2, &d).unwrap();
        let doc = br#"{"name":"item9999","kind":"widget","enabled":false,"tags":["alpha","gamma"],"weight":42}"#;
        let (c, enc) = compress_smart(Codec::Zstd(3), doc, None, Hint::Auto);
        assert_eq!(c, Codec::ZstdDict(2), "sniffed as JSON and dictionary used");
        let plain = zstd::bulk::compress(doc, 3).unwrap();
        assert!(enc.len() < plain.len() / 2, "dict {} vs plain {}", enc.len(), plain.len());
        let mut out = vec![0u8; doc.len()];
        decompress(c, &enc, &mut out).unwrap();
        assert_eq!(&out, doc);
        // Wrong / missing dictionary fails loudly.
        assert!(decompress(Codec::ZstdDict(7), &enc, &mut out).is_err());
        assert!(decompress(Codec::Zstd(3), &enc, &mut out).is_err());
        dict::clear();
        assert!(decompress(c, &enc, &mut out).is_err());
        // Ext hint routes to the class; no dictionary loaded -> plain.
        assert_eq!(compress_smart(Codec::Zstd(3), doc, None, Hint::Ext("json")).0, Codec::Zstd(3));
    }
}
