use std::io::Cursor;

use brotli::enc::backward_references::BrotliEncoderMode;
use brotli::enc::BrotliEncoderParams;
use brotli_decompressor::{BrotliDecompressStream, BrotliResult, BrotliState, StandardAlloc};
use liblzma::stream::{Action, LzmaOptions, MatchFinder, Mode, Status, Stream};

use crate::archive::ArchiveError;

pub const BROTLI_QUALITY: i32 = 11;
pub const FAST_QUALITY: i32 = 5;
pub const BROTLI_WINDOW_BITS: i32 = 24;
pub const LZMA_PROPS_LEN: usize = 5;
pub const LZMA_MAX_DICTIONARY: u32 = 1 << 26;
const LZMA_MIN_DICTIONARY: u32 = 1 << 12;
const LZMA_ALONE_HEADER_LEN: usize = 13;

/// Compresses with Brotli quality 11, 16 MiB window, generic mode (Janus 0.2 settings).
pub fn brotli_compress(data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    brotli_with_quality(data, BROTLI_QUALITY)
}

pub(crate) fn fast_brotli(data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    brotli_with_quality(data, FAST_QUALITY)
}

fn brotli_with_quality(data: &[u8], quality: i32) -> Result<Vec<u8>, ArchiveError> {
    let params = BrotliEncoderParams {
        quality,
        lgwin: BROTLI_WINDOW_BITS,
        mode: BrotliEncoderMode::BROTLI_MODE_GENERIC,
        size_hint: data.len(),
        ..BrotliEncoderParams::default()
    };
    let mut output = Vec::with_capacity(data.len() / 2 + 64);
    brotli::BrotliCompress(&mut Cursor::new(data), &mut output, &params)
        .map_err(|error| ArchiveError::Backend(format!("brotli compression failed: {error}")))?;
    Ok(output)
}

/// Decodes a complete Brotli stream into at most `limit` bytes.
///
/// When `exact` is set the decoded length must equal `limit`. Trailing input after
/// the end of the stream is rejected.
pub fn brotli_decompress(data: &[u8], limit: usize, exact: bool) -> Result<Vec<u8>, ArchiveError> {
    let mut state = BrotliState::new(
        StandardAlloc::default(),
        StandardAlloc::default(),
        StandardAlloc::default(),
    );
    let mut output = vec![0u8; limit];
    let mut available_in = data.len();
    let mut input_offset = 0;
    let mut available_out = limit;
    let mut output_offset = 0;
    let mut total_out = 0;
    let result = BrotliDecompressStream(
        &mut available_in,
        &mut input_offset,
        data,
        &mut available_out,
        &mut output_offset,
        &mut output,
        &mut total_out,
        &mut state,
    );
    match result {
        BrotliResult::ResultSuccess => {}
        BrotliResult::NeedsMoreOutput => {
            return Err(ArchiveError::Corrupt("brotli output exceeds declared size"))
        }
        BrotliResult::NeedsMoreInput => {
            return Err(ArchiveError::Corrupt("brotli stream truncated"))
        }
        BrotliResult::ResultFailure => return Err(ArchiveError::Corrupt("brotli stream invalid")),
    }
    if available_in != 0 {
        return Err(ArchiveError::Corrupt("trailing data after brotli stream"));
    }
    if exact && output_offset != limit {
        return Err(ArchiveError::Corrupt("brotli size mismatch"));
    }
    output.truncate(output_offset);
    Ok(output)
}

fn lzma_dictionary_for(length: usize) -> u32 {
    let wanted = u32::try_from(length).unwrap_or(LZMA_MAX_DICTIONARY);
    wanted
        .max(LZMA_MIN_DICTIONARY)
        .checked_next_power_of_two()
        .unwrap_or(LZMA_MAX_DICTIONARY)
        .min(LZMA_MAX_DICTIONARY)
}

fn lzma_options(length: usize) -> Result<LzmaOptions, ArchiveError> {
    let mut options = LzmaOptions::new_preset(9)
        .map_err(|error| ArchiveError::Backend(format!("lzma preset: {error}")))?;
    options
        .dict_size(lzma_dictionary_for(length))
        .literal_context_bits(4)
        .literal_position_bits(0)
        .position_bits(2)
        .mode(Mode::Normal)
        .nice_len(273)
        .match_finder(MatchFinder::BinaryTree4)
        .depth(128);
    Ok(options)
}

fn run_stream(
    mut stream: Stream,
    input: &[u8],
    capacity: usize,
    limit: Option<usize>,
) -> Result<Vec<u8>, ArchiveError> {
    let mut output = Vec::with_capacity(capacity);
    loop {
        if output.len() == output.capacity() {
            output.reserve(output.capacity().max(4096));
        }
        let consumed_before = stream.total_in();
        let produced_before = output.len();
        let status = stream
            .process_vec(
                &input[consumed_before as usize..],
                &mut output,
                Action::Finish,
            )
            .map_err(|error| ArchiveError::Backend(format!("lzma: {error}")))?;
        if limit.is_some_and(|limit| output.len() > limit) {
            return Err(ArchiveError::Corrupt("lzma output exceeds declared size"));
        }
        if status == Status::StreamEnd {
            if stream.total_in() as usize != input.len() {
                return Err(ArchiveError::Corrupt("trailing data after lzma stream"));
            }
            return Ok(output);
        }
        if stream.total_in() == consumed_before && output.len() == produced_before {
            return Err(ArchiveError::Corrupt("lzma stream truncated"));
        }
    }
}

/// LZMA "ultra" (level 9, lc=4, bt4, nice_len 273) with an end marker.
///
/// Output layout: 5 property bytes followed by the raw LZMA stream, exactly as
/// written by Janus 0.2. The dictionary is clamped to the input size to bound memory.
pub fn lzma_compress(data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    let stream = Stream::new_lzma_encoder(&lzma_options(data.len())?)
        .map_err(|error| ArchiveError::Backend(format!("lzma encoder: {error}")))?;
    let mut encoded = run_stream(stream, data, data.len() / 2 + 4096, None)?;
    if encoded.len() < LZMA_ALONE_HEADER_LEN {
        return Err(ArchiveError::Backend(
            "lzma encoder produced no header".into(),
        ));
    }
    encoded.drain(LZMA_PROPS_LEN..LZMA_ALONE_HEADER_LEN);
    Ok(encoded)
}

/// Decodes `[props][stream]` into at most `limit` bytes (exactly `limit` when `exact`).
pub fn lzma_decompress(data: &[u8], limit: usize, exact: bool) -> Result<Vec<u8>, ArchiveError> {
    if data.len() < LZMA_PROPS_LEN {
        return Err(ArchiveError::Corrupt("lzma properties truncated"));
    }
    let dictionary = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
    if dictionary > LZMA_MAX_DICTIONARY {
        return Err(ArchiveError::Corrupt("lzma dictionary exceeds 64 MiB"));
    }
    if data[0] >= 9 * 5 * 5 {
        return Err(ArchiveError::Corrupt("lzma properties invalid"));
    }
    let mut framed = Vec::with_capacity(data.len() + 8);
    framed.extend_from_slice(&data[..LZMA_PROPS_LEN]);
    framed.extend_from_slice(&u64::MAX.to_le_bytes());
    framed.extend_from_slice(&data[LZMA_PROPS_LEN..]);
    let stream = Stream::new_lzma_decoder(u64::MAX)
        .map_err(|error| ArchiveError::Backend(format!("lzma decoder: {error}")))?;
    let decoded = run_stream(
        stream,
        &framed,
        limit.min(16 * 1024 * 1024) + 1,
        Some(limit),
    )
    .map_err(|error| match error {
        ArchiveError::Backend(_) => ArchiveError::Corrupt("lzma stream invalid"),
        other => other,
    })?;
    if exact && decoded.len() != limit {
        return Err(ArchiveError::Corrupt("lzma size mismatch"));
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        b"Janus backend round trip. ".repeat(500)
    }

    #[test]
    fn brotli_round_trip() {
        let data = sample();
        let packed = brotli_compress(&data).unwrap();
        assert!(packed.len() < data.len() / 10);
        assert_eq!(brotli_decompress(&packed, data.len(), true).unwrap(), data);
    }

    #[test]
    fn brotli_rejects_wrong_size_and_trailing_bytes() {
        let data = sample();
        let packed = brotli_compress(&data).unwrap();
        assert!(brotli_decompress(&packed, data.len() - 1, false).is_err());
        assert!(brotli_decompress(&packed, data.len() + 1, true).is_err());
        let mut trailing = packed.clone();
        trailing.push(0);
        assert!(brotli_decompress(&trailing, data.len(), true).is_err());
        assert!(brotli_decompress(&packed[..packed.len() / 2], data.len(), true).is_err());
    }

    #[test]
    fn lzma_round_trip_and_layout() {
        let data = sample();
        let packed = lzma_compress(&data).unwrap();
        assert_eq!(packed[0], 4 + 9 * (5 * 2));
        assert_eq!(lzma_decompress(&packed, data.len(), true).unwrap(), data);
    }

    #[test]
    fn lzma_rejects_bad_input() {
        let data = sample();
        let packed = lzma_compress(&data).unwrap();
        assert!(lzma_decompress(&packed, data.len() - 1, false).is_err());
        assert!(lzma_decompress(&packed[..3], data.len(), true).is_err());
        assert!(lzma_decompress(&packed[..packed.len() - 4], data.len(), true).is_err());
        let mut huge_dictionary = packed.clone();
        huge_dictionary[1..5].copy_from_slice(&(LZMA_MAX_DICTIONARY * 2).to_le_bytes());
        assert!(lzma_decompress(&huge_dictionary, data.len(), true).is_err());
    }

    #[test]
    fn empty_inputs_round_trip() {
        let packed = brotli_compress(&[]).unwrap();
        assert!(brotli_decompress(&packed, 0, true).unwrap().is_empty());
        let packed = lzma_compress(&[]).unwrap();
        assert!(lzma_decompress(&packed, 0, true).unwrap().is_empty());
    }
}
