//! Lossless JPEG → JPEG XL recompression and bit-exact JPEG reconstruction (libjxl 0.12,
//! statically linked through `jpegxl-sys`'s vendored build).
//!
//! The JPEG's DCT coefficients are re-entropy-coded (`JxlEncoderAddJPEGFrame`) and the
//! reconstruction data (`jbrd` box: markers, Huffman tables, padding, tail) is stored alongside,
//! so the decoder reproduces the original file byte for byte. The store never trusts that: a
//! conversion is only published after the reconstruction was hashed and matched (store/media.rs).
//!
//! libjxl's parallel work runs on a rayon pool through a custom `JxlParallelRunner` (no threads
//! of its own): a reconstruction uses the store's pool, so a folder read decodes several files
//! at once on the same workers without oversubscription.

use anyhow::{bail, Context, Result};
use jpegxl_sys::common::types::JxlBool;
use jpegxl_sys::decode::*;
use jpegxl_sys::encoder::encode::*;
use jpegxl_sys::threads::parallel_runner::{JxlParallelRetCode, JxlParallelRunFunction, JxlParallelRunInit, JXL_PARALLEL_RET_RUNNER_ERROR};
use rayon::prelude::*;
use std::ffi::c_void;

/// JPEG SOI + first marker prefix (FF D8 FF).
pub fn is_jpeg(data: &[u8]) -> bool {
    data.len() >= 3 && data[..3] == [0xFF, 0xD8, 0xFF]
}

/// File extensions of JPEG files the converter considers (lowercase comparison).
pub fn is_jpeg_name(name: &[u8]) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else { return false };
    let ext = name[dot + 1..].to_ascii_lowercase();
    matches!(&ext[..], b"jpg" | b"jpeg" | b"jpe" | b"jfif")
}

/// `JxlParallelRunner` on a rayon pool: `init` with the pool size, then every value of the range
/// on the pool's workers; `thread_id` is the worker index (unique among concurrent calls).
unsafe extern "C-unwind" fn rayon_runner(
    runner_opaque: *mut c_void,
    jpegxl_opaque: *mut c_void,
    init: JxlParallelRunInit,
    func: JxlParallelRunFunction,
    start: u32,
    end: u32,
) -> JxlParallelRetCode {
    // SAFETY: `runner_opaque` is the `&rayon::ThreadPool` handed to Set*ParallelRunner, which
    // outlives the encoder/decoder (both are destroyed before the borrow ends).
    let pool = unsafe { &*(runner_opaque as *const rayon::ThreadPool) };
    let threads = pool.current_num_threads().max(1);
    let r = unsafe { init(jpegxl_opaque, threads) };
    if r != 0 {
        return r;
    }
    let opaque = jpegxl_opaque as usize;
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pool.install(|| {
            (start..end).into_par_iter().for_each(|v| {
                let tid = rayon::current_thread_index().unwrap_or(0).min(threads - 1);
                // SAFETY: libjxl's contract — `func` may run concurrently for distinct values
                // with distinct thread ids below the count passed to `init`.
                unsafe { func(opaque as *mut c_void, v, tid) };
            })
        })
    }));
    if ok.is_ok() { 0 } else { JXL_PARALLEL_RET_RUNNER_ERROR }
}

struct Encoder(*mut JxlEncoder);
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { JxlEncoderDestroy(self.0) }
    }
}

struct Decoder(*mut JxlDecoder);
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { JxlDecoderDestroy(self.0) }
    }
}

/// Why a JPEG cannot be converted (the store marks it and never retries it unchanged).
#[derive(Debug)]
pub struct Rejected(pub String);
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Rejected {}

/// Lossless JPEG transcoding (as `cjxl --lossless_jpeg=1 -e <effort>`). Errors of libjxl on the
/// input (unsupported JPEG, too much tail data, ...) come back as [`Rejected`].
pub fn encode_jpeg(jpeg: &[u8], effort: u32, pool: &rayon::ThreadPool) -> Result<Vec<u8>> {
    if !is_jpeg(jpeg) {
        return Err(Rejected("not a JPEG".into()).into());
    }
    unsafe {
        let enc = Encoder(JxlEncoderCreate(std::ptr::null()));
        if enc.0.is_null() {
            bail!("JxlEncoderCreate failed");
        }
        if JxlEncoderSetParallelRunner(enc.0, rayon_runner, pool as *const _ as *mut c_void) != JxlEncoderStatus::Success {
            bail!("JxlEncoderSetParallelRunner failed");
        }
        if JxlEncoderUseContainer(enc.0, JxlBool::True) != JxlEncoderStatus::Success || JxlEncoderStoreJPEGMetadata(enc.0, JxlBool::True) != JxlEncoderStatus::Success {
            bail!("libjxl: JPEG reconstruction data unsupported");
        }
        let fs = JxlEncoderFrameSettingsCreate(enc.0, std::ptr::null());
        if fs.is_null() {
            bail!("JxlEncoderFrameSettingsCreate failed");
        }
        JxlEncoderFrameSettingsSetOption(fs, JxlEncoderFrameSettingId::Effort, effort.clamp(1, 9) as i64);
        if JxlEncoderAddJPEGFrame(fs, jpeg.as_ptr(), jpeg.len()) != JxlEncoderStatus::Success {
            let err = JxlEncoderGetError(enc.0);
            return Err(Rejected(format!("libjxl refused the JPEG ({err:?})")).into());
        }
        JxlEncoderCloseInput(enc.0);
        let mut out: Vec<u8> = Vec::with_capacity((jpeg.len() / 2 + 4096).max(64 << 10));
        loop {
            let used = out.len();
            let mut next = out.as_mut_ptr().add(used);
            let mut avail = out.capacity() - used;
            let st = JxlEncoderProcessOutput(enc.0, &mut next, &mut avail);
            out.set_len(out.capacity() - avail);
            match st {
                JxlEncoderStatus::Success => break,
                JxlEncoderStatus::NeedMoreOutput => {
                    out.reserve(out.capacity().max(64 << 10));
                }
                JxlEncoderStatus::Error => {
                    let err = JxlEncoderGetError(enc.0);
                    return Err(Rejected(format!("libjxl encode failed ({err:?})")).into());
                }
            }
        }
        Ok(out)
    }
}

/// Reconstructs the original JPEG from a JPEG XL file made by [`encode_jpeg`]. `size_hint`: the
/// expected output size (the original's length) — one buffer, no regrowth.
pub fn decode_jpeg(jxl: &[u8], size_hint: usize, pool: &rayon::ThreadPool) -> Result<Vec<u8>> {
    unsafe {
        let mut out: Vec<u8> = Vec::new();
        // Declare `buf` before `dec` so `dec` (which borrows `buf`'s pointer via
        // `JxlDecoderSetJPEGBuffer`) always drops before `buf` on early error returns.
        let mut buf = vec![0u8; size_hint.max(4096) + 64];
        let dec = Decoder(JxlDecoderCreate(std::ptr::null()));
        if dec.0.is_null() {
            bail!("JxlDecoderCreate failed");
        }
        if JxlDecoderSetParallelRunner(dec.0, rayon_runner, pool as *const _ as *mut c_void) != JxlDecoderStatus::Success {
            bail!("JxlDecoderSetParallelRunner failed");
        }
        let events = JxlDecoderStatus::JPEGReconstruction as i32 | JxlDecoderStatus::FullImage as i32;
        if JxlDecoderSubscribeEvents(dec.0, events) != JxlDecoderStatus::Success {
            bail!("JxlDecoderSubscribeEvents failed");
        }
        if JxlDecoderSetInput(dec.0, jxl.as_ptr(), jxl.len()) != JxlDecoderStatus::Success {
            bail!("JxlDecoderSetInput failed");
        }
        JxlDecoderCloseInput(dec.0);
        let mut reconstructing = false;
        loop {
            match JxlDecoderProcessInput(dec.0) {
                JxlDecoderStatus::JPEGReconstruction => {
                    reconstructing = true;
                    if JxlDecoderSetJPEGBuffer(dec.0, buf.as_mut_ptr(), buf.len()) != JxlDecoderStatus::Success {
                        bail!("JxlDecoderSetJPEGBuffer failed");
                    }
                }
                JxlDecoderStatus::JPEGNeedMoreOutput => {
                    let used = buf.len() - JxlDecoderReleaseJPEGBuffer(dec.0);
                    out.extend_from_slice(&buf[..used]);
                    if used == 0 {
                        buf.resize(buf.len() * 2, 0);
                    }
                    if JxlDecoderSetJPEGBuffer(dec.0, buf.as_mut_ptr(), buf.len()) != JxlDecoderStatus::Success {
                        bail!("JxlDecoderSetJPEGBuffer failed");
                    }
                }
                JxlDecoderStatus::FullImage => {}
                JxlDecoderStatus::Success => break,
                JxlDecoderStatus::NeedImageOutBuffer => bail!("JPEG XL file carries no JPEG reconstruction data"),
                JxlDecoderStatus::NeedMoreInput => bail!("JPEG XL file is truncated"),
                s => bail!("JPEG XL decode failed ({s:?})"),
            }
        }
        if !reconstructing {
            bail!("JPEG XL file carries no JPEG reconstruction data");
        }
        let used = buf.len() - JxlDecoderReleaseJPEGBuffer(dec.0);
        drop(dec);
        if out.is_empty() {
            buf.truncate(used);
            return Ok(buf);
        }
        out.extend_from_slice(&buf[..used]);
        Ok(out)
    }
}

/// Encodes and immediately reconstructs; returns the JPEG XL bytes only if the reconstruction is
/// identical to `jpeg` (BLAKE3 compared) — the check every conversion passes before it is kept.
pub fn transcode_verified(jpeg: &[u8], effort: u32, pool: &rayon::ThreadPool) -> Result<Vec<u8>> {
    let jxl = encode_jpeg(jpeg, effort, pool)?;
    let back = decode_jpeg(&jxl, jpeg.len(), pool).context("reconstruction of the fresh JPEG XL file")?;
    if blake3::hash(&back) != blake3::hash(jpeg) {
        return Err(Rejected(format!("reconstruction differs from the original ({} vs {} bytes)", back.len(), jpeg.len())).into());
    }
    Ok(jxl)
}
