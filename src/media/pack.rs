//! Media-aware directory packing.
//!
//! `lossless` keeps every file restorable: pixel-restorable rasters (PNG, BMP, TIFF, TGA,
//! PNM, QOI) are stored as JPIX or WebP-lossless pixel streams and PCM WAV as FLAC; on
//! unpack they are re-encoded into their original format with identical pixels/samples.
//! `balanced` and `small` first run the batch transcoder into a staging tree (lossy,
//! files keep their new formats) and then pack that tree the same way. Segments that are
//! already compressed (JPEG, MP4, ...) are stored instead of being re-compressed.

use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::Serialize;

use crate::archive::bundle::{scan_directory, BundleSource, EntryEncoding, EntryKind, PackReport};
use crate::archive::container::{compress_source, CompressOptions, ProgressObserver};
use crate::archive::format::ContainerMode;
use crate::media::audio::wav_to_exact_flac;
use crate::media::batch::{process_directory, BatchOptions, BatchReport};
use crate::media::image::{encode_lossless_file_bytes, PixelCodec, RestoreFormat};
use crate::media::profile::MediaProfile;
use crate::media::{
    extension_of, MediaError, ENCODING_FLAC_WAV, ENCODING_JPIX, ENCODING_WEBP_LOSSLESS,
};

/// Codec id, layout byte, restore byte and encoded payload.
type EncodedData = (u8, u8, u8, Vec<u8>);
/// Codec id, layout byte, restore byte, path of the staged payload and its size.
type StoredData = (u8, u8, u8, PathBuf, u64);

/// One file stored in encoded form.
#[derive(Debug, Clone, Serialize)]
pub struct EncodedFile {
    pub path: String,
    pub codec: &'static str,
    pub original_size: u64,
    pub encoded_size: u64,
}

/// Result of a media-aware pack.
#[derive(Debug, Clone, Serialize)]
pub struct MediaPackReport {
    pub profile: MediaProfile,
    pub source_bytes: u64,
    pub pack: PackReport,
    pub encoded: Vec<EncodedFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchReport>,
}

/// Settings for [`pack_media_directory`].
#[derive(Debug, Clone, Default)]
pub struct MediaPackOptions {
    pub profile: MediaProfile,
    pub compress: CompressOptions,
    /// Threads for pixel/sample coding and the batch pass (0 = all cores).
    pub media_threads: usize,
}

fn quick_compressed_size(bytes: &[u8]) -> usize {
    let params = brotli::enc::BrotliEncoderParams {
        quality: 5,
        lgwin: 22,
        ..Default::default()
    };
    let mut output = Vec::new();
    match brotli::BrotliCompress(&mut std::io::Cursor::new(bytes), &mut output, &params) {
        Ok(_) => output.len(),
        Err(_) => bytes.len(),
    }
}

/// Encodes one candidate file; keeps the pixel/sample form only when it beats a fast
/// byte-level compression of the original (synthetic tones or flat bitmaps can compress
/// better as bytes than as FLAC/WebP).
fn encode_entry(path: &Path, bytes: &[u8]) -> Result<Option<EncodedData>, MediaError> {
    let encoded = encode_entry_unchecked(path, bytes)?;
    Ok(encoded.filter(|(_, _, _, data)| data.len() < quick_compressed_size(bytes)))
}

fn encode_entry_unchecked(path: &Path, bytes: &[u8]) -> Result<Option<EncodedData>, MediaError> {
    let extension = extension_of(path);
    if RestoreFormat::from_extension(&extension).is_some() {
        return Ok(
            encode_lossless_file_bytes(&extension, bytes)?.map(|encoded| {
                let codec = match encoded.codec {
                    PixelCodec::Jpix => ENCODING_JPIX,
                    PixelCodec::WebpLossless => ENCODING_WEBP_LOSSLESS,
                };
                (
                    codec,
                    encoded.layout.to_byte(),
                    encoded.restore.to_byte(),
                    encoded.data,
                )
            }),
        );
    }
    if matches!(extension.as_str(), "wav" | "wave") {
        if let Some(encoded) = wav_to_exact_flac(bytes)? {
            return Ok(Some((ENCODING_FLAC_WAV, 0, 0, encoded)));
        }
    }
    Ok(None)
}

fn codec_name(codec: u8) -> &'static str {
    match codec {
        ENCODING_JPIX => "jpix",
        ENCODING_WEBP_LOSSLESS => "webp-lossless",
        ENCODING_FLAC_WAV => "flac",
        _ => "unknown",
    }
}

fn pack_tree(
    root: &Path,
    output: &Path,
    options: &MediaPackOptions,
    workspace: &Path,
    observer: &dyn ProgressObserver,
) -> Result<(PackReport, Vec<EncodedFile>, u64), MediaError> {
    let mut scan = scan_directory(root, Some(output))?;
    let source_bytes = scan.manifest.data_size();
    let file_entries: Vec<usize> = scan
        .manifest
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == EntryKind::File)
        .map(|(index, _)| index)
        .collect();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(options.media_threads)
        .build()
        .map_err(|error| MediaError::Unsupported(format!("thread pool: {error}")))?;
    let outcomes: Vec<Result<Option<StoredData>, MediaError>> = pool.install(|| {
        scan.files
            .par_iter()
            .enumerate()
            .map(|(position, path)| {
                if observer.is_cancelled() {
                    return Err(MediaError::Cancelled);
                }
                let extension = extension_of(path);
                let candidate = RestoreFormat::from_extension(&extension).is_some()
                    || matches!(extension.as_str(), "wav" | "wave");
                if !candidate {
                    return Ok(None);
                }
                let bytes = fs::read(path)
                    .map_err(|error| MediaError::io(format!("read {}", path.display()), error))?;
                let Ok(Some((codec, layout, restore, data))) = encode_entry(path, &bytes) else {
                    return Ok(None);
                };
                let stored = workspace.join(format!("{position}.enc"));
                fs::write(&stored, &data).map_err(|error| {
                    MediaError::io(format!("write {}", stored.display()), error)
                })?;
                Ok(Some((codec, layout, restore, stored, data.len() as u64)))
            })
            .collect()
    });
    let mut encoded = Vec::new();
    for (position, outcome) in outcomes.into_iter().enumerate() {
        let Some((codec, layout, restore, stored, size)) = outcome? else {
            continue;
        };
        let Some(&entry_index) = file_entries.get(position) else {
            continue;
        };
        let entry = &mut scan.manifest.entries[entry_index];
        encoded.push(EncodedFile {
            path: entry.path.clone(),
            codec: codec_name(codec),
            original_size: entry.size,
            encoded_size: size,
        });
        entry.encoding = Some(EntryEncoding {
            codec,
            layout,
            restore,
            original_size: entry.size,
        });
        entry.kind = EntryKind::Encoded;
        entry.size = size;
        scan.files[position] = stored;
    }
    let source = BundleSource::new(&scan);
    let mut compress = options.compress;
    compress.store_incompressible = true;
    let archive = compress_source(
        &source,
        Path::new(""),
        ContainerMode::DirectoryBundle,
        output,
        &compress,
        observer,
    )?;
    let pack = PackReport {
        files: scan.manifest.file_count(),
        directories: scan.manifest.directory_count(),
        skipped: scan.skipped,
        data_bytes: scan.manifest.restored_size(),
        archive,
    };
    Ok((pack, encoded, source_bytes))
}

/// Packs `root` into a directory bundle with media-aware coding (see module docs).
pub fn pack_media_directory(
    root: &Path,
    output: &Path,
    options: &MediaPackOptions,
    observer: &dyn ProgressObserver,
) -> Result<MediaPackReport, MediaError> {
    let parent = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let workspace = tempfile::Builder::new()
        .prefix(".janus-media-")
        .tempdir_in(&parent)
        .map_err(|error| {
            MediaError::io(format!("create staging in {}", parent.display()), error)
        })?;
    let (pack_root, batch, original_bytes) = match options.profile {
        MediaProfile::Lossless => (root.to_path_buf(), None, None),
        profile => {
            let staged = workspace.path().join("tree");
            let batch = process_directory(
                root,
                &staged,
                &BatchOptions {
                    profile,
                    threads: options.media_threads,
                    keep_larger: false,
                },
                &|_| {},
            )?;
            let original = batch.input_size;
            (staged, Some(batch), Some(original))
        }
    };
    let encoded_dir = workspace.path().join("encoded");
    fs::create_dir_all(&encoded_dir).map_err(|error| MediaError::io("create staging", error))?;
    let (pack, encoded, scanned) = pack_tree(&pack_root, output, options, &encoded_dir, observer)?;
    Ok(MediaPackReport {
        profile: options.profile,
        source_bytes: original_bytes.unwrap_or(scanned),
        pack,
        encoded,
        batch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::bundle::unpack_directory;
    use crate::archive::container::NoProgress;
    use std::io::Cursor;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([
                (x * 3) as u8,
                (y * 5) as u8,
                ((x ^ y) & 0xff) as u8,
                if x % 7 == 0 { 128 } else { 255 },
            ])
        });
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn wav() -> Vec<u8> {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut output = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut output, spec).unwrap();
            for index in 0..30_000 {
                let value = ((index as f64 * 0.03).sin() * 9000.0) as i16;
                writer.write_sample(value).unwrap();
                writer.write_sample(value / 2).unwrap();
            }
            writer.finalize().unwrap();
        }
        output.into_inner()
    }

    #[test]
    fn lossless_pack_restores_pixels_and_samples() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("in");
        fs::create_dir_all(root.join("img")).unwrap();
        let png_bytes = png(200, 150);
        let wav_bytes = wav();
        fs::write(root.join("img/a.png"), &png_bytes).unwrap();
        fs::write(root.join("song.wav"), &wav_bytes).unwrap();
        fs::write(root.join("notes.txt"), b"hello hello hello").unwrap();
        let archive = temp.path().join("out.jan");
        let report =
            pack_media_directory(&root, &archive, &MediaPackOptions::default(), &NoProgress)
                .unwrap();
        assert_eq!(report.encoded.len(), 2);
        let restored = temp.path().join("restored");
        unpack_directory(&archive, &restored, 1, &NoProgress).unwrap();
        let original = image::load_from_memory(&png_bytes).unwrap().to_rgba8();
        let back = image::open(restored.join("img/a.png")).unwrap().to_rgba8();
        assert_eq!(original, back);
        let samples = |bytes: &[u8]| {
            hound::WavReader::new(Cursor::new(bytes))
                .unwrap()
                .samples::<i16>()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        };
        let restored_wav = fs::read(restored.join("song.wav")).unwrap();
        assert_eq!(samples(&wav_bytes), samples(&restored_wav));
        assert_eq!(wav_bytes, restored_wav);
        assert_eq!(
            fs::read(restored.join("notes.txt")).unwrap(),
            b"hello hello hello"
        );
    }
}
