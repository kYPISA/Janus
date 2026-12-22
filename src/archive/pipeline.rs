use std::path::Path;

use crate::archive::analysis::AnalysisEngine;
use crate::archive::backend::{
    brotli_compress, fast_brotli, lzma_compress, BROTLI_QUALITY, FAST_QUALITY,
};
use crate::archive::format::{crc32, Algorithm, Prefilter, SegmentDescriptor};
use crate::archive::notation::{
    encode_segment, encode_templates, push_unsigned, EncodedSegment as NotationSegment,
};
use crate::archive::prefilter::{fast_prefilter, prefilter};
use crate::archive::report::SegmentLog;
use crate::archive::ArchiveError;

const ALGORITHM_SAMPLE: usize = 4096;
const NOTATION_MIN_SEGMENT: usize = 64;
const NOTATION_FRAMING_ALLOWANCE: usize = 16;
/// High-entropy media segments get a cheap pass before falling back to storage.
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
    /// Compare transforms, both Brotli settings and LZMA, then keep the smallest payload.
    Trial,
    /// Fast Brotli with a bounded extra trial for compact numeric templates.
    Fast,
}

/// Prefer the file extension when known, then use the entropy of the sample.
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

struct Payload {
    algorithm: Algorithm,
    brotli_quality: Option<i32>,
    bytes: Vec<u8>,
}

impl Payload {
    fn brotli(data: &[u8], quality: i32) -> Result<Self, ArchiveError> {
        let bytes = if quality == FAST_QUALITY {
            fast_brotli(data)?
        } else {
            brotli_compress(data)?
        };
        Ok(Self {
            algorithm: Algorithm::BrotliL11,
            brotli_quality: Some(quality),
            bytes,
        })
    }

    fn lzma(data: &[u8]) -> Result<Self, ArchiveError> {
        Ok(Self {
            algorithm: Algorithm::LzmaUltra,
            brotli_quality: None,
            bytes: lzma_compress(data)?,
        })
    }

    fn store(data: &[u8]) -> Self {
        Self {
            algorithm: Algorithm::Store,
            brotli_quality: None,
            bytes: data.to_vec(),
        }
    }

    fn smaller(self, other: Self) -> Self {
        if other.bytes.len() < self.bytes.len() {
            other
        } else {
            self
        }
    }
}

fn encode_payload(
    data: &[u8],
    selection: EngineSelection,
    heuristic: Algorithm,
) -> Result<Payload, ArchiveError> {
    let candidate = match selection {
        EngineSelection::Fast => Payload::brotli(data, FAST_QUALITY)?,
        // Segments already run in parallel. Keep the candidate encodes within
        // the requested worker count, including when --threads 1 is used.
        EngineSelection::Trial => Payload::brotli(data, BROTLI_QUALITY)?
            .smaller(Payload::lzma(data)?)
            .smaller(Payload::brotli(data, FAST_QUALITY)?),
        EngineSelection::Heuristic => match heuristic {
            Algorithm::BrotliL11 => Payload::brotli(data, BROTLI_QUALITY)?,
            Algorithm::LzmaUltra => Payload::lzma(data)?,
            Algorithm::Store => Payload::store(data),
        },
    };
    Ok(
        if candidate.bytes.is_empty() || candidate.bytes.len() >= data.len() {
            Payload::store(data)
        } else {
            candidate
        },
    )
}

struct Candidate {
    payload: Payload,
    filter: Prefilter,
    notation: Option<(&'static str, usize)>,
}

impl Candidate {
    fn new(payload: Payload, filter: Prefilter) -> Self {
        Self {
            payload,
            filter,
            notation: None,
        }
    }

    fn consider(&mut self, payload: Payload, filter: Prefilter) {
        if payload.bytes.len() < self.payload.bytes.len() {
            *self = Self::new(payload, filter);
        }
    }

    fn consider_notation(
        &mut self,
        notation: NotationSegment,
        mut stream: Payload,
        style: &'static str,
    ) {
        let size = stream.bytes.len() + notation.vocab.len() + NOTATION_FRAMING_ALLOWANCE;
        if size >= self.payload.bytes.len() {
            return;
        }
        let mut framed = Vec::with_capacity(size);
        push_unsigned(&mut framed, notation.vocab.len() as u32);
        framed.extend_from_slice(&notation.vocab);
        push_unsigned(&mut framed, notation.body.len() as u32);
        framed.extend_from_slice(&stream.bytes);
        stream.bytes = framed;
        self.payload = stream;
        self.filter = Prefilter::Notation;
        self.notation = Some((style, notation.body.len() + notation.vocab.len()));
    }

    fn try_templates(
        &mut self,
        data: &[u8],
        selection: EngineSelection,
    ) -> Result<(), ArchiveError> {
        let Some(notation) = encode_templates(data, false) else {
            return Ok(());
        };
        let mut stream = encode_payload(&notation.body, selection, Algorithm::BrotliL11)?;
        // A small numeric stream can be faster to compress with LZMA than
        // running a high-quality text pass over the original segment.
        if selection == EngineSelection::Fast
            && notation.body.len() <= 1024 * 1024
            && notation.body.len() * 3 <= data.len()
        {
            stream = stream.smaller(Payload::lzma(&notation.body)?);
        }
        self.consider_notation(notation, stream, "templates");
        if selection == EngineSelection::Trial {
            if let Some(fields) = encode_templates(data, true) {
                let stream = encode_payload(&fields.body, selection, Algorithm::BrotliL11)?;
                self.consider_notation(fields, stream, "templates-integers");
            }
        }
        Ok(())
    }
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

/// Like [`encode_segment_payload`]. With `store_incompressible`, media
/// segments above [`INCOMPRESSIBLE_ENTROPY`] get a fast pass by default.
pub fn encode_segment_payload_with(
    index: usize,
    data: &[u8],
    name_hint: &Path,
    selection: EngineSelection,
    analysis: &dyn AnalysisEngine,
    store_incompressible: bool,
) -> Result<EncodedSegment, ArchiveError> {
    let original_size = data.len();
    let fast = selection == EngineSelection::Fast
        || (selection == EngineSelection::Heuristic
            && store_incompressible
            && analysis.entropy(data) > INCOMPRESSIBLE_ENTROPY);

    // High byte entropy can also mean repeated copies of a compressed asset.
    // A quick pass catches those repeats without a full high-effort trial.
    if fast {
        let (filter, filtered) = fast_prefilter(data);
        let payload = encode_payload(&filtered, EngineSelection::Fast, Algorithm::BrotliL11)?;
        let mut best = Candidate::new(payload, filter);
        if selection == EngineSelection::Fast {
            best.try_templates(data, selection)?;
        }
        return finish_segment(index, data, best);
    }

    let sample = &data[..original_size.min(ALGORITHM_SAMPLE)];
    let heuristic = heuristic_algorithm(name_hint, sample, analysis);
    let (filter, prefiltered) = prefilter(data);
    let mut best = Candidate::new(encode_payload(&prefiltered, selection, heuristic)?, filter);

    if selection == EngineSelection::Trial {
        // A strong prefix can suggest a bad transform for the rest of the
        // segment. Compare the raw input and the distributed sample too.
        let (alternate, bytes) = fast_prefilter(data);
        if alternate != Prefilter::None && alternate != filter {
            best.consider(encode_payload(&bytes, selection, heuristic)?, alternate);
        }
        if filter != Prefilter::None {
            best.consider(encode_payload(data, selection, heuristic)?, Prefilter::None);
        }
        best.try_templates(data, selection)?;
    }

    if (filter == Prefilter::None || selection == EngineSelection::Trial)
        && original_size >= NOTATION_MIN_SEGMENT
    {
        if let Some(notation) = encode_segment(data) {
            let original_bits = analysis.entropy(data) * original_size as f64;
            let notation_bits = analysis.entropy(&notation.body) * notation.body.len() as f64
                + 8.0 * notation.vocab.len() as f64;
            if notation_bits < original_bits * 0.99 {
                let stream = encode_payload(&notation.body, selection, heuristic)?;
                best.consider_notation(notation, stream, "identifiers");
            }
        }
    }

    finish_segment(index, data, best)
}

fn finish_segment(
    index: usize,
    data: &[u8],
    best: Candidate,
) -> Result<EncodedSegment, ArchiveError> {
    let Payload {
        algorithm,
        brotli_quality,
        bytes: payload,
    } = best.payload;
    let prefilter = best.filter;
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
        brotli_quality,
        prefilter,
        notation_applied: best.notation.is_some(),
        notation_style: best.notation.map(|(style, _)| style),
        notation_size_before: original_size as u64,
        notation_size_after: best.notation.map_or(original_size, |(_, size)| size) as u64,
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
    fn fast_mode_finds_repeats_even_in_high_entropy_media() {
        let mut state = 0x72657374u32;
        let block: Vec<u8> = (0..32_768)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let data = block.repeat(8);
        assert!(CpuAnalysis.entropy(&data) > INCOMPRESSIBLE_ENTROPY);
        let encoded = encode_segment_payload_with(
            0,
            &data,
            Path::new("x.bin"),
            EngineSelection::Fast,
            &CpuAnalysis,
            true,
        )
        .unwrap();
        assert!(encoded.payload.len() < data.len() / 4);
        assert_eq!(encoded.log.brotli_quality, Some(FAST_QUALITY));
        assert_eq!(
            crate::archive::container::decode_segment_payload(
                0,
                &encoded.descriptor,
                &encoded.payload
            )
            .unwrap(),
            data
        );
    }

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
        assert!(trial.payload.len() <= heuristic.payload.len());
        let fast = encode_segment_payload(
            0,
            &data,
            Path::new("d.dat"),
            EngineSelection::Fast,
            &CpuAnalysis,
        )
        .unwrap();
        assert!(trial.payload.len() <= fast.payload.len());
    }
}
