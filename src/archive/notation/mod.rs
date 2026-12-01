//! Janus Notation: a reversible token-substitution transform for structured text.
//!
//! This is a Rust port of `libjanus_notation` from Janus 0.2. Streams produced by
//! either implementation decode identically.

mod decoder;
mod encoder;
mod segment;
mod token;
mod varint;

pub use decoder::NotationDecoder;
pub use encoder::{NotationConfig, NotationEncoder, WhitespaceMode};
pub use segment::{decode_segment, encode_segment, EncodedSegment};
pub use token::{
    is_escape_byte, NotationToken, ADAPTIVE_BEGIN, ADAPTIVE_END, CORE_END, MAX_ADAPTIVE_TOKENS,
};
pub use varint::{decode_signed, decode_unsigned, encode_signed, encode_unsigned, push_unsigned};

/// Failure categories reported by the notation encoder and decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotationError {
    #[error("invalid notation token")]
    InvalidToken,
    #[error("unbalanced container")]
    UnbalancedContainer,
    #[error("truncated notation stream")]
    TruncatedStream,
    #[error("adaptive vocabulary overflow")]
    AdaptiveVocabOverflow,
    #[error("reference out of bounds")]
    ReferenceOutOfBounds,
    #[error("malformed varint")]
    MalformedVarint,
    #[error("literal too large")]
    LiteralTooLarge,
    #[error("notation stream already finalized")]
    AlreadyFinalized,
}
