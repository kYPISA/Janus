use std::borrow::Cow;

use crate::archive::analysis::{histogram_entropy, shannon_entropy};
use crate::archive::format::{Prefilter, MAX_SEGMENT_SIZE};
use crate::archive::ArchiveError;

const PREFILTER_SAMPLE_SIZE: usize = 256 * 1024;

/// Run-length encodes `source` as `(count, byte)` pairs.
///
/// Returns a copy of the input when the encoding would not be smaller.
pub fn apply_rle(source: &[u8]) -> Vec<u8> {
    smaller_rle(source).unwrap_or_else(|| source.to_vec())
}

fn smaller_rle(source: &[u8]) -> Option<Vec<u8>> {
    let mut encoded = Vec::with_capacity(source.len().min(PREFILTER_SAMPLE_SIZE));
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
            return None;
        }
        index += 1;
    }
    (encoded.len() < source.len()).then_some(encoded)
}

/// Reverses [`apply_rle`], validating that the expansion matches `expected_size`.
pub fn undo_rle(source: &[u8], expected_size: usize) -> Result<Vec<u8>, ArchiveError> {
    let (pairs, remainder) = source.as_chunks::<2>();
    if !remainder.is_empty() || expected_size > MAX_SEGMENT_SIZE {
        return Err(ArchiveError::CorruptPrefilter("invalid RLE length"));
    }
    let mut decoded = Vec::with_capacity(expected_size);
    for &[count, byte] in pairs {
        let count = usize::from(count);
        if count == 0 || count > expected_size - decoded.len() {
            return Err(ArchiveError::CorruptPrefilter(
                "RLE expansion exceeds declared size",
            ));
        }
        decoded.resize(decoded.len() + count, byte);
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
    for &byte in source {
        encoded.push(byte.wrapping_sub(previous));
        previous = byte;
    }
    encoded
}

/// Reverses [`apply_delta`].
pub fn undo_delta(source: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(source.len());
    let mut accumulator = 0u8;
    for &byte in source {
        accumulator = accumulator.wrapping_add(byte);
        decoded.push(accumulator);
    }
    decoded
}

/// Chooses RLE, Delta or no prefilter from the first 256 KiB.
pub fn select_prefilter(input: &[u8]) -> (Prefilter, Vec<u8>) {
    let (filter, bytes) = prefilter(input);
    (filter, bytes.into_owned())
}

pub(crate) fn prefilter(input: &[u8]) -> (Prefilter, Cow<'_, [u8]>) {
    let sample = &input[..input.len().min(PREFILTER_SAMPLE_SIZE)];
    if let Some(encoded) = smaller_rle(sample) {
        if (encoded.len() as f64) < sample.len() as f64 * 0.85 {
            if sample.len() == input.len() {
                return (Prefilter::Rle, Cow::Owned(encoded));
            }
            if let Some(full) = smaller_rle(input) {
                return (Prefilter::Rle, Cow::Owned(full));
            }
        }
    }
    let mut delta = [0usize; 256];
    let mut previous = 0u8;
    for &byte in sample {
        delta[byte.wrapping_sub(previous) as usize] += 1;
        previous = byte;
    }
    if histogram_entropy(&delta, sample.len()) < shannon_entropy(sample) - 0.25 {
        return (Prefilter::Delta, Cow::Owned(apply_delta(input)));
    }
    (Prefilter::None, Cow::Borrowed(input))
}

/// A mixed bundle can start with one long run and end in compressed media.
/// Sample all thirds before committing to a transform for the fast profile.
pub(crate) fn fast_prefilter(input: &[u8]) -> (Prefilter, Cow<'_, [u8]>) {
    const WINDOW: usize = 16 * 1024;
    if input.len() <= WINDOW * 3 {
        return prefilter(input);
    }
    let last = input.len() - WINDOW;
    let mut sample = Vec::with_capacity(WINDOW * 3);
    for start in [0, last / 2, last] {
        sample.extend_from_slice(&input[start..start + WINDOW]);
    }
    match prefilter(&sample).0 {
        Prefilter::Rle => {
            if let Some(full) = smaller_rle(input) {
                return (Prefilter::Rle, Cow::Owned(full));
            }
        }
        Prefilter::Delta => return (Prefilter::Delta, Cow::Owned(apply_delta(input))),
        _ => {}
    }
    (Prefilter::None, Cow::Borrowed(input))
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
        assert_eq!(apply_delta(&[254, 0, 255]), [254, 2, 255]);
        assert_eq!(undo_delta(&[254, 2, 255]), [254, 0, 255]);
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
