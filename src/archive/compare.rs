//! Optional comparison with the source, without a temporary extraction.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use crate::archive::bundle::{scan_directory, BundleEntry, BundleManifest};
use crate::archive::error::IoContext;
use crate::archive::ArchiveError;
use crate::media::{
    extension_of,
    image::{inspect_raster, RestoreFormat},
    ENCODING_FLAC_WAV,
};

/// What was compared. Links and special files follow the same policy as pack.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct SourceComparison {
    pub byte_exact_files: usize,
    pub pixel_exact_files: usize,
    pub skipped_entries: usize,
}

pub(super) fn check_tree(
    manifest: &BundleManifest,
    root: &Path,
    archive: &Path,
) -> Result<SourceComparison, ArchiveError> {
    let source = scan_directory(root, Some(archive))?;
    let mut paths: BTreeMap<_, _> = source
        .manifest
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.is_file()))
        .collect();
    let mut result = SourceComparison {
        skipped_entries: source.skipped.len(),
        ..SourceComparison::default()
    };
    for entry in &manifest.entries {
        if paths.remove(entry.path.as_str()) != Some(entry.is_file()) {
            return Err(ArchiveError::SourceMismatch(format!(
                "missing or wrong type: {}",
                entry.path
            )));
        }
        if entry.is_file() {
            if entry.encoding.is_some_and(|e| e.codec != ENCODING_FLAC_WAV) {
                result.pixel_exact_files += 1;
            } else {
                result.byte_exact_files += 1;
            }
        }
    }
    if let Some((path, _)) = paths.first_key_value() {
        return Err(ArchiveError::SourceMismatch(format!("extra entry: {path}")));
    }
    Ok(result)
}

pub(super) fn compare_bytes(
    decoded: &mut impl Read,
    path: &Path,
    length: u64,
) -> Result<(), ArchiveError> {
    let open_error = || format!("cannot read reference {}", path.display());
    let mut file = File::open(path).context(open_error)?;
    let metadata = file.metadata().context(open_error)?;
    if !metadata.is_file() || metadata.len() != length {
        return Err(ArchiveError::SourceMismatch(format!(
            "size or type differs: {}",
            path.display()
        )));
    }
    let mut buffers = vec![0; 128 * 1024];
    let (left, right) = buffers.split_at_mut(64 * 1024);
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(left.len() as u64) as usize;
        file.read_exact(&mut left[..count]).context(open_error)?;
        decoded
            .read_exact(&mut right[..count])
            .context(|| format!("cannot decode {}", path.display()))?;
        if left[..count] != right[..count] {
            let at = left[..count]
                .iter()
                .zip(right.iter())
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            return Err(ArchiveError::SourceMismatch(format!(
                "{} differs at byte {}",
                path.display(),
                offset + at as u64
            )));
        }
        offset += count as u64;
    }
    if file.read(&mut left[..1]).context(open_error)? != 0 {
        return Err(ArchiveError::SourceMismatch(format!(
            "{} grew during comparison",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn compare_restored(
    entry: &BundleEntry,
    path: &Path,
    restored: &[u8],
) -> Result<(), ArchiveError> {
    let encoding = entry
        .encoding
        .ok_or_else(|| ArchiveError::CorruptBundle(entry.path.clone()))?;
    if encoding.codec == ENCODING_FLAC_WAV {
        return compare_bytes(&mut &restored[..], path, restored.len() as u64);
    }
    let format = RestoreFormat::from_byte(encoding.restore)
        .ok_or_else(|| ArchiveError::CorruptBundle(entry.path.clone()))?
        .image_format();
    let file = File::open(path).context(|| format!("cannot read reference {}", entry.path))?;
    let mut reader = BufReader::new(file);
    if matches!(format, image::ImageFormat::Png | image::ImageFormat::Tiff) {
        let header = inspect_raster(&extension_of(path), &mut reader)
            .map_err(|error| ArchiveError::SourceMismatch(format!("{}: {error}", entry.path)))?;
        if header.multiple_frames {
            return Err(ArchiveError::SourceMismatch(format!(
                "reference contains multiple frames: {}",
                entry.path
            )));
        }
        reader
            .rewind()
            .context(|| format!("cannot rewind {}", entry.path))?;
    }
    let source = image::ImageReader::with_format(reader, format)
        .decode()
        .map_err(|error| ArchiveError::SourceMismatch(format!("{}: {error}", entry.path)))?;
    let actual = image::load_from_memory_with_format(restored, format)
        .map_err(|error| ArchiveError::CorruptBundle(format!("{}: {error}", entry.path)))?;
    if source.width() != actual.width()
        || source.height() != actual.height()
        || source.color() != actual.color()
        || source.as_bytes() != actual.as_bytes()
    {
        return Err(ArchiveError::SourceMismatch(format!(
            "pixels differ: {}",
            entry.path
        )));
    }
    Ok(())
}
