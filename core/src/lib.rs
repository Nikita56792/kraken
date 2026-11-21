//! Kraken core: compressed, deduplicated, verified chunk store for a macOS filesystem front-end.

pub mod apfs;
pub mod codec;
pub mod disk;
pub mod ffi;
pub mod link;
pub mod media;
pub mod meta;
pub mod profile;
pub mod relocate;
pub mod scan;
pub mod segment;
pub mod service;
pub mod store;
pub mod transform;
