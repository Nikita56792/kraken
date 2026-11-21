//! Media-aware storage: a lossless PCM codec for audio chunks ([`audio`]) and, behind the
//! `jxl` feature, whole-file JPEG → JPEG XL recompression with bit-exact JPEG reconstruction
//! ([`jpegxl`]; the store side lives in `store/media.rs`).

pub mod audio;
#[cfg(feature = "jxl")]
pub mod jpegxl;
