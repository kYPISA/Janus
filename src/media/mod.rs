//! Pixel- and sample-level media compression: lossless pixel coding (JPIX, WebP lossless),
//! lossless audio (FLAC), lossy transcoding of video/audio/images through ffmpeg presets,
//! quality metrics, and mixed batch processing.

pub mod audio;
pub mod batch;
pub mod ffmpeg;
pub mod image;
pub mod pack;
pub mod pixel;
pub mod plan;
pub mod profile;
pub mod quality;
pub mod video;

use std::path::Path;

use crate::archive::ArchiveError;

/// Errors produced by the media layer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MediaError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("unsupported media: {0}")]
    Unsupported(String),
    #[error("corrupt media data: {0}")]
    Corrupt(String),
    #[error("image codec error: {0}")]
    Image(String),
    #[error("audio codec error: {0}")]
    Audio(String),
    #[error("ffmpeg not found; install ffmpeg or set JANUS_FFMPEG / JANUS_FFPROBE")]
    FfmpegMissing,
    #[error("ffmpeg failed ({status}): {stderr}")]
    Ffmpeg { status: String, stderr: String },
    #[error("archive error: {0}")]
    Archive(#[from] ArchiveError),
    #[error("operation cancelled")]
    Cancelled,
}

impl MediaError {
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        MediaError::Io {
            context: context.into(),
            source,
        }
    }
}

// Keep the target extension so FFmpeg can choose the correct muxer.
fn temporary_for(destination: &Path) -> Result<tempfile::TempPath, MediaError> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|error| MediaError::io(format!("create {}", parent.display()), error))?;
    let suffix = destination
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let file = tempfile::Builder::new()
        .prefix(".janus-tmp-")
        .suffix(&suffix)
        .tempfile_in(parent)
        .map_err(|error| MediaError::io("create temporary file", error))?;
    Ok(file.into_temp_path())
}

/// Broad media category used to route a file to a lane and codec family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Other,
}

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff", "tga", "ppm", "pgm", "pbm", "pnm",
    "qoi", "avif", "jxl", "heic",
];
const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "wave", "flac", "mp3", "aac", "m4a", "ogg", "oga", "opus", "aif", "aiff", "wma", "alac",
];
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts", "3gp",
    "y4m",
];

/// Bundle encoding id: JPIX pixel stream.
pub const ENCODING_JPIX: u8 = 1;
/// Bundle encoding id: WebP lossless pixel stream.
pub const ENCODING_WEBP_LOSSLESS: u8 = 2;
/// Bundle encoding id: FLAC samples plus WAV header/trailer, restored byte-exact.
pub const ENCODING_FLAC_WAV: u8 = 3;

pub(crate) fn valid_encoding(encoding: &crate::archive::bundle::EntryEncoding) -> bool {
    match encoding.codec {
        ENCODING_JPIX | ENCODING_WEBP_LOSSLESS => {
            pixel::PixelLayout::from_byte(encoding.layout).is_some()
                && image::RestoreFormat::from_byte(encoding.restore).is_some()
        }
        ENCODING_FLAC_WAV => encoding.layout == 0 && encoding.restore == 0,
        _ => false,
    }
}

/// Restores a raster to the original format or an exact WAV to its original bytes.
pub fn restore_bundle_entry(
    encoding: &crate::archive::bundle::EntryEncoding,
    data: &[u8],
) -> Result<Vec<u8>, MediaError> {
    match encoding.codec {
        ENCODING_JPIX | ENCODING_WEBP_LOSSLESS => {
            let codec = image::PixelCodec::from_byte(encoding.codec)
                .ok_or_else(|| MediaError::Corrupt("pixel codec".into()))?;
            let layout = pixel::PixelLayout::from_byte(encoding.layout)
                .ok_or_else(|| MediaError::Corrupt("pixel layout".into()))?;
            let restore = image::RestoreFormat::from_byte(encoding.restore)
                .ok_or_else(|| MediaError::Corrupt("restore format".into()))?;
            image::restore_lossless(codec, layout, restore, data)
        }
        ENCODING_FLAC_WAV => audio::exact_flac_to_wav(data),
        other => Err(MediaError::Corrupt(format!("unknown encoding {other}"))),
    }
}

/// Lower-case extension of `path` (empty if none).
pub fn extension_of(path: &Path) -> String {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Classifies a file by extension.
pub fn classify(path: &Path) -> MediaKind {
    let extension = extension_of(path);
    let extension = extension.as_str();
    if IMAGE_EXTENSIONS.contains(&extension) {
        MediaKind::Image
    } else if AUDIO_EXTENSIONS.contains(&extension) {
        MediaKind::Audio
    } else if VIDEO_EXTENSIONS.contains(&extension) {
        MediaKind::Video
    } else {
        MediaKind::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        assert_eq!(classify(Path::new("a/B.PNG")), MediaKind::Image);
        assert_eq!(classify(Path::new("song.flac")), MediaKind::Audio);
        assert_eq!(classify(Path::new("clip.MKV")), MediaKind::Video);
        assert_eq!(classify(Path::new("notes.txt")), MediaKind::Other);
        assert_eq!(classify(Path::new("noext")), MediaKind::Other);
    }
}
