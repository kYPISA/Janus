//! Video re-encoding (H.264 / H.265 / AV1 / VP9) through ffmpeg presets.

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::media::ffmpeg::{Ffmpeg, MediaInfo, VideoQuality};
use crate::media::MediaError;

/// Video codec family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
    Vp9,
}

/// Encoder speed / efficiency trade-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Speed {
    Fast,
    Medium,
    Slow,
}

/// Settings for one video encode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoSettings {
    pub codec: VideoCodec,
    /// Constant rate factor (codec scale: x264/x265 0..51, AV1 0..63, VP9 0..63).
    pub crf: u32,
    pub speed: Speed,
    /// Optional downscale so that height <= this value (keeps aspect ratio).
    pub max_height: Option<u32>,
    /// Audio bitrate in kbit/s when audio has to be re-encoded (Opus/AAC).
    pub audio_kbps: u32,
    /// Copy compatible audio streams instead of re-encoding.
    pub copy_audio: bool,
}

impl VideoSettings {
    pub fn new(codec: VideoCodec, crf: u32, speed: Speed) -> Self {
        Self {
            codec,
            crf,
            speed,
            max_height: None,
            audio_kbps: 128,
            copy_audio: true,
        }
    }

    // The encoder and the reference for quality measurements must see the
    // same resize. YUV 4:2:0 encoders also require an even height.
    fn scale_filter(&self, info: &MediaInfo) -> Option<String> {
        let limit = self.max_height?;
        let height = info.video()?.height?;
        (height > limit).then(|| format!("scale=-2:{}:flags=lanczos", limit & !1))
    }

    /// File extension of the produced container.
    pub fn extension(&self) -> &'static str {
        match self.codec {
            VideoCodec::Vp9 => "webm",
            _ => "mp4",
        }
    }
}

/// Outcome of a video encode.
#[derive(Debug, Clone, Serialize)]
pub struct VideoReport {
    pub encoder: String,
    pub input_size: u64,
    pub output_size: u64,
    pub elapsed_s: f64,
    pub duration_s: Option<f64>,
    pub ratio: f64,
}

fn encoder_arguments(
    ffmpeg: &Ffmpeg,
    settings: &VideoSettings,
) -> Result<(String, Vec<String>), MediaError> {
    let max_crf = match settings.codec {
        VideoCodec::H264 | VideoCodec::H265 => 51,
        VideoCodec::Av1 | VideoCodec::Vp9 => 63,
    };
    if settings.crf > max_crf {
        return Err(MediaError::Unsupported(format!(
            "CRF must be between 0 and {max_crf} for {:?}",
            settings.codec
        )));
    }
    if settings.max_height.is_some_and(|height| height < 2) {
        return Err(MediaError::Unsupported(
            "max-height must be at least 2".into(),
        ));
    }
    let crf = settings.crf.to_string();
    let named = |speed: Speed| match speed {
        Speed::Fast => "fast",
        Speed::Medium => "medium",
        Speed::Slow => "slow",
    };
    let pick = |candidates: &[&str]| {
        candidates
            .iter()
            .find(|name| ffmpeg.has_encoder(name))
            .map(|name| name.to_string())
    };
    Ok(match settings.codec {
        VideoCodec::H264 => {
            let encoder = pick(&["libx264"])
                .ok_or_else(|| MediaError::Unsupported("ffmpeg lacks libx264".into()))?;
            let arguments = vec![
                "-crf".into(),
                crf,
                "-preset".into(),
                named(settings.speed).into(),
            ];
            (encoder, arguments)
        }
        VideoCodec::H265 => {
            let encoder = pick(&["libx265"])
                .ok_or_else(|| MediaError::Unsupported("ffmpeg lacks libx265".into()))?;
            let arguments = vec![
                "-crf".into(),
                crf,
                "-preset".into(),
                named(settings.speed).into(),
                "-tag:v".into(),
                "hvc1".into(),
                "-x265-params".into(),
                "log-level=error".into(),
            ];
            (encoder, arguments)
        }
        VideoCodec::Av1 => {
            if ffmpeg.has_encoder("libsvtav1") {
                let preset = match settings.speed {
                    Speed::Fast => "10",
                    Speed::Medium => "8",
                    Speed::Slow => "5",
                };
                (
                    "libsvtav1".into(),
                    vec!["-crf".into(), crf, "-preset".into(), preset.into()],
                )
            } else if ffmpeg.has_encoder("libaom-av1") {
                let cpu = match settings.speed {
                    Speed::Fast => "8",
                    Speed::Medium => "6",
                    Speed::Slow => "4",
                };
                (
                    "libaom-av1".into(),
                    vec![
                        "-crf".into(),
                        crf,
                        "-b:v".into(),
                        "0".into(),
                        "-cpu-used".into(),
                        cpu.into(),
                        "-row-mt".into(),
                        "1".into(),
                    ],
                )
            } else {
                return Err(MediaError::Unsupported(
                    "ffmpeg lacks an AV1 encoder".into(),
                ));
            }
        }
        VideoCodec::Vp9 => {
            let encoder = pick(&["libvpx-vp9"])
                .ok_or_else(|| MediaError::Unsupported("ffmpeg lacks libvpx-vp9".into()))?;
            let cpu = match settings.speed {
                Speed::Fast => "4",
                Speed::Medium => "2",
                Speed::Slow => "1",
            };
            (
                encoder,
                vec![
                    "-crf".into(),
                    crf,
                    "-b:v".into(),
                    "0".into(),
                    "-deadline".into(),
                    "good".into(),
                    "-cpu-used".into(),
                    cpu.into(),
                    "-row-mt".into(),
                    "1".into(),
                ],
            )
        }
    })
}

fn audio_arguments(info: &MediaInfo, settings: &VideoSettings) -> Vec<String> {
    let Some(audio) = info.audio() else {
        return vec!["-an".into()];
    };
    let webm = settings.codec == VideoCodec::Vp9;
    let compatible = if webm {
        matches!(audio.codec.as_str(), "opus" | "vorbis")
    } else {
        matches!(
            audio.codec.as_str(),
            "aac" | "mp3" | "opus" | "ac3" | "eac3" | "alac"
        )
    };
    if settings.copy_audio && compatible {
        vec!["-c:a".into(), "copy".into()]
    } else {
        vec![
            "-c:a".into(),
            "libopus".into(),
            "-b:a".into(),
            format!("{}k", settings.audio_kbps),
        ]
    }
}

pub(crate) fn check_encoders(
    ffmpeg: &Ffmpeg,
    info: &MediaInfo,
    settings: &VideoSettings,
) -> Result<(), MediaError> {
    encoder_arguments(ffmpeg, settings)?;
    if audio_arguments(info, settings)
        .iter()
        .any(|arg| arg == "libopus")
        && !ffmpeg.has_encoder("libopus")
    {
        return Err(MediaError::Unsupported("ffmpeg lacks libopus".into()));
    }
    Ok(())
}

/// Builds the full ffmpeg argument list for a video encode.
pub fn build_arguments(
    ffmpeg: &Ffmpeg,
    info: &MediaInfo,
    input: &Path,
    output: &Path,
    settings: &VideoSettings,
) -> Result<(String, Vec<OsString>), MediaError> {
    let (encoder, codec_arguments) = encoder_arguments(ffmpeg, settings)?;
    let mut arguments: Vec<OsString> = vec!["-v".into(), "error".into(), "-i".into(), input.into()];
    arguments.extend(["-map", "0:v:0", "-map", "0:a:0?", "-c:v"].map(OsString::from));
    arguments.push(encoder.clone().into());
    arguments.extend(codec_arguments.into_iter().map(OsString::from));
    arguments.extend(["-pix_fmt", "yuv420p", "-fps_mode", "passthrough"].map(OsString::from));
    if let Some(scale) = settings.scale_filter(info) {
        arguments.extend(["-vf".into(), scale.into()]);
    }
    arguments.extend(
        audio_arguments(info, settings)
            .into_iter()
            .map(OsString::from),
    );
    if settings.extension() == "mp4" {
        arguments.extend(["-movflags", "+faststart"].map(OsString::from));
    }
    arguments.push(output.into());
    Ok((encoder, arguments))
}

/// Re-encodes `input` into `output` (container chosen by the output extension).
pub fn transcode_video(
    ffmpeg: &Ffmpeg,
    input: &Path,
    output: &Path,
    settings: &VideoSettings,
    progress: &(dyn Fn(f64) + Sync),
    cancel: &AtomicBool,
) -> Result<VideoReport, MediaError> {
    let info = ffmpeg.probe(input)?;
    transcode_probed(ffmpeg, &info, output, settings, progress, cancel)
}

pub fn transcode_probed(
    ffmpeg: &Ffmpeg,
    info: &MediaInfo,
    output: &Path,
    settings: &VideoSettings,
    progress: &(dyn Fn(f64) + Sync),
    cancel: &AtomicBool,
) -> Result<VideoReport, MediaError> {
    transcode_with_metrics(ffmpeg, info, output, settings, progress, cancel, false)
        .map(|(report, _)| report)
}

/// Optionally measure the staged video before replacing the output. When
/// downscaling, scores describe compression relative to the resized source.
pub fn transcode_with_metrics(
    ffmpeg: &Ffmpeg,
    info: &MediaInfo,
    output: &Path,
    settings: &VideoSettings,
    progress: &(dyn Fn(f64) + Sync),
    cancel: &AtomicBool,
    measure: bool,
) -> Result<(VideoReport, Option<VideoQuality>), MediaError> {
    let started = Instant::now();
    let input = &info.path;
    if info.video().is_none() {
        return Err(MediaError::Unsupported(format!(
            "{} has no video stream",
            input.display()
        )));
    }
    let (encoder, arguments) = build_arguments(ffmpeg, info, input, output, settings)?;
    let (output_size, (elapsed_s, quality)) = ffmpeg.run_to_file_checked(
        input,
        arguments,
        info.duration_s,
        progress,
        cancel,
        |staged| {
            let elapsed_s = started.elapsed().as_secs_f64();
            let quality = if measure {
                Some(ffmpeg.measure_video_scaled(
                    input,
                    staged,
                    settings.scale_filter(info).as_deref(),
                )?)
            } else {
                None
            };
            Ok((elapsed_s, quality))
        },
    )?;
    let input_size = std::fs::metadata(input)
        .map(|metadata| metadata.len())
        .unwrap_or(info.size);
    let report = VideoReport {
        encoder,
        input_size,
        output_size,
        elapsed_s,
        duration_s: info.duration_s,
        ratio: if input_size > 0 {
            output_size as f64 / input_size as f64
        } else {
            0.0
        },
    };
    Ok((report, quality))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::ffmpeg::StreamInfo;

    #[test]
    fn scaling_respects_the_height_limit_without_upscaling() {
        let info = MediaInfo {
            streams: vec![StreamInfo {
                kind: "video".into(),
                height: Some(270),
                ..StreamInfo::default()
            }],
            ..MediaInfo::default()
        };
        let mut settings = VideoSettings::new(VideoCodec::H265, 23, Speed::Medium);
        assert!(settings.scale_filter(&info).is_none());
        settings.max_height = Some(480);
        assert!(settings.scale_filter(&info).is_none());
        settings.max_height = Some(181);
        assert_eq!(
            settings.scale_filter(&info).as_deref(),
            Some("scale=-2:180:flags=lanczos")
        );
    }
}
