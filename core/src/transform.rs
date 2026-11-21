//! Content-aware, lossless chunk transforms applied before the entropy codec.
//!
//! Every transform is a bijection on the chunk bytes for *any* input, independent of what the
//! detector decided: a wrong verdict costs ratio, never correctness. The inverse needs only
//! what the record's codec tag carries (transform kind + a 2-bit alignment phase), so the read
//! path stays free of file context and a deduplicated chunk decodes identically wherever it
//! appears. Neither transform changes the length.
//!
//! * [`bcj64`]: ARM64 branch/call/jump filter (after xz's `arm64` simple filter). BL and ADRP
//!   immediates are rewritten from PC-relative to chunk-relative absolute, so repeated calls
//!   to the same function become identical words that LZ can match. Positions are relative to
//!   the chunk (not the file): chunks are compressed independently, so only consistency
//!   *within* a chunk matters, and content-addressed dedup forbids per-file state anyway.
//!   `phase` (0..=3) is where the 4-byte instruction grid starts — CDC boundaries land on
//!   arbitrary bytes, so it is detected from the content.
//! * [`planes_split`] / [`planes_join`]: byte-plane transpose for tensors of 2- or 4-byte
//!   elements (fp16/bf16/fp32). Sign+exponent bytes land in one plane where the entropy coder
//!   sees their low entropy; mantissa bytes land in another. No phase is needed: a chunk
//!   starting mid-element only rotates which plane holds which byte.
//! * [`rotate_elems`]: optional bit rotation of every element before the split, so that the
//!   exponent field lines up with a byte (bf16's 8-bit exponent straddles bytes; so does
//!   IEEE fp32's). Rotation does need the element grid, detected by [`planes_phase`].

/// One BCJ step on a little-endian instruction word at chunk position `pc` (bytes).
#[inline(always)]
fn bcj64_word(instr: u32, pc: u32, encode: bool) -> u32 {
    if (instr >> 26) == 0x25 {
        // BL: the full 26-bit immediate is converted (wrap-around: every such word round-trips).
        let pc = pc >> 2;
        let pc = if encode { pc } else { pc.wrapping_neg() };
        0x9400_0000 | (instr.wrapping_add(pc) & 0x03FF_FFFF)
    } else if (instr & 0x9F00_0000) == 0x9000_0000 {
        // ADRP: converted only within ±512 MiB. The converted form is sign-extended from 18
        // bits, so it passes the same test on decode — encoder and decoder always agree.
        let src = ((instr >> 29) & 3) | ((instr >> 3) & 0x001F_FFFC);
        if src.wrapping_add(0x0002_0000) & 0x001C_0000 != 0 {
            return instr;
        }
        let pc = pc >> 12;
        let pc = if encode { pc } else { pc.wrapping_neg() };
        let dest = src.wrapping_add(pc);
        (instr & 0x9000_001F)
            | ((dest & 3) << 29)
            | ((dest & 0x0003_FFFC) << 3)
            | (0u32.wrapping_sub(dest & 0x0002_0000) & 0x00E0_0000)
    } else {
        instr
    }
}

/// Branchless equivalent of [`bcj64_word`] — select masks instead of branches, so the loop
/// in [`bcj64_at`] vectorises (NEON, 4 words per step) instead of mispredicting on every
/// ~10th word of real code.
#[inline(always)]
fn bcj64_word_branchless(instr: u32, pc: u32, encode: bool) -> u32 {
    let sel = |c: bool| 0u32.wrapping_sub(c as u32);
    let pc2 = if encode { pc >> 2 } else { (pc >> 2).wrapping_neg() };
    let pc12 = if encode { pc >> 12 } else { (pc >> 12).wrapping_neg() };
    let bl = 0x9400_0000 | (instr.wrapping_add(pc2) & 0x03FF_FFFF);
    let src = ((instr >> 29) & 3) | ((instr >> 3) & 0x001F_FFFC);
    let dest = src.wrapping_add(pc12);
    let adrp = (instr & 0x9000_001F) | ((dest & 3) << 29) | ((dest & 0x0003_FFFC) << 3) | (0u32.wrapping_sub(dest & 0x0002_0000) & 0x00E0_0000);
    let is_bl = sel((instr >> 26) == 0x25);
    let is_adrp = sel((instr & 0x9F00_0000) == 0x9000_0000 && (src.wrapping_add(0x0002_0000) & 0x001C_0000) == 0);
    (bl & is_bl) | (adrp & is_adrp) | (instr & !(is_bl | is_adrp))
}

/// Applies (or, with `encode == false`, undoes) the ARM64 BCJ filter in place. Words are
/// taken on the 4-byte grid starting at byte `phase`; the leading `phase` bytes and the
/// trailing `< 4` bytes are untouched. `base` is the position assigned to the first word
/// (0 for the position-independent form used by the store).
pub fn bcj64_at(buf: &mut [u8], phase: usize, base: u32, encode: bool) {
    let start = phase.min(buf.len());
    let (words, _tail) = buf[start..].as_chunks_mut::<4>();
    #[cfg(target_arch = "aarch64")]
    let done = {
        // SAFETY: NEON is mandatory on AArch64; the kernel only touches `words`.
        unsafe { bcj64_neon(words, base, encode) }
    };
    #[cfg(not(target_arch = "aarch64"))]
    let done = 0usize;
    for (i, w) in words.iter_mut().enumerate().skip(done) {
        *w = bcj64_word_branchless(u32::from_le_bytes(*w), base.wrapping_add((i as u32).wrapping_mul(4)), encode).to_le_bytes();
    }
}

/// NEON kernel: 4 words per step, the same mask selection as [`bcj64_word_branchless`].
/// Returns how many leading words it processed (a multiple of 4).
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn bcj64_neon(words: &mut [[u8; 4]], base: u32, encode: bool) -> usize {
    unsafe {
        use std::arch::aarch64::*;
        let n = words.len() / 4 * 4;
        let p = words.as_mut_ptr() as *mut u8;
        let c = |v: u32| vdupq_n_u32(v);
        let mut pc = vaddq_u32(vdupq_n_u32(base), vld1q_u32([0u32, 4, 8, 12].as_ptr()));
        let step = c(16);
        let mut i = 0;
        while i < n {
            // Little-endian host: the bytes are the instruction words (read/write unaligned via vld1/vst1 on u8).
            let w = vreinterpretq_u32_u8(vld1q_u8(p.add(i * 4)));
            let mut pc2 = vshrq_n_u32(pc, 2);
            let mut pc12 = vshrq_n_u32(pc, 12);
            if !encode {
                pc2 = vreinterpretq_u32_s32(vnegq_s32(vreinterpretq_s32_u32(pc2)));
                pc12 = vreinterpretq_u32_s32(vnegq_s32(vreinterpretq_s32_u32(pc12)));
            }
            let bl = vorrq_u32(c(0x9400_0000), vandq_u32(vaddq_u32(w, pc2), c(0x03FF_FFFF)));
            let src = vorrq_u32(vandq_u32(vshrq_n_u32(w, 29), c(3)), vandq_u32(vshrq_n_u32(w, 3), c(0x001F_FFFC)));
            let dest = vaddq_u32(src, pc12);
            let sign = vandq_u32(vreinterpretq_u32_s32(vnegq_s32(vreinterpretq_s32_u32(vandq_u32(dest, c(0x0002_0000))))), c(0x00E0_0000));
            let adrp = vorrq_u32(
                vorrq_u32(vandq_u32(w, c(0x9000_001F)), vshlq_n_u32(vandq_u32(dest, c(3)), 29)),
                vorrq_u32(vshlq_n_u32(vandq_u32(dest, c(0x0003_FFFC)), 3), sign),
            );
            let is_bl = vceqq_u32(vshrq_n_u32(w, 26), c(0x25));
            let in_range = vceqzq_u32(vandq_u32(vaddq_u32(src, c(0x0002_0000)), c(0x001C_0000)));
            let is_adrp = vandq_u32(vceqq_u32(vandq_u32(w, c(0x9F00_0000)), c(0x9000_0000)), in_range);
            let out = vbslq_u32(is_bl, bl, vbslq_u32(is_adrp, adrp, w));
            vst1q_u8(p.add(i * 4), vreinterpretq_u8_u32(out));
            pc = vaddq_u32(pc, step);
            i += 4;
        }
        n
    }
}

/// Scalar reference implementation of [`bcj64_at`] (tests).
#[doc(hidden)]
pub fn bcj64_at_reference(buf: &mut [u8], phase: usize, base: u32, encode: bool) {
    let start = phase.min(buf.len());
    let (words, _tail) = buf[start..].as_chunks_mut::<4>();
    for (i, w) in words.iter_mut().enumerate() {
        *w = bcj64_word(u32::from_le_bytes(*w), base.wrapping_add((i as u32).wrapping_mul(4)), encode).to_le_bytes();
    }
}

/// Forward ARM64 BCJ filter (position-independent), in place.
pub fn bcj64_encode(buf: &mut [u8], phase: u8) {
    bcj64_at(buf, phase as usize, 0, true)
}

/// Inverse of [`bcj64_encode`], in place.
pub fn bcj64_decode(buf: &mut [u8], phase: u8) {
    bcj64_at(buf, phase as usize, 0, false)
}

/// Words that only real AArch64 code contains at its true 4-byte grid: `ret`, `retab`,
/// `mov x29, sp`, and `stp`/`ldp x29, x30, [sp, #imm]` (any immediate, either indexing form).
/// Exact 22–32-bit patterns cannot be hit by chance data at a wrong alignment, which is what
/// BL/ADRP density alone falls for (symbol tables and fixup chains score high at a shifted grid).
#[inline(always)]
fn is_signature(w: u32) -> bool {
    w == 0xD65F_03C0 || w == 0xD65F_0FFF || w == 0x9100_03FD || (w & 0xFF40_7FFF) == 0xA900_7BFD
}

#[inline(always)]
fn is_branch(w: u32) -> bool {
    (w >> 26) == 0x25 || (w & 0x9F00_0000) == 0x9000_0000
}

/// Result of [`bcj64_probe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeProbe {
    /// Byte offset of the instruction grid (0..=3).
    pub phase: u8,
    /// BL + ADRP density per mille of the sampled words at `phase`. Random bytes ≈ 31‰,
    /// ASCII 0, real AArch64 code 60–150‰.
    pub density: u32,
    /// Number of signature words (prologue/epilogue instructions) seen at `phase`.
    pub signatures: u32,
}

impl CodeProbe {
    /// The verdict used by `codec::compress_smart`: a grid with prologue/epilogue words and
    /// branch density well above random. Any 16+ KB of compiled code satisfies both.
    pub fn is_code(self) -> bool {
        self.signatures >= BCJ64_MIN_SIGNATURES && self.density >= BCJ64_MIN_DENSITY
    }
}

/// Minimum signature words for [`CodeProbe::is_code`] (over ≤ 4096 sampled words).
pub const BCJ64_MIN_SIGNATURES: u32 = 2;
/// Minimum BL+ADRP density (‰) for [`CodeProbe::is_code`]; random data sits at ≈ 31‰.
pub const BCJ64_MIN_DENSITY: u32 = 45;

/// Cheap AArch64 code detector over up to 4096 sampled words at each of the four grid
/// phases. The phase with the most signature words wins (ties broken by branch density), so
/// a shifted grid that merely *looks* branch-dense on non-code data is never chosen.
pub fn bcj64_probe(data: &[u8]) -> CodeProbe {
    let mut best = CodeProbe { phase: 0, density: 0, signatures: 0 };
    if data.len() < 64 {
        return best;
    }
    let words_total = (data.len() - 3) / 4;
    // Odd word stride so periodic data (tables, synthetic tests) cannot alias with the sample.
    let step = 4 * (words_total.div_ceil(4096) | 1);
    for phase in 0..4usize {
        let (mut n, mut branches, mut sigs) = (0u32, 0u32, 0u32);
        let mut i = phase;
        while i + 4 <= data.len() {
            let w = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
            branches += is_branch(w) as u32;
            sigs += is_signature(w) as u32;
            n += 1;
            i += step;
        }
        let density = if n == 0 { 0 } else { branches * 1000 / n };
        if (sigs, density) > (best.signatures, best.density) {
            best = CodeProbe { phase: phase as u8, density, signatures: sigs };
        }
    }
    best
}

/// Transposes `src` (elements of `stride` bytes) into `dst` as `stride` byte planes:
/// plane `p` is every byte at index ≡ p (mod stride), in order. Lengths that are not a
/// multiple of `stride` need no special case — the first `len % stride` planes are simply one
/// byte longer.
pub fn planes_split(src: &[u8], stride: usize, dst: &mut [u8]) {
    assert_eq!(src.len(), dst.len());
    assert!(stride >= 2);
    let n = src.len();
    match stride {
        2 => {
            let (whole, tail) = src.as_chunks::<2>();
            let m = whole.len();
            let (d0, d1) = dst.split_at_mut(m + tail.len());
            // Fixed-size element loops: LLVM emits NEON ld2/st1 for these.
            for ((e, a), b) in whole.iter().zip(d0.iter_mut()).zip(d1.iter_mut()) {
                *a = e[0];
                *b = e[1];
            }
            if let [t] = tail {
                d0[m] = *t;
            }
        }
        4 => {
            let (whole, tail) = src.as_chunks::<4>();
            let m = whole.len();
            let r = tail.len();
            let l0 = m + (r > 0) as usize;
            let l1 = m + (r > 1) as usize;
            let l2 = m + (r > 2) as usize;
            let (d0, rest) = dst.split_at_mut(l0);
            let (d1, rest) = rest.split_at_mut(l1);
            let (d2, d3) = rest.split_at_mut(l2);
            for (i, e) in whole.iter().enumerate() {
                d0[i] = e[0];
                d1[i] = e[1];
                d2[i] = e[2];
                d3[i] = e[3];
            }
            for (k, t) in tail.iter().enumerate() {
                [&mut *d0, &mut *d1, &mut *d2][k][m] = *t;
            }
        }
        _ => {
            let mut out = 0;
            for p in 0..stride.min(n) {
                let cnt = (n - p).div_ceil(stride);
                for (j, d) in dst[out..out + cnt].iter_mut().enumerate() {
                    *d = src[p + j * stride];
                }
                out += cnt;
            }
        }
    }
}

/// Inverse of [`planes_split`].
pub fn planes_join(src: &[u8], stride: usize, dst: &mut [u8]) {
    assert_eq!(src.len(), dst.len());
    assert!(stride >= 2);
    let n = src.len();
    match stride {
        2 => {
            let m = n / 2;
            let (s0, s1) = src.split_at(n - m);
            let (whole, tail) = dst.as_chunks_mut::<2>();
            for ((e, a), b) in whole.iter_mut().zip(s0.iter()).zip(s1.iter()) {
                *e = [*a, *b];
            }
            if let [t] = tail {
                *t = s0[m];
            }
        }
        4 => {
            let m = n / 4;
            let r = n % 4;
            let (s0, rest) = src.split_at(m + (r > 0) as usize);
            let (s1, rest) = rest.split_at(m + (r > 1) as usize);
            let (s2, s3) = rest.split_at(m + (r > 2) as usize);
            let (whole, tail) = dst.as_chunks_mut::<4>();
            let (s0w, s1w, s2w, s3w) = (&s0[..m], &s1[..m], &s2[..m], &s3[..m]);
            for (i, e) in whole.iter_mut().enumerate() {
                *e = [s0w[i], s1w[i], s2w[i], s3w[i]];
            }
            for (k, t) in tail.iter_mut().enumerate() {
                *t = [s0, s1, s2][k][m];
            }
        }
        _ => {
            let mut inp = 0;
            for p in 0..stride.min(n) {
                let cnt = (n - p).div_ceil(stride);
                for (j, s) in src[inp..inp + cnt].iter().enumerate() {
                    dst[p + j * stride] = *s;
                }
                inp += cnt;
            }
        }
    }
}

/// Rotates every whole `stride`-byte little-endian element of `buf[phase..]` left (or right)
/// by `rot` bits, in place. Leading `phase` bytes and a trailing partial element are left
/// as is, so the operation is a bijection on any buffer.
pub fn rotate_elems(buf: &mut [u8], stride: usize, phase: usize, rot: u32, left: bool) {
    let start = phase.min(buf.len());
    let rot = if left { rot } else { rot.wrapping_neg() };
    match stride {
        2 => {
            let r = rot & 15;
            for e in buf[start..].as_chunks_mut::<2>().0 {
                *e = u16::from_le_bytes(*e).rotate_left(r).to_le_bytes();
            }
        }
        4 => {
            let r = rot & 31;
            for e in buf[start..].as_chunks_mut::<4>().0 {
                *e = u32::from_le_bytes(*e).rotate_left(r).to_le_bytes();
            }
        }
        _ => panic!("rotate_elems: stride {stride}"),
    }
}

/// Element grid offset of a little-endian float tensor sample: the plane with the lowest
/// entropy holds the most significant (sign+exponent) byte, i.e. element byte `stride−1`.
pub fn planes_phase(sample: &[u8], stride: usize) -> u8 {
    let mut hists = vec![[0u32; 256]; stride];
    for (i, &b) in sample.iter().enumerate() {
        hists[i % stride][b as usize] += 1;
    }
    let q = (0..stride).min_by(|&a, &b| hist_entropy(&hists[a]).total_cmp(&hist_entropy(&hists[b]))).unwrap_or(0);
    ((q + 1) % stride) as u8
}

/// Rotation in `0..8` minimising the mean per-plane entropy of `sample` (rotations by `r`
/// and `r + 8` give the same planes in a different order, so eight candidates cover all).
pub fn planes_best_rotation(sample: &[u8], stride: usize, phase: usize) -> (u8, f64) {
    let body = &sample[phase.min(sample.len())..];
    let body = &body[..body.len() / stride * stride];
    let mut best = (0u8, f64::INFINITY);
    if body.is_empty() {
        return (0, 0.0);
    }
    for r in 0..8u32 {
        let mut hists = vec![[0u32; 256]; stride];
        match stride {
            2 => for e in body.as_chunks::<2>().0 {
                let v = u16::from_le_bytes(*e).rotate_left(r).to_le_bytes();
                hists[0][v[0] as usize] += 1;
                hists[1][v[1] as usize] += 1;
            },
            4 => for e in body.as_chunks::<4>().0 {
                let v = u32::from_le_bytes(*e).rotate_left(r).to_le_bytes();
                for k in 0..4 {
                    hists[k][v[k] as usize] += 1;
                }
            },
            _ => return (0, 0.0),
        }
        let h = hists.iter().map(hist_entropy).sum::<f64>() / stride as f64;
        if h < best.1 - 1e-9 {
            best = (r as u8, h);
        }
    }
    best
}

/// Shannon entropy (bits/byte) of a histogram with Miller–Madow bias correction: the plug-in
/// estimate is low by ≈ (K−1)/(2N ln 2) on N samples with K distinct values, which would
/// otherwise favour splitting a 4 KB sample into many small planes.
fn hist_entropy(h: &[u32; 256]) -> f64 {
    let n: u32 = h.iter().sum();
    if n == 0 {
        return 0.0;
    }
    let nf = n as f64;
    let k = h.iter().filter(|&&c| c > 0).count() as f64;
    let plug: f64 = h.iter().filter(|&&c| c > 0).map(|&c| { let p = c as f64 / nf; -p * p.log2() }).sum();
    (plug + (k - 1.0) / (2.0 * nf * std::f64::consts::LN_2)).min(8.0)
}

/// Bias-corrected Shannon entropy (bits/byte) of a byte slice.
pub fn entropy(data: &[u8]) -> f64 {
    let mut hist = [0u32; 256];
    for &b in data {
        hist[b as usize] += 1;
    }
    hist_entropy(&hist)
}

/// Entropy prefilter for the byte-plane transform on a sample: mean per-plane entropy at
/// `stride`, i.e. what an order-0 coder with one table per plane would pay after the split.
/// Compared with [`entropy`] by the caller; float tensors have almost no LZ matches, so the
/// gap predicts the zstd gain well.
pub fn planes_entropy(sample: &[u8], stride: usize) -> f64 {
    let mut hists = vec![[0u32; 256]; stride];
    for (i, &b) in sample.iter().enumerate() {
        hists[i % stride][b as usize] += 1;
    }
    let total: f64 = hists.iter().map(|h| hist_entropy(h) * h.iter().sum::<u32>() as f64).sum();
    total / sample.len().max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xorshift(n: usize, mut s: u64) -> Vec<u8> {
        (0..n).map(|_| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s as u8 }).collect()
    }

    #[test]
    fn bcj64_is_a_bijection_for_any_input() {
        for (len, seed) in [(0, 1), (1, 2), (3, 3), (4, 4), (5, 5), (7, 6), (64, 7), (65_537, 8), (262_144, 9)] {
            let orig = xorshift(len, seed);
            for phase in 0..4u8 {
                let mut buf = orig.clone();
                bcj64_encode(&mut buf, phase);
                bcj64_decode(&mut buf, phase);
                assert_eq!(buf, orig, "len {len} phase {phase}");
            }
        }
        // Every 32-bit word pattern class: exhaustive over the top byte × a few immediates.
        let mut words = Vec::new();
        for top in 0..=255u8 {
            for imm in [0u32, 1, 0x1FFFF, 0x20000, 0x3FFFF, 0xFFFFF, 0x1FFFFF, 0xFFFFFF, 0x3FFFFFF] {
                words.extend_from_slice(&(((top as u32) << 24) | (imm & 0x00FF_FFFF)).to_le_bytes());
                words.extend_from_slice(&(((top as u32) << 24) | (imm.rotate_left(29) & 0x00FF_FFFF)).to_le_bytes());
            }
        }
        for base in [0u32, 4, 4096, 0x1234_5678, u32::MAX - 8] {
            let mut buf = words.clone();
            bcj64_at(&mut buf, 0, base, true);
            bcj64_at(&mut buf, 0, base, false);
            assert_eq!(buf, words, "base {base}");
        }
    }

    #[test]
    fn bcj64_branchless_matches_reference() {
        let mut words = xorshift(1 << 20, 77);
        // Densify BL/ADRP words, including ADRP immediates at the ±512 MiB range edges.
        for (i, w) in words.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let r = u32::from_le_bytes(*w);
            *w = match i % 5 {
                0 => (0x9400_0000 | (r & 0x03FF_FFFF)).to_le_bytes(),
                1 => (r & !0x6F00_0000 | 0x9000_0000).to_le_bytes(),
                2 => (0x9000_0000 | (((0x1_0000 + (i as u32 % 0x4_0000)) & 0x7FFFF) << 5)).to_le_bytes(),
                _ => *w,
            };
        }
        for base in [0u32, 4, 0x0FFF, 0x1000, 0xFFFF_F000, 0x1234_5678] {
            for encode in [true, false] {
                for phase in 0..4 {
                    let mut a = words.clone();
                    let mut b = words.clone();
                    bcj64_at(&mut a, phase, base, encode);
                    bcj64_at_reference(&mut b, phase, base, encode);
                    assert!(a == b, "base {base:#x} encode {encode} phase {phase}");
                }
            }
        }
    }

    #[test]
    fn bcj64_rewrites_calls_to_absolute() {
        // Two BLs at different positions calling the same target become the same word.
        let target = 0x4000u32;
        let mut buf = vec![0u8; 0x100];
        for pc in [0x10u32, 0x80] {
            let imm = ((target.wrapping_sub(pc)) >> 2) & 0x03FF_FFFF;
            buf[pc as usize..pc as usize + 4].copy_from_slice(&(0x9400_0000 | imm).to_le_bytes());
        }
        let orig = buf.clone();
        bcj64_encode(&mut buf, 0);
        assert_eq!(buf[0x10..0x14], buf[0x80..0x84]);
        assert_ne!(buf, orig);
        bcj64_decode(&mut buf, 0);
        assert_eq!(buf, orig);
    }

    #[test]
    fn probe_scores() {
        let text = bcj64_probe(b"hello world, plain ascii text that is certainly not code ".repeat(200).as_slice());
        assert_eq!((text.density, text.signatures), (0, 0));
        let noise = bcj64_probe(&xorshift(1 << 16, 42));
        assert!((15..50).contains(&noise.density) && noise.signatures == 0 && !noise.is_code(), "noise: {noise:?}");
        let mut code = vec![0u8; 1 << 16];
        for (i, w) in code.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *w = match i % 32 { 0 => 0x9400_0010u32, 1 => 0x9000_0001, 2 => 0xD65F_03C0, 3 => 0xA9BF_7BFD, _ => 0xF900_0000 }.to_le_bytes();
        }
        let p = bcj64_probe(&code);
        assert!(p.is_code() && p.phase == 0 && p.density >= 60, "code: {p:?}");
        // Misaligned code is found at its phase.
        let mut shifted = vec![0xAAu8; 3];
        shifted.extend_from_slice(&code);
        let p = bcj64_probe(&shifted);
        assert!(p.is_code() && p.phase == 3, "shifted: {p:?}");
        // Branch-dense words at a wrong grid without prologues are not code.
        let mut fake = vec![0u8; 1 << 16];
        for (i, w) in fake.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *w = if i % 4 == 0 { 0x9400_0010u32 } else { 0x9000_0001 }.to_le_bytes();
        }
        let p = bcj64_probe(&fake);
        assert!(!p.is_code() && p.density > 400, "fake: {p:?}");
    }

    #[test]
    fn planes_roundtrip_all_lengths() {
        for stride in [2usize, 3, 4, 8] {
            for len in [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 1023, 4096, 65_537] {
                let orig = xorshift(len, len as u64 + stride as u64);
                let mut split = vec![0u8; len];
                let mut back = vec![0u8; len];
                planes_split(&orig, stride, &mut split);
                planes_join(&split, stride, &mut back);
                assert_eq!(back, orig, "stride {stride} len {len}");
                if len >= 2 * stride {
                    assert_ne!(split, orig);
                }
            }
        }
        let zeros = vec![0u8; 1000];
        let mut out = vec![1u8; 1000];
        planes_split(&zeros, 2, &mut out);
        assert_eq!(out, zeros);
    }

    fn planes_reference(src: &[u8], stride: usize) -> Vec<u8> {
        (0..stride).flat_map(|p| src.iter().skip(p).step_by(stride).copied()).collect()
    }

    #[test]
    fn planes_match_reference() {
        for stride in [2usize, 3, 4, 5] {
            for len in 0..70usize {
                let src = xorshift(len, 99 + len as u64);
                let mut dst = vec![0u8; len];
                planes_split(&src, stride, &mut dst);
                assert_eq!(dst, planes_reference(&src, stride), "stride {stride} len {len}");
            }
        }
    }

    #[test]
    fn rotation_is_a_bijection_and_finds_the_exponent() {
        for stride in [2usize, 4] {
            for len in [0usize, 1, 3, 4, 5, 9, 1001] {
                let orig = xorshift(len, len as u64 + 5);
                for phase in 0..stride {
                    for rot in 0..8 {
                        let mut b = orig.clone();
                        rotate_elems(&mut b, stride, phase, rot, true);
                        rotate_elems(&mut b, stride, phase, rot, false);
                        assert_eq!(b, orig, "stride {stride} len {len} phase {phase} rot {rot}");
                    }
                }
            }
        }
        // bf16 of Gaussian weights (σ ≈ 0.02; bf16 = top 16 bits of the f32 pattern), starting
        // mid-element: magnitude correlates the exponent with the top mantissa bits, which is
        // what a rotation regroups.
        let u = xorshift(1 << 18, 3);
        let mut bf16 = vec![0x55u8];
        for q in u.as_chunks::<4>().0 {
            let g = (q.iter().map(|&b| b as f32).sum::<f32>() / 1020.0 - 0.5) * 0.08;
            bf16.extend_from_slice(&((g.to_bits() >> 16) as u16).to_le_bytes());
        }
        let sample = &bf16[..4096];
        assert_eq!(planes_phase(sample, 2), 1);
        let (rot, h) = planes_best_rotation(sample, 2, 1);
        let h0 = planes_entropy(&sample[1..4095], 2);
        // The selector is a minimum over rotations incl. 0 (real bf16 gain is measured in the
        // corpus benchmark: ≈ −5 % on Qwen3-TTS weights).
        assert!(rot < 8 && h <= h0 + 1e-6, "rot {rot} h {h} h0 {h0}");
    }

    #[test]
    fn planes_layout() {
        let src = [0u8, 1, 2, 3, 4, 5, 6];
        let mut dst = [0u8; 7];
        planes_split(&src, 2, &mut dst);
        assert_eq!(dst, [0, 2, 4, 6, 1, 3, 5]);
        planes_split(&src, 4, &mut dst);
        assert_eq!(dst, [0, 4, 1, 5, 2, 6, 3]);
    }
}

// ---- nucleotide text (FASTA / GenBank sequence lines) ------------------------------------------------
//
// DNA text is a 4-letter alphabet with case used as a repeat mask and a fixed line width. Generic
// LZ codecs spend ~2.2 bits per base; packing 4 bases per byte first gets zstd to ~1.9 bits and
// lets it see repeats at 4× the distance. Streams (all reversible for ANY input, the probe only
// decides whether it pays): 2-bit bases (A C G T, case-folded) │ case runs (varint, alternating,
// starting with upper) │ exceptions (varint gap in bases, raw byte) for every non-ACGT byte —
// newlines every 80 bases and N runs become near-constant tuples that zstd folds away.
//
// Stream layout (frozen: records written by every earlier version decode with this code):
//   0xD7 │ varint total │ varint nbases │ varint case_len │ varint exc_len │ case runs │ exceptions │
//   bases (4 per byte, first base in the top 2 bits, last byte left-aligned)
//
// Speed (M4 Max P-core, synthetic 60-column soft-masked FASTA with N runs): the byte-at-a-time
// original ran at ~175 MB/s encode; the SWAR version below classifies and packs 8 bytes per step
// (a line of same-case bases never leaves the fast path) — see `nuc_*` in docs/BENCHMARKS.md
// and NOTES.md for the measured numbers. Codes: A=0 C=1 G=2 T=3 = ((b >> 1) & 3) ^ ((b >> 2) & 1),
// identical for both cases, so the case bit (0x20) is the only difference between A and a.

const NUC_MAGIC: u8 = 0xD7;
const LANES: u64 = 0x0101_0101_0101_0101;
const CASE_BITS: u64 = 0x2020_2020_2020_2020;
const HIGH_BITS: u64 = 0x8080_8080_8080_8080;

#[inline]
fn is_base(b: u8) -> bool {
    matches!(b | 0x20, b'a' | b'c' | b'g' | b't')
}

#[inline(always)]
fn base_code(b: u8) -> u8 {
    ((b >> 1) & 3) ^ ((b >> 2) & 1)
}

/// 0x80 in every byte of `x` that is zero, 0 elsewhere (exact: no false positives, no carries
/// between bytes because `(y & 0x7F) + 0x7F <= 0xFE`).
#[inline(always)]
fn zero_bytes(x: u64) -> u64 {
    !((((x & 0x7F7F_7F7F_7F7F_7F7F).wrapping_add(0x7F7F_7F7F_7F7F_7F7F)) | x) | 0x7F7F_7F7F_7F7F_7F7F)
}

/// 0x80 in every byte of the little-endian word `w` that is one of ACGTacgt.
#[inline(always)]
fn base_bytes(w: u64) -> u64 {
    let f = w | CASE_BITS;
    zero_bytes(f ^ (LANES * b'a' as u64)) | zero_bytes(f ^ (LANES * b'c' as u64)) | zero_bytes(f ^ (LANES * b'g' as u64)) | zero_bytes(f ^ (LANES * b't' as u64))
}

/// Packs the 2-bit codes of 8 bases (little-endian word, byte k = base k) into 16 bits, first base
/// in the top two bits. Per 32-bit half the multiply moves code k to bit 30 − 2k; every cross term
/// lands either above bit 31 or (summed) below bit 24, so bits 24..32 are exactly the packed byte.
#[inline(always)]
fn pack8(w: u64) -> u64 {
    const M: u32 = (1 << 30) | (1 << 20) | (1 << 10) | 1;
    let c = ((w >> 1) & (LANES * 3)) ^ ((w >> 2) & LANES);
    let lo = (c as u32).wrapping_mul(M) >> 24;
    let hi = ((c >> 32) as u32).wrapping_mul(M) >> 24;
    ((lo << 8) | hi) as u64
}

fn put_varint(v: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 { v.push((x as u8) | 0x80); x >>= 7; }
    v.push(x as u8);
}
fn get_varint(s: &[u8], pos: &mut usize) -> Option<u64> {
    let (mut x, mut shift) = (0u64, 0u32);
    loop {
        let b = *s.get(*pos)?; *pos += 1;
        x |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 { return Some(x); }
        shift += 7;
        if shift > 63 { return None; }
    }
}

/// Fraction of ACGT/acgt bytes in a sparse sample — cheap gate before trying the transform.
pub fn nuc_probe(data: &[u8]) -> f64 {
    nuc_probe_n(data).0
}

/// `(bases, bases + N/n)` fractions of a sparse sample. Assembly gaps are N runs: a chunk that
/// straddles one has < 90 % bases but still packs far better than plain zstd, whose Huffman-only
/// coding of the DNA part runs at ~450 MB/s per thread (see [`nuc_gate`]).
pub fn nuc_probe_n(data: &[u8]) -> (f64, f64) {
    let step = (data.len() / 8192).max(1);
    let (mut n, mut hit, mut gap) = (0u32, 0u32, 0u32);
    for &b in data.iter().step_by(step) {
        n += 1;
        hit += is_base(b) as u32;
        gap += (b | 0x20 == b'n') as u32;
    }
    if n == 0 { (0.0, 0.0) } else { (hit as f64 / n as f64, (hit + gap) as f64 / n as f64) }
}

/// Whether [`compress_smart`](crate::codec::compress_smart) tries the nucleotide transform:
/// ≥ 90 % bases, or ≥ 90 % bases + N with at least half bases (a chunk that is mostly one N run
/// is left to plain zstd, which folds the run at GB/s).
pub fn nuc_gate(data: &[u8]) -> bool {
    let (b, bn) = nuc_probe_n(data);
    b >= 0.9 || (b >= 0.5 && bn >= 0.9)
}

/// Encoder state: 2-bit bases go through a bit accumulator that is flushed 32 bits at a time
/// (at most 30 + 16 bits are pending, so a u64 never overflows).
struct NucEnc {
    bases: Vec<u8>,
    bw: usize,
    acc: u64,
    nbits: u32,
    case_runs: Vec<u8>,
    exc: Vec<u8>,
    upper: bool,
    run: u64,
    gap: u64,
    nbases: u64,
}

impl NucEnc {
    #[inline(always)]
    fn push_bits(&mut self, v: u64, bits: u32) {
        self.acc = (self.acc << bits) | v;
        self.nbits += bits;
        if self.nbits >= 32 {
            self.nbits -= 32;
            self.bases[self.bw..self.bw + 4].copy_from_slice(&((self.acc >> self.nbits) as u32).to_be_bytes());
            self.bw += 4;
        }
    }

    #[inline(always)]
    fn set_case(&mut self, up: bool) {
        if up != self.upper {
            put_varint(&mut self.case_runs, self.run);
            self.run = 0;
            self.upper = up;
        }
    }

    /// `k` bases of one case whose 2-bit codes are the low `2k` bits of `codes`.
    #[inline(always)]
    fn bases_run(&mut self, up: bool, codes: u64, k: usize) {
        self.set_case(up);
        self.run += k as u64;
        self.gap += k as u64;
        self.nbases += k as u64;
        self.push_bits(codes, 2 * k as u32);
    }

    #[inline(always)]
    fn exception(&mut self, b: u8) {
        put_varint(&mut self.exc, self.gap);
        self.exc.push(b);
        self.gap = 0;
    }

    #[inline]
    fn byte(&mut self, b: u8) {
        if is_base(b) {
            self.set_case(b & 0x20 == 0);
            self.run += 1;
            self.gap += 1;
            self.nbases += 1;
            self.push_bits(base_code(b) as u64, 2);
        } else {
            self.exception(b);
        }
    }
}

/// Encodes `data` into the nucleotide stream layout (uncompressed; caller applies zstd).
/// Bit-exact with the original byte-at-a-time encoder (kept as the reference in tests/nuc.rs).
pub fn nuc_encode(data: &[u8]) -> Vec<u8> {
    let n = data.len();
    let mut e = NucEnc {
        bases: vec![0u8; n / 4 + 8],
        bw: 0,
        acc: 0,
        nbits: 0,
        case_runs: Vec::new(),
        exc: Vec::new(),
        upper: true,
        run: 0,
        gap: 0,
        nbases: 0,
    };
    let (words, tail) = data.as_chunks::<8>();
    for w8 in words {
        let w = u64::from_le_bytes(*w8);
        let case = w & CASE_BITS;
        if base_bytes(w) == HIGH_BITS && (case == 0 || case == CASE_BITS) {
            // 8 same-case bases: one case check, one 16-bit append.
            e.bases_run(case == 0, pack8(w), 8);
        } else {
            // Mixed word, typically a line end or the edge of an N run: if its bases share one
            // case, emit them as packed runs between the exceptions instead of byte by byte.
            let vb = base_bytes(w);
            let lanes = (vb >> 2) & CASE_BITS;
            let case = w & lanes;
            if vb != 0 && (case == 0 || case == lanes) {
                let packed = pack8(w);
                let up = case == 0;
                let mut s = 0usize;
                let mut exc = !vb & HIGH_BITS;
                while exc != 0 {
                    let j = (exc.trailing_zeros() / 8) as usize;
                    if j > s {
                        e.bases_run(up, (packed >> (16 - 2 * j)) & ((1 << (2 * (j - s))) - 1), j - s);
                    }
                    e.exception(w8[j]);
                    s = j + 1;
                    exc &= exc - 1;
                }
                if s < 8 {
                    e.bases_run(up, packed & ((1 << (2 * (8 - s))) - 1), 8 - s);
                }
            } else if vb == 0 {
                // 8 exceptions (inside an N run): the first carries the base gap, the rest 0.
                e.exception(w8[0]);
                e.exc.extend_from_slice(&[0, w8[1], 0, w8[2], 0, w8[3], 0, w8[4], 0, w8[5], 0, w8[6], 0, w8[7]]);
            } else {
                for &b in w8 {
                    e.byte(b);
                }
            }
        }
    }
    for &b in tail {
        e.byte(b);
    }
    while e.nbits >= 8 {
        e.nbits -= 8;
        e.bases[e.bw] = (e.acc >> e.nbits) as u8;
        e.bw += 1;
    }
    if e.nbits > 0 {
        e.bases[e.bw] = (e.acc << (8 - e.nbits)) as u8;
        e.bw += 1;
    }
    put_varint(&mut e.case_runs, e.run);
    debug_assert_eq!(e.bw as u64, e.nbases.div_ceil(4));
    let mut out = Vec::with_capacity(32 + e.bw + e.case_runs.len() + e.exc.len());
    out.push(NUC_MAGIC);
    put_varint(&mut out, n as u64);
    put_varint(&mut out, e.nbases);
    put_varint(&mut out, e.case_runs.len() as u64);
    put_varint(&mut out, e.exc.len() as u64);
    out.extend_from_slice(&e.case_runs);
    out.extend_from_slice(&e.exc);
    out.extend_from_slice(&e.bases[..e.bw]);
    out
}

/// Packed byte → its 4 upper-case bases as a little-endian u32 (first base = top bits = byte 0).
const NUC_EXPAND: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut x = 0;
    while x < 256 {
        let l = *b"ACGT";
        t[x] = u32::from_le_bytes([l[(x >> 6) & 3], l[(x >> 4) & 3], l[(x >> 2) & 3], l[x & 3]]);
        x += 1;
    }
    t
};

/// Writes bases `bi .. bi + dst.len()` of the packed stream as ASCII (lower case: | 0x20).
#[inline]
fn nuc_expand(bases: &[u8], mut bi: usize, dst: &mut [u8], lower: bool) {
    let mask = if lower { 0x20u8 } else { 0 };
    let mask64 = if lower { CASE_BITS } else { 0 };
    let up = *b"ACGT";
    let mut o = 0;
    let n = dst.len();
    while o < n && bi % 4 != 0 {
        dst[o] = up[((bases[bi / 4] >> (2 * (3 - bi % 4))) & 3) as usize] | mask;
        o += 1;
        bi += 1;
    }
    while n - o >= 8 {
        let q = bi / 4;
        let v = (NUC_EXPAND[bases[q] as usize] as u64 | (NUC_EXPAND[bases[q + 1] as usize] as u64) << 32) | mask64;
        dst[o..o + 8].copy_from_slice(&v.to_le_bytes());
        o += 8;
        bi += 8;
    }
    while o < n {
        dst[o] = up[((bases[bi / 4] >> (2 * (3 - bi % 4))) & 3) as usize] | mask;
        o += 1;
        bi += 1;
    }
}

/// Inverse of [`nuc_encode`]; `out` must be exactly the original length. Accepts every stream the
/// encoder (any version) produced; malformed input fails with an error, never a panic.
pub fn nuc_decode(s: &[u8], out: &mut [u8]) -> anyhow::Result<()> {
    use anyhow::{anyhow, ensure};
    ensure!(s.first() == Some(&NUC_MAGIC), "bad nucleotide stream magic");
    let mut pos = 1usize;
    let mut field = || get_varint(s, &mut pos).ok_or_else(|| anyhow!("truncated"));
    let (total, nbases, cr_len, exc_len) = (field()?, field()?, field()?, field()?);
    ensure!(total == out.len() as u64, "nucleotide length mismatch");
    ensure!(nbases <= total && cr_len <= s.len() as u64 && exc_len <= s.len() as u64, "bad nucleotide stream header");
    let (nbases, cr_len, exc_len) = (nbases as usize, cr_len as usize, exc_len as usize);
    ensure!(pos + cr_len + exc_len <= s.len(), "truncated nucleotide streams");
    let case_runs = &s[pos..pos + cr_len];
    let exc = &s[pos + cr_len..pos + cr_len + exc_len];
    let bases = &s[pos + cr_len + exc_len..];
    ensure!(bases.len() == nbases.div_ceil(4), "bases stream length");
    // Emits `count` bases in case-run pieces. A zero-length run just flips the case (the encoder
    // writes one when the data starts lower-case).
    struct Dec<'a> { case_runs: &'a [u8], bases: &'a [u8], nbases: usize, cpos: usize, upper: bool, run: u64, bi: usize, o: usize }
    impl Dec<'_> {
        fn emit(&mut self, mut count: usize, out: &mut [u8]) -> anyhow::Result<()> {
            ensure!(count <= self.nbases - self.bi && count <= out.len() - self.o, "base overflow");
            while count > 0 {
                while self.run == 0 {
                    self.run = get_varint(self.case_runs, &mut self.cpos).ok_or_else(|| anyhow!("case runs exhausted"))?;
                    self.upper = !self.upper;
                }
                let k = self.run.min(count as u64) as usize;
                nuc_expand(self.bases, self.bi, &mut out[self.o..self.o + k], !self.upper);
                self.bi += k;
                self.o += k;
                self.run -= k as u64;
                count -= k;
            }
            Ok(())
        }
    }
    let mut d = Dec { case_runs, bases, nbases, cpos: 0, upper: false, run: 0, bi: 0, o: 0 }; // first run flips to upper
    let mut epos = 0usize;
    while epos < exc.len() {
        let gap = get_varint(exc, &mut epos).ok_or_else(|| anyhow!("truncated exceptions"))?;
        ensure!(gap <= nbases as u64, "base overflow");
        d.emit(gap as usize, out)?;
        ensure!(epos < exc.len() && d.o < out.len(), "exception overflow");
        out[d.o] = exc[epos];
        d.o += 1;
        epos += 1;
        // Adjacent exceptions (N runs, CR LF) are (0, byte) pairs: copy them in a tight loop.
        while epos + 1 < exc.len() && exc[epos] == 0 && d.o < out.len() {
            out[d.o] = exc[epos + 1];
            d.o += 1;
            epos += 2;
        }
    }
    d.emit(nbases - d.bi, out)?;
    ensure!(d.o == out.len(), "decoded {} bytes, expected {}", d.o, out.len());
    Ok(())
}
