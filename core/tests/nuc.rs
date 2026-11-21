use kraken_core::codec::{compress_smart, decompress, Codec, Hint};
use kraken_core::transform::{nuc_decode, nuc_encode};

fn roundtrip(data: &[u8]) {
    let enc = nuc_encode(data);
    let mut out = vec![0u8; data.len()];
    nuc_decode(&enc, &mut out).unwrap();
    assert!(out == data, "nuc roundtrip failed for {} bytes", data.len());
    let (codec, packed) = compress_smart(Codec::Zstd(3), data, None, Hint::Auto);
    let mut out2 = vec![0u8; data.len()];
    decompress(codec, &packed, &mut out2).unwrap();
    assert!(out2 == data, "codec {:?} roundtrip failed", codec);
}

#[test]
fn nucleotide_roundtrips_and_is_chosen_for_fasta() {
    let mut s = 0x2545F4914F6CDD1Du64;
    let mut fasta = b">chr1 test\n".to_vec();
    for i in 0..200_000usize {
        s ^= s << 13; s ^= s >> 7; s ^= s << 17;
        let b = b"ACGT"[(s % 4) as usize];
        fasta.push(if (i / 5000) % 2 == 0 { b } else { b.to_ascii_lowercase() });
        if i % 80 == 79 { fasta.push(b'\n'); }
        if i % 30000 == 0 { fasta.extend_from_slice(b"NNNNNNNNNN"); }
    }
    roundtrip(&fasta);
    let (codec, packed) = compress_smart(Codec::Zstd(3), &fasta, None, Hint::Auto);
    assert!(matches!(codec, Codec::Nuc(3)), "FASTA should pick the nucleotide codec, got {codec:?}");
    let (_, plain) = compress_smart(Codec::Zstd(3), &fasta, None, Hint::Plain);
    assert!(packed.len() < plain.len(), "nuc {} vs plain {}", packed.len(), plain.len());
    // every input must round-trip through the transform, whatever it is
    for data in [&b""[..], b"A", b"acgtN\n", b">only header\n", &vec![0u8; 5000][..], &(0..100_000u32).map(|i| (i * 2654435761u32 >> 24) as u8).collect::<Vec<u8>>()[..]] {
        roundtrip(data);
    }
    // non-DNA data never gets the codec
    let text = b"the quick brown fox jumps over the lazy dog ".repeat(2000);
    let (codec, _) = compress_smart(Codec::Zstd(3), &text, None, Hint::Auto);
    assert!(!matches!(codec, Codec::Nuc(_)));
}

// ---- reference implementation: the original byte-at-a-time codec (stream format frozen) --------

mod reference {
    fn nuc_code(b: u8) -> Option<(u8, bool)> {
        match b {
            b'A' => Some((0, true)), b'C' => Some((1, true)), b'G' => Some((2, true)), b'T' => Some((3, true)),
            b'a' => Some((0, false)), b'c' => Some((1, false)), b'g' => Some((2, false)), b't' => Some((3, false)),
            _ => None,
        }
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
    pub fn encode(data: &[u8]) -> Vec<u8> {
        let mut bases: Vec<u8> = Vec::with_capacity(data.len() / 4 + 1);
        let mut case_runs = Vec::new();
        let mut exc = Vec::new();
        let (mut acc, mut nacc, mut nbases) = (0u8, 0u32, 0u64);
        let (mut upper, mut run) = (true, 0u64);
        let mut gap = 0u64;
        for &b in data {
            match nuc_code(b) {
                Some((code, up)) => {
                    if up != upper { put_varint(&mut case_runs, run); run = 0; upper = up; }
                    run += 1;
                    acc = (acc << 2) | code; nacc += 1;
                    if nacc == 4 { bases.push(acc); acc = 0; nacc = 0; }
                    nbases += 1; gap += 1;
                }
                None => { put_varint(&mut exc, gap); exc.push(b); gap = 0; }
            }
        }
        if nacc > 0 { bases.push(acc << (2 * (4 - nacc))); }
        put_varint(&mut case_runs, run);
        let mut out = vec![0xD7];
        put_varint(&mut out, data.len() as u64);
        put_varint(&mut out, nbases);
        put_varint(&mut out, case_runs.len() as u64);
        put_varint(&mut out, exc.len() as u64);
        out.extend_from_slice(&case_runs);
        out.extend_from_slice(&exc);
        out.extend_from_slice(&bases);
        out
    }
    pub fn decode(s: &[u8], len: usize) -> Option<Vec<u8>> {
        let mut out = vec![0u8; len];
        if s.first() != Some(&0xD7) { return None; }
        let mut pos = 1;
        let total = get_varint(s, &mut pos)? as usize;
        let nbases = get_varint(s, &mut pos)? as usize;
        let cr_len = get_varint(s, &mut pos)? as usize;
        let exc_len = get_varint(s, &mut pos)? as usize;
        if total != len || pos + cr_len + exc_len > s.len() { return None; }
        let (cr, exc, bases) = (&s[pos..pos + cr_len], &s[pos + cr_len..pos + cr_len + exc_len], &s[pos + cr_len + exc_len..]);
        if bases.len() != nbases.div_ceil(4) { return None; }
        // (case-run cursor, upper, remaining run, base index, output position)
        let mut st = (0usize, false, 0u64, 0usize, 0usize);
        let emit = |count: usize, out: &mut Vec<u8>, st: &mut (usize, bool, u64, usize, usize)| -> Option<()> {
            for _ in 0..count {
                while st.2 == 0 { st.2 = get_varint(cr, &mut st.0)?; st.1 = !st.1; }
                if st.3 >= nbases || st.4 >= out.len() { return None; }
                let code = (bases[st.3 / 4] >> (2 * (3 - st.3 % 4))) & 3;
                out[st.4] = if st.1 { b"ACGT"[code as usize] } else { b"acgt"[code as usize] };
                st.3 += 1; st.4 += 1; st.2 -= 1;
            }
            Some(())
        };
        let mut epos = 0;
        while epos < exc.len() {
            let gap = get_varint(exc, &mut epos)? as usize;
            emit(gap, &mut out, &mut st)?;
            if epos >= exc.len() || st.4 >= out.len() { return None; }
            out[st.4] = exc[epos]; st.4 += 1; epos += 1;
        }
        emit(nbases - st.3, &mut out, &mut st)?;
        (st.4 == len).then_some(out)
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
    fn below(&mut self, n: u64) -> u64 { self.next() % n.max(1) }
}

/// Sequence-like bytes: same-case base runs, soft-masked lower-case runs, N runs, IUPAC codes,
/// LF / CR LF line ends at a random width, headers and arbitrary binary bytes, all mixed.
fn dna_like(r: &mut Rng, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len + 64);
    let width = [60u64, 61, 70, 80, 1, 7][r.below(6) as usize];
    let crlf = r.below(4) == 0;
    let mut col = 0;
    let mut lower = false;
    while v.len() < len {
        match r.below(1000) {
            0..=3 => { let k = r.below(3000) as usize + 1; for _ in 0..k { v.push(b'N'); } }
            4..=9 => v.push(b"RYKMSWBDHVNrykmswbdhvn-*"[r.below(24) as usize]),
            10 => v.extend_from_slice(b"\n>chrUn_KI270302v1 some header text\n"),
            11 => v.push(r.next() as u8),
            12..=20 => lower = !lower,
            _ => {
                let b = b"ACGT"[r.below(4) as usize];
                v.push(if lower { b.to_ascii_lowercase() } else { b });
            }
        }
        col += 1;
        if col as u64 >= width { col = 0; if crlf { v.push(b'\r'); } v.push(b'\n'); }
    }
    v.truncate(len);
    v
}

fn check_bit_exact(data: &[u8]) {
    let fast = nuc_encode(data);
    let slow = reference::encode(data);
    assert!(fast == slow, "stream differs from the reference for {} bytes", data.len());
    let mut out = vec![0u8; data.len()];
    nuc_decode(&slow, &mut out).unwrap();
    assert!(out == data, "decode of reference stream differs ({} bytes)", data.len());
    assert!(reference::decode(&fast, data.len()).as_deref() == Some(data), "reference decode of new stream ({} bytes)", data.len());
}

#[test]
fn nuc_fast_codec_is_bit_exact_with_reference() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    // every length 0..300 for alignment / tail handling, then random lengths up to 70 000
    for len in 0..300 {
        check_bit_exact(&dna_like(&mut r, len));
    }
    for _ in 0..400 {
        let len = r.below(70_000) as usize;
        check_bit_exact(&dna_like(&mut r, len));
    }
    // pure cases
    for len in [0usize, 1, 7, 8, 9, 15, 16, 17, 63, 64, 65, 4096, 65_537] {
        let upper: Vec<u8> = (0..len).map(|i| b"ACGT"[(i * 7 + i / 3) % 4]).collect();
        let lower = upper.to_ascii_lowercase();
        let alt: Vec<u8> = upper.iter().enumerate().map(|(i, &b)| if (i / 5) % 2 == 1 { b.to_ascii_lowercase() } else { b }).collect();
        let ns = vec![b'N'; len];
        let noise: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        for d in [&upper, &lower, &alt, &ns, &noise] {
            check_bit_exact(d);
        }
    }
    // every byte value at every position of an 8-byte word inside a base run
    for b in 0..=255u8 {
        for p in 0..24 {
            let mut d: Vec<u8> = (0..24).map(|i| b"acgT"[i % 4]).collect();
            d[p] = b;
            check_bit_exact(&d);
        }
    }
}

#[test]
fn nuc_decode_rejects_malformed_streams_without_panicking() {
    let mut r = Rng(12345);
    for _ in 0..300 {
        let len = r.below(5000) as usize;
        let data = dna_like(&mut r, len);
        let enc = nuc_encode(&data);
        let mut out = vec![0u8; data.len()];
        // truncations
        for cut in [0usize, 1, 2, enc.len() / 2, enc.len().saturating_sub(1)] {
            let _ = nuc_decode(&enc[..cut.min(enc.len())], &mut out);
        }
        // random byte flips: may decode to something else, must not panic
        for _ in 0..8 {
            let mut bad = enc.clone();
            if bad.is_empty() { break; }
            let i = r.below(bad.len() as u64) as usize;
            bad[i] ^= 1 << r.below(8);
            let _ = nuc_decode(&bad, &mut out);
        }
        // wrong output length
        let mut short = vec![0u8; data.len() + 1];
        assert!(nuc_decode(&enc, &mut short).is_err());
    }
}

#[test]
fn nuc_codec_roundtrips_through_compress_smart_at_every_level() {
    let mut r = Rng(777);
    for level in [1i8, 3, 9, 19] {
        for _ in 0..20 {
            let len = 1024 + r.below(200_000) as usize;
            let mut d = dna_like(&mut r, len);
            // mostly bases so that the probe picks the codec
            d.retain(|&b| b != b'N' || r.below(4) == 0);
            let (codec, enc) = compress_smart(Codec::Zstd(level), &d, None, Hint::Auto);
            let mut out = vec![0u8; d.len()];
            decompress(codec, &enc, &mut out).unwrap();
            assert!(out == d, "{codec:?} level {level}");
        }
    }
}

/// Assembly-gap chunks: 50–90 % bases with N runs pass `nuc_gate` (not the 90 % base probe) and
/// must round-trip through the packed codec; a chunk that is mostly one N run stays plain zstd.
#[test]
fn nuc_gate_takes_n_gap_chunks_and_round_trips() {
    use kraken_core::transform::{nuc_gate, nuc_probe};
    let mut r = Rng(4242);
    let mut nuc_chosen = 0;
    for level in [1i8, 3, 9] {
        for case in 0..60 {
            let len = 16_384 + r.below(240_000) as usize;
            let n_share = [0.12f64, 0.25, 0.4][case % 3];
            let mut d = Vec::with_capacity(len + 60_000);
            while d.len() < len {
                if (r.below(1000) as f64) < n_share * 20.0 {
                    let k = r.below(8000) as usize + 1;
                    d.extend(std::iter::repeat_n(if r.below(3) == 0 { b'n' } else { b'N' }, k));
                } else {
                    let line = dna_like(&mut r, 61);
                    d.extend(line.iter().filter(|&&b| b != b'N'));
                }
            }
            d.truncate(len);
            let (codec, enc) = compress_smart(Codec::Zstd(level), &d, None, Hint::Auto);
            let mut out = vec![0u8; d.len()];
            decompress(codec, &enc, &mut out).unwrap();
            assert!(out == d, "{codec:?} level {level}");
            if nuc_gate(&d) && nuc_probe(&d) < 0.9 {
                nuc_chosen += matches!(codec, Codec::Nuc(_)) as u32;
            }
            check_bit_exact(&d);
        }
    }
    assert!(nuc_chosen > 20, "N-gap chunks should pick the nucleotide codec ({nuc_chosen})");
    // one long N run with a little sequence: plain zstd folds it
    let mut d = vec![b'N'; 60_000];
    d.extend_from_slice(&dna_like(&mut r, 4000));
    assert!(!nuc_gate(&d));
    let (codec, enc) = compress_smart(Codec::Zstd(1), &d, None, Hint::Auto);
    let mut out = vec![0u8; d.len()];
    decompress(codec, &enc, &mut out).unwrap();
    assert!(out == d && !matches!(codec, Codec::Nuc(_)), "{codec:?}");
}

/// Exception-heavy chunks right at the gate (half bases, half IUPAC / CR LF / N): the packed
/// stream is larger than the input, which the decode buffer sizing must handle.
#[test]
fn nuc_exception_heavy_streams_decode() {
    let mut r = Rng(99);
    for len in [1024usize, 4096, 65_536, 262_144] {
        for _ in 0..10 {
            let d: Vec<u8> = (0..len).map(|i| if i % 2 == 0 { b"ACGTacgt"[r.below(8) as usize] } else { b"NRYKM\r\n-"[r.below(8) as usize] }).collect();
            for level in [1i8, 19] {
                let (codec, enc) = compress_smart(Codec::Zstd(level), &d, None, Hint::Auto);
                let mut out = vec![0u8; d.len()];
                decompress(codec, &enc, &mut out).unwrap();
                assert!(out == d, "{codec:?}");
            }
            let packed = nuc_encode(&d);
            assert!(packed.len() > d.len(), "exception-heavy input packs larger");
            let z = zstd::bulk::compress(&packed, 1).unwrap();
            let mut out = vec![0u8; d.len()];
            decompress(Codec::Nuc(1), &z, &mut out).unwrap();
            assert!(out == d);
            check_bit_exact(&d);
        }
    }
}
