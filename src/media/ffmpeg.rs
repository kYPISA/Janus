//! Thin, dependency-free wrapper around the `ffmpeg` / `ffprobe` executables.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::media::image::ImageTarget;
use crate::media::{classify, MediaError, MediaKind};

const STDERR_TAIL_LINES: usize = 40;

/// Located ffmpeg/ffprobe pair and the set of available encoders.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    encoders: HashSet<String>,
    version: String,
}

/// One stream reported by ffprobe.
#[derive(Debug, Clone, Default, Serialize)]
pub struct StreamInfo {
    pub index: u32,
    pub kind: String,
    pub codec: String,
    pub profile: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub pixel_format: Option<String>,
    pub color_transfer: Option<String>,
    pub attached_picture: bool,
    pub rotated: bool,
    pub frame_rate: Option<f64>,
    pub frames: Option<u64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub bit_rate: Option<u64>,
    pub duration_s: Option<f64>,
}

/// Container-level metadata.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub kind: Option<MediaKind>,
    pub format: String,
    pub size: u64,
    pub duration_s: Option<f64>,
    pub bit_rate: Option<u64>,
    pub streams: Vec<StreamInfo>,
    pub chapters: usize,
}

impl MediaInfo {
    /// The batch video presets map one image stream and at most one audio track.
    pub fn conversion_risk(&self) -> Option<&'static str> {
        let Some(video) = self.video() else {
            return Some("missing video stream");
        };
        if self.streams.len() != 1 + usize::from(self.audio().is_some()) {
            return Some("extra tracks, subtitles or attachments");
        }
        if self.chapters > 0 {
            return Some("chapter markers");
        }
        if video.attached_picture || video.rotated {
            return Some("cover art or display rotation");
        }
        if matches!(
            video.color_transfer.as_deref(),
            Some("smpte2084" | "arib-std-b67")
        ) {
            return Some("HDR transfer function");
        }
        if !matches!(video.pixel_format.as_deref(), Some("yuv420p" | "yuvj420p")) {
            return Some("pixel format would change to 8-bit YUV 4:2:0");
        }
        None
    }

    pub fn video(&self) -> Option<&StreamInfo> {
        self.streams.iter().find(|stream| stream.kind == "video")
    }

    pub fn audio(&self) -> Option<&StreamInfo> {
        self.streams.iter().find(|stream| stream.kind == "audio")
    }
}

/// PSNR / SSIM of a re-encoded video against its source (ffmpeg filters).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct VideoQuality {
    pub psnr_db: f64,
    pub ssim: f64,
}

fn parse_rate(value: &str) -> Option<f64> {
    let (numerator, denominator) = value.split_once('/')?;
    let numerator: f64 = numerator.parse().ok()?;
    let denominator: f64 = denominator.parse().ok()?;
    (denominator > 0.0 && numerator > 0.0).then_some(numerator / denominator)
}

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn json_f64(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn quality_to_crf(quality: u8, best: u32, worst: u32) -> u32 {
    let quality = u32::from(quality.min(100));
    worst - (worst - best) * quality / 100
}

fn ffprobe_path() -> PathBuf {
    std::env::var_os("JANUS_FFPROBE")
        .map(PathBuf::from)
        .unwrap_or_else(|| "ffprobe".into())
}

impl Ffmpeg {
    /// Finds ffmpeg and ffprobe (`JANUS_FFMPEG` / `JANUS_FFPROBE`, else `PATH`).
    pub fn locate() -> Result<Self, MediaError> {
        Self::locate_with(|probe| {
            let output = Command::new(probe)
                .arg("-version")
                .stdin(Stdio::null())
                .output()
                .map_err(|_| MediaError::FfmpegMissing)?;
            output
                .status
                .success()
                .then_some(())
                .ok_or(MediaError::FfmpegMissing)
        })
        .map(|(tools, ())| tools)
    }

    /// Probe the first input while FFmpeg lists its encoders. This avoids
    /// separate version checks on the critical path of a single conversion.
    pub fn locate_and_probe(path: &Path) -> Result<(Self, MediaInfo), MediaError> {
        Self::locate_with(|probe| Self::probe_with(probe, path))
    }

    fn locate_with<T>(
        check: impl FnOnce(&Path) -> Result<T, MediaError>,
    ) -> Result<(Self, T), MediaError> {
        let ffmpeg = std::env::var_os("JANUS_FFMPEG")
            .map(PathBuf::from)
            .unwrap_or_else(|| "ffmpeg".into());
        let ffprobe = ffprobe_path();
        let process = Command::new(&ffmpeg)
            .arg("-encoders")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| MediaError::FfmpegMissing)?;
        let checked = check(&ffprobe);
        // Always reap the child, including when ffprobe rejects the input.
        let output = process
            .wait_with_output()
            .map_err(|_| MediaError::FfmpegMissing)?;
        if !output.status.success() {
            return Err(MediaError::FfmpegMissing);
        }
        let version = String::from_utf8_lossy(&output.stderr)
            .lines()
            .find(|line| line.starts_with("ffmpeg version"))
            .unwrap_or_default()
            .to_string();
        let listing = String::from_utf8_lossy(&output.stdout);
        let encoders = listing
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let flags = parts.next()?;
                let name = parts.next()?;
                (flags.len() == 6 && name != "=").then(|| name.to_string())
            })
            .collect();
        Ok((
            Self {
                ffmpeg,
                ffprobe,
                encoders,
                version,
            },
            checked?,
        ))
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn has_encoder(&self, name: &str) -> bool {
        self.encoders.contains(name)
    }

    /// Probes a media file with ffprobe.
    pub fn probe(&self, path: &Path) -> Result<MediaInfo, MediaError> {
        Self::probe_with(&self.ffprobe, path)
    }

    /// Read metadata with ffprobe only. No encoder lookup is needed.
    pub fn probe_file(path: &Path) -> Result<MediaInfo, MediaError> {
        Self::probe_with(&ffprobe_path(), path)
    }

    fn probe_with(probe: &Path, path: &Path) -> Result<MediaInfo, MediaError> {
        let output = Command::new(probe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
                "-show_chapters",
                "-i",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    MediaError::FfmpegMissing
                } else {
                    MediaError::io("run ffprobe", error)
                }
            })?;
        if !output.status.success() {
            return Err(MediaError::Ffmpeg {
                status: output.status.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| MediaError::Corrupt(format!("ffprobe JSON: {error}")))?;
        let format = &json["format"];
        let streams = json["streams"]
            .as_array()
            .map(|streams| {
                streams
                    .iter()
                    .map(|stream| StreamInfo {
                        index: json_u64(&stream["index"]).unwrap_or(0) as u32,
                        kind: stream["codec_type"]
                            .as_str()
                            .unwrap_or("unknown")
                            .to_string(),
                        codec: stream["codec_name"]
                            .as_str()
                            .unwrap_or("unknown")
                            .to_string(),
                        profile: stream["profile"].as_str().map(str::to_string),
                        width: json_u64(&stream["width"]).map(|value| value as u32),
                        height: json_u64(&stream["height"]).map(|value| value as u32),
                        pixel_format: stream["pix_fmt"].as_str().map(str::to_string),
                        color_transfer: stream["color_transfer"].as_str().map(str::to_string),
                        attached_picture: json_u64(&stream["disposition"]["attached_pic"])
                            == Some(1),
                        rotated: json_f64(&stream["tags"]["rotate"])
                            .is_some_and(|angle| angle != 0.0)
                            || stream["side_data_list"].as_array().is_some_and(|list| {
                                list.iter().any(|side| {
                                    json_f64(&side["rotation"]).is_some_and(|angle| angle != 0.0)
                                })
                            }),
                        frame_rate: stream["avg_frame_rate"].as_str().and_then(parse_rate),
                        frames: json_u64(&stream["nb_frames"]),
                        sample_rate: json_u64(&stream["sample_rate"]).map(|value| value as u32),
                        channels: json_u64(&stream["channels"]).map(|value| value as u32),
                        bit_rate: json_u64(&stream["bit_rate"]),
                        duration_s: json_f64(&stream["duration"]),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(MediaInfo {
            path: path.to_path_buf(),
            kind: Some(classify(path)),
            format: format["format_name"]
                .as_str()
                .unwrap_or("unknown")
                .to_string(),
            size: json_u64(&format["size"]).unwrap_or(0),
            duration_s: json_f64(&format["duration"]),
            bit_rate: json_u64(&format["bit_rate"]),
            streams,
            chapters: json["chapters"].as_array().map_or(0, Vec::len),
        })
    }

    /// Runs ffmpeg with `arguments`, reporting progress (0..1) when `duration_s` is known.
    pub fn run(
        &self,
        arguments: &[OsString],
        duration_s: Option<f64>,
        progress: &(dyn Fn(f64) + Sync),
        cancel: &AtomicBool,
    ) -> Result<String, MediaError> {
        let mut child = Command::new(&self.ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-xerror",
                "-y",
                "-progress",
                "pipe:1",
                "-nostats",
            ])
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| MediaError::io("run ffmpeg", error))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tail, cancelled) = std::thread::scope(|scope| {
            let collector = scope.spawn(move || {
                let mut tail = VecDeque::new();
                if let Some(stderr) = stderr {
                    for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                        if tail.len() == STDERR_TAIL_LINES {
                            tail.pop_front();
                        }
                        tail.push_back(String::from_utf8_lossy(&line).trim_end().to_owned());
                    }
                }
                tail.into_iter().collect::<Vec<_>>().join("\n")
            });
            let mut cancelled = false;
            if let Some(stdout) = stdout {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if cancel.load(Ordering::Relaxed) {
                        let _ignored = child.kill();
                        cancelled = true;
                        break;
                    }
                    if let (Some(value), Some(total)) =
                        (line.strip_prefix("out_time_us="), duration_s)
                    {
                        if let Ok(micros) = value.trim().parse::<f64>() {
                            if total > 0.0 {
                                progress((micros / 1e6 / total).clamp(0.0, 1.0));
                            }
                        }
                    }
                }
            }
            (collector.join().unwrap_or_default(), cancelled)
        });
        let status = child
            .wait()
            .map_err(|error| MediaError::io("wait for ffmpeg", error))?;
        if cancelled {
            return Err(MediaError::Cancelled);
        }
        if !status.success() {
            return Err(MediaError::Ffmpeg {
                status: status.to_string(),
                stderr: tail,
            });
        }
        progress(1.0);
        Ok(tail)
    }

    /// Stage a single-output command alongside its destination. FFmpeg can
    /// truncate a file before reporting an incompatible codec or container.
    pub(crate) fn run_to_file(
        &self,
        input: &Path,
        arguments: Vec<OsString>,
        duration_s: Option<f64>,
        progress: &(dyn Fn(f64) + Sync),
        cancel: &AtomicBool,
    ) -> Result<u64, MediaError> {
        self.run_to_file_checked(input, arguments, duration_s, progress, cancel, |_| Ok(()))
            .map(|(bytes, ())| bytes)
    }

    /// Keep a previous output intact until the caller has checked the encode.
    pub(crate) fn run_to_file_checked<T>(
        &self,
        input: &Path,
        mut arguments: Vec<OsString>,
        duration_s: Option<f64>,
        progress: &(dyn Fn(f64) + Sync),
        cancel: &AtomicBool,
        check: impl FnOnce(&Path) -> Result<T, MediaError>,
    ) -> Result<(u64, T), MediaError> {
        use crate::archive::fsio::{ensure_distinct, ensure_writable_destination};

        let output = arguments
            .pop()
            .map(PathBuf::from)
            .ok_or_else(|| MediaError::Unsupported("missing ffmpeg output".into()))?;
        ensure_distinct(input, &output)?;
        ensure_writable_destination(&output)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(MediaError::Cancelled);
        }
        let temporary = crate::media::temporary_for(&output)?;
        arguments.push(temporary.as_os_str().to_owned());
        self.run(&arguments, duration_s, progress, cancel)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(MediaError::Cancelled);
        }
        let size = std::fs::metadata(&temporary)
            .map_err(|error| MediaError::io("stat ffmpeg output", error))?
            .len();
        if size == 0 {
            return Err(MediaError::Corrupt("ffmpeg produced an empty file".into()));
        }
        let checked = check(&temporary)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(MediaError::Cancelled);
        }
        ensure_writable_destination(&output)?;
        temporary
            .persist(&output)
            .map_err(|error| MediaError::io(format!("write {}", output.display()), error.error))?;
        Ok((size, checked))
    }

    /// Encodes a still image to AVIF or JPEG XL.
    pub fn encode_still(
        &self,
        input: &Path,
        output: &Path,
        target: ImageTarget,
        quality: u8,
    ) -> Result<(), MediaError> {
        let mut arguments: Vec<OsString> =
            vec!["-v".into(), "error".into(), "-i".into(), input.into()];
        match target {
            ImageTarget::Avif => {
                if self.has_encoder("libsvtav1") {
                    let crf = quality_to_crf(quality, 10, 55);
                    arguments.extend(
                        [
                            "-c:v",
                            "libsvtav1",
                            "-crf",
                            &crf.to_string(),
                            "-preset",
                            "6",
                            "-pix_fmt",
                            "yuv420p",
                        ]
                        .map(OsString::from),
                    );
                } else if self.has_encoder("libaom-av1") {
                    let crf = quality_to_crf(quality, 10, 55);
                    arguments.extend(
                        [
                            "-c:v",
                            "libaom-av1",
                            "-crf",
                            &crf.to_string(),
                            "-b:v",
                            "0",
                            "-cpu-used",
                            "6",
                            "-still-picture",
                            "1",
                        ]
                        .map(OsString::from),
                    );
                } else {
                    return Err(MediaError::Unsupported("no AV1 encoder in ffmpeg".into()));
                }
                arguments.extend(["-frames:v", "1", "-f", "avif"].map(OsString::from));
            }
            ImageTarget::Jxl => {
                if !self.has_encoder("libjxl") {
                    return Err(MediaError::Unsupported("ffmpeg lacks libjxl".into()));
                }
                let distance = if quality >= 100 {
                    0.0
                } else {
                    (100.0 - f64::from(quality)) / 10.0 + 0.1
                };
                arguments.extend(
                    [
                        "-c:v",
                        "libjxl",
                        "-distance",
                        &format!("{distance:.2}"),
                        "-effort",
                        "7",
                        "-frames:v",
                        "1",
                    ]
                    .map(OsString::from),
                );
            }
            _ => {
                return Err(MediaError::Unsupported(
                    "encode_still supports AVIF and JPEG XL".into(),
                ))
            }
        }
        arguments.push(output.into());
        self.run_to_file(input, arguments, None, &|_| {}, &AtomicBool::new(false))
            .map(|_| ())
    }

    /// Measures PSNR and SSIM by matching decoded frames in order.
    pub fn measure_video(
        &self,
        reference: &Path,
        distorted: &Path,
    ) -> Result<VideoQuality, MediaError> {
        self.measure_video_scaled(reference, distorted, None)
    }

    pub(crate) fn measure_video_scaled(
        &self,
        reference: &Path,
        distorted: &Path,
        scale: Option<&str>,
    ) -> Result<VideoQuality, MediaError> {
        let scale = scale.map(|filter| format!("{filter},")).unwrap_or_default();
        let filters = format!(
            "[0:v:0]settb=1/25,setpts=N[d];[1:v:0]{scale}settb=1/25,setpts=N[r];\
             [d]split[d1][d2];[r]split[r1][r2];[d1][r1]psnr;[d2][r2]ssim"
        );
        let arguments: Vec<OsString> = vec![
            "-v".into(),
            "info".into(),
            "-i".into(),
            distorted.into(),
            "-i".into(),
            reference.into(),
            "-lavfi".into(),
            filters.into(),
            "-an".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ];
        let output = Command::new(&self.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-xerror", "-nostats"])
            .args(&arguments)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| MediaError::io("run ffmpeg", error))?;
        let text = String::from_utf8_lossy(&output.stderr);
        let psnr = text
            .lines()
            .filter(|line| line.contains("PSNR") && line.contains("average:"))
            .filter_map(|line| {
                line.split("average:")
                    .nth(1)?
                    .split_whitespace()
                    .next()?
                    .parse::<f64>()
                    .ok()
            })
            .next_back();
        let ssim = text
            .lines()
            .filter(|line| line.contains("SSIM") && line.contains("All:"))
            .filter_map(|line| {
                line.split("All:")
                    .nth(1)?
                    .split_whitespace()
                    .next()?
                    .parse::<f64>()
                    .ok()
            })
            .next_back();
        match (psnr, ssim) {
            (Some(psnr_db), Some(ssim)) if output.status.success() => {
                Ok(VideoQuality { psnr_db, ssim })
            }
            _ => Err(MediaError::Ffmpeg {
                status: output.status.to_string(),
                stderr: text
                    .lines()
                    .rev()
                    .take(20)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_simple_sdr_streams_are_batch_candidates() {
        let mut info = MediaInfo {
            streams: vec![StreamInfo {
                kind: "video".into(),
                pixel_format: Some("yuv420p".into()),
                ..StreamInfo::default()
            }],
            ..MediaInfo::default()
        };
        assert_eq!(info.conversion_risk(), None);
        info.chapters = 1;
        assert!(info.conversion_risk().is_some());
        info.chapters = 0;
        info.streams[0].color_transfer = Some("smpte2084".into());
        assert!(info.conversion_risk().is_some());
        info.streams[0].color_transfer = None;
        info.streams[0].rotated = true;
        assert!(info.conversion_risk().is_some());
        info.streams[0].rotated = false;
        info.streams.push(StreamInfo {
            kind: "subtitle".into(),
            ..StreamInfo::default()
        });
        assert!(info.conversion_risk().is_some());
    }

    #[test]
    fn rates_and_crf_mapping() {
        assert_eq!(parse_rate("60/1"), Some(60.0));
        assert_eq!(parse_rate("0/0"), None);
        assert_eq!(quality_to_crf(100, 10, 55), 10);
        assert_eq!(quality_to_crf(0, 10, 55), 55);
    }
}
