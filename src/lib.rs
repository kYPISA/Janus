//! Janus Engine: adaptive Brotli/LZMA compressor with the `.jan` container,
//! a Rust rewrite of Janus 0.2 that also packs whole directories into one file.

#![allow(
    unknown_lints,
    clippy::chunks_exact_to_as_chunks,
    clippy::manual_is_multiple_of
)]

pub mod archive;
pub mod ffi;
pub mod media;

pub use archive::*;

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
