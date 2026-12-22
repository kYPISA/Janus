//! Preview the same conversion choices used by packing, without encoding a file.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Serialize;

use super::audio::{AudioCodec, AudioSettings};
use super::ffmpeg::{Ffmpeg, MediaInfo};
use super::image::{inspect_raster, ImageTarget, RestoreFormat};
use super::profile::{AudioAction, ImageAction, MediaProfile, VideoAction};
use super::video::VideoSettings;
use super::{classify, extension_of, MediaError, MediaKind};
use crate::archive::bundle::scan_directory;

#[derive(Default)]
pub(crate) struct Tools(OnceLock<Option<Ffmpeg>>);

impl Tools {
    pub fn ffmpeg(&self) -> Result<&Ffmpeg, MediaError> {
        self.0
            .get_or_init(|| Ffmpeg::locate().ok())
            .as_ref()
            .ok_or(MediaError::FfmpegMissing)
    }

    fn require(&self, names: &[&str]) -> Result<(), MediaError> {
        let ffmpeg = self.ffmpeg()?;
        if !names.iter().any(|name| ffmpeg.has_encoder(name)) {
            return Err(MediaError::Unsupported(format!(
                "ffmpeg lacks {}",
                names.join(" or ")
            )));
        }
        Ok(())
    }
}

pub(crate) enum Conversion {
    Keep(&'static str),
    Image(ImageTarget, u8),
    NativeFlac,
    Audio(AudioSettings, MediaInfo),
    Video(VideoSettings, MediaInfo),
}

fn open(path: &Path) -> Result<BufReader<File>, MediaError> {
    File::open(path)
        .map(BufReader::new)
        .map_err(|error| MediaError::io("read input", error))
}

/// A batch writes new files. A lossless archive instead restores the original
/// extension and can use representations that ordinary image viewers cannot read.
pub(crate) fn conversion(
    path: &Path,
    profile: MediaProfile,
    tools: &Tools,
) -> Result<Conversion, MediaError> {
    let ext = extension_of(path);
    let unchanged = Conversion::Keep("original");
    match classify(path) {
        MediaKind::Image => {
            if profile.image_action(&ext, false) == ImageAction::Keep {
                return Ok(unchanged);
            }
            let info = inspect_raster(&ext, open(path)?)?;
            if let Some(reason) = info.keep {
                return Ok(Conversion::Keep(reason));
            }
            let ImageAction::Encode { target, quality } =
                profile.image_action(&ext, info.color.has_alpha())
            else {
                return Ok(unchanged);
            };
            if info.color.bytes_per_pixel() > info.color.channel_count() {
                return Ok(Conversion::Keep("high bit depth"));
            }
            if target == ImageTarget::Avif {
                tools.require(&["libsvtav1", "libaom-av1"])?;
            }
            Ok(Conversion::Image(target, quality))
        }
        MediaKind::Audio => {
            let AudioAction::Encode(settings) = profile.audio_action(&ext) else {
                return Ok(unchanged);
            };
            if settings.codec == AudioCodec::Flac && matches!(ext.as_str(), "wav" | "wave") {
                return if supported_wav(path)? {
                    Ok(Conversion::NativeFlac)
                } else {
                    Ok(Conversion::Keep("unsupported WAV sample format"))
                };
            }
            tools.require(&[if settings.codec == AudioCodec::Flac {
                "flac"
            } else {
                "libopus"
            }])?;
            let info = tools.ffmpeg()?.probe(path)?;
            if info.streams.len() != 1 || info.audio().is_none() || info.chapters != 0 {
                return Ok(Conversion::Keep(
                    "additional streams, chapters or cover art",
                ));
            }
            if settings.codec == AudioCodec::Flac
                && !matches!(
                    info.streams[0].codec.as_str(),
                    "pcm_s8" | "pcm_u8" | "pcm_s16le" | "pcm_s16be" | "pcm_s24le" | "pcm_s24be"
                )
            {
                return Ok(Conversion::Keep("unsupported integer PCM format for FLAC"));
            }
            Ok(Conversion::Audio(settings, info))
        }
        MediaKind::Video => {
            let VideoAction::Encode(settings) = profile.video_action() else {
                return Ok(unchanged);
            };
            let ffmpeg = tools.ffmpeg()?;
            let info = ffmpeg.probe(path)?;
            if let Some(reason) = info.conversion_risk() {
                return Ok(Conversion::Keep(reason));
            }
            super::video::check_encoders(ffmpeg, &info, &settings)?;
            Ok(Conversion::Video(settings, info))
        }
        MediaKind::Other => Ok(unchanged),
    }
}

fn supported_wav(path: &Path) -> Result<bool, MediaError> {
    let reader =
        hound::WavReader::new(open(path)?).map_err(|error| MediaError::Audio(error.to_string()))?;
    Ok(super::audio::supported_pcm(reader.spec()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preservation {
    Bytes,
    Pixels,
    Samples,
    Lossy,
}

impl Preservation {
    pub fn name(self) -> &'static str {
        match self {
            Self::Bytes => "bytes",
            Self::Pixels => "pixels",
            Self::Samples => "samples",
            Self::Lossy => "lossy",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct PlanItem {
    pub path: String,
    pub size: u64,
    pub kind: MediaKind,
    pub preservation: Preservation,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_extension: Option<&'static str>,
}

#[derive(Debug, Default, Serialize)]
pub struct Group {
    pub files: usize,
    pub bytes: u64,
}

/// Aggregate counts deliberately contain no paths or individual file names.
#[derive(Debug, Serialize)]
pub struct PlanSummary {
    pub profile: Option<MediaProfile>,
    pub files: usize,
    pub directories: usize,
    pub skipped_count: usize,
    pub source_bytes: u64,
    /// Size before byte compression, including the directory manifest.
    pub plain_stream_bytes: u64,
    pub stream_limit_bytes: u64,
    pub groups: BTreeMap<Preservation, Group>,
    /// None means no decision needed an external encoder.
    pub ffmpeg_available: Option<bool>,
    pub unresolved: usize,
}

#[derive(Debug, Serialize)]
pub struct Plan {
    #[serde(flatten)]
    pub summary: PlanSummary,
    pub items: Vec<PlanItem>,
    pub skipped: Vec<PathBuf>,
}

type Preview = (Preservation, String, Option<&'static str>);

fn preview(
    path: &Path,
    profile: Option<MediaProfile>,
    tools: &Tools,
) -> Result<Preview, MediaError> {
    use Preservation::*;
    let original = (Bytes, "archive original".into(), None);
    let Some(profile) = profile else {
        return Ok(original);
    };
    if profile == MediaProfile::Lossless {
        let ext = extension_of(path);
        if RestoreFormat::from_extension(&ext).is_some() {
            let info = inspect_raster(&ext, open(path)?)?;
            if let Some(reason) = info.keep {
                return Ok((Bytes, format!("keep original ({reason})"), None));
            }
            let codec = if info.color.bytes_per_pixel() > info.color.channel_count() {
                "JPIX"
            } else {
                "JPIX or WebP lossless"
            };
            return Ok((Pixels, format!("try {codec}, metadata may change"), None));
        }
        if matches!(ext.as_str(), "wav" | "wave") && supported_wav(path)? {
            return Ok((
                Bytes,
                "try FLAC with original WAV header and trailer".into(),
                None,
            ));
        }
        return Ok(original);
    }
    Ok(match conversion(path, profile, tools)? {
        Conversion::Keep(reason) => (Bytes, format!("keep {reason}"), None),
        Conversion::Image(target, quality) => {
            let (mode, action) = if target == ImageTarget::WebpLossless {
                (Pixels, "try WebP lossless, metadata may change".into())
            } else {
                (Lossy, format!("try {} q{quality}", target.extension()))
            };
            (mode, action, Some(target.extension()))
        }
        Conversion::NativeFlac => (Samples, "try FLAC".into(), Some("flac")),
        Conversion::Audio(settings, _) => {
            let (mode, action) = if settings.codec == AudioCodec::Flac {
                (Samples, "try FLAC".into())
            } else {
                (Lossy, format!("try Opus {} kb/s", settings.kbps))
            };
            (mode, action, Some(settings.codec.extension()))
        }
        Conversion::Video(settings, _) => (
            Lossy,
            format!("try {:?} CRF {}", settings.codec, settings.crf),
            Some(settings.extension()),
        ),
    })
}

/// Inspect paths and media headers only. The encoder can still fall back to
/// original bytes if a candidate fails or does not save enough space.
pub fn plan_directory(root: &Path, profile: Option<MediaProfile>) -> Result<Plan, MediaError> {
    let scan = scan_directory(root, None)?;
    let tools = Tools::default();
    let mut groups = BTreeMap::<Preservation, Group>::new();
    let mut unresolved = 0;
    let mut items = Vec::with_capacity(scan.files.len());
    for (entry, path) in scan
        .manifest
        .entries
        .iter()
        .filter(|e| e.is_file())
        .zip(&scan.files)
    {
        let (preservation, action, target_extension) = preview(path, profile, &tools)
            .unwrap_or_else(|error| {
                unresolved += 1;
                (
                    Preservation::Bytes,
                    format!("keep original ({error})"),
                    None,
                )
            });
        let group = groups.entry(preservation).or_default();
        group.files += 1;
        group.bytes += entry.size;
        items.push(PlanItem {
            path: entry.path.clone(),
            size: entry.size,
            kind: classify(path),
            preservation,
            action,
            target_extension,
        });
    }
    let summary = PlanSummary {
        profile,
        files: items.len(),
        directories: scan.manifest.directory_count(),
        skipped_count: scan.skipped.len(),
        source_bytes: scan.manifest.data_size(),
        plain_stream_bytes: scan.manifest.stream_size(),
        stream_limit_bytes: crate::archive::format::MAX_OUTPUT_SIZE,
        groups,
        ffmpeg_available: tools.0.get().map(Option::is_some),
        unresolved,
    };
    let skipped = scan
        .skipped
        .iter()
        .map(|p| p.strip_prefix(root).unwrap_or(p).to_path_buf())
        .collect();
    Ok(Plan {
        summary,
        items,
        skipped,
    })
}
