//! Thin, dependency-free wrapper around the `ffmpeg` / `ffprobe` executables.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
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
}

impl MediaInfo {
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

impl Ffmpeg {
    /// Finds ffmpeg and ffprobe (`JANUS_FFMPEG` / `JANUS_FFPROBE`, else `PATH`).
    pub fn locate() -> Result<Self, MediaError> {
        let ffmpeg = std::env::var_os("JANUS_FFMPEG")
            .map(PathBuf::from)
            .unwrap_or_else(|| "ffmpeg".into());
        let ffprobe = std::env::var_os("JANUS_FFPROBE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "ffprobe".into());
        let output = Command::new(&ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .stdin(Stdio::null())
            .output()
            .map_err(|_| MediaError::FfmpegMissing)?;
        if !output.status.success() {
            return Err(MediaError::FfmpegMissing);
        }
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
        Command::new(&ffprobe)
            .arg("-version")
            .stdin(Stdio::null())
            .output()
            .map_err(|_| MediaError::FfmpegMissing)?;
        let version = Command::new(&ffmpeg)
            .arg("-version")
            .output()
            .ok()
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .map(str::to_string)
            })
            .unwrap_or_default();
        Ok(Self {
            ffmpeg,
            ffprobe,
            encoders,
            version,
        })
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn has_encoder(&self, name: &str) -> bool {
        self.encoders.contains(name)
    }

    /// Probes a media file with ffprobe.
    pub fn probe(&self, path: &Path) -> Result<MediaInfo, MediaError> {
        let output = Command::new(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| MediaError::io("run ffprobe", error))?;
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
                    let mut text = String::new();
                    let mut reader = BufReader::new(stderr);
                    let _ignored = reader.read_to_string(&mut text);
                    for line in text.lines() {
                        if tail.len() == STDERR_TAIL_LINES {
                            tail.pop_front();
                        }
                        tail.push_back(line.to_string());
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
        self.run(&arguments, None, &|_| {}, &AtomicBool::new(false))
            .map(|_| ())
    }

    /// Measures PSNR and SSIM of `distorted` against `reference` (all frames, passthrough timing).
    pub fn measure_video(
        &self,
        reference: &Path,
        distorted: &Path,
    ) -> Result<VideoQuality, MediaError> {
        let arguments: Vec<OsString> = vec![
            "-v".into(),
            "info".into(),
            "-i".into(),
            distorted.into(),
            "-i".into(),
            reference.into(),
            "-lavfi".into(),
            "[0:v:0]settb=1/25,setpts=N[d];[1:v:0]settb=1/25,setpts=N[r];[d]split[d1][d2];[r]split[r1][r2];[d1][r1]psnr;[d2][r2]ssim".into(),
            "-f".into(),
            "null".into(),
            "-".into(),
        ];
        let output = Command::new(&self.ffmpeg)
            .args(["-hide_banner", "-nostdin"])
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
            (Some(psnr_db), Some(ssim)) => Ok(VideoQuality { psnr_db, ssim }),
            _ => Err(MediaError::Ffmpeg {
                status: output.status.to_string(),
                stderr: text.lines().rev().take(10).collect::<Vec<_>>().join("\n"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_and_crf_mapping() {
        assert_eq!(parse_rate("60/1"), Some(60.0));
        assert_eq!(parse_rate("0/0"), None);
        assert_eq!(quality_to_crf(100, 10, 55), 10);
        assert_eq!(quality_to_crf(0, 10, 55), 55);
    }
}
