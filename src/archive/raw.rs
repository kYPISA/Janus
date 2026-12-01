use std::fs;
use std::path::Path;

use crate::archive::backend::{
    brotli_compress, brotli_decompress, lzma_compress, lzma_decompress, LZMA_PROPS_LEN,
};
use crate::archive::error::IoContext;
use crate::archive::format::MAX_RAW_SIZE;
use crate::archive::fsio::{ensure_distinct, write_atomically};
use crate::archive::ArchiveError;

/// Raw single-stream codec used by the `--raw-brotli` / `--raw-lzma` debug modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawCodec {
    /// `[u64 original size][brotli stream]`
    Brotli,
    /// `[5 bytes LZMA props][u64 original size][raw LZMA stream]`
    Lzma,
}

/// Sizes reported by raw operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawReport {
    pub original_size: u64,
    pub compressed_size: u64,
}

/// Encodes `data` with the raw framing of Janus 0.2.
pub fn raw_compress(codec: RawCodec, data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    if data.len() > MAX_RAW_SIZE {
        return Err(ArchiveError::RawInputTooLarge);
    }
    let size = (data.len() as u64).to_le_bytes();
    match codec {
        RawCodec::Brotli => {
            let payload = brotli_compress(data)?;
            let mut output = Vec::with_capacity(payload.len() + 8);
            output.extend_from_slice(&size);
            output.extend_from_slice(&payload);
            Ok(output)
        }
        RawCodec::Lzma => {
            let payload = lzma_compress(data)?;
            if payload.len() < LZMA_PROPS_LEN {
                return Err(ArchiveError::Backend("LZMA produced no properties".into()));
            }
            let mut output = Vec::with_capacity(payload.len() + 8);
            output.extend_from_slice(&payload[..LZMA_PROPS_LEN]);
            output.extend_from_slice(&size);
            output.extend_from_slice(&payload[LZMA_PROPS_LEN..]);
            Ok(output)
        }
    }
}

/// Decodes raw-framed data, enforcing the 128 MiB limit.
pub fn raw_decompress(codec: RawCodec, data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    let size_offset = match codec {
        RawCodec::Brotli => 0,
        RawCodec::Lzma => LZMA_PROPS_LEN,
    };
    let size_bytes = data
        .get(size_offset..size_offset + 8)
        .ok_or(ArchiveError::Truncated("raw header"))?;
    let mut buffer = [0u8; 8];
    buffer.copy_from_slice(size_bytes);
    let original = u64::from_le_bytes(buffer);
    if original > MAX_RAW_SIZE as u64 {
        return Err(ArchiveError::RawInputTooLarge);
    }
    let original = original as usize;
    match codec {
        RawCodec::Brotli => brotli_decompress(&data[8..], original, true),
        RawCodec::Lzma => {
            let mut payload = Vec::with_capacity(data.len() - 8);
            payload.extend_from_slice(&data[..LZMA_PROPS_LEN]);
            payload.extend_from_slice(&data[LZMA_PROPS_LEN + 8..]);
            lzma_decompress(&payload, original, true)
        }
    }
}

fn transform_file(
    input: &Path,
    output: &Path,
    transform: impl FnOnce(&[u8]) -> Result<Vec<u8>, ArchiveError>,
) -> Result<RawReport, ArchiveError> {
    ensure_distinct(input, output)?;
    let metadata =
        fs::metadata(input).context(|| format!("cannot open input {}", input.display()))?;
    if metadata.len() > (MAX_RAW_SIZE as u64) + 64 * 1024 * 1024 {
        return Err(ArchiveError::RawInputTooLarge);
    }
    let data = fs::read(input).context(|| format!("cannot read {}", input.display()))?;
    let result = transform(&data)?;
    write_atomically(output, |writer| writer.write_all_bytes(&result))?;
    Ok(RawReport {
        original_size: data.len() as u64,
        compressed_size: result.len() as u64,
    })
}

/// Compresses a file with raw framing (output sizes: original -> compressed).
pub fn raw_compress_file(
    codec: RawCodec,
    input: &Path,
    output: &Path,
) -> Result<RawReport, ArchiveError> {
    transform_file(input, output, |data| raw_compress(codec, data))
}

/// Decompresses a raw-framed file. The report lists decoded size as `original_size`.
pub fn raw_decompress_file(
    codec: RawCodec,
    input: &Path,
    output: &Path,
) -> Result<RawReport, ArchiveError> {
    let report = transform_file(input, output, |data| raw_decompress(codec, data))?;
    Ok(RawReport {
        original_size: report.compressed_size,
        compressed_size: report.original_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_round_trips() {
        let data = b"raw framing test ".repeat(300);
        for codec in [RawCodec::Brotli, RawCodec::Lzma] {
            let encoded = raw_compress(codec, &data).unwrap();
            assert_eq!(raw_decompress(codec, &encoded).unwrap(), data);
            assert!(raw_decompress(codec, &encoded[..7]).is_err());
        }
    }

    #[test]
    fn oversized_declared_length_is_rejected() {
        let mut encoded = raw_compress(RawCodec::Brotli, b"abc").unwrap();
        encoded[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(matches!(
            raw_decompress(RawCodec::Brotli, &encoded),
            Err(ArchiveError::RawInputTooLarge)
        ));
    }
}
