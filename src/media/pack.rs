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

use crate::archive::bundle::{
    scan_directory, scan_for_archive, BundleSource, DirectoryScan, EntryEncoding, EntryKind,
    PackReport,
};
use crate::archive::container::{compress_source, CompressOptions, ProgressObserver};
use crate::archive::format::ContainerMode;
use crate::archive::EngineSelection;
use crate::media::audio::wav_to_exact_flac;
use crate::media::batch::{process_scan, BatchOptions, BatchReport};
use crate::media::image::{encode_raster, inspect_raster, RestoreFormat};
use crate::media::pixel::PixelEncodeInfo;
use crate::media::profile::MediaProfile;
use crate::media::{
    extension_of, MediaError, ENCODING_FLAC_WAV, ENCODING_JPIX, ENCODING_WEBP_LOSSLESS,
};

enum Candidate {
    Encoded(EntryEncoding, Vec<u8>, Option<PixelEncodeInfo>),
    Keep(&'static str),
}

enum Outcome {
    Encoded(EntryEncoding, PathBuf, u64, Option<PixelEncodeInfo>),
    Retained(String, bool),
    Pass,
}

/// A candidate kept in its original form, including failed conversion attempts.
#[derive(Debug, Clone, Serialize)]
pub struct RetainedFile {
    pub path: String,
    pub reason: String,
    pub error: bool,
}

/// One file stored in encoded form.
#[derive(Debug, Clone, Serialize)]
pub struct EncodedFile {
    pub path: String,
    pub codec: &'static str,
    pub original_size: u64,
    pub encoded_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jpix: Option<PixelEncodeInfo>,
}

/// Result of a media-aware pack.
#[derive(Debug, Clone, Serialize)]
pub struct MediaPackReport {
    pub profile: MediaProfile,
    pub source_bytes: u64,
    pub pack: PackReport,
    pub encoded: Vec<EncodedFile>,
    pub retained: Vec<RetainedFile>,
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

fn encode_entry(
    extension: &str,
    bytes: &[u8],
    selection: EngineSelection,
) -> Result<Candidate, MediaError> {
    let (codec, layout, restore, data, jpix) =
        if let Some(format) = RestoreFormat::from_extension(extension) {
            let header = inspect_raster(extension, std::io::Cursor::new(bytes))?;
            if let Some(reason) = header.keep {
                return Ok(Candidate::Keep(reason));
            }
            let Some(image) = encode_raster(format, bytes, selection)? else {
                return Ok(Candidate::Keep("no smaller restorable image"));
            };
            (
                image.codec.to_byte(),
                image.layout.to_byte(),
                image.restore.to_byte(),
                image.data,
                image.jpix,
            )
        } else {
            let Some(encoded) = wav_to_exact_flac(bytes)? else {
                return Ok(Candidate::Keep(
                    "unsupported PCM or no gain from exact FLAC",
                ));
            };
            (ENCODING_FLAC_WAV, 0, 0, encoded, None)
        };
    // Include the additional encoded-entry fields in the size comparison.
    if data.len() + 11 >= quick_compressed_size(bytes) {
        return Ok(Candidate::Keep("byte compression was smaller"));
    }
    Ok(Candidate::Encoded(
        EntryEncoding {
            codec,
            layout,
            restore,
            original_size: bytes.len() as u64,
        },
        data,
        jpix,
    ))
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
    mut scan: DirectoryScan,
    output: &Path,
    options: &MediaPackOptions,
    workspace: &Path,
    observer: &dyn ProgressObserver,
) -> Result<MediaPackReport, MediaError> {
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
    let outcomes: Vec<Result<Outcome, MediaError>> = pool.install(|| {
        scan.files
            .par_iter()
            .enumerate()
            .map(|(position, path)| {
                if observer.is_cancelled() {
                    return Err(MediaError::Cancelled);
                }
                // A lossy batch has already chosen the final file for every input.
                // In particular, do not re-encode a fallback copy.
                if options.profile != MediaProfile::Lossless {
                    return Ok(Outcome::Pass);
                }
                let extension = extension_of(path);
                if RestoreFormat::from_extension(&extension).is_none()
                    && !matches!(extension.as_str(), "wav" | "wave")
                {
                    return Ok(Outcome::Pass);
                }
                let bytes = fs::read(path)
                    .map_err(|error| MediaError::io(format!("read {}", path.display()), error))?;
                if bytes.len() as u64 != scan.manifest.entries[file_entries[position]].size {
                    return Err(MediaError::Corrupt(format!(
                        "{} changed during packing",
                        path.display()
                    )));
                }
                match encode_entry(&extension, &bytes, options.compress.selection) {
                    Ok(Candidate::Encoded(encoding, data, jpix)) => {
                        let stored = workspace.join(format!("{position}.enc"));
                        fs::write(&stored, &data).map_err(|error| {
                            MediaError::io(format!("write {}", stored.display()), error)
                        })?;
                        Ok(Outcome::Encoded(encoding, stored, data.len() as u64, jpix))
                    }
                    Ok(Candidate::Keep(reason)) => Ok(Outcome::Retained(reason.into(), false)),
                    Err(error) => Ok(Outcome::Retained(error.to_string(), true)),
                }
            })
            .collect()
    });
    let mut encoded = Vec::new();
    let mut retained = Vec::new();
    for (position, outcome) in outcomes.into_iter().enumerate() {
        let entry = &mut scan.manifest.entries[file_entries[position]];
        match outcome? {
            Outcome::Encoded(encoding, stored, size, jpix) => {
                encoded.push(EncodedFile {
                    path: entry.path.clone(),
                    codec: codec_name(encoding.codec),
                    original_size: entry.size,
                    encoded_size: size,
                    jpix,
                });
                entry.encoding = Some(encoding);
                entry.kind = EntryKind::Encoded;
                entry.size = size;
                scan.files[position] = stored;
            }
            Outcome::Retained(reason, error) => retained.push(RetainedFile {
                path: entry.path.clone(),
                reason,
                error,
            }),
            Outcome::Pass => {}
        }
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
    Ok(MediaPackReport {
        profile: options.profile,
        pack,
        encoded,
        retained,
        source_bytes,
        batch: None,
    })
}

/// Packs `root` into a directory bundle with media-aware coding (see module docs).
pub fn pack_media_directory(
    root: &Path,
    output: &Path,
    options: &MediaPackOptions,
    observer: &dyn ProgressObserver,
) -> Result<MediaPackReport, MediaError> {
    // The destination may be inside the input. Take the snapshot before
    // creating any working directories next to the archive.
    let scan = scan_for_archive(root, output)?;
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
    let (pack_scan, batch, original_bytes) = match options.profile {
        MediaProfile::Lossless => (scan, None, None),
        profile => {
            let staged = workspace.path().join("tree");
            let batch = process_scan(
                &scan,
                &staged,
                &BatchOptions {
                    profile,
                    threads: options.media_threads,
                    keep_larger: false,
                },
                &|_| {},
            )?;
            let original = batch.input_size;
            let mut staged_scan = scan_directory(&staged, None)?;
            if staged_scan.files.len() != scan.files.len() {
                return Err(MediaError::Corrupt("incomplete media batch".into()));
            }
            staged_scan.skipped = scan.skipped;
            (staged_scan, Some(batch), Some(original))
        }
    };
    let encoded_dir = workspace.path().join("encoded");
    fs::create_dir_all(&encoded_dir).map_err(|error| MediaError::io("create staging", error))?;
    let mut report = pack_tree(pack_scan, output, options, &encoded_dir, observer)?;
    report.source_bytes = original_bytes.unwrap_or(report.source_bytes);
    report.batch = batch;
    Ok(report)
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
    fn output_inside_input_never_packs_itself_or_its_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("assets.jan");
        fs::write(tmp.path().join("asset.txt"), b"level 1").unwrap();
        for profile in [MediaProfile::Lossless, MediaProfile::Balanced] {
            let options = MediaPackOptions {
                profile,
                ..Default::default()
            };
            pack_media_directory(tmp.path(), &output, &options, &NoProgress).unwrap();
            let manifest = crate::list_bundle(&output).unwrap();
            assert_eq!(manifest.entries.len(), 1);
            assert_eq!(manifest.entries[0].path, "asset.txt");
        }
    }

    #[cfg(windows)]
    #[test]
    fn locked_input_preserves_previous_archive() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("src");
        fs::create_dir(&source).unwrap();
        let path = source.join("locked.png");
        let output = tmp.path().join("old.jan");
        fs::write(&output, b"previous").unwrap();
        fs::write(&path, b"placeholder").unwrap();
        let _lock = fs::File::options()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let options = MediaPackOptions {
            profile: MediaProfile::Balanced,
            ..Default::default()
        };
        assert!(pack_media_directory(&source, &output, &options, &NoProgress).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"previous");
    }

    #[test]
    fn multi_page_tiff_and_16_bit_png_keep_their_information() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("assets");
        fs::create_dir(&input).unwrap();
        let tiff = input.join("layers.tiff");
        {
            let mut writer =
                tiff::encoder::TiffEncoder::new(fs::File::create(&tiff).unwrap()).unwrap();
            for value in [7, 42] {
                writer
                    .write_image::<tiff::encoder::colortype::Gray8>(32, 32, &[value; 1024])
                    .unwrap();
            }
        }
        let map = image::ImageBuffer::from_fn(64, 64, |x, y| image::Luma([(x + y * 352) as u16]));
        map.save(input.join("terrain.png")).unwrap();
        for profile in [
            MediaProfile::Lossless,
            MediaProfile::Balanced,
            MediaProfile::Small,
        ] {
            let archive = tmp.path().join(format!("{}.jan", profile.name()));
            let plan = crate::media::plan::plan_directory(&input, Some(profile)).unwrap();
            assert!(plan.items[0].action.contains("multi-page"));
            let options = MediaPackOptions {
                profile,
                ..Default::default()
            };
            pack_media_directory(&input, &archive, &options, &NoProgress).unwrap();
            let restored = tmp.path().join(profile.name());
            unpack_directory(&archive, &restored, 1, &NoProgress).unwrap();
            assert_eq!(
                fs::read(restored.join("layers.tiff")).unwrap(),
                fs::read(&tiff).unwrap()
            );
            assert_eq!(
                image::open(restored.join("terrain.png"))
                    .unwrap()
                    .to_luma16(),
                map
            );
        }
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
        let check = crate::verify_archive(&archive, 2, &NoProgress).unwrap();
        assert_eq!((check.files, check.encoded_files), (3, 2));
        let check = crate::verify_against(&archive, &root, 2, &NoProgress).unwrap();
        let stats = check.comparison.unwrap();
        assert_eq!((stats.byte_exact_files, stats.pixel_exact_files), (2, 1));
        let mut changed = image::load_from_memory(&png_bytes).unwrap().to_rgba8();
        changed.get_pixel_mut(1, 2).0[3] ^= 1;
        changed.save(root.join("img/a.png")).unwrap();
        let mismatch = crate::verify_against(&archive, &root, 1, &NoProgress).unwrap_err();
        assert!(mismatch.to_string().contains("pixels differ: img/a.png"));
        fs::write(root.join("img/a.png"), &png_bytes).unwrap();
        let mut changed = wav_bytes.clone();
        *changed.last_mut().unwrap() ^= 1;
        fs::write(root.join("song.wav"), changed).unwrap();
        let mismatch = crate::verify_against(&archive, &root, 1, &NoProgress).unwrap_err();
        assert!(mismatch.to_string().contains("song.wav"));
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
