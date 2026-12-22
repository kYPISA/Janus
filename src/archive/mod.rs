//! `.jan` container engine: segmentation, prefilters, Brotli/LZMA backends,
//! Janus Notation, directory bundles and raw debug codecs.

pub mod analysis;
pub mod backend;
pub mod bundle;
mod compare;
pub mod container;
pub mod error;
pub mod format;
pub mod fsio;
pub mod notation;
pub mod parallel;
pub mod pipeline;
pub mod prefilter;
pub mod raw;
pub mod report;
pub mod segment;
pub mod source;

pub use bundle::{
    list_bundle, pack_directory, unpack_directory, verify_against, verify_archive, BundleEntry,
    BundleManifest, EntryEncoding, EntryKind, PackReport, UnpackReport, VerifyReport,
};
pub use compare::SourceComparison;
pub use container::{
    archive_mode, compress_bytes, compress_file, compress_source, decompress_bytes,
    decompress_file, decompress_to_writer, inspect_archive, ArchiveInfo, CompressOptions,
    CompressReport, DecompressReport, NoProgress, ProgressObserver, SegmentInfo,
};
pub use error::ArchiveError;
pub use format::{Algorithm, ContainerMode, Prefilter};
pub use pipeline::EngineSelection;
pub use raw::{
    raw_compress, raw_compress_file, raw_decompress, raw_decompress_file, RawCodec, RawReport,
};
pub use report::{format_bytes, BenchmarkLog, SegmentLog};
