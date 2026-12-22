//! Compress files and directories into `.jan` archives and verify them against
//! their sources. The optional media profiles can store decoded pixels or PCM
//! samples instead of the original file representation.

pub mod archive;
pub mod ffi;
pub mod media;

pub use archive::*;

/// Crate version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
