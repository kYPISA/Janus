use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rayon::prelude::*;
use serde::Serialize;

use crate::archive::analysis::{AnalysisEngine, CpuAnalysis};
use crate::archive::backend::{brotli_decompress, lzma_decompress};
use crate::archive::error::IoContext;
use crate::archive::format::{
    crc32, Algorithm, ContainerHeader, ContainerMode, Prefilter, SegmentDescriptor,
    CURRENT_VERSION, DEFAULT_SEGMENT_SIZE, DESCRIPTOR_LEN, HEADER_LEN, LEGACY_DESCRIPTOR_LEN,
    LEGACY_TOTAL_SIZE_LEN, MAX_NOTATION_SIZE, MAX_OUTPUT_SIZE, MAX_SEGMENT_SIZE, VERSION_V2,
    VERSION_V3,
};
use crate::archive::fsio::{ensure_distinct, open_input, AtomicWriter};
use crate::archive::notation::{decode_segment, decode_unsigned};
use crate::archive::parallel::{default_threads, run_ordered};
use crate::archive::pipeline::{encode_segment_payload_with, EncodedSegment, EngineSelection};
use crate::archive::prefilter::{undo_delta, undo_rle};
use crate::archive::report::SegmentLog;
use crate::archive::segment::plan_for_input;
use crate::archive::source::{FileSource, MemorySource, SegmentSource};
use crate::archive::ArchiveError;

const MAX_PAYLOAD_SIZE: u32 = 65 * 1024 * 1024;
const PLAN_HEADER_PROBE: usize = 16;

/// Receives progress callbacks from compression and decompression.
pub trait ProgressObserver: Sync {
    /// Called after each segment with processed and total input bytes.
    fn on_progress(&self, _processed: u64, _total: u64) {}

    /// Called after each segment is written (compression only).
    fn on_segment(&self, _log: &SegmentLog) {}

    /// Polled between segments; returning true aborts with [`ArchiveError::Cancelled`].
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Observer that ignores every callback.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoProgress;

impl ProgressObserver for NoProgress {}

/// Compression settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CompressOptions {
    /// Worker threads (0 = default: half the cores, 1..=2).
    pub threads: usize,
    /// Backend selection strategy.
    pub selection: EngineSelection,
    /// Target segment size in bytes (1..=16 MiB).
    pub segment_size: usize,
    /// Give high-entropy media a fast pass and store it if compression
    /// does not help. Disabled by default for ordinary file compression.
    pub store_incompressible: bool,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            threads: 0,
            selection: EngineSelection::Heuristic,
            store_incompressible: false,
            segment_size: DEFAULT_SEGMENT_SIZE,
        }
    }
}

impl CompressOptions {
    fn effective_threads(&self, segments: usize) -> usize {
        let requested = if self.threads == 0 {
            default_threads()
        } else {
            self.threads
        };
        requested.clamp(1, segments.clamp(1, 16))
    }
}

/// Outcome of a compression call.
#[derive(Debug, Clone, Serialize)]
pub struct CompressReport {
    pub mode: ContainerMode,
    pub original_size: u64,
    pub compressed_size: u64,
    pub elapsed_s: f64,
    pub segments: Vec<SegmentLog>,
}

impl CompressReport {
    /// Compressed / original size (0 for empty inputs).
    pub fn ratio(&self) -> f64 {
        if self.original_size == 0 {
            0.0
        } else {
            self.compressed_size as f64 / self.original_size as f64
        }
    }
}

/// Outcome of a decompression call.
#[derive(Debug, Clone, Serialize)]
pub struct DecompressReport {
    pub version: u8,
    pub mode: ContainerMode,
    pub original_size: u64,
    pub compressed_size: u64,
    pub segment_count: usize,
    pub elapsed_s: f64,
}

pub(crate) fn compress_source_to(
    source: &dyn SegmentSource,
    name_hint: &Path,
    mode: ContainerMode,
    options: &CompressOptions,
    observer: &dyn ProgressObserver,
    writer: &mut AtomicWriter,
) -> Result<CompressReport, ArchiveError> {
    let started = Instant::now();
    let total = source.len();
    if total > MAX_OUTPUT_SIZE {
        return Err(ArchiveError::OutputTooLarge);
    }
    let mut probe = vec![0u8; total.min(PLAN_HEADER_PROBE as u64) as usize];
    source.read_at(0, &mut probe)?;
    let plan = plan_for_input(name_hint, &probe, total, options.segment_size)?;
    let segment_count =
        u16::try_from(plan.len()).map_err(|_| ArchiveError::TooManySegments(plan.len()))?;

    writer.write_all_bytes(&ContainerHeader::new(mode, segment_count).to_bytes())?;
    writer.write_all_bytes(&vec![0u8; plan.len() * DESCRIPTOR_LEN])?;

    let analysis = CpuAnalysis;
    let threads = options.effective_threads(plan.len());
    let mut descriptors = Vec::with_capacity(plan.len());
    let mut logs = Vec::with_capacity(plan.len());
    let mut payload_offset = (HEADER_LEN + plan.len() * DESCRIPTOR_LEN) as u64;
    let mut processed = 0u64;
    let mut boundaries = plan.iter().enumerate();

    run_ordered(
        threads,
        || {
            if observer.is_cancelled() {
                return Err(ArchiveError::Cancelled);
            }
            let Some((index, boundary)) = boundaries.next() else {
                return Ok(None);
            };
            let mut data = vec![0u8; boundary.size];
            source.read_at(boundary.offset, &mut data)?;
            Ok(Some((index, data)))
        },
        |(index, data): (usize, Vec<u8>)| {
            encode_segment_payload_with(
                index,
                &data,
                name_hint,
                options.selection,
                &analysis as &dyn AnalysisEngine,
                options.store_incompressible,
            )
        },
        |segment: EncodedSegment| {
            let EncodedSegment {
                descriptor,
                payload,
                mut log,
            } = segment;
            writer.write_all_bytes(&payload)?;
            log.payload_offset = payload_offset;
            payload_offset += payload.len() as u64;
            processed += log.original_size;
            observer.on_segment(&log);
            observer.on_progress(processed, total);
            descriptors.push(descriptor);
            logs.push(log);
            Ok(())
        },
    )?;

    let table: Vec<u8> = descriptors
        .iter()
        .flat_map(|descriptor| descriptor.to_bytes())
        .collect();
    writer.write_at(HEADER_LEN as u64, &table)?;

    Ok(CompressReport {
        mode,
        original_size: total,
        compressed_size: payload_offset,
        elapsed_s: started.elapsed().as_secs_f64(),
        segments: logs,
    })
}

/// Compresses any [`SegmentSource`] into a `.jan` container at `output`.
pub fn compress_source(
    source: &dyn SegmentSource,
    name_hint: &Path,
    mode: ContainerMode,
    output: &Path,
    options: &CompressOptions,
    observer: &dyn ProgressObserver,
) -> Result<CompressReport, ArchiveError> {
    let mut writer = AtomicWriter::create(output)?;
    let report = compress_source_to(source, name_hint, mode, options, observer, &mut writer)?;
    writer.commit()?;
    Ok(report)
}

/// Compresses one file into a `.jan` container (atomic replace of `output`).
pub fn compress_file(
    input: &Path,
    output: &Path,
    options: &CompressOptions,
    observer: &dyn ProgressObserver,
) -> Result<CompressReport, ArchiveError> {
    ensure_distinct(input, output)?;
    let source = FileSource::open(input)?;
    compress_source(
        &source,
        input,
        ContainerMode::SingleFile,
        output,
        options,
        observer,
    )
}

/// Compresses an in-memory buffer and returns the container bytes.
pub fn compress_bytes(
    data: &[u8],
    name_hint: &Path,
    options: &CompressOptions,
) -> Result<Vec<u8>, ArchiveError> {
    let directory =
        tempfile::tempdir().context(|| "cannot create temporary directory".to_string())?;
    let path = directory.path().join("buffer.jan");
    compress_source(
        &MemorySource::new(data),
        name_hint,
        ContainerMode::SingleFile,
        &path,
        options,
        &NoProgress,
    )?;
    std::fs::read(&path).context(|| format!("cannot read {}", path.display()))
}

/// One segment as seen by [`inspect_archive`].
#[derive(Debug, Clone, Serialize)]
pub struct SegmentInfo {
    pub index: usize,
    pub payload_offset: u64,
    pub algorithm: Algorithm,
    pub prefilter: Prefilter,
    pub compressed_size: u32,
    pub original_size: u32,
    pub crc32: u32,
}

/// Parsed and validated container metadata.
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveInfo {
    pub path: PathBuf,
    pub version: u8,
    pub mode: ContainerMode,
    pub file_size: u64,
    pub original_size: u64,
    pub segments: Vec<SegmentInfo>,
}

impl ArchiveInfo {
    /// Bytes occupied by headers and descriptor tables.
    pub fn overhead(&self) -> u64 {
        let payload: u64 = self
            .segments
            .iter()
            .map(|segment| u64::from(segment.compressed_size))
            .sum();
        self.file_size - payload
    }
}

struct ParsedTable {
    version: u8,
    mode: ContainerMode,
    descriptors: Vec<SegmentDescriptor>,
    payload_start: u64,
    file_size: u64,
    original_size: u64,
}

fn read_exact_or(
    reader: &mut impl Read,
    buffer: &mut [u8],
    what: &'static str,
) -> Result<(), ArchiveError> {
    reader.read_exact(buffer).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            ArchiveError::Truncated(what)
        } else {
            ArchiveError::io(format!("cannot read {what}"), error)
        }
    })
}

fn validate_descriptor(
    index: usize,
    descriptor: &SegmentDescriptor,
    version: u8,
) -> Result<(), ArchiveError> {
    let original_ok =
        descriptor.original_size >= 1 && descriptor.original_size as usize <= MAX_SEGMENT_SIZE;
    let payload_ok =
        descriptor.compressed_size >= 1 && descriptor.compressed_size <= MAX_PAYLOAD_SIZE;
    let algorithm_ok = descriptor.algorithm().is_some();
    let prefilter_ok = match descriptor.prefilter() {
        Some(Prefilter::Notation) => version >= VERSION_V3,
        Some(_) => true,
        None => false,
    };
    if original_ok && payload_ok && algorithm_ok && prefilter_ok {
        Ok(())
    } else {
        Err(ArchiveError::InvalidDescriptor { segment: index + 1 })
    }
}

fn parse_table(file: &mut BufReader<File>, file_size: u64) -> Result<ParsedTable, ArchiveError> {
    let mut header_bytes = [0u8; HEADER_LEN];
    read_exact_or(file, &mut header_bytes, "header")?;
    let header = ContainerHeader::parse(&header_bytes)?;
    if header.version != VERSION_V2 && header.version != VERSION_V3 {
        return Err(ArchiveError::UnsupportedVersion(header.version));
    }
    let mode = match header.mode() {
        Some(ContainerMode::DirectoryBundle) if header.version == VERSION_V2 => None,
        other => other,
    }
    .ok_or(ArchiveError::UnsupportedContainerMode(header.mode_byte))?;
    let count = usize::from(header.segment_count);

    let mut declared_total = None;
    let descriptors = match header.version {
        VERSION_V3 => {
            let mut table = vec![0u8; count * DESCRIPTOR_LEN];
            read_exact_or(file, &mut table, "segment table")?;
            table
                .as_chunks::<DESCRIPTOR_LEN>()
                .0
                .iter()
                .map(|bytes| SegmentDescriptor::parse(bytes))
                .collect::<Vec<_>>()
        }
        VERSION_V2 => {
            let mut total = [0u8; LEGACY_TOTAL_SIZE_LEN];
            read_exact_or(file, &mut total, "legacy total size")?;
            declared_total = Some(u64::from_le_bytes(total));
            let mut table = vec![0u8; count * LEGACY_DESCRIPTOR_LEN];
            read_exact_or(file, &mut table, "legacy segment table")?;
            table
                .as_chunks::<LEGACY_DESCRIPTOR_LEN>()
                .0
                .iter()
                .map(|bytes| SegmentDescriptor::parse_legacy(bytes))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ArchiveError::Corrupt("legacy descriptor out of range"))?
        }
        other => return Err(ArchiveError::UnsupportedVersion(other)),
    };

    for (index, descriptor) in descriptors.iter().enumerate() {
        validate_descriptor(index, descriptor, header.version)?;
    }
    let payload_start = file
        .stream_position()
        .context(|| "cannot query archive position".to_string())?;
    let payload_total: u64 = descriptors
        .iter()
        .map(|descriptor| u64::from(descriptor.compressed_size))
        .sum();
    if payload_start + payload_total != file_size {
        return Err(ArchiveError::Corrupt(
            "payload sizes do not match the archive size",
        ));
    }
    let original_size: u64 = descriptors
        .iter()
        .map(|descriptor| u64::from(descriptor.original_size))
        .sum();
    if original_size > MAX_OUTPUT_SIZE {
        return Err(ArchiveError::OutputTooLarge);
    }
    if declared_total.is_some_and(|declared| declared != original_size) {
        return Err(ArchiveError::Corrupt("legacy total size mismatch"));
    }
    Ok(ParsedTable {
        version: header.version,
        mode,
        descriptors,
        payload_start,
        file_size,
        original_size,
    })
}

fn open_archive(path: &Path) -> Result<(BufReader<File>, ParsedTable), ArchiveError> {
    let file = open_input(path)?;
    let file_size = file
        .metadata()
        .context(|| format!("cannot stat {}", path.display()))?
        .len();
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let table = parse_table(&mut reader, file_size)?;
    Ok((reader, table))
}

/// Reads and validates a container's header and segment table without decoding payloads.
pub fn inspect_archive(path: &Path) -> Result<ArchiveInfo, ArchiveError> {
    let (_, table) = open_archive(path)?;
    let mut offset = table.payload_start;
    let segments = table
        .descriptors
        .iter()
        .enumerate()
        .map(|(index, descriptor)| {
            let info = SegmentInfo {
                index,
                payload_offset: offset,
                algorithm: descriptor.algorithm().unwrap_or(Algorithm::Store),
                prefilter: descriptor.prefilter().unwrap_or(Prefilter::None),
                compressed_size: descriptor.compressed_size,
                original_size: descriptor.original_size,
                crc32: descriptor.crc32,
            };
            offset += u64::from(descriptor.compressed_size);
            info
        })
        .collect();
    Ok(ArchiveInfo {
        path: path.to_path_buf(),
        version: table.version,
        mode: table.mode,
        file_size: table.file_size,
        original_size: table.original_size,
        segments,
    })
}

/// Returns the container mode stored in an archive header.
pub fn archive_mode(path: &Path) -> Result<ContainerMode, ArchiveError> {
    Ok(open_archive(path)?.1.mode)
}

fn backend_decode(
    algorithm: Algorithm,
    payload: &[u8],
    limit: usize,
    exact: bool,
) -> Result<Vec<u8>, ArchiveError> {
    match algorithm {
        Algorithm::Store => {
            if payload.len() > limit || (exact && payload.len() != limit) {
                return Err(ArchiveError::Corrupt("stored payload size mismatch"));
            }
            Ok(payload.to_vec())
        }
        Algorithm::BrotliL11 => brotli_decompress(payload, limit, exact),
        Algorithm::LzmaUltra => lzma_decompress(payload, limit, exact),
    }
}

fn read_varint(payload: &[u8], cursor: &mut usize) -> Result<usize, ArchiveError> {
    let rest = payload
        .get(*cursor..)
        .ok_or(ArchiveError::Truncated("notation framing"))?;
    let (value, consumed) = decode_unsigned(rest)?;
    *cursor += consumed;
    Ok(value as usize)
}

/// Decodes one segment payload described by `descriptor` and verifies size and CRC.
pub fn decode_segment_payload(
    index: usize,
    descriptor: &SegmentDescriptor,
    payload: &[u8],
) -> Result<Vec<u8>, ArchiveError> {
    let failed = |error: ArchiveError| match error {
        ArchiveError::Io { .. } => error,
        other => ArchiveError::SegmentFailed {
            segment: index + 1,
            reason: other.to_string(),
        },
    };
    let algorithm = descriptor
        .algorithm()
        .ok_or(ArchiveError::InvalidDescriptor { segment: index + 1 })?;
    let prefilter = descriptor
        .prefilter()
        .ok_or(ArchiveError::InvalidDescriptor { segment: index + 1 })?;
    let original = descriptor.original_size as usize;

    let decoded = match prefilter {
        Prefilter::None => backend_decode(algorithm, payload, original, true).map_err(failed)?,
        Prefilter::Rle => {
            let inner = backend_decode(algorithm, payload, original.saturating_mul(2), false)
                .map_err(failed)?;
            undo_rle(&inner, original).map_err(failed)?
        }
        Prefilter::Delta => {
            let inner = backend_decode(algorithm, payload, original, true).map_err(failed)?;
            undo_delta(&inner)
        }
        Prefilter::Notation => {
            let mut cursor = 0;
            let vocab_len = read_varint(payload, &mut cursor).map_err(failed)?;
            let vocab = payload
                .get(cursor..cursor.saturating_add(vocab_len))
                .ok_or_else(|| failed(ArchiveError::Truncated("notation vocabulary")))?;
            cursor += vocab_len;
            let body_len = read_varint(payload, &mut cursor).map_err(failed)?;
            if body_len == 0 || body_len > MAX_NOTATION_SIZE {
                return Err(failed(ArchiveError::Corrupt(
                    "notation body size out of range",
                )));
            }
            let stream = payload
                .get(cursor..)
                .ok_or_else(|| failed(ArchiveError::Truncated("notation stream")))?;
            let body = backend_decode(algorithm, stream, body_len, true).map_err(failed)?;
            decode_segment(&body, vocab, original).map_err(|error| failed(error.into()))?
        }
    };
    if decoded.len() != original {
        return Err(ArchiveError::SegmentFailed {
            segment: index + 1,
            reason: format!("decoded {} bytes, expected {original}", decoded.len()),
        });
    }
    if crc32(&decoded) != descriptor.crc32 {
        return Err(ArchiveError::CrcMismatch { segment: index + 1 });
    }
    Ok(decoded)
}

/// Reads verified segments on demand. A listing asks for one segment at a time.
/// Full reads decode at most one batch of workers ahead of the consumer.
pub(crate) struct DecodedArchive<'a> {
    reader: BufReader<File>,
    table: ParsedTable,
    next: usize,
    workers: Option<rayon::ThreadPool>,
    ready: std::vec::IntoIter<Result<Vec<u8>, ArchiveError>>,
    current: Cursor<Vec<u8>>,
    consumed: u64,
    observer: &'a dyn ProgressObserver,
    started: Instant,
    failure: Option<ArchiveError>,
}

impl<'a> DecodedArchive<'a> {
    pub(crate) fn open(
        path: &Path,
        threads: usize,
        observer: &'a dyn ProgressObserver,
    ) -> Result<Self, ArchiveError> {
        let started = Instant::now();
        let (reader, table) = open_archive(path)?;
        let count = if threads == 0 {
            default_threads()
        } else {
            threads
        }
        .min(table.descriptors.len())
        .min(16);
        let workers = if count > 1 {
            Some(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(count)
                    .build()
                    .map_err(|error| ArchiveError::Backend(format!("decoder workers: {error}")))?,
            )
        } else {
            None
        };
        Ok(Self {
            reader,
            table,
            next: 0,
            workers,
            ready: Vec::new().into_iter(),
            current: Cursor::default(),
            consumed: 0,
            observer,
            started,
            failure: None,
        })
    }

    pub(crate) fn mode(&self) -> ContainerMode {
        self.table.mode
    }

    pub(crate) fn remaining(&self) -> u64 {
        self.table.original_size - self.consumed
    }

    pub(crate) fn report(&self) -> DecompressReport {
        DecompressReport {
            version: self.table.version,
            mode: self.table.mode,
            original_size: self.table.original_size,
            compressed_size: self.table.file_size,
            segment_count: self.table.descriptors.len(),
            elapsed_s: self.started.elapsed().as_secs_f64(),
        }
    }

    fn next_segment(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        if self.ready.len() == 0 && self.next == self.table.descriptors.len() {
            return Ok(None);
        }
        if self.observer.is_cancelled() {
            return Err(ArchiveError::Cancelled);
        }
        if let Some(result) = self.ready.next() {
            return result.map(Some);
        }
        let count = self
            .workers
            .as_ref()
            .map_or(1, rayon::ThreadPool::current_num_threads);
        let end = (self.next + count).min(self.table.descriptors.len());
        let mut jobs = Vec::with_capacity(end - self.next);
        for index in self.next..end {
            let descriptor = self.table.descriptors[index];
            let mut payload = vec![0u8; descriptor.compressed_size as usize];
            read_exact_or(&mut self.reader, &mut payload, "segment payload")?;
            jobs.push((index, descriptor, payload));
        }
        self.next = end;
        let decode = |(index, descriptor, payload): (usize, SegmentDescriptor, Vec<u8>)| {
            decode_segment_payload(index, &descriptor, &payload)
        };
        if let Some(pool) = &self.workers {
            let results = pool.install(|| jobs.into_par_iter().map(decode).collect::<Vec<_>>());
            self.ready = results.into_iter();
            self.ready.next().transpose()
        } else {
            jobs.pop().map(decode).transpose()
        }
    }

    /// Keep the segment error (including its number) when a manifest parser
    /// maps an underlying read error to a generic truncated-entry message.
    pub(crate) fn read_with<T>(
        &mut self,
        consume: impl FnOnce(&mut Self) -> Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        let result = consume(self);
        match self.failure.take() {
            Some(error) => Err(error),
            None => result,
        }
    }

    pub(crate) fn copy_to(&mut self, sink: &mut dyn Write) -> Result<(), ArchiveError> {
        while let Some(bytes) = self.next_segment()? {
            sink.write_all(&bytes)
                .context(|| "cannot write decoded output".to_string())?;
            self.consumed += bytes.len() as u64;
            self.observer
                .on_progress(self.consumed, self.table.original_size);
        }
        sink.flush()
            .context(|| "cannot flush decoded output".to_string())
    }
}

impl Read for DecodedArchive<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.current.position() == self.current.get_ref().len() as u64 {
            self.current = Cursor::default();
            match self.next_segment() {
                Ok(Some(bytes)) => self.current = Cursor::new(bytes),
                Ok(None) => return Ok(0),
                Err(error) => {
                    let message = error.to_string();
                    self.failure = Some(error);
                    return Err(std::io::Error::other(message));
                }
            }
        }
        let count = self.current.read(buf)?;
        self.consumed += count as u64;
        if self.current.position() == self.current.get_ref().len() as u64 {
            self.observer
                .on_progress(self.consumed, self.table.original_size);
        }
        Ok(count)
    }
}

/// Decodes the archive at `input` into `sink`, segment by segment, in order.
pub fn decompress_to_writer(
    input: &Path,
    sink: &mut dyn Write,
    threads: usize,
    observer: &dyn ProgressObserver,
) -> Result<DecompressReport, ArchiveError> {
    let mut decoded = DecodedArchive::open(input, threads, observer)?;
    decoded.copy_to(sink)?;
    Ok(decoded.report())
}

/// Decompresses a single-file container to `output` (atomic, never leaves partial output).
pub fn decompress_file(
    input: &Path,
    output: &Path,
    threads: usize,
    observer: &dyn ProgressObserver,
) -> Result<DecompressReport, ArchiveError> {
    ensure_distinct(input, output)?;
    let mut decoded = DecodedArchive::open(input, threads, observer)?;
    if decoded.mode() != ContainerMode::SingleFile {
        return Err(ArchiveError::WrongContainerKind {
            expected: "single-file",
            found: "directory-bundle",
        });
    }
    let mut writer = AtomicWriter::create(output)?;
    decoded.copy_to(&mut writer)?;
    writer.commit()?;
    Ok(decoded.report())
}

/// Decompresses container bytes held in memory.
pub fn decompress_bytes(archive: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    let directory =
        tempfile::tempdir().context(|| "cannot create temporary directory".to_string())?;
    let path = directory.path().join("buffer.jan");
    std::fs::write(&path, archive).context(|| format!("cannot write {}", path.display()))?;
    let mut output = Vec::new();
    decompress_to_writer(&path, &mut output, 1, &NoProgress)?;
    Ok(output)
}

/// Current container version written by this crate.
pub const fn container_version() -> u8 {
    CURRENT_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_text(lines: usize) -> Vec<u8> {
        let mut text = Vec::new();
        for index in 0..lines {
            text.extend_from_slice(
                format!("{{\"id\": {index}, \"name\": \"item_{index}\", \"active\": true, \"score\": {}.5}}\n", index % 97)
                    .as_bytes(),
            );
        }
        text
    }

    #[test]
    fn round_trip_in_memory_with_many_segments() {
        let data = sample_text(20_000);
        let options = CompressOptions {
            threads: 3,
            segment_size: 64 * 1024,
            ..CompressOptions::default()
        };
        let archive = compress_bytes(&data, Path::new("data.json"), &options).unwrap();
        assert!(archive.len() < data.len() / 4);
        assert_eq!(decompress_bytes(&archive).unwrap(), data);
    }

    #[test]
    fn empty_input_produces_header_only() {
        let archive = compress_bytes(&[], Path::new("e"), &CompressOptions::default()).unwrap();
        assert_eq!(archive.len(), HEADER_LEN);
        assert!(decompress_bytes(&archive).unwrap().is_empty());
    }

    #[test]
    fn flipped_payload_byte_is_detected() {
        let data = sample_text(500);
        let mut archive =
            compress_bytes(&data, Path::new("d.txt"), &CompressOptions::default()).unwrap();
        let last = archive.len() - 3;
        archive[last] ^= 0x55;
        assert!(decompress_bytes(&archive).is_err());
    }

    #[test]
    fn truncated_archive_is_rejected() {
        let data = sample_text(500);
        let archive =
            compress_bytes(&data, Path::new("d.txt"), &CompressOptions::default()).unwrap();
        for cut in [3, HEADER_LEN + 5, archive.len() - 1] {
            assert!(decompress_bytes(&archive[..cut]).is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn invalid_descriptor_is_rejected() {
        let data = sample_text(50);
        let mut archive =
            compress_bytes(&data, Path::new("d.txt"), &CompressOptions::default()).unwrap();
        archive[HEADER_LEN] = 9;
        assert!(matches!(
            decompress_bytes(&archive),
            Err(ArchiveError::InvalidDescriptor { segment: 1 })
        ));
    }

    #[test]
    fn oversized_segment_option_is_rejected() {
        let options = CompressOptions {
            segment_size: MAX_SEGMENT_SIZE + 1,
            ..CompressOptions::default()
        };
        assert!(matches!(
            compress_bytes(b"abc", Path::new("x"), &options),
            Err(ArchiveError::InvalidSegmentSize(_))
        ));
    }

    #[test]
    fn refuses_oversized_streams_before_reading_any_data() {
        struct SizedSource(u64);
        impl SegmentSource for SizedSource {
            fn len(&self) -> u64 {
                self.0
            }
            fn read_at(&self, _: u64, _: &mut [u8]) -> Result<(), ArchiveError> {
                Err(ArchiveError::Cancelled)
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("existing.jan");
        std::fs::write(&output, b"preserve").unwrap();
        let attempt = |size| {
            compress_source(
                &SizedSource(size),
                Path::new(""),
                ContainerMode::DirectoryBundle,
                &output,
                &CompressOptions::default(),
                &NoProgress,
            )
        };
        assert!(matches!(
            attempt(MAX_OUTPUT_SIZE),
            Err(ArchiveError::Cancelled)
        ));
        assert!(matches!(
            attempt(MAX_OUTPUT_SIZE + 1),
            Err(ArchiveError::OutputTooLarge)
        ));
        assert_eq!(std::fs::read(&output).unwrap(), b"preserve");
    }

    #[test]
    fn cancellation_stops_compression() {
        struct Cancel;
        impl ProgressObserver for Cancel {
            fn is_cancelled(&self) -> bool {
                true
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("x.jan");
        let data = sample_text(100);
        let result = compress_source(
            &MemorySource::new(&data),
            Path::new("x"),
            ContainerMode::SingleFile,
            &output,
            &CompressOptions::default(),
            &Cancel,
        );
        assert!(matches!(result, Err(ArchiveError::Cancelled)));
        assert!(!output.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
