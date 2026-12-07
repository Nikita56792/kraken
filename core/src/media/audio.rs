//! FLAC-class lossless PCM codec for store chunks ([`crate::codec::Codec::Audio`]).
//!
//! CDC cuts audio files at arbitrary bytes, so a chunk carries its sample layout: channels
//! (1–8), bytes per sample (2 or 3), endianness and the phase of the audio region's first byte
//! within a frame. The sealer derives them from the file header ([`sniff`]) and hands them to
//! `compress_smart` as `Hint::Audio`; the record stores them in its codec tag and level byte, so
//! decoding needs nothing but the record (a deduplicated chunk decodes the same in every file).
//!
//! Payload: `flags u8` (bit 0: side bytes zstd-compressed), varint `pre`, varint `post`, varint
//! side length, the side bytes, then the bit stream. The side bytes are everything that is not a
//! whole frame of the audio region: `pre` bytes before it (file header), the partial frame at its
//! start (`phase`), the partial frame at its end and `post` bytes after it (trailing RIFF chunks).
//!
//! Bit stream (MSB first), per block of up to 4096 frames (a chunk's frames are split into
//! equal blocks): stereo mode (2 bits, stereo only: independent, left/side, side/right,
//! mid/side), then one subframe per channel: type (2 bits: constant, verbatim, fixed, LPC),
//! wasted low bits (5 bits), then the FLAC-style body — fixed polynomial predictors of order 0–4
//! or LPC of order 1–12 with quantized integer coefficients, warm-up samples verbatim and the
//! residual Rice-coded in 2^p partitions (4-bit p, 5-bit parameter each). Every encode is
//! decoded again and compared before it is returned, so a result is bit-exact by construction.

use anyhow::{bail, ensure, Result};
use std::cell::RefCell;

/// Frames per block (FLAC's default for 44.1/48 kHz).
const BLOCK: usize = 4096;
const MAX_LPC_ORDER: usize = 12;
const MAX_PARTITION_ORDER: u32 = 6;
/// Residuals must stay well inside i32 (zigzag to u32, Rice unary lengths bounded).
const RESIDUAL_LIMIT: i64 = 1 << 30;

const SUB_CONSTANT: u32 = 0;
const SUB_VERBATIM: u32 = 1;
const SUB_FIXED: u32 = 2;
const SUB_LPC: u32 = 3;

/// Interleaved integer PCM layout of an audio region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PcmFormat {
    /// 1..=8
    pub channels: u8,
    /// Bytes per sample: 2 or 3.
    pub bytes: u8,
    pub big_endian: bool,
}

impl PcmFormat {
    pub fn new(channels: u8, bytes: u8, big_endian: bool) -> Option<Self> {
        ((1..=8).contains(&channels) && (bytes == 2 || bytes == 3)).then_some(Self { channels, bytes, big_endian })
    }

    /// Bytes per frame (one sample of every channel).
    pub fn frame(self) -> usize {
        self.channels as usize * self.bytes as usize
    }

    fn bits(self) -> u32 {
        self.bytes as u32 * 8
    }
}

// ------------------------------------------------------------------ container sniffing

/// Where the PCM samples of a file are: `[start, end)` in file offsets, and their layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioRegion {
    pub fmt: PcmFormat,
    pub start: u64,
    pub end: u64,
}

impl AudioRegion {
    /// The codec hint for the chunk `[off, off + len)` of the file: the part of the chunk inside
    /// the region and the frame phase of its first byte (None if the chunk holds no audio).
    pub fn chunk(&self, off: u64, len: usize) -> Option<(u8, u32, u32)> {
        let (lo, hi) = (off.max(self.start), (off + len as u64).min(self.end));
        if lo >= hi {
            return None;
        }
        let phase = ((lo - self.start) % self.fmt.frame() as u64) as u8;
        Some((phase, (lo - off) as u32, (hi - off) as u32))
    }
}

/// Parses the header of a RIFF/RIFX WAVE, RF64/BW64, Sony Wave64 or AIFF/AIFC file (`head` = the
/// first bytes of the file, `size` = its current length, unused: a file being written may grow
/// past it) and returns its integer PCM region. Formats the
/// codec does not model (float, 8/32-bit, compressed AIFC, > 8 channels) return None.
pub fn sniff(head: &[u8], size: u64) -> Option<AudioRegion> {
    if head.len() < 12 {
        return None;
    }
    let r = match &head[..4] {
        b"RIFF" | b"RF64" | b"BW64" if &head[8..12] == b"WAVE" => sniff_riff(head, size, false),
        b"RIFX" if &head[8..12] == b"WAVE" => sniff_riff(head, size, true),
        b"riff" if head.len() >= 40 && head[4..16] == W64_RIFF_GUID[4..] && head[24..40] == W64_WAVE_GUID => sniff_w64(head, size),
        b"FORM" if &head[8..12] == b"AIFF" || &head[8..12] == b"AIFC" => sniff_aiff(head, size),
        _ => None,
    }?;
    (r.start < r.end && r.end - r.start >= r.fmt.frame() as u64).then_some(r)
}

/// Cheap pre-check on a file's first 12 bytes: could it be a container [`sniff`] parses?
pub fn maybe_header(first: &[u8]) -> bool {
    first.len() >= 12
        && match &first[..4] {
            b"RIFF" | b"RIFX" | b"RF64" | b"BW64" => &first[8..12] == b"WAVE",
            b"riff" => true,
            b"FORM" => &first[8..12] == b"AIFF" || &first[8..12] == b"AIFC",
            _ => false,
        }
}

const W64_RIFF_GUID: [u8; 16] = [b'r', b'i', b'f', b'f', 0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00];
const W64_WAVE_GUID: [u8; 16] = [b'w', b'a', b'v', b'e', 0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A];
const W64_FMT_GUID: [u8; 16] = [b'f', b'm', b't', b' ', 0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A];
const W64_DATA_GUID: [u8; 16] = [b'd', b'a', b't', b'a', 0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A];

fn u16_at(b: &[u8], i: usize, be: bool) -> Option<u16> {
    let v: [u8; 2] = b.get(i..i + 2)?.try_into().ok()?;
    Some(if be { u16::from_be_bytes(v) } else { u16::from_le_bytes(v) })
}
fn u32_at(b: &[u8], i: usize, be: bool) -> Option<u32> {
    let v: [u8; 4] = b.get(i..i + 4)?.try_into().ok()?;
    Some(if be { u32::from_be_bytes(v) } else { u32::from_le_bytes(v) })
}
fn u64_le_at(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(i..i + 8)?.try_into().ok()?))
}

/// `fmt ` body → layout (WAVE_FORMAT_PCM, or EXTENSIBLE with the PCM subformat).
fn wave_fmt(body: &[u8], be: bool) -> Option<PcmFormat> {
    let tag = u16_at(body, 0, be)?;
    let channels = u16_at(body, 2, be)?;
    let align = u16_at(body, 12, be)?;
    let bits = u16_at(body, 14, be)?;
    let pcm = match tag {
        1 => true,
        0xFFFE => body.get(24..26).is_some_and(|s| u16::from_le_bytes([s[0], s[1]]) == 1),
        _ => false,
    };
    let bytes = bits.div_ceil(8);
    if !pcm || channels == 0 || channels > 8 || !(bytes == 2 || bytes == 3) || align != channels * bytes {
        return None;
    }
    PcmFormat::new(channels as u8, bytes as u8, be)
}

fn sniff_riff(head: &[u8], size: u64, be: bool) -> Option<AudioRegion> {
    let rf64 = &head[..4] != b"RIFF" && &head[..4] != b"RIFX";
    let mut fmt = None;
    let mut ds64_data: Option<u64> = None;
    let mut at = 12usize;
    while at + 8 <= head.len() {
        let id = &head[at..at + 4];
        let len = u32_at(head, at + 4, be)? as u64;
        let body = at + 8;
        match id {
            b"ds64" if rf64 => ds64_data = u64_le_at(head, body + 8),
            b"fmt " => fmt = wave_fmt(head.get(body..body + (len as usize).min(40))?, be),
            b"data" => {
                let fmt = fmt?;
                let len = if rf64 && len == 0xFFFF_FFFF { ds64_data? } else { len };
                let start = body as u64;
                // A header written before the length was known (streaming writers) says 0: the
                // samples run to the end of the file, however far it grows. A length past the
                // current end is kept (the file may still be growing); chunks clip it anyway.
                let end = if len == 0 { u64::MAX } else { start.checked_add(len)? };
                let _ = size;
                return Some(AudioRegion { fmt, start, end });
            }
            _ => {}
        }
        at = body.checked_add(len as usize + (len as usize & 1))?;
    }
    None
}

fn sniff_w64(head: &[u8], size: u64) -> Option<AudioRegion> {
    let mut fmt = None;
    let mut at = 40usize;
    while at + 24 <= head.len() {
        let guid = &head[at..at + 16];
        let len = u64_le_at(head, at + 16)?; // includes the 24-byte header
        if len < 24 {
            return None;
        }
        if guid == W64_FMT_GUID {
            let body_len = usize::try_from(len - 24).unwrap_or(usize::MAX).min(40);
            fmt = wave_fmt(head.get(at + 24..at + 24 + body_len)?, false);
        } else if guid == W64_DATA_GUID {
            let start = at as u64 + 24;
            let _ = size;
            let end = (at as u64).checked_add(len)?;
            return Some(AudioRegion { fmt: fmt?, start, end });
        }
        if len > head.len() as u64 {
            return None;
        }
        let step = usize::try_from(len).ok()?.checked_add(7)? & !7usize;
        at = at.checked_add(step)?;
    }
    None
}

fn sniff_aiff(head: &[u8], size: u64) -> Option<AudioRegion> {
    let aifc = &head[8..12] == b"AIFC";
    let mut fmt = None;
    let mut at = 12usize;
    while at + 8 <= head.len() {
        let id = &head[at..at + 4];
        let len = u32_at(head, at + 4, true)? as u64;
        let body = at + 8;
        match id {
            b"COMM" => {
                let channels = u16_at(head, body, true)?;
                let bits = u16_at(head, body + 6, true)?;
                // AIFC: only uncompressed big-endian ('NONE') or little-endian ('sowt') PCM.
                let be = if aifc {
                    match head.get(body + 18..body + 22)? {
                        b"NONE" | b"twos" => true,
                        b"sowt" => false,
                        _ => return None,
                    }
                } else {
                    true
                };
                let bytes = bits.div_ceil(8);
                fmt = (channels <= 8 && channels > 0).then(|| PcmFormat::new(channels as u8, bytes as u8, be)).flatten();
                fmt?;
            }
            b"SSND" => {
                let offset = u32_at(head, body, true)? as u64;
                let start = body as u64 + 8 + offset;
                let end = if len == 0 { u64::MAX } else { body as u64 + len };
                let _ = size;
                return Some(AudioRegion { fmt: fmt?, start, end });
            }
            _ => {}
        }
        at = body.checked_add(len as usize + (len as usize & 1))?;
    }
    None
}

/// File extensions of the containers [`sniff`] understands (lowercase, no dot).
pub fn is_audio_ext(ext: &str) -> bool {
    matches!(ext.to_ascii_lowercase().as_str(), "wav" | "wave" | "bwf" | "rf64" | "w64" | "aif" | "aiff" | "aifc")
}

// ------------------------------------------------------------------ bit I/O

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn new(out: Vec<u8>) -> Self {
        BitWriter { out, acc: 0, n: 0 }
    }

    /// Appends the low `bits` (≤ 32) bits of `v`.
    #[inline(always)]
    fn put(&mut self, v: u32, bits: u32) {
        debug_assert!(bits <= 32);
        if bits == 0 {
            return;
        }
        self.acc = (self.acc << bits) | (v as u64 & ((1u64 << bits) - 1));
        self.n += bits;
        if self.n >= 32 {
            self.n -= 32;
            self.out.extend_from_slice(&((self.acc >> self.n) as u32).to_be_bytes());
        }
    }

    #[inline(always)]
    fn put_signed(&mut self, v: i32, bits: u32) {
        self.put(v as u32, bits)
    }

    /// Rice code of zigzag value `u` with parameter `k`: `u >> k` zeros, a one, `k` low bits.
    #[inline(always)]
    fn rice(&mut self, u: u32, k: u32) {
        let q = u >> k;
        if q + 1 + k <= 32 {
            self.put((1u32 << k) | (u & ((1u32 << k) - 1)), q + 1 + k);
        } else {
            let mut q = q;
            while q >= 32 {
                self.put(0, 32);
                q -= 32;
            }
            self.put(1, q + 1);
            self.put(u & ((1u32 << k) - 1), k);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
        if self.n > 0 {
            self.out.push((self.acc << (8 - self.n)) as u8);
        }
        self.out
    }
}

/// MSB-first reader over a buffer with at least 8 bytes of zero padding past the stream.
struct BitReader<'a> {
    buf: &'a [u8],
    pos: usize,
    /// Bits in the stream proper (padding excluded).
    limit: usize,
}

impl BitReader<'_> {
    #[inline(always)]
    fn peek64(&self) -> Result<u64> {
        let byte = self.pos >> 3;
        let Some(b) = byte.checked_add(8).and_then(|end| self.buf.get(byte..end)) else { bail!("audio: bit stream overrun") };
        Ok(u64::from_be_bytes(b.try_into().unwrap()) << (self.pos & 7))
    }

    /// Reads `bits` (≤ 32) bits.
    #[inline(always)]
    fn get(&mut self, bits: u32) -> Result<u32> {
        if bits == 0 {
            return Ok(0);
        }
        let v = (self.peek64()? >> (64 - bits)) as u32;
        self.pos += bits as usize;
        Ok(v)
    }

    #[inline(always)]
    fn get_signed(&mut self, bits: u32) -> Result<i32> {
        if bits == 0 {
            return Ok(0);
        }
        let v = self.get(bits)?;
        Ok(((v << (32 - bits)) as i32) >> (32 - bits))
    }

    fn check(&self) -> Result<()> {
        ensure!(self.pos <= self.limit, "audio: bit stream truncated");
        Ok(())
    }

    /// Decodes `out.len()` Rice-coded residuals with parameter `k` (≤ 30).
    ///
    /// Refill decoupled from consumption (Giesen's "variant 4"): the load address depends only
    /// on the previous refill, not on the value being decoded, so the per-sample dependency chain
    /// is clz → shift instead of load → shift → clz → add (measured 1.6× on 16-bit music).
    /// Invariant: `ptr * 8 == pos + count`; bits of `buf` below `count` are stream bits.
    #[inline(always)]
    fn rice_block(&mut self, k: u32, out: &mut [i32]) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        // Every fast-path sample advances `ptr` by at most 8 bytes: when the whole partition fits
        // the buffer, the loads need no per-sample bounds check.
        if (self.pos >> 3).checked_add(8 * (out.len() + 2)).is_some_and(|end| end <= self.buf.len()) {
            self.rice_run::<false>(k, out)
        } else {
            self.rice_run::<true>(k, out)
        }
    }

    #[inline(always)]
    fn rice_run<const CHECKED: bool>(&mut self, k: u32, out: &mut [i32]) -> Result<()> {
        let buf = self.buf;
        let load = |at: usize| -> Result<u64> {
            if CHECKED {
                let Some(b) = at.checked_add(8).and_then(|end| buf.get(at..end)) else { bail!("audio: bit stream overrun") };
                Ok(u64::from_be_bytes(b.try_into().unwrap()))
            } else {
                // SAFETY: checked by `rice_block` and re-verified after `rice_slow`: at + 8 <= buf.len() for every sample.
                Ok(u64::from_be(unsafe { std::ptr::read_unaligned(buf.as_ptr().add(at) as *const u64) }))
            }
        };
        let pos = self.pos;
        let mut ptr = (pos >> 3) + 7;
        let mut bits = load(pos >> 3)? << (pos & 7);
        let mut count = 56 - (pos & 7) as u32;
        for idx in 0..out.len() {
            bits |= load(ptr)? >> count;
            ptr += ((63 - count) >> 3) as usize;
            count |= 56;
            let q = bits.leading_zeros();
            let n = q + 1 + k;
            let u = if n <= count {
                let rem = ((bits << (q + 1)) >> 1) >> (63 - k);
                bits <<= n;
                count -= n;
                ((q as u64) << k | rem) as u32
            } else {
                self.pos = ptr * 8 - count as usize;
                let u = self.rice_slow(k)?;
                out[idx] = ((u >> 1) as i32) ^ -((u & 1) as i32);
                let rem = &mut out[idx + 1..];
                if rem.is_empty() {
                    return Ok(());
                }
                // `rice_slow` may advance `self.pos` by > 8 bytes, invalidating the unchecked
                // buffer invariant. Re-verify the bound or finish the block in checked mode.
                if !CHECKED && (self.pos >> 3).checked_add(8 * (rem.len() + 2)).is_none_or(|end| end > buf.len()) {
                    return self.rice_run::<true>(k, rem);
                }
                let pos = self.pos;
                ptr = (pos >> 3) + 7;
                bits = load(pos >> 3)? << (pos & 7);
                count = 56 - (pos & 7) as u32;
                continue;
            };
            out[idx] = ((u >> 1) as i32) ^ -((u & 1) as i32);
        }
        self.pos = ptr * 8 - count as usize;
        Ok(())
    }

    /// A Rice code whose unary run and remainder do not fit one 57-bit window.
    #[cold]
    fn rice_slow(&mut self, k: u32) -> Result<u32> {
        let mut q = 0u64;
        loop {
            let w = self.peek64()?;
            let z = w.leading_zeros().min(56);
            if z < 56 {
                q += z as u64;
                self.pos += z as usize + 1;
                break;
            }
            q += 56;
            self.pos += 56;
            ensure!(self.pos <= self.limit, "audio: unterminated Rice code");
            ensure!(q <= (u32::MAX as u64) >> k, "audio: Rice value out of range");
        }
        let rem = self.get(k)? as u64;
        let u = (q << k) | rem;
        ensure!(u <= u32::MAX as u64, "audio: Rice value out of range");
        Ok(u as u32)
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(b: &[u8], at: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let Some(&x) = b.get(*at) else { bail!("audio: truncated header") };
        *at += 1;
        v |= ((x & 0x7F) as u64) << shift;
        if x & 0x80 == 0 {
            return Ok(v);
        }
    }
    bail!("audio: bad varint")
}

// ------------------------------------------------------------------ sample (de)interleaving

#[inline(always)]
fn read_sample<const B: usize, const BE: bool>(p: &[u8]) -> i32 {
    match (B, BE) {
        (2, false) => i16::from_le_bytes([p[0], p[1]]) as i32,
        (2, true) => i16::from_be_bytes([p[0], p[1]]) as i32,
        (3, false) => ((p[0] as i32) << 8 | (p[1] as i32) << 16 | (p[2] as i32) << 24) >> 8,
        _ => ((p[2] as i32) << 8 | (p[1] as i32) << 16 | (p[0] as i32) << 24) >> 8,
    }
}

#[inline(always)]
fn write_sample<const B: usize, const BE: bool>(p: &mut [u8], v: i32) {
    match (B, BE) {
        (2, false) => p[..2].copy_from_slice(&(v as i16).to_le_bytes()),
        (2, true) => p[..2].copy_from_slice(&(v as i16).to_be_bytes()),
        (3, false) => {
            p[0] = v as u8;
            p[1] = (v >> 8) as u8;
            p[2] = (v >> 16) as u8;
        }
        _ => {
            p[2] = v as u8;
            p[1] = (v >> 8) as u8;
            p[0] = (v >> 16) as u8;
        }
    }
}

fn deinterleave_t<const B: usize, const BE: bool>(src: &[u8], ch: usize, chans: &mut [Vec<i32>]) {
    let frame = ch * B;
    for (c, v) in chans.iter_mut().enumerate().take(ch) {
        v.clear();
        v.extend(src.chunks_exact(frame).map(|f| read_sample::<B, BE>(&f[c * B..])));
    }
}

fn deinterleave(fmt: PcmFormat, src: &[u8], chans: &mut [Vec<i32>]) {
    let ch = fmt.channels as usize;
    match (fmt.bytes, fmt.big_endian) {
        (2, false) => deinterleave_t::<2, false>(src, ch, chans),
        (2, true) => deinterleave_t::<2, true>(src, ch, chans),
        (3, false) => deinterleave_t::<3, false>(src, ch, chans),
        _ => deinterleave_t::<3, true>(src, ch, chans),
    }
}

fn interleave_t<const B: usize, const BE: bool>(chans: &[Vec<i32>], ch: usize, n: usize, dst: &mut [u8]) {
    let frame = ch * B;
    if ch == 2 {
        let (l, r) = (&chans[0][..n], &chans[1][..n]);
        for ((f, &a), &b) in dst.chunks_exact_mut(frame).zip(l).zip(r) {
            write_sample::<B, BE>(&mut f[..B], a);
            write_sample::<B, BE>(&mut f[B..], b);
        }
        return;
    }
    for (c, v) in chans.iter().enumerate().take(ch) {
        for (f, &s) in dst.chunks_exact_mut(frame).zip(&v[..n]) {
            write_sample::<B, BE>(&mut f[c * B..], s);
        }
    }
}

fn interleave(fmt: PcmFormat, chans: &[Vec<i32>], n: usize, dst: &mut [u8]) {
    let ch = fmt.channels as usize;
    match (fmt.bytes, fmt.big_endian) {
        (2, false) => interleave_t::<2, false>(chans, ch, n, dst),
        (2, true) => interleave_t::<2, true>(chans, ch, n, dst),
        (3, false) => interleave_t::<3, false>(chans, ch, n, dst),
        _ => interleave_t::<3, true>(chans, ch, n, dst),
    }
}

/// Block sizes for `nf` frames: equal blocks of at most `BLOCK` (the last one shorter).
fn block_size(nf: usize) -> usize {
    let nb = nf.div_ceil(BLOCK).max(1);
    nf.div_ceil(nb)
}

// ------------------------------------------------------------------ encoder

/// Zigzag: 0, -1, 1, -2 … → 0, 1, 2, 3 …
#[inline(always)]
fn zigzag(r: i32) -> u32 {
    ((r << 1) ^ (r >> 31)) as u32
}

/// Chosen residual coding: partition order and one parameter per partition, estimated bits.
struct RicePlan {
    p: u32,
    ks: Vec<u8>,
    bits: u64,
}

/// Best partition order / parameters for `res` (the residuals of samples `order..n`), from
/// prefix sums of the zigzag values (the unary cost is estimated as `sum >> k`).
fn rice_plan(res: &[i32], n: usize, order: usize, prefix: &mut Vec<u64>) -> RicePlan {
    prefix.clear();
    prefix.reserve(res.len() + 1);
    let mut s = 0u64;
    prefix.push(0);
    for &r in res {
        s += zigzag(r) as u64;
        prefix.push(s);
    }
    let cost = |sum: u64, cnt: u64| -> (u64, u8) {
        if cnt == 0 {
            return (5, 0);
        }
        let mean = sum / cnt;
        let k0 = if mean > 0 { 63 - mean.leading_zeros() } else { 0 };
        let mut best = (u64::MAX, 0u8);
        for k in k0.saturating_sub(1)..=(k0 + 1).min(30) {
            let bits = cnt * (k as u64 + 1) + (sum >> k);
            if bits < best.0 {
                best = (bits, k as u8);
            }
        }
        (best.0 + 5, best.1)
    };
    let mut best = RicePlan { p: 0, ks: vec![], bits: u64::MAX };
    let mut ks = Vec::with_capacity(1 << MAX_PARTITION_ORDER);
    for p in 0..=MAX_PARTITION_ORDER {
        let psize = n >> p;
        if p > 0 && (psize <= order || psize < 16) {
            break;
        }
        ks.clear();
        let parts = 1usize << p;
        let mut bits = 4u64;
        for i in 0..parts {
            // Partition i covers samples [i * psize, (i + 1) * psize) (the last one runs to n);
            // residual index = sample index - order.
            let lo = (i * psize).max(order) - order;
            let hi = if i + 1 == parts { n } else { (i + 1) * psize } - order;
            let (b, k) = cost(prefix[hi] - prefix[lo], (hi - lo) as u64);
            bits += b;
            ks.push(k);
        }
        if bits < best.bits {
            best = RicePlan { p, ks: ks.clone(), bits };
        }
    }
    best
}

#[inline(never)]
fn write_residual(w: &mut BitWriter, res: &[i32], n: usize, order: usize, plan: &RicePlan) {
    w.put(plan.p, 4);
    let parts = 1usize << plan.p;
    let psize = n >> plan.p;
    for i in 0..parts {
        let lo = (i * psize).max(order) - order;
        let hi = if i + 1 == parts { n } else { (i + 1) * psize } - order;
        let k = plan.ks[i] as u32;
        w.put(k, 5);
        for &r in &res[lo..hi] {
            w.rice(zigzag(r), k);
        }
    }
}

/// Fixed-predictor residual of order `o` for samples `o..n`.
#[inline(never)]
fn fixed_residual(x: &[i32], o: usize, out: &mut Vec<i32>) {
    out.clear();
    let n = x.len();
    if n <= o {
        return;
    }
    match o {
        0 => out.extend_from_slice(x),
        1 => out.extend((1..n).map(|i| x[i] - x[i - 1])),
        2 => out.extend((2..n).map(|i| x[i] - 2 * x[i - 1] + x[i - 2])),
        3 => out.extend((3..n).map(|i| x[i] - 3 * x[i - 1] + 3 * x[i - 2] - x[i - 3])),
        _ => out.extend((4..n).map(|i| x[i] - 4 * x[i - 1] + 6 * x[i - 2] - 4 * x[i - 3] + x[i - 4])),
    }
}

/// Sum of |residual| of fixed orders 0..=4 over samples 4..n; returns the best order and its sum.
#[inline(never)]
fn best_fixed(x: &[i32]) -> (usize, u64) {
    let n = x.len();
    if n < 5 {
        return (0, x.iter().map(|v| v.unsigned_abs() as u64).sum());
    }
    let mut t = [0u64; 5];
    let (mut e0, mut e1, mut e2, mut e3) = (x[3] as i64, (x[3] - x[2]) as i64, (x[3] - 2 * x[2] + x[1]) as i64, (x[3] - 3 * x[2] + 3 * x[1] - x[0]) as i64);
    for &v in &x[4..] {
        let a0 = v as i64;
        let a1 = a0 - e0;
        let a2 = a1 - e1;
        let a3 = a2 - e2;
        let a4 = a3 - e3;
        t[0] += a0.unsigned_abs();
        t[1] += a1.unsigned_abs();
        t[2] += a2.unsigned_abs();
        t[3] += a3.unsigned_abs();
        t[4] += a4.unsigned_abs();
        (e0, e1, e2, e3) = (a0, a1, a2, a3);
    }
    let mut best = (0usize, t[0]);
    for (o, &s) in t.iter().enumerate().skip(1) {
        if s < best.1 {
            best = (o, s);
        }
    }
    best
}

/// Estimated bits per sample of a channel from its best fixed-predictor sum (stereo decision).
fn est_bits(sum: u64, n: usize) -> f64 {
    let mean = sum as f64 / n.max(1) as f64;
    n as f64 * (1.0 + mean).log2()
}

/// Tukey(0.5) window of length n (cached per length by the caller).
fn tukey(n: usize) -> Vec<f32> {
    let p = 0.5f64;
    let np = ((p / 2.0) * n as f64) as usize;
    (0..n)
        .map(|i| {
            let w = if np == 0 {
                1.0
            } else if i < np {
                0.5 - 0.5 * (std::f64::consts::PI * i as f64 / np as f64).cos()
            } else if i >= n - np {
                0.5 - 0.5 * (std::f64::consts::PI * (n - 1 - i) as f64 / np as f64).cos()
            } else {
                1.0
            };
            w as f32
        })
        .collect()
}

/// Autocorrelation of the windowed block for lags 0..=max, in f64 (8 lanes: vectorizes to
/// NEON FMAs). f32 accumulation was 10 % faster here but cost 0.3 % ratio on quiet material.
#[inline(never)]
fn autocorrelation(d: &[f64], max: usize) -> Vec<f64> {
    let n = d.len();
    let mut r = vec![0f64; max + 1];
    for (lag, rv) in r.iter_mut().enumerate() {
        let (a, b) = (&d[lag..], &d[..n - lag]);
        let mut acc = [0f64; 8];
        let mut ca = a.chunks_exact(8);
        let mut cb = b.chunks_exact(8);
        for (x, y) in (&mut ca).zip(&mut cb) {
            for l in 0..8 {
                acc[l] = x[l].mul_add(y[l], acc[l]);
            }
        }
        *rv = acc.iter().sum::<f64>() + ca.remainder().iter().zip(cb.remainder()).map(|(&x, &y)| x * y).sum::<f64>();
    }
    r
}

/// Levinson–Durbin on the autocorrelation `r[0..=max]`: predictor coefficients (x̂[i] =
/// Σ a[j]·x[i-1-j]) and prediction error for every order 1..=max. Stops early on a singular
/// matrix.
#[inline(never)]
fn levinson(r: &[f64], max: usize) -> Vec<(Vec<f64>, f64)> {
    let mut out = Vec::with_capacity(max);
    let mut a: Vec<f64> = Vec::with_capacity(max);
    let mut err = r[0];
    for i in 0..max {
        if err <= 0.0 {
            break;
        }
        let mut acc = r[i + 1];
        for j in 0..i {
            acc -= a[j] * r[i - j];
        }
        let k = acc / err;
        let prev = a.clone();
        for j in 0..i {
            a[j] = prev[j] - k * prev[i - 1 - j];
        }
        a.push(k);
        err *= 1.0 - k * k;
        out.push((a.clone(), err.max(0.0)));
    }
    out
}

/// FLAC-style quantization with error feedback: integer coefficients of `precision` bits and
/// the right shift that scales them back.
fn quantize(a: &[f64], precision: u32) -> Option<(Vec<i32>, u32)> {
    let cmax = a.iter().fold(0f64, |m, &c| m.max(c.abs()));
    if !(cmax > 0.0) || !cmax.is_finite() {
        return None;
    }
    let log2cmax = cmax.log2().floor() as i32 + 1;
    let shift = precision as i32 - 1 - log2cmax;
    if shift < 0 {
        return None;
    }
    let shift = shift.min(20) as u32;
    let qmax = (1i32 << (precision - 1)) - 1;
    let qmin = -(1i32 << (precision - 1));
    let scale = (1u64 << shift) as f64;
    let mut err = 0f64;
    let q = a
        .iter()
        .map(|&c| {
            err += c * scale;
            let v = (err.round() as i64).clamp(qmin as i64, qmax as i64) as i32;
            err -= v as f64;
            v
        })
        .collect();
    Some((q, shift))
}

/// LPC residual of samples `order..n` (false if a residual leaves the safe range). Unlike the
/// decoder this has no recurrence: it runs coefficient by coefficient over the whole block
/// (vectorizes), in i32 when `order · 2^(precision-1) · max|x|` cannot overflow it, else i64.
/// Either way the sum is exact, so the result equals the decoder's i64 evaluation.
#[inline(never)]
fn lpc_residual(x: &[i32], q: &[i32], shift: u32, precision: u32, bits: u32, out: &mut Vec<i32>, wide: &mut Vec<i64>) -> bool {
    let order = q.len();
    let n = x.len();
    out.clear();
    out.resize(n - order, 0);
    if (order as u64) << (precision - 1 + bits - 1) < 1u64 << 31 {
        for (j, &c) in q.iter().enumerate() {
            for (a, &v) in out.iter_mut().zip(&x[order - 1 - j..n - 1 - j]) {
                *a = a.wrapping_add(c.wrapping_mul(v));
            }
        }
        let mut ok = true;
        for (a, &v) in out.iter_mut().zip(&x[order..]) {
            let r = v as i64 - (*a >> shift) as i64;
            ok &= (-RESIDUAL_LIMIT..RESIDUAL_LIMIT).contains(&r);
            *a = r as i32;
        }
        return ok;
    }
    wide.clear();
    wide.resize(n - order, 0);
    for (j, &c) in q.iter().enumerate() {
        for (a, &v) in wide.iter_mut().zip(&x[order - 1 - j..n - 1 - j]) {
            *a = a.wrapping_add(c as i64 * v as i64);
        }
    }
    let mut ok = true;
    for ((o, &a), &v) in out.iter_mut().zip(wide.iter()).zip(&x[order..]) {
        let r = v as i64 - (a >> shift);
        ok &= (-RESIDUAL_LIMIT..RESIDUAL_LIMIT).contains(&r);
        *o = r as i32;
    }
    ok
}

/// Scratch buffers of one encoding thread.
#[derive(Default)]
struct EncScratch {
    chans: Vec<Vec<i32>>,
    work: Vec<i32>,
    res_a: Vec<i32>,
    res_b: Vec<i32>,
    wide: Vec<i64>,
    prefix: Vec<u64>,
    windowed: Vec<f64>,
    window: (usize, Vec<f32>),
}

enum Model {
    Fixed(usize),
    Lpc { q: Vec<i32>, shift: u32, precision: u32 },
}

/// Encodes one channel of one block (`x` has `sbits`-bit samples).
fn encode_subframe(w: &mut BitWriter, x: &[i32], sbits: u32, sc: &mut EncScratch) {
    let n = x.len();
    if x.iter().all(|&v| v == x[0]) {
        w.put(SUB_CONSTANT, 2);
        w.put(0, 5);
        w.put_signed(x[0], sbits);
        return;
    }
    let or = x.iter().fold(0i32, |a, &v| a | v);
    let wasted = (or.trailing_zeros()).min(sbits - 1);
    let bits = sbits - wasted;
    let mut work = std::mem::take(&mut sc.work);
    work.clear();
    work.extend(x.iter().map(|&v| v >> wasted));
    let x = &work[..];

    // Candidates: best fixed order, LPC at the order the Levinson errors suggest.
    let (fo, _) = best_fixed(x);
    let mut res = std::mem::take(&mut sc.res_a);
    let mut cand = std::mem::take(&mut sc.res_b);
    fixed_residual(x, fo, &mut res);
    let mut plan = rice_plan(&res, n, fo, &mut sc.prefix);
    let mut model = Model::Fixed(fo);
    let mut total = plan.bits + (fo as u64) * bits as u64 + 3;

    if n > 32 {
        let precision = if sbits <= 17 { 12 } else { 15 };
        if sc.window.0 != n {
            sc.window = (n, tukey(n));
        }
        sc.windowed.clear();
        sc.windowed.extend(x.iter().zip(&sc.window.1).map(|(&v, &wv)| v as f64 * wv as f64));
        let d = &sc.windowed[..];
        let max = MAX_LPC_ORDER.min(n / 4);
        let mut r = autocorrelation(d, max);
        if r[0] > 0.0 {
            // Tiny lag-0 regularization: keeps Levinson stable on near-periodic signals.
            r[0] *= 1.0 + 1e-9;
            let orders = levinson(&r, max);
            // Expected residual bits per sample from the prediction error (Gaussian estimate).
            let scale = 0.5 / n as f64;
            let mut ranked: Vec<(f64, usize)> = orders
                .iter()
                .enumerate()
                .map(|(i, (_, e))| {
                    let o = i + 1;
                    let bps = if *e > 0.0 { (0.5 * (e * scale).log2()).max(0.0) } else { 0.0 };
                    (bps * (n - o) as f64 + (o as u32 * (precision + bits)) as f64, o)
                })
                .collect();
            ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
            // The estimate's favourite, and the next one if it is close (exact cost decides).
            let tries: Vec<usize> = ranked.iter().take(2).filter(|t| t.0 <= ranked[0].0 * 1.02 + 16.0).map(|t| t.1).collect();
            for o in tries {
                let Some((q, shift)) = quantize(&orders[o - 1].0, precision) else { continue };
                if !lpc_residual(x, &q, shift, precision, bits, &mut cand, &mut sc.wide) {
                    continue;
                }
                let p = rice_plan(&cand, n, o, &mut sc.prefix);
                let t = p.bits + (o as u64) * (bits + precision) as u64 + 4 + 4 + 5;
                if t < total {
                    total = t;
                    plan = p;
                    std::mem::swap(&mut res, &mut cand);
                    model = Model::Lpc { q, shift, precision };
                }
            }
        }
    }

    if total >= (n as u64) * bits as u64 {
        w.put(SUB_VERBATIM, 2);
        w.put(wasted, 5);
        for &v in x {
            w.put_signed(v, bits);
        }
    } else {
        match &model {
            Model::Fixed(o) => {
                w.put(SUB_FIXED, 2);
                w.put(wasted, 5);
                w.put(*o as u32, 3);
                for &v in &x[..*o] {
                    w.put_signed(v, bits);
                }
                write_residual(w, &res, n, *o, &plan);
            }
            Model::Lpc { q, shift, precision } => {
                let o = q.len();
                w.put(SUB_LPC, 2);
                w.put(wasted, 5);
                w.put(o as u32 - 1, 4);
                w.put(precision - 1, 4);
                w.put(*shift, 5);
                for &c in q {
                    w.put_signed(c, *precision);
                }
                for &v in &x[..o] {
                    w.put_signed(v, bits);
                }
                write_residual(w, &res, n, o, &plan);
            }
        }
    }
    sc.res_a = res;
    sc.res_b = cand;
    sc.work = work;
}

thread_local! {
    static ENC: RefCell<EncScratch> = RefCell::new(EncScratch::default());
    static DEC: RefCell<DecScratch> = RefCell::new(DecScratch::default());
}

/// Encodes `data`, whose bytes `[start, end)` are PCM of layout `fmt` starting `phase` bytes
/// into a frame (the rest is kept verbatim). Returns the payload, already verified to decode
/// to `data`, or None when there is no whole frame to model.
pub fn encode(data: &[u8], fmt: PcmFormat, phase: u8, start: usize, end: usize) -> Option<Vec<u8>> {
    let frame = fmt.frame();
    if start > end || end > data.len() || phase as usize >= frame {
        return None;
    }
    let audio = &data[start..end];
    let lead = ((frame - phase as usize) % frame).min(audio.len());
    let nf = (audio.len() - lead) / frame;
    if nf == 0 {
        return None;
    }
    let body = &audio[lead..lead + nf * frame];
    let tail = &audio[lead + nf * frame..];
    let mut side = Vec::with_capacity(start + lead + tail.len() + data.len() - end);
    side.extend_from_slice(&data[..start]);
    side.extend_from_slice(&audio[..lead]);
    side.extend_from_slice(tail);
    side.extend_from_slice(&data[end..]);

    let mut head = Vec::with_capacity(data.len() / 2 + 64);
    let mut flags = 0u8;
    let packed = if side.len() >= 64 {
        match crate::codec::zstd_compress(&side, 3) {
            Ok(z) if z.len() + 8 < side.len() => {
                flags |= 1;
                z
            }
            _ => side,
        }
    } else {
        side
    };
    head.push(flags);
    put_varint(&mut head, start as u64);
    put_varint(&mut head, (data.len() - end) as u64);
    put_varint(&mut head, packed.len() as u64);
    head.extend_from_slice(&packed);

    let payload = ENC.with(|sc| {
        let mut sc = sc.borrow_mut();
        let sc = &mut *sc;
        let ch = fmt.channels as usize;
        let mut chans = std::mem::take(&mut sc.chans);
        chans.resize_with(ch.max(4), Vec::new);
        let mut w = BitWriter::new(head);
        let bs = block_size(nf);
        let sbits = fmt.bits();
        for blk in body.chunks(bs * frame) {
            let n = blk.len() / frame;
            deinterleave(fmt, blk, &mut chans);
            if ch == 2 {
                // Stereo decorrelation: pick the pair with the lowest fixed-predictor estimate.
                let (l, r) = (&chans[0], &chans[1]);
                let side: Vec<i32> = l.iter().zip(r).map(|(&a, &b)| a - b).collect();
                let mid: Vec<i32> = l.iter().zip(r).map(|(&a, &b)| (a + b) >> 1).collect();
                let e = |x: &[i32]| est_bits(best_fixed(x).1, n);
                let (el, er, es, em) = (e(l), e(r), e(&side), e(&mid));
                let modes = [el + er, el + es, es + er, em + es];
                let mode = (0..4).min_by(|&a, &b| modes[a].total_cmp(&modes[b])).unwrap();
                w.put(mode as u32, 2);
                let (a, b, sa, sb): (Vec<i32>, Vec<i32>, u32, u32) = match mode {
                    0 => (chans[0].clone(), chans[1].clone(), sbits, sbits),
                    1 => (chans[0].clone(), side, sbits, sbits + 1),
                    2 => (side, chans[1].clone(), sbits + 1, sbits),
                    _ => (mid, side, sbits, sbits + 1),
                };
                encode_subframe(&mut w, &a, sa, sc);
                encode_subframe(&mut w, &b, sb, sc);
            } else {
                for c in chans.iter().take(ch) {
                    encode_subframe(&mut w, c, sbits, sc);
                }
            }
        }
        sc.chans = chans;
        w.finish()
    });
    // Bit-exact by construction: the payload is only returned if it decodes to the input.
    let mut check = vec![0u8; data.len()];
    match decode(&payload, fmt, phase, &mut check) {
        Ok(()) if check == data => Some(payload),
        _ => None,
    }
}

// ------------------------------------------------------------------ decoder

#[derive(Default)]
struct DecScratch {
    padded: Vec<u8>,
    chans: Vec<Vec<i32>>,
}

/// Restores `x[order..]` in place from residuals (already in `x[order..]`). The newest sample
/// stays in a register: re-reading it from memory would put store-to-load forwarding on the
/// per-sample dependency chain.
fn restore_fixed(x: &mut [i32], o: usize) {
    let n = x.len();
    if n <= o {
        return;
    }
    match o {
        0 => {}
        1 => {
            let mut a = x[0];
            for v in &mut x[1..] {
                a = v.wrapping_add(a);
                *v = a;
            }
        }
        2 => {
            let (mut b, mut a) = (x[0], x[1]);
            for v in &mut x[2..] {
                let s = v.wrapping_add(a.wrapping_mul(2).wrapping_sub(b));
                *v = s;
                (b, a) = (a, s);
            }
        }
        3 => {
            let (mut c, mut b, mut a) = (x[0], x[1], x[2]);
            for v in &mut x[3..] {
                let s = v.wrapping_add(a.wrapping_sub(b).wrapping_mul(3).wrapping_add(c));
                *v = s;
                (c, b, a) = (b, a, s);
            }
        }
        _ => {
            let (mut d, mut c, mut b, mut a) = (x[0], x[1], x[2], x[3]);
            for v in &mut x[4..] {
                let p = a.wrapping_mul(4).wrapping_sub(b.wrapping_mul(6)).wrapping_add(c.wrapping_mul(4)).wrapping_sub(d);
                let s = v.wrapping_add(p);
                *v = s;
                (d, c, b, a) = (c, b, a, s);
            }
        }
    }
}

/// LPC synthesis with the order fixed at compile time (fully unrolled; the newest sample's
/// product is added last, so only one multiply-add waits for the previous output). Scalar i64
/// on purpose: an i32 accumulator lets LLVM vectorize the window loads, which then stall on
/// store-to-load forwarding of the sample written one iteration earlier (measured 16-bit decode
/// 300 MB/s with i32, 450+ with i64).
#[inline(always)]
fn restore_lpc_n<const O: usize>(x: &mut [i32], q: &[i32], shift: u32) {
    let n = x.len();
    if n <= O {
        return;
    }
    let mut c = [0i64; O];
    for j in 0..O {
        c[j] = q[j] as i64;
    }
    let p = x.as_mut_ptr();
    for i in O..n {
        // SAFETY: O <= i < n, so every index i - 1 - j (j < O) is in bounds.
        unsafe {
            let mut acc = 0i64;
            for j in (0..O).rev() {
                acc = acc.wrapping_add(c[j].wrapping_mul(*p.add(i - 1 - j) as i64));
            }
            *p.add(i) = (*p.add(i)).wrapping_add((acc >> shift) as i32);
        }
    }
}

fn restore_lpc(x: &mut [i32], q: &[i32], shift: u32) {
    macro_rules! go {
        ($($o:literal)*) => {
            match q.len() {
                $($o => restore_lpc_n::<$o>(x, q, shift),)*
                _ => restore_lpc_n::<16>(x, q, shift),
            }
        };
    }
    go!(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15)
}

fn read_residual(r: &mut BitReader, x: &mut [i32], order: usize) -> Result<()> {
    let n = x.len();
    let p = r.get(4)?;
    ensure!(p <= 8 && (p == 0 || (n >> p) > order), "audio: bad partition order {p}");
    let parts = 1usize << p;
    let psize = n >> p;
    for i in 0..parts {
        let lo = (i * psize).max(order);
        let hi = if i + 1 == parts { n } else { (i + 1) * psize };
        let k = r.get(5)?;
        ensure!(k <= 30, "audio: bad Rice parameter {k}");
        r.rice_block(k, &mut x[lo..hi])?;
    }
    r.check()
}

fn decode_subframe(r: &mut BitReader, x: &mut [i32], sbits: u32) -> Result<()> {
    let kind = r.get(2)?;
    let wasted = r.get(5)?;
    ensure!(wasted < sbits, "audio: bad wasted-bits count");
    let bits = sbits - wasted;
    match kind {
        SUB_CONSTANT => {
            let v = r.get_signed(sbits)?;
            x.fill(v);
            return r.check();
        }
        SUB_VERBATIM => {
            for v in x.iter_mut() {
                *v = r.get_signed(bits)?;
            }
        }
        SUB_FIXED => {
            let o = r.get(3)? as usize;
            ensure!(o <= 4 && o <= x.len(), "audio: bad fixed order");
            for v in x[..o].iter_mut() {
                *v = r.get_signed(bits)?;
            }
            read_residual(r, x, o)?;
            restore_fixed(x, o);
        }
        _ => {
            let o = r.get(4)? as usize + 1;
            let precision = r.get(4)? + 1;
            let shift = r.get(5)?;
            ensure!(o <= x.len(), "audio: LPC order beyond block");
            let mut q = [0i32; 16];
            for c in q[..o].iter_mut() {
                *c = r.get_signed(precision)?;
            }
            for v in x[..o].iter_mut() {
                *v = r.get_signed(bits)?;
            }
            read_residual(r, x, o)?;
            restore_lpc(x, &q[..o], shift);
        }
    }
    if wasted > 0 {
        for v in x.iter_mut() {
            *v = v.wrapping_shl(wasted);
        }
    }
    r.check()
}

/// Decodes a payload of [`encode`] into `out` (exactly the chunk's length).
pub fn decode(payload: &[u8], fmt: PcmFormat, phase: u8, out: &mut [u8]) -> Result<()> {
    let frame = fmt.frame();
    ensure!((phase as usize) < frame, "audio: phase {phase} outside a {frame}-byte frame");
    let mut at = 1usize;
    let flags = *payload.first().ok_or_else(|| anyhow::anyhow!("audio: empty payload"))?;
    let start = usize::try_from(get_varint(payload, &mut at)?).map_err(|_| anyhow::anyhow!("audio: bad start"))?;
    let post = usize::try_from(get_varint(payload, &mut at)?).map_err(|_| anyhow::anyhow!("audio: bad post"))?;
    let side_len = usize::try_from(get_varint(payload, &mut at)?).map_err(|_| anyhow::anyhow!("audio: bad side_len"))?;
    ensure!(start.checked_add(post).is_some_and(|s| s <= out.len()), "audio: header does not fit the chunk");
    let end = out.len() - post;
    let side_end = at.checked_add(side_len).ok_or_else(|| anyhow::anyhow!("audio: truncated side bytes"))?;
    let side_packed = payload.get(at..side_end).ok_or_else(|| anyhow::anyhow!("audio: truncated side bytes"))?;
    at = side_end;
    let audio_len = end - start;
    let lead = ((frame - phase as usize) % frame).min(audio_len);
    let nf = (audio_len - lead) / frame;
    let tail = audio_len - lead - nf * frame;
    let side_n = start + lead + tail + post;
    // Side bytes back in place.
    {
        let unpacked;
        let side: &[u8] = if flags & 1 != 0 {
            let mut v = vec![0u8; side_n];
            let got = crate::codec::with_dctx(|dc| Ok(dc.decompress_to_buffer(side_packed, &mut v)?))?;
            ensure!(got == side_n, "audio: side bytes decoded to {got}, expected {side_n}");
            unpacked = v;
            &unpacked
        } else {
            side_packed
        };
        ensure!(side.len() == side_n, "audio: {} side bytes, expected {side_n}", side.len());
        let (s0, rest) = side.split_at(start);
        let (s1, rest) = rest.split_at(lead);
        let (s2, s3) = rest.split_at(tail);
        out[..start].copy_from_slice(s0);
        out[start..start + lead].copy_from_slice(s1);
        out[end - tail..end].copy_from_slice(s2);
        out[end..].copy_from_slice(s3);
    }
    if nf == 0 {
        return Ok(());
    }
    let bits_in = &payload[at..];
    DEC.with(|sc| {
        let mut sc = sc.borrow_mut();
        let sc = &mut *sc;
        sc.padded.clear();
        sc.padded.extend_from_slice(bits_in);
        sc.padded.extend_from_slice(&[0u8; 16]);
        let ch = fmt.channels as usize;
        let mut chans = std::mem::take(&mut sc.chans);
        chans.resize_with(ch.max(2), Vec::new);
        let mut r = BitReader { buf: &sc.padded, pos: 0, limit: bits_in.len() * 8 };
        let bs = block_size(nf);
        let sbits = fmt.bits();
        let body = &mut out[start + lead..start + lead + nf * frame];
        let res = (|| -> Result<()> {
            for blk in body.chunks_mut(bs * frame) {
                let n = blk.len() / frame;
                for c in chans.iter_mut().take(ch) {
                    c.resize(n, 0);
                }
                if ch == 2 {
                    let mode = r.get(2)?;
                    let (sa, sb) = match mode {
                        0 => (sbits, sbits),
                        1 => (sbits, sbits + 1),
                        2 => (sbits + 1, sbits),
                        _ => (sbits, sbits + 1),
                    };
                    let (a, b) = chans.split_at_mut(1);
                    decode_subframe(&mut r, &mut a[0], sa)?;
                    decode_subframe(&mut r, &mut b[0], sb)?;
                    let (a, b) = (&mut a[0][..n], &mut b[0][..n]);
                    match mode {
                        0 => {}
                        1 => b.iter_mut().zip(a.iter()).for_each(|(s, &l)| *s = l.wrapping_sub(*s)),
                        2 => a.iter_mut().zip(b.iter()).for_each(|(s, &rr)| *s = s.wrapping_add(rr)),
                        _ => a.iter_mut().zip(b.iter_mut()).for_each(|(m, s)| {
                            let sum = m.wrapping_shl(1) | (*s & 1);
                            let (l, rr) = (sum.wrapping_add(*s) >> 1, sum.wrapping_sub(*s) >> 1);
                            *m = l;
                            *s = rr;
                        }),
                    }
                } else {
                    for c in chans.iter_mut().take(ch) {
                        decode_subframe(&mut r, &mut c[..n], sbits)?;
                    }
                }
                interleave(fmt, &chans, n, blk);
            }
            Ok(())
        })();
        sc.chans = chans;
        res
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_wav_and_aiff() {
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x44\xac\0\0\x10\xb1\x02\0\x04\0\x10\0data\x10\0\0\0".to_vec();
        wav.extend_from_slice(&[0u8; 16]);
        let r = sniff(&wav, wav.len() as u64).unwrap();
        assert_eq!(r, AudioRegion { fmt: PcmFormat { channels: 2, bytes: 2, big_endian: false }, start: 44, end: 60 });
        assert_eq!(r.chunk(40, 8), Some((0, 4, 8)));
        assert_eq!(r.chunk(46, 8), Some((2, 0, 8)));
        assert_eq!(r.chunk(0, 44), None);
        let mut aiff = b"FORM\0\0\0\0AIFFCOMM\0\0\0\x12\0\x01\0\0\0\x08\0\x18".to_vec();
        aiff.extend_from_slice(&[0u8; 10]);
        aiff.extend_from_slice(b"SSND\0\0\0\x20\0\0\0\0\0\0\0\0");
        aiff.extend_from_slice(&[0u8; 24]);
        let r = sniff(&aiff, aiff.len() as u64).unwrap();
        assert_eq!(r.fmt, PcmFormat { channels: 1, bytes: 3, big_endian: true });
        assert_eq!(r.start, 54);
        assert_eq!(r.end, 78);
    }
}
