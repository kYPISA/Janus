use std::path::Path;

use crate::archive::format::{DEFAULT_SEGMENT_SIZE, MAX_SEGMENT_SIZE};
use crate::archive::ArchiveError;

const GGUF_ESTIMATED_HEADER: usize = 1024;

/// A contiguous byte range of the input that becomes one container segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentBoundary {
    pub offset: u64,
    pub size: usize,
}

/// Input layout detected from the file name and its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    Generic,
    Safetensors,
    Gguf,
}

fn lowercase_extension(path: &Path) -> String {
    path.extension()
        .map(|extension| format!(".{}", extension.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Detects safetensors / GGUF model files by extension or magic bytes.
pub fn detect_format(path: &Path, header: &[u8]) -> FileFormat {
    match lowercase_extension(path).as_str() {
        ".safetensors" => FileFormat::Safetensors,
        ".gguf" => FileFormat::Gguf,
        _ if header.starts_with(b"GGUF") => FileFormat::Gguf,
        _ => FileFormat::Generic,
    }
}

/// Splits `total_size` bytes into evenly sized segments no larger than `target`.
pub fn plan_segments(total_size: u64, target: usize) -> Result<Vec<SegmentBoundary>, ArchiveError> {
    if target == 0 || target > MAX_SEGMENT_SIZE {
        return Err(ArchiveError::InvalidSegmentSize(target));
    }
    if total_size == 0 {
        return Ok(Vec::new());
    }
    let target = target as u64;
    if total_size <= target {
        return Ok(vec![SegmentBoundary {
            offset: 0,
            size: total_size as usize,
        }]);
    }
    let count = total_size.div_ceil(target);
    if count > u64::from(u16::MAX) {
        return Err(ArchiveError::TooManySegments(
            usize::try_from(count).unwrap_or(usize::MAX),
        ));
    }
    let base = total_size / count;
    let remainder = total_size % count;
    let mut offset = 0;
    let mut segments = Vec::with_capacity(count as usize);
    for index in 0..count {
        let size = base + u64::from(index < remainder);
        segments.push(SegmentBoundary {
            offset,
            size: size as usize,
        });
        offset += size;
    }
    Ok(segments)
}

fn shift_segments(
    segments: Vec<SegmentBoundary>,
    by: u64,
) -> impl Iterator<Item = SegmentBoundary> {
    segments.into_iter().map(move |segment| SegmentBoundary {
        offset: segment.offset + by,
        size: segment.size,
    })
}

/// Keeps the safetensors JSON header in its own segment.
pub fn split_safetensors(
    header: &[u8],
    total_size: u64,
    target: usize,
) -> Result<Vec<SegmentBoundary>, ArchiveError> {
    if total_size < 8 || header.len() < 8 {
        return plan_segments(total_size, target);
    }
    let mut length_bytes = [0u8; 8];
    length_bytes.copy_from_slice(&header[..8]);
    let json_length = u64::from_le_bytes(length_bytes);
    if json_length == 0
        || json_length > total_size - 8
        || json_length > (MAX_SEGMENT_SIZE - 8) as u64
    {
        return plan_segments(total_size, target);
    }
    let header_end = 8 + json_length;
    let mut segments = vec![SegmentBoundary {
        offset: 0,
        size: header_end as usize,
    }];
    segments.extend(shift_segments(
        plan_segments(total_size - header_end, target)?,
        header_end,
    ));
    Ok(segments)
}

/// Keeps an estimated GGUF metadata header (1 KiB) in its own segment.
pub fn split_gguf(
    header: &[u8],
    total_size: u64,
    target: usize,
) -> Result<Vec<SegmentBoundary>, ArchiveError> {
    if total_size < 16 || header.len() < 8 {
        return plan_segments(total_size, target);
    }
    let version = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if version > 10 {
        return plan_segments(total_size, target);
    }
    let header_size = (GGUF_ESTIMATED_HEADER as u64).min(total_size);
    let mut segments = vec![SegmentBoundary {
        offset: 0,
        size: header_size as usize,
    }];
    if total_size > header_size {
        segments.extend(shift_segments(
            plan_segments(total_size - header_size, target)?,
            header_size,
        ));
    }
    Ok(segments)
}

/// Plans segments for an input, honouring model-file layouts.
pub fn plan_for_input(
    path: &Path,
    header: &[u8],
    total_size: u64,
    target: usize,
) -> Result<Vec<SegmentBoundary>, ArchiveError> {
    match detect_format(path, header) {
        FileFormat::Safetensors => split_safetensors(header, total_size, target),
        FileFormat::Gguf => split_gguf(header, total_size, target),
        FileFormat::Generic => plan_segments(total_size, target),
    }
}

/// Default segment size used by the CLI and library (8 MiB).
pub const fn default_segment_size() -> usize {
    DEFAULT_SEGMENT_SIZE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_covers(segments: &[SegmentBoundary], total: u64, limit: usize) {
        let mut offset = 0;
        for segment in segments {
            assert_eq!(segment.offset, offset);
            assert!(segment.size > 0 && segment.size <= limit);
            offset += segment.size as u64;
        }
        assert_eq!(offset, total);
    }

    #[test]
    fn rejects_invalid_targets() {
        assert!(plan_segments(1, 0).is_err());
        assert!(plan_segments(1, MAX_SEGMENT_SIZE + 1).is_err());
        assert!(matches!(
            plan_segments(u64::MAX, 1),
            Err(ArchiveError::TooManySegments(_))
        ));
    }

    #[test]
    fn segment_counts_match_original_engine() {
        let chunk = DEFAULT_SEGMENT_SIZE as u64;
        for size in [0, 1, chunk, chunk + 1, chunk * 2 + 1] {
            let segments = plan_segments(size, DEFAULT_SEGMENT_SIZE).unwrap();
            assert_eq!(segments.len() as u64, size.div_ceil(chunk));
            assert_covers(&segments, size, DEFAULT_SEGMENT_SIZE);
        }
    }

    #[test]
    fn segments_are_balanced() {
        let segments = plan_segments(10, 4).unwrap();
        let sizes: Vec<usize> = segments.iter().map(|segment| segment.size).collect();
        assert_eq!(sizes, vec![4, 3, 3]);
    }

    #[test]
    fn safetensors_header_gets_its_own_segment() {
        let json = br#"{"a":1}"#;
        let mut header = (json.len() as u64).to_le_bytes().to_vec();
        header.extend_from_slice(json);
        let total = header.len() as u64 + 100;
        let segments = split_safetensors(&header, total, 64).unwrap();
        assert_eq!(segments[0].size, 8 + json.len());
        assert_covers(&segments, total, 64);
    }

    #[test]
    fn gguf_detection_and_split() {
        let mut header = b"GGUF".to_vec();
        header.extend_from_slice(&3u32.to_le_bytes());
        header.resize(64, 0);
        assert_eq!(
            detect_format(Path::new("model.bin"), &header),
            FileFormat::Gguf
        );
        let segments = split_gguf(&header, 5000, 4096).unwrap();
        assert_eq!(segments[0].size, 1024);
        assert_covers(&segments, 5000, 4096);
        assert_eq!(
            detect_format(Path::new("MODEL.SafeTensors"), b""),
            FileFormat::Safetensors
        );
    }
}
