use crate::archive::analysis::shannon_entropy;
use crate::archive::format::{Prefilter, MAX_SEGMENT_SIZE};
use crate::archive::ArchiveError;

const PREFILTER_SAMPLE_SIZE: usize = 256 * 1024;

/// Run-length encodes `source` as `(count, byte)` pairs.
///
/// Returns an exact copy of the input when the encoding would not be smaller,
/// mirroring the original engine's early bail-out.
pub fn apply_rle(source: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(source.len());
    let mut index = 0;
    while index < source.len() {
        let value = source[index];
        let mut count: u8 = 1;
        while index + 1 < source.len() && source[index + 1] == value && count < 255 {
            count += 1;
            index += 1;
        }
        encoded.push(count);
        encoded.push(value);
        if encoded.len() >= source.len() {
            return source.to_vec();
        }
        index += 1;
    }
    if encoded.len() >= source.len() {
        return source.to_vec();
    }
    encoded
}

/// Reverses [`apply_rle`], validating that the expansion matches `expected_size`.
pub fn undo_rle(source: &[u8], expected_size: usize) -> Result<Vec<u8>, ArchiveError> {
    if source.len() % 2 != 0 || expected_size > MAX_SEGMENT_SIZE {
        return Err(ArchiveError::CorruptPrefilter("invalid RLE length"));
    }
    let mut decoded = Vec::with_capacity(expected_size);
    for pair in source.chunks_exact(2) {
        let count = pair[0] as usize;
        if count == 0 || count > expected_size - decoded.len() {
            return Err(ArchiveError::CorruptPrefilter(
                "RLE expansion exceeds declared size",
            ));
        }
        decoded.resize(decoded.len() + count, pair[1]);
    }
    if decoded.len() != expected_size {
        return Err(ArchiveError::CorruptPrefilter("RLE size mismatch"));
    }
    Ok(decoded)
}

/// Byte-wise delta transform (`out[i] = in[i] - in[i-1]`).
pub fn apply_delta(source: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(source.len());
    let mut previous = 0u8;
    for (index, &byte) in source.iter().enumerate() {
        encoded.push(if index == 0 {
            byte
        } else {
            byte.wrapping_sub(previous)
        });
        previous = byte;
    }
    encoded
}

/// Reverses [`apply_delta`].
pub fn undo_delta(source: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(source.len());
    let mut accumulator = 0u8;
    for (index, &byte) in source.iter().enumerate() {
        accumulator = if index == 0 {
            byte
        } else {
            accumulator.wrapping_add(byte)
        };
        decoded.push(accumulator);
    }
    decoded
}

/// Chooses RLE, Delta or no prefilter from a 256 KiB sample, exactly as Janus 0.2 did.
pub fn select_prefilter(input: &[u8]) -> (Prefilter, Vec<u8>) {
    let sample = &input[..input.len().min(PREFILTER_SAMPLE_SIZE)];
    let original_entropy = shannon_entropy(sample);
    let rle_sample = apply_rle(sample);
    let delta_entropy = shannon_entropy(&apply_delta(sample));

    if (rle_sample.len() as f64) < sample.len() as f64 * 0.85 {
        let encoded = apply_rle(input);
        if encoded.len() < input.len() {
            return (Prefilter::Rle, encoded);
        }
    }
    if delta_entropy < original_entropy - 0.25 {
        return (Prefilter::Delta, apply_delta(input));
    }
    (Prefilter::None, input.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rle_round_trips_runs() {
        let data = [vec![b'A'; 300], vec![b'B'; 5], vec![b'C']].concat();
        let encoded = apply_rle(&data);
        assert_eq!(encoded, vec![255, b'A', 45, b'A', 5, b'B', 1, b'C']);
        assert_eq!(undo_rle(&encoded, data.len()).unwrap(), data);
    }

    #[test]
    fn rle_falls_back_to_copy_when_not_smaller() {
        let data = b"abcdef".to_vec();
        assert_eq!(apply_rle(&data), data);
    }

    #[test]
    fn rle_rejects_malformed_streams() {
        assert!(undo_rle(&[1], 1).is_err());
        assert!(undo_rle(&[0, b'a'], 1).is_err());
        assert!(undo_rle(&[255, b'a'], 1).is_err());
        assert!(undo_rle(&[1, b'a'], 2).is_err());
    }

    #[test]
    fn delta_round_trips() {
        let data: Vec<u8> = (0..1000u32).map(|value| (value * 7 % 251) as u8).collect();
        assert_eq!(undo_delta(&apply_delta(&data)), data);
        assert!(apply_delta(&[]).is_empty());
    }

    #[test]
    fn selects_rle_for_runs_and_delta_for_ramps() {
        let runs = [vec![0u8; 4096], vec![1u8; 4096]].concat();
        assert_eq!(select_prefilter(&runs).0, Prefilter::Rle);
        let ramp: Vec<u8> = (0..32768u32).map(|value| value as u8).collect();
        assert_eq!(select_prefilter(&ramp).0, Prefilter::Delta);
        let text = b"The quick brown fox jumps over the lazy dog. ".repeat(50);
        assert_eq!(select_prefilter(&text).0, Prefilter::None);
    }
}
