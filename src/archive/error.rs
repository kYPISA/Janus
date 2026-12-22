use std::io;
use std::path::PathBuf;

use crate::archive::notation::NotationError;

/// Errors produced by the archive engine.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ArchiveError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("invalid header signature")]
    InvalidSignature,
    #[error("unsupported container version {0}")]
    UnsupportedVersion(u8),
    #[error("unsupported container mode {0}")]
    UnsupportedContainerMode(u8),
    #[error("truncated archive ({0})")]
    Truncated(&'static str),
    #[error("corrupt archive: {0}")]
    Corrupt(&'static str),
    #[error("corrupt prefilter data: {0}")]
    CorruptPrefilter(&'static str),
    #[error("invalid segment descriptor at segment {segment}")]
    InvalidDescriptor { segment: usize },
    #[error("decompression failed at segment {segment}: {reason}")]
    SegmentFailed { segment: usize, reason: String },
    #[error("CRC32 mismatch at segment {segment}")]
    CrcMismatch { segment: usize },
    #[error("segment too large for this container version")]
    SegmentTooLarge,
    #[error("too many segments ({0}); the container supports at most 65535")]
    TooManySegments(usize),
    #[error("invalid segment size {0}")]
    InvalidSegmentSize(usize),
    #[error("decoded output exceeds the 8 GiB limit")]
    OutputTooLarge,
    #[error("raw input exceeds the 128 MiB limit")]
    RawInputTooLarge,
    #[error("backend failure: {0}")]
    Backend(String),
    #[error("notation error: {0}")]
    Notation(#[from] NotationError),
    #[error("input and output refer to the same file")]
    SamePath,
    #[error("refusing to write through {0}: destination is a symlink or not a regular file")]
    InvalidDestination(PathBuf),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("archive is a {found} container, expected {expected}")]
    WrongContainerKind {
        expected: &'static str,
        found: &'static str,
    },
    #[error("unsafe path in directory bundle: {0}")]
    UnsafeBundlePath(String),
    #[error("source mismatch: {0}")]
    SourceMismatch(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("corrupt directory bundle: {0}")]
    CorruptBundle(String),
}

impl ArchiveError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        ArchiveError::Io {
            context: context.into(),
            source,
        }
    }
}

pub(crate) trait IoContext<T> {
    fn context(self, context: impl FnOnce() -> String) -> Result<T, ArchiveError>;
}

impl<T> IoContext<T> for Result<T, io::Error> {
    fn context(self, context: impl FnOnce() -> String) -> Result<T, ArchiveError> {
        self.map_err(|source| ArchiveError::io(context(), source))
    }
}
