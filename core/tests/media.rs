//! Media-aware storage: the lossless PCM codec (property tests, container sniffing, sealed /
//! imported / streamed WAV files, idle recompression of audio written before the codec) and
//! JPEG → JPEG XL conversion (bit-exact reads, write materializes, restore, crash, toggling).

use kraken_core::codec::{self, Codec, Hint};
use kraken_core::media::audio::{self, PcmFormat};
use kraken_core::meta::ROOT_INO;
use kraken_core::profile::Profile;
use kraken_core::store::{RecompressPolicy, SealConfig, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kraken-media-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn settings() -> kraken_core::profile::Settings {
    let mut s = Profile::Balanced.settings();
    s.codec = Codec::Zstd(1);
    s.cache_bytes = 64 << 20;
    s.threads = 8;
    s
}

fn seal_now() -> SealConfig {
    SealConfig { seal_after: Duration::ZERO, stream_min_bytes: 16 << 20, stream_lag_bytes: 2 << 20, checkpoint_bytes: 32 << 20, ..SealConfig::realtime() }
}

fn read_all(st: &Store, ino: u64) -> Vec<u8> {
    let size = st.stat(ino).unwrap().size;
    let mut out = vec![0u8; size as usize];
    let mut done = 0;
    while done < out.len() {
        // Odd request sizes: reads of a converted file are served from its reconstruction.
        let want = (out.len() - done).min(100_003);
        let n = st.read_at(ino, done as u64, &mut out[done..done + want]).unwrap();
        assert!(n > 0, "short read at {done}");
        done += n;
    }
    out
}

fn assert_clean(st: &Store) {
    let (problems, _, _, _) = st.fsck().unwrap();
    assert!(problems.is_empty(), "fsck: {problems:?}");
    let (_, _, errors) = st.scrub().unwrap();
    assert!(errors.is_empty(), "scrub: {errors:?}");
}

fn write_file(st: &Store, name: &str, data: &[u8]) -> u64 {
    let (ino, _) = st.create_file(ROOT_INO, name.as_bytes(), 0o644, false).unwrap();
    for (i, piece) in data.chunks(1 << 20).enumerate() {
        st.write_at(ino, (i << 20) as u64, piece).unwrap();
    }
    ino
}

// ------------------------------------------------------------------ PCM signals and containers

/// Interleaved PCM of a "musical" signal: a few partials with slow vibrato plus a little noise
/// (so neither exact repetition nor pure noise), `frames` frames of `fmt`.
fn music(frames: usize, fmt: PcmFormat, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let full = if fmt.bytes == 2 { 32767.0 } else { 8_388_607.0 };
    let mut out = Vec::with_capacity(frames * fmt.frame());
    for i in 0..frames {
        let t = i as f64 / 44100.0;
        for c in 0..fmt.channels as usize {
            let f = 220.0 * (1.0 + c as f64 * 0.01);
            let v = 0.30 * (2.0 * std::f64::consts::PI * f * t + 0.3 * (5.0 * t).sin()).sin()
                + 0.15 * (2.0 * std::f64::consts::PI * f * 2.01 * t).sin()
                + 0.08 * (2.0 * std::f64::consts::PI * f * 3.02 * t).sin()
                + ((r.next() % 2001) as f64 - 1000.0) / 1000.0 * 0.002;
            let s = (v * full) as i32;
            let b = s.to_le_bytes();
            match (fmt.bytes, fmt.big_endian) {
                (2, false) => out.extend_from_slice(&b[..2]),
                (2, true) => out.extend_from_slice(&[b[1], b[0]]),
                (_, false) => out.extend_from_slice(&b[..3]),
                (_, true) => out.extend_from_slice(&[b[2], b[1], b[0]]),
            }
        }
    }
    out
}

/// A RIFF/WAVE file: `fmt `, a LIST chunk, `data`, and a trailing `id3 ` chunk.
fn wav(pcm: &[u8], fmt: PcmFormat) -> Vec<u8> {
    assert!(!fmt.big_endian);
    let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
    v.extend_from_slice(b"fmt \x10\0\0\0\x01\0");
    v.extend_from_slice(&(fmt.channels as u16).to_le_bytes());
    v.extend_from_slice(&44100u32.to_le_bytes());
    v.extend_from_slice(&(44100 * fmt.frame() as u32).to_le_bytes());
    v.extend_from_slice(&(fmt.frame() as u16).to_le_bytes());
    v.extend_from_slice(&(fmt.bytes as u16 * 8).to_le_bytes());
    let list = b"INFOISFT\x0e\0\0\0Kraken tests!\0";
    v.extend_from_slice(b"LIST");
    v.extend_from_slice(&(list.len() as u32).to_le_bytes());
    v.extend_from_slice(list);
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    v.extend_from_slice(pcm);
    if pcm.len() % 2 == 1 {
        v.push(0);
    }
    let tail = vec![0x5Au8; 3001];
    v.extend_from_slice(b"id3 ");
    v.extend_from_slice(&(tail.len() as u32).to_le_bytes());
    v.extend_from_slice(&tail);
    let n = (v.len() - 8) as u32;
    v[4..8].copy_from_slice(&n.to_le_bytes());
    v
}

fn aiff(pcm_be: &[u8], fmt: PcmFormat) -> Vec<u8> {
    assert!(fmt.big_endian);
    let frames = (pcm_be.len() / fmt.frame()) as u32;
    let mut v = b"FORM\0\0\0\0AIFFCOMM\0\0\0\x12".to_vec();
    v.extend_from_slice(&(fmt.channels as u16).to_be_bytes());
    v.extend_from_slice(&frames.to_be_bytes());
    v.extend_from_slice(&(fmt.bytes as u16 * 8).to_be_bytes());
    v.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]); // 44100 Hz, 80-bit float
    v.extend_from_slice(b"SSND");
    v.extend_from_slice(&(pcm_be.len() as u32 + 8).to_be_bytes());
    v.extend_from_slice(&[0u8; 8]);
    v.extend_from_slice(pcm_be);
    let n = (v.len() - 8) as u32;
    v[4..8].copy_from_slice(&n.to_be_bytes());
    v
}

// ------------------------------------------------------------------ codec properties

#[test]
fn audio_codec_round_trips_every_input() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let mut modeled = 0;
    for case in 0..400 {
        let fmt = PcmFormat::new(1 + r.below(8) as u8, if r.below(2) == 0 { 2 } else { 3 }, r.below(3) == 0).unwrap();
        let frame = fmt.frame();
        let frames = match case % 5 {
            0 => r.below(8) as usize,
            1 => r.below(300) as usize,
            _ => r.below(20_000) as usize,
        };
        let mut pcm = match case % 7 {
            0 => r.bytes(frames * frame),                                     // random bytes
            1 => vec![0u8; frames * frame],                                   // digital silence
            2 => (0..frames * frame).map(|i| if (i / frame) % 2 == 0 { 0x7F } else { 0x80 }).collect(), // full-scale square-ish
            3 => { let mut v = r.bytes(frames * frame); for (i, b) in v.iter_mut().enumerate() { if i % fmt.bytes as usize != 0 { *b = if r.below(2) == 0 { 0xFF } else { 0x7F }; } } v } // full-scale noise
            4 => { let mut v = music(frames, fmt, case); let n = v.len(); v[n / 2..].fill(0); v } // music then silence
            _ => music(frames, fmt, case),
        };
        // Partial frames at both ends and non-audio bytes around the region.
        let pre = if r.below(3) == 0 { r.below(200) as usize } else { 0 };
        let post = if r.below(3) == 0 { r.below(5000) as usize } else { 0 };
        let cut_tail = r.below(frame as u64) as usize;
        pcm.truncate(pcm.len().saturating_sub(cut_tail));
        let phase = if pre == 0 { r.below(frame as u64) as u8 } else { 0 };
        let mut chunk = r.bytes(pre);
        chunk.extend_from_slice(&pcm);
        chunk.extend(r.bytes(post));
        let (start, end) = (pre as u32, (pre + pcm.len()) as u32);
        // The codec itself (verified inside encode), then the store's entry point.
        if let Some(enc) = audio::encode(&chunk, fmt, phase, start as usize, end as usize) {
            let mut out = vec![0u8; chunk.len()];
            audio::decode(&enc, fmt, phase, &mut out).unwrap();
            assert_eq!(out, chunk, "case {case} {fmt:?} phase {phase} pre {pre} post {post}");
            modeled += 1;
        } else {
            assert!(pcm.len() < frame * 2 + frame, "case {case}: codec refused {} bytes of PCM", pcm.len());
        }
        let (c, enc) = codec::compress_smart(Codec::Zstd(3), &chunk, None, Hint::Audio { fmt, phase, start, end });
        let mut out = vec![0u8; chunk.len()];
        codec::decompress(c, &enc, &mut out).unwrap();
        assert_eq!(out, chunk, "case {case} via compress_smart ({c:?})");
        let (t, l) = c.tag();
        assert_eq!(Codec::from_tag(t, l).unwrap(), c, "tag round trip");
    }
    assert!(modeled > 300, "the codec modeled only {modeled} of 400 cases");
}

#[test]
fn audio_codec_beats_zstd_on_music_and_takes_silence_to_nothing() {
    for fmt in [PcmFormat::new(2, 2, false).unwrap(), PcmFormat::new(2, 3, false).unwrap(), PcmFormat::new(6, 3, false).unwrap(), PcmFormat::new(1, 2, true).unwrap()] {
        let pcm = music(16_384, fmt, 7);
        let (c, enc) = codec::compress_smart(Codec::Zstd(3), &pcm, None, Hint::Audio { fmt, phase: 0, start: 0, end: pcm.len() as u32 });
        let plain = codec::compress_smart(Codec::Zstd(3), &pcm, None, Hint::Auto).1.len();
        assert!(matches!(c, Codec::Audio { .. }), "{fmt:?}: {c:?}");
        assert!(enc.len() * 10 < plain * 8, "{fmt:?}: audio {} vs zstd {plain}", enc.len());
    }
    let fmt = PcmFormat::new(2, 2, false).unwrap();
    let silence = vec![0u8; 65536];
    let (c, enc) = codec::compress_smart(Codec::Zstd(3), &silence, None, Hint::Audio { fmt, phase: 0, start: 0, end: 65536 });
    assert!(enc.len() < 100, "{c:?} {}", enc.len());
    // Exact repetition (a synthetic loop) is zstd's: the fallback picks it.
    let period: Vec<u8> = music(100, fmt, 3);
    let looped: Vec<u8> = period.iter().cycle().take(65536).copied().collect();
    let (c, _) = codec::compress_smart(Codec::Zstd(3), &looped, None, Hint::Audio { fmt, phase: 0, start: 0, end: 65536 });
    assert_eq!(c, Codec::Zstd(3), "a 100-frame loop should stay zstd");
}

#[test]
fn containers_are_sniffed() {
    let fmt = PcmFormat::new(2, 2, false).unwrap();
    let pcm = music(1000, fmt, 1);
    let w = wav(&pcm, fmt);
    let r = audio::sniff(&w, w.len() as u64).unwrap();
    assert_eq!((r.fmt, r.end - r.start), (fmt, pcm.len() as u64));
    assert_eq!(&w[r.start as usize..r.end as usize], &pcm[..]);
    let be = PcmFormat::new(1, 3, true).unwrap();
    let pcm_be = music(1000, be, 2);
    let a = aiff(&pcm_be, be);
    let r = audio::sniff(&a, a.len() as u64).unwrap();
    assert_eq!((r.fmt, &a[r.start as usize..r.end as usize]), (be, &pcm_be[..]));
    // IEEE float and 8-bit are not modeled.
    let mut float = w.clone();
    float[20] = 3;
    assert!(audio::sniff(&float, float.len() as u64).is_none());
    let mut eight = w.clone();
    eight[34] = 8;
    assert!(audio::sniff(&eight, eight.len() as u64).is_none());
    assert!(audio::sniff(b"RIFF\0\0\0\0AVI LIST", 16).is_none());
}

// ------------------------------------------------------------------ audio through the store

#[test]
fn sealed_imported_and_streamed_audio_reads_back_bit_exact() {
    let _s = serial();
    let dir = tmpdir("audio");
    let st = Store::create(&dir.join("store"), settings()).unwrap();
    let fmt16 = PcmFormat::new(2, 2, false).unwrap();
    let fmt24 = PcmFormat::new(2, 3, false).unwrap();
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("song.wav", wav(&music(44100 * 6, fmt16, 11), fmt16)),
        ("hires.wav", wav(&music(44100 * 3, fmt24, 12), fmt24)),
        ("mono.aiff", aiff(&music(44100 * 4, PcmFormat::new(1, 2, true).unwrap(), 13), PcmFormat::new(1, 2, true).unwrap())),
        ("odd.wav", wav(&music(44100 * 2, fmt16, 14)[..44100 * 8 - 3], fmt16)),
    ];
    let inos: Vec<u64> = files.iter().map(|(n, d)| write_file(&st, n, d)).collect();
    let before = st.stats().unwrap();
    st.seal_pass(&seal_now()).unwrap();
    let after = st.stats().unwrap();
    for ((name, data), &ino) in files.iter().zip(&inos) {
        assert!(!st.stat(ino).unwrap().hot, "{name} sealed");
        assert!(read_all(&st, ino) == *data, "{name}: sealed read differs");
        assert!(st.read_file(ino).unwrap() == *data, "{name}: read_file differs");
    }
    let logical: u64 = files.iter().map(|f| f.1.len() as u64).sum();
    let stored = after.stored_chunk_bytes - before.stored_chunk_bytes;
    // What content-aware zstd alone makes of the same bytes (64 KiB pieces).
    let zstd_only: u64 = files.iter().flat_map(|f| f.1.chunks(64 << 10)).map(|c| codec::compress_smart(Codec::Zstd(1), c, None, Hint::Auto).1.len() as u64).sum();
    assert!(stored * 100 < zstd_only * 80, "stored {stored}, zstd alone {zstd_only}, logical {logical}");
    assert!(stored * 100 < logical * 70, "stored {stored} of {logical}");

    // Import (the `kraken import` path) of the same files from a directory.
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    for (name, data) in &files {
        fs::write(src.join(format!("i-{name}")), data).unwrap();
    }
    let s2 = Store::create(&dir.join("store2"), settings()).unwrap();
    s2.import_tree(&src, "imp", |_| {}).unwrap();
    for (name, data) in &files {
        let ino = s2.lookup(&format!("/imp/i-{name}")).unwrap().unwrap();
        assert!(s2.read_file(ino).unwrap() == *data, "imported {name}");
    }
    assert!(s2.stats().unwrap().stored_chunk_bytes * 100 < zstd_only * 80);

    // Streaming ingest: a WAV larger than the stream threshold, sealed while it is written.
    let big = wav(&music(44100 * 120, fmt16, 15), fmt16); // ~21 MB
    let (ino, _) = st.create_file(ROOT_INO, b"long.wav", 0o644, false).unwrap();
    let cfg = SealConfig { seal_after: Duration::from_secs(3600), ..seal_now() };
    let mut streamed = 0;
    for (i, piece) in big.chunks(1 << 20).enumerate() {
        st.write_at(ino, (i << 20) as u64, piece).unwrap();
        if i % 4 == 3 {
            streamed += st.seal_pass(&cfg).unwrap().streamed_bytes;
        }
    }
    assert!(streamed > 0, "the WAV was streamed while written");
    let before = st.stats().unwrap();
    st.seal_pass(&seal_now()).unwrap();
    assert!(!st.stat(ino).unwrap().hot && !st.stat(ino).unwrap().cow);
    assert!(read_all(&st, ino) == big, "streamed WAV differs");
    let s = st.stats().unwrap();
    assert!(s.stored_chunk_bytes < before.stored_chunk_bytes + big.len() as u64);
    assert_clean(&st);
    assert_clean(&s2);
    drop(st);
    let st = Store::open(&dir.join("store"), settings()).unwrap();
    assert!(read_all(&st, ino) == big, "after reopen");
    drop((st, s2));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn idle_recompression_gives_old_audio_chunks_the_codec() {
    let _s = serial();
    let dir = tmpdir("recompress");
    let st = Store::create(&dir.join("store"), settings()).unwrap();
    let fmt = PcmFormat::new(2, 2, false).unwrap();
    let data = wav(&music(44100 * 30, fmt, 21), fmt); // ~5.3 MB (≥ COW_MIN)
    // Written as if by a version without the codec: the header is not a WAV header at seal time.
    let mut disguised = data.clone();
    disguised[..4].copy_from_slice(b"XIFF");
    let ino = write_file(&st, "old.wav", &disguised);
    st.seal_pass(&seal_now()).unwrap();
    let plain = st.stats().unwrap().stored_chunk_bytes;
    // Fixing the header re-chunks only the first chunk (copy-on-write); the rest keeps its codec.
    st.write_at(ino, 0, b"RIFF").unwrap();
    st.seal_pass(&seal_now()).unwrap();
    assert!(read_all(&st, ino) == data);
    let before = st.stats().unwrap();
    let mut total = 0;
    for _ in 0..16 {
        // Small budget: the open segment (a few MiB) is closed and examined too.
        let r = st.recompress(&RecompressPolicy { max_bytes: 1 << 20, min_saving: 0.0, ..Default::default() }).unwrap();
        total += r.chunks_recompressed;
        if r.done {
            break;
        }
    }
    st.compact(&Default::default()).unwrap();
    let after = st.stats().unwrap();
    assert!(total > 10, "{total} chunks recompressed");
    assert!(after.stored_chunk_bytes * 10 < before.stored_chunk_bytes * 8, "{} -> {} (plain {plain})", before.stored_chunk_bytes, after.stored_chunk_bytes);
    assert!(read_all(&st, ino) == data, "after recompression");
    assert_clean(&st);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------ JPEG XL

/// A real JPEG made by `sips` from a synthetic 24-bit BMP (gradient + noise), `w`×`h`.
#[cfg(feature = "jxl")]
fn make_jpeg(dir: &Path, name: &str, w: usize, h: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let row = (w * 3).div_ceil(4) * 4;
    let mut px = vec![0u8; row * h];
    for y in 0..h {
        for x in 0..w {
            let o = y * row + x * 3;
            px[o] = ((x * 255 / w) as u64 + r.below(48)) as u8;
            px[o + 1] = ((y * 255 / h) as u64 + r.below(48)) as u8;
            px[o + 2] = ((x + y + seed as usize) % 256) as u8;
        }
    }
    let mut bmp = b"BM".to_vec();
    bmp.extend_from_slice(&((54 + px.len()) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0, 0, 0, 0]);
    bmp.extend_from_slice(&54u32.to_le_bytes());
    for v in [40u32, w as u32, h as u32] {
        bmp.extend_from_slice(&v.to_le_bytes());
    }
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    for v in [0u32, px.len() as u32, 2835, 2835, 0, 0] {
        bmp.extend_from_slice(&v.to_le_bytes());
    }
    bmp.extend_from_slice(&px);
    let (b, j) = (dir.join(format!("{name}.bmp")), dir.join(name));
    fs::write(&b, &bmp).unwrap();
    let ok = std::process::Command::new("/usr/bin/sips").args(["-s", "format", "jpeg", "-s", "formatOptions", "90"]).arg(&b).arg("--out").arg(&j)
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
    assert!(ok.success(), "sips failed");
    let v = fs::read(&j).unwrap();
    assert!(v.starts_with(&[0xFF, 0xD8, 0xFF]) && v.len() > 20_000, "sips made {} bytes", v.len());
    v
}

#[cfg(feature = "jxl")]
fn low_pool() -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap()
}

#[cfg(feature = "jxl")]
#[test]
fn jpeg_xl_convert_read_write_restore() {
    use kraken_core::store::ConvertOutcome;
    let _s = serial();
    let dir = tmpdir("jxl");
    let root = dir.join("store");
    let pool = low_pool();
    let st = Store::create(&root, settings()).unwrap();
    let jpegs: Vec<(String, Vec<u8>)> = (0..6).map(|i| (format!("p{i}.jpg"), make_jpeg(&dir, &format!("src{i}.jpg"), 320 + 40 * i, 240, i as u64 + 1))).collect();
    let mut inos: Vec<u64> = jpegs.iter().map(|(n, d)| write_file(&st, n, d)).collect();
    // A JPEG libjxl refuses (valid magic, garbage body), a non-JPEG named .jpg, a tiny one.
    let mut r = Rng(5);
    let mut bad = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bad.extend(r.bytes(40_000));
    let bad_ino = write_file(&st, "bad.jpg", &bad);
    let png_ino = write_file(&st, "fake.jpeg", &[b"\x89PNG\r\n\x1a\n".to_vec(), r.bytes(30_000)].concat());
    write_file(&st, "tiny.jpg", &jpegs[0].1[..2000]);
    st.seal_pass(&seal_now()).unwrap();

    let s = st.media_scan().unwrap();
    assert_eq!((s.jpeg_files, s.jpeg_converted, s.jpeg_pending), (9, 0, 8), "{s:?}");
    let footprint = |st: &Store| -> u64 { inos.iter().map(|&i| st.file_footprint(i).unwrap().1).sum() };
    let before = footprint(&st);
    for &ino in &inos {
        let o = st.jxl_convert(ino, &pool).unwrap();
        assert!(matches!(o, ConvertOutcome::Converted { orig, jxl } if jxl < orig), "{o:?}");
    }
    assert!(matches!(st.jxl_convert(bad_ino, &pool).unwrap(), ConvertOutcome::Declined(_)));
    assert!(matches!(st.jxl_convert(png_ino, &pool).unwrap(), ConvertOutcome::Declined(_)));
    st.jxl_flush().unwrap();
    assert!(matches!(st.jxl_convert(bad_ino, &pool).unwrap(), ConvertOutcome::Ineligible(_)), "declined files are not retried");
    let s = st.media_scan().unwrap();
    assert_eq!((s.jpeg_converted, s.jpeg_pending), (6, 0), "{s:?}");
    assert!(s.jpeg_saved_bytes > 0 && s.pending.is_empty());
    let after = footprint(&st);
    assert!(after * 100 < before * 90, "JPEG XL must take less space: {before} -> {after}");
    // Size and bytes are the original's, through every read path; also after a reopen.
    for ((name, data), &ino) in jpegs.iter().zip(&inos) {
        assert_eq!(st.stat(ino).unwrap().size, data.len() as u64, "{name}");
        assert!(read_all(&st, ino) == *data, "{name}");
        assert!(st.read_file(ino).unwrap() == *data, "{name}");
    }
    assert_clean(&st);
    st.clear_cache();
    drop(st);
    let st = Store::open(&root, settings()).unwrap();
    for ((name, data), &ino) in jpegs.iter().zip(&inos) {
        assert!(read_all(&st, ino) == *data, "{name} after reopen");
    }
    let (n, ms) = st.media_reconstructions();
    assert!(n >= 1, "reads reconstructed ({n}, {ms:.1} ms)");

    // A write materializes the original first; a truncate too; a chmod does not.
    let (w_ino, t_ino, m_ino) = (inos[0], inos[1], inos[2]);
    st.write_at(w_ino, 10, b"KRAKEN").unwrap();
    let mut expect = jpegs[0].1.clone();
    expect[10..16].copy_from_slice(b"KRAKEN");
    assert!(!st.stat(w_ino).unwrap().media);
    assert!(read_all(&st, w_ino) == expect);
    st.truncate(t_ino, 1000).unwrap();
    assert!(read_all(&st, t_ino) == jpegs[1].1[..1000]);
    st.setattr(m_ino, kraken_core::store::SetAttr { mode: Some(0o600), ..Default::default() }).unwrap();
    assert!(st.stat(m_ino).unwrap().media, "chmod keeps the conversion");
    st.seal_pass(&seal_now()).unwrap();
    assert!(read_all(&st, w_ino) == expect);
    let s = st.media_scan().unwrap();
    assert_eq!(s.jpeg_converted, 4, "{s:?}");
    assert_clean(&st);

    // Restore everything (the option off), then convert again (on again).
    for &ino in &s.converted {
        assert!(st.jxl_restore(ino).unwrap());
    }
    assert_eq!(st.media_scan().unwrap().jpeg_converted, 0);
    for ((name, data), &ino) in jpegs.iter().zip(&inos).skip(2) {
        assert!(!st.stat(ino).unwrap().media && read_all(&st, ino) == *data, "{name} restored");
    }
    assert_clean(&st);
    inos.drain(..2);
    for &ino in &inos {
        assert!(matches!(st.jxl_convert(ino, &pool).unwrap(), ConvertOutcome::Converted { .. }));
    }
    for ((_, data), &ino) in jpegs.iter().skip(2).zip(&inos) {
        assert!(read_all(&st, ino) == *data);
    }
    // Unlink of a converted file: its row is swept, its chunks become garbage.
    st.unlink(ROOT_INO, jpegs[5].0.as_bytes()).unwrap();
    let s = st.media_scan().unwrap();
    assert_eq!(s.jpeg_converted, 3, "{s:?}");
    assert_clean(&st);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "jxl")]
#[test]
fn jpeg_xl_crash_mid_conversion_leaves_the_original() {
    use kraken_core::store::ConvertOutcome;
    let _s = serial();
    let dir = tmpdir("jxlcrash");
    let root = dir.join("store");
    let pool = low_pool();
    let data = make_jpeg(&dir, "c.jpg", 640, 480, 9);
    let (ino, ino2) = {
        let st = Store::create(&root, settings()).unwrap();
        let ino = write_file(&st, "c.jpg", &data);
        let ino2 = write_file(&st, "d.jpg", &data[..data.len() - 1].iter().chain(std::iter::once(&0xD9u8)).copied().collect::<Vec<u8>>());
        st.seal_pass(&seal_now()).unwrap();
        // Records appended and synced, never published — then the process dies.
        assert_eq!(st.jxl_convert_staged(ino, &pool, true).unwrap(), ConvertOutcome::Raced);
        st.simulate_crash();
        (ino, ino2)
    };
    {
        let st = Store::open(&root, settings()).unwrap();
        assert!(!st.stat(ino).unwrap().media);
        assert!(read_all(&st, ino) == data, "original after the crash");
        assert_clean(&st);
        // Converted and published, then a crash: the conversion is durable.
        assert!(matches!(st.jxl_convert(ino, &pool).unwrap(), ConvertOutcome::Converted { .. }));
        st.simulate_crash();
    }
    {
        let st = Store::open(&root, settings()).unwrap();
        assert!(st.stat(ino).unwrap().media);
        assert!(read_all(&st, ino) == data);
        let _ = st.jxl_convert(ino2, &pool).unwrap();
        // A crash right after a restore's publish: plain again, same bytes.
        assert!(st.jxl_restore(ino).unwrap());
        st.simulate_crash();
    }
    let st = Store::open(&root, settings()).unwrap();
    assert!(!st.stat(ino).unwrap().media);
    assert!(read_all(&st, ino) == data);
    assert_clean(&st);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "jxl")]
#[test]
fn jpeg_xl_concurrent_readers_and_folder_prefetch() {
    use kraken_core::store::ConvertOutcome;
    let _s = serial();
    let dir = tmpdir("jxlread");
    let pool = low_pool();
    let st = std::sync::Arc::new(Store::create(&dir.join("store"), settings()).unwrap());
    let jpegs: Vec<Vec<u8>> = (0..12).map(|i| make_jpeg(&dir, &format!("s{i}.jpg"), 400, 300, 100 + i)).collect();
    let inos: Vec<u64> = jpegs.iter().enumerate().map(|(i, d)| write_file(&st, &format!("img{i:02}.jpg"), d)).collect();
    st.seal_pass(&seal_now()).unwrap();
    for &ino in &inos {
        assert!(matches!(st.jxl_convert(ino, &pool).unwrap(), ConvertOutcome::Converted { .. }));
    }
    st.clear_cache();
    // 8 readers of one file: one reconstruction.
    let (n0, _) = st.media_reconstructions();
    std::thread::scope(|s| {
        for _ in 0..8 {
            let st = st.clone();
            let (ino, want) = (inos[0], &jpegs[0]);
            s.spawn(move || assert!(read_all(&st, ino) == *want));
        }
    });
    // The first read prefetched the next files of the folder in the background.
    std::thread::sleep(Duration::from_millis(1500));
    let (n1, ms) = st.media_reconstructions();
    assert!(n1 - n0 >= 2, "prefetch reconstructed {} files", n1 - n0);
    assert!(n1 - n0 <= 1 + 8, "readers of one file share one reconstruction ({} total, {ms:.1} ms each)", n1 - n0);
    for (ino, want) in inos.iter().zip(&jpegs) {
        assert!(read_all(&st, *ino) == *want);
    }
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

/// Preferences ▸ Photos ▸ Estimate: the saving measured on a sample matches what converting
/// everything actually frees; once converted, the cost of turning it off is exact.
#[cfg(feature = "jxl")]
#[test]
fn jpeg_xl_estimate_predicts_the_saving() {
    let _s = serial();
    let dir = tmpdir("jxlest");
    let pool = low_pool();
    let st = Store::create(&dir.join("store"), settings()).unwrap();
    let inos: Vec<u64> = (0..10)
        .map(|i| {
            let d = make_jpeg(&dir, &format!("src{i}.jpg"), 300 + 30 * i, 260, i as u64 + 11);
            write_file(&st, &format!("p{i}.jpg"), &d)
        })
        .collect();
    write_file(&st, "notes.txt", b"not a photo");
    st.seal_pass(&seal_now()).unwrap();
    let footprint = |st: &Store| -> u64 { inos.iter().map(|&i| st.file_footprint(i).unwrap().1).sum() };

    let e = st.jpeg_xl_estimate(4, &pool).unwrap();
    assert_eq!((e.jpeg_files, e.pending_files, e.converted_files, e.sampled_files), (10, 10, 0, 4), "{e:?}");
    assert!(e.sampled_jxl_bytes < e.sampled_stored_bytes && e.est_saving_bytes > 0, "{e:?}");
    // Nothing changed: still unconverted, same bytes.
    assert_eq!(st.media_scan().unwrap().jpeg_converted, 0);

    let before = footprint(&st);
    for &ino in &inos {
        st.jxl_convert(ino, &pool).unwrap();
    }
    st.jxl_flush().unwrap();
    let freed = before - footprint(&st);
    let (est, real) = (e.est_saving_bytes as f64, freed as f64);
    assert!((est - real).abs() < real * 0.25, "estimated {est}, freed {real}");

    let e = st.jpeg_xl_estimate(4, &pool).unwrap();
    assert_eq!((e.converted_files, e.pending_files, e.est_saving_bytes), (10, 0, 0), "{e:?}");
    let off_cost = e.converted_saved_bytes as f64;
    assert!((off_cost - real).abs() < real * 0.10, "turning off costs {off_cost}, conversion freed {real}");
    assert_clean(&st);
}
