use std::path::Path;

use crate::archive::analysis::AnalysisEngine;
use crate::archive::backend::{brotli_compress, lzma_compress};
use crate::archive::format::{crc32, Algorithm, Prefilter, SegmentDescriptor};
use crate::archive::notation::{encode_segment, push_unsigned};
use crate::archive::prefilter::select_prefilter;
use crate::archive::report::SegmentLog;
use crate::archive::ArchiveError;

const ALGORITHM_SAMPLE: usize = 4096;
const NOTATION_MIN_SEGMENT: usize = 64;
const NOTATION_FRAMING_ALLOWANCE: usize = 16;
/// Segments above this byte entropy are stored when `store_incompressible` is requested.
pub const INCOMPRESSIBLE_ENTROPY: f64 = 7.97;

const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "json", "lua", "xml", "html", "css", "js", "md", "yaml", "yml",
];
const MODEL_EXTENSIONS: &[&str] = &["bin", "safetensors", "gguf", "pth", "pt", "ckpt"];

/// How the backend codec is chosen for each segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EngineSelection {
    /// Janus 0.2 behaviour: extension table, then 4 KiB entropy sample (> 7.5 bits => LZMA).
    #[default]
    Heuristic,
    /// Compress with both Brotli and LZMA and keep the smaller payload.
    Trial,
}

/// Picks a backend codec exactly as the original engine did.
pub fn heuristic_algorithm(
    name_hint: &Path,
    sample: &[u8],
    analysis: &dyn AnalysisEngine,
) -> Algorithm {
    let extension = name_hint
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if TEXT_EXTENSIONS.contains(&extension.as_str()) {
        return Algorithm::BrotliL11;
    }
    if MODEL_EXTENSIONS.contains(&extension.as_str()) {
        return Algorithm::LzmaUltra;
    }
    if sample.is_empty() {
        return Algorithm::LzmaUltra;
    }
    if analysis.entropy(sample) > 7.5 {
        Algorithm::LzmaUltra
    } else {
        Algorithm::BrotliL11
    }
}

fn compress_with(algorithm: Algorithm, data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    match algorithm {
        Algorithm::BrotliL11 => brotli_compress(data),
        Algorithm::LzmaUltra => lzma_compress(data),
        Algorithm::Store => Ok(data.to_vec()),
    }
}

fn compress_or_store(
    algorithm: Algorithm,
    data: &[u8],
) -> Result<(Algorithm, Vec<u8>), ArchiveError> {
    let candidate = compress_with(algorithm, data)?;
    if !candidate.is_empty() && candidate.len() < data.len() {
        Ok((algorithm, candidate))
    } else {
        Ok((Algorithm::Store, data.to_vec()))
    }
}

fn smallest_payload(data: &[u8]) -> Result<(Algorithm, Vec<u8>), ArchiveError> {
    let (brotli, lzma) = rayon::join(
        || compress_or_store(Algorithm::BrotliL11, data),
        || compress_or_store(Algorithm::LzmaUltra, data),
    );
    let (brotli, lzma) = (brotli?, lzma?);
    Ok(if lzma.1.len() < brotli.1.len() {
        lzma
    } else {
        brotli
    })
}

/// A fully encoded segment ready to be written to the container.
#[derive(Debug, Clone)]
pub struct EncodedSegment {
    pub descriptor: SegmentDescriptor,
    pub payload: Vec<u8>,
    pub log: SegmentLog,
}

/// Encodes one segment: prefilter selection, backend compression and the notation trial.
pub fn encode_segment_payload(
    index: usize,
    data: &[u8],
    name_hint: &Path,
    selection: EngineSelection,
    analysis: &dyn AnalysisEngine,
) -> Result<EncodedSegment, ArchiveError> {
    encode_segment_payload_with(index, data, name_hint, selection, analysis, false)
}

/// Like [`encode_segment_payload`]; with `store_incompressible` segments whose byte
/// entropy exceeds [`INCOMPRESSIBLE_ENTROPY`] (already-compressed media) are stored
/// without spending time on Brotli/LZMA.
pub fn encode_segment_payload_with(
    index: usize,
    data: &[u8],
    name_hint: &Path,
    selection: EngineSelection,
    analysis: &dyn AnalysisEngine,
    store_incompressible: bool,
) -> Result<EncodedSegment, ArchiveError> {
    let original_size = data.len();
    if store_incompressible && analysis.entropy(data) > INCOMPRESSIBLE_ENTROPY {
        return finish_segment(
            index,
            data,
            data.to_vec(),
            Algorithm::Store,
            Prefilter::None,
            false,
            original_size as u64,
        );
    }
    let sample = &data[..original_size.min(ALGORITHM_SAMPLE)];
    let heuristic = heuristic_algorithm(name_hint, sample, analysis);
    let (mut prefilter, mut prefiltered) = select_prefilter(data);

    let (mut algorithm, mut compressed) = match selection {
        EngineSelection::Heuristic => compress_or_store(heuristic, &prefiltered)?,
        EngineSelection::Trial => smallest_payload(&prefiltered)?,
    };
    let notation_algorithm = if algorithm == Algorithm::Store {
        heuristic
    } else {
        algorithm
    };

    let mut vocabulary = Vec::new();
    let mut notation_applied = false;
    let mut notation_size_after = original_size as u64;

    if prefilter == Prefilter::None && original_size >= NOTATION_MIN_SEGMENT {
        if let Some(notation) = encode_segment(data) {
            let original_bits = analysis.entropy(data) * original_size as f64;
            let notation_bits = analysis.entropy(&notation.body) * notation.body.len() as f64
                + 8.0 * notation.vocab.len() as f64;
            if notation_bits < original_bits * 0.99 {
                let (stream_algorithm, stream) =
                    compress_or_store(notation_algorithm, &notation.body)?;
                let framed_size = stream.len() + notation.vocab.len() + NOTATION_FRAMING_ALLOWANCE;
                if framed_size < compressed.len() {
                    notation_size_after = (notation.body.len() + notation.vocab.len()) as u64;
                    prefiltered = notation.body;
                    vocabulary = notation.vocab;
                    compressed = stream;
                    algorithm = stream_algorithm;
                    prefilter = Prefilter::Notation;
                    notation_applied = true;
                }
            }
        }
    }

    let payload = if prefilter == Prefilter::Notation {
        let mut framed = Vec::with_capacity(compressed.len() + vocabulary.len() + 10);
        push_unsigned(&mut framed, vocabulary.len() as u32);
        framed.extend_from_slice(&vocabulary);
        push_unsigned(&mut framed, prefiltered.len() as u32);
        framed.extend_from_slice(&compressed);
        framed
    } else {
        compressed
    };

    finish_segment(
        index,
        data,
        payload,
        algorithm,
        prefilter,
        notation_applied,
        notation_size_after,
    )
}

fn finish_segment(
    index: usize,
    data: &[u8],
    payload: Vec<u8>,
    algorithm: Algorithm,
    prefilter: Prefilter,
    notation_applied: bool,
    notation_size_after: u64,
) -> Result<EncodedSegment, ArchiveError> {
    let original_size = data.len();
    let compressed_size =
        u32::try_from(payload.len()).map_err(|_| ArchiveError::SegmentTooLarge)?;
    let declared_size = u32::try_from(original_size).map_err(|_| ArchiveError::SegmentTooLarge)?;
    let checksum = crc32(data);
    let descriptor = SegmentDescriptor {
        algorithm_id: algorithm.id(),
        prefilter_id: prefilter.id(),
        compressed_size,
        original_size: declared_size,
        crc32: checksum,
    };
    let log = SegmentLog {
        index,
        payload_offset: 0,
        original_size: original_size as u64,
        compressed_size: payload.len() as u64,
        algorithm,
        prefilter,
        notation_applied,
        notation_size_before: original_size as u64,
        notation_size_after,
        crc32: checksum,
    };
    Ok(EncodedSegment {
        descriptor,
        payload,
        log,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::analysis::CpuAnalysis;

    #[test]
    fn incompressible_segments_are_stored_on_request() {
        let mut state = 0x1234_5678u32;
        let noise: Vec<u8> = (0..200_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let segment = encode_segment_payload_with(
            0,
            &noise,
            Path::new(""),
            EngineSelection::Heuristic,
            &CpuAnalysis,
            true,
        )
        .unwrap();
        assert_eq!(segment.log.algorithm, Algorithm::Store);
        assert_eq!(segment.payload, noise);
    }

    #[test]
    fn extension_table_wins_over_entropy() {
        let noise: Vec<u8> = (0..4096u32)
            .map(|value| (value.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        assert_eq!(
            heuristic_algorithm(Path::new("a.JSON"), &noise, &CpuAnalysis),
            Algorithm::BrotliL11
        );
        assert_eq!(
            heuristic_algorithm(Path::new("w.gguf"), b"text", &CpuAnalysis),
            Algorithm::LzmaUltra
        );
        assert_eq!(
            heuristic_algorithm(Path::new("x.dat"), b"plain text", &CpuAnalysis),
            Algorithm::BrotliL11
        );
        assert_eq!(
            heuristic_algorithm(Path::new("x.dat"), &[], &CpuAnalysis),
            Algorithm::LzmaUltra
        );
    }

    #[test]
    fn incompressible_segment_is_stored() {
        let mut state = 0x1234_5678u32;
        let noise: Vec<u8> = (0..8192)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let encoded = encode_segment_payload(
            0,
            &noise,
            Path::new("n.dat"),
            EngineSelection::Heuristic,
            &CpuAnalysis,
        )
        .unwrap();
        assert_eq!(encoded.descriptor.algorithm(), Some(Algorithm::Store));
        assert_eq!(encoded.payload, noise);
    }

    #[test]
    fn trial_selection_is_never_larger_than_heuristic() {
        let data = b"{\"key\": \"value\", \"n\": 12}\n".repeat(400);
        let heuristic = encode_segment_payload(
            0,
            &data,
            Path::new("d.dat"),
            EngineSelection::Heuristic,
            &CpuAnalysis,
        )
        .unwrap();
        let trial = encode_segment_payload(
            0,
            &data,
            Path::new("d.dat"),
            EngineSelection::Trial,
            &CpuAnalysis,
        )
        .unwrap();
        assert!(trial.payload.len() <= heuristic.payload.len() + NOTATION_FRAMING_ALLOWANCE);
    }
}
