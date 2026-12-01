//! Mixed media batch processing with lane scheduling.
//!
//! Video files run one at a time on a dedicated lane (each ffmpeg encode is already
//! multi-threaded), while images, audio and plain copies run concurrently on a rayon pool
//! sized to the remaining cores. Every output is written to a temporary file and renamed;
//! when an encode does not make a file at least 5 % smaller the original is copied instead.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Instant;

use rayon::prelude::*;
use serde::Serialize;

use crate::archive::bundle::{scan_directory, validate_relative_path};
use crate::media::audio::transcode_audio;
use crate::media::ffmpeg::Ffmpeg;
use crate::media::image::{decode_image, encode_image};
use crate::media::profile::{AudioAction, ImageAction, MediaProfile, VideoAction};
use crate::media::video::transcode_video;
use crate::media::{classify, extension_of, MediaError, MediaKind};

const MIN_GAIN: f64 = 0.95;

/// Batch settings.
#[derive(Debug, Clone, Default)]
pub struct BatchOptions {
    pub profile: MediaProfile,
    /// Worker threads for images/audio (0 = all cores, minus one while video runs).
    pub threads: usize,
    /// Keep encodes even when they are not smaller than the source.
    pub keep_larger: bool,
}

/// Result for one input file.
#[derive(Debug, Clone, Serialize)]
pub struct BatchItem {
    pub source: String,
    pub output: String,
    pub kind: MediaKind,
    pub action: String,
    pub input_size: u64,
    pub output_size: u64,
    pub elapsed_s: f64,
    pub error: Option<String>,
}

/// Totals per media kind.
#[derive(Debug, Clone, Default, Serialize)]
pub struct KindTotals {
    pub files: usize,
    pub input_size: u64,
    pub output_size: u64,
}

/// Summary of a batch run.
#[derive(Debug, Clone, Serialize)]
pub struct BatchReport {
    pub profile: MediaProfile,
    pub input_size: u64,
    pub output_size: u64,
    pub wall_s: f64,
    pub failures: usize,
    pub by_kind: BTreeMap<String, KindTotals>,
    pub items: Vec<BatchItem>,
}

/// Progress events emitted during a batch.
#[derive(Debug, Clone)]
pub enum BatchEvent<'a> {
    Started { total: usize },
    VideoProgress { source: &'a str, fraction: f64 },
    ItemDone(&'a BatchItem),
}

struct Job {
    source: PathBuf,
    relative: String,
    kind: MediaKind,
    size: u64,
}

fn kind_name(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::Other => "other",
    }
}

fn with_extension(relative: &str, extension: &str) -> String {
    match relative.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() && !stem.ends_with('/') => {
            format!("{stem}.{extension}")
        }
        _ => format!("{relative}.{extension}"),
    }
}

fn unique(relative: String, taken: &Mutex<HashSet<String>>) -> String {
    let Ok(mut taken) = taken.lock() else {
        return relative;
    };
    if taken.insert(relative.to_ascii_lowercase()) {
        return relative;
    }
    let (stem, extension) = relative.rsplit_once('.').unwrap_or((relative.as_str(), ""));
    for counter in 1.. {
        let candidate = if extension.is_empty() {
            format!("{stem}-{counter}")
        } else {
            format!("{stem}-{counter}.{extension}")
        };
        if taken.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    relative
}

fn local(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn temporary_for(destination: &Path) -> Result<tempfile::TempPath, MediaError> {
    let parent = destination.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|error| MediaError::io(format!("create {}", parent.display()), error))?;
    let extension = destination
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let file = tempfile::Builder::new()
        .prefix(".janus-tmp-")
        .suffix(&extension)
        .tempfile_in(parent)
        .map_err(|error| MediaError::io("create temporary file", error))?;
    Ok(file.into_temp_path())
}

fn copy_original(
    job: &Job,
    output_root: &Path,
    taken: &Mutex<HashSet<String>>,
) -> Result<(String, u64), MediaError> {
    let relative = unique(job.relative.clone(), taken);
    let destination = local(output_root, &relative);
    let temporary = temporary_for(&destination)?;
    fs::copy(&job.source, &temporary)
        .map_err(|error| MediaError::io(format!("copy {}", job.source.display()), error))?;
    temporary
        .persist(&destination)
        .map_err(|error| MediaError::io(format!("write {}", destination.display()), error.error))?;
    Ok((relative, job.size))
}

struct Encoded {
    relative: String,
    size: u64,
    action: String,
}

fn finish_encode(
    job: &Job,
    temporary: tempfile::TempPath,
    relative: String,
    action: String,
    output_root: &Path,
    options: &BatchOptions,
    taken: &Mutex<HashSet<String>>,
) -> Result<Encoded, MediaError> {
    let size = fs::metadata(&temporary)
        .map_err(|error| MediaError::io("stat encoded output", error))?
        .len();
    if !options.keep_larger && (size as f64) >= job.size as f64 * MIN_GAIN {
        drop(temporary);
        let (relative, size) = copy_original(job, output_root, taken)?;
        return Ok(Encoded {
            relative,
            size,
            action: format!("kept (no gain from {action})"),
        });
    }
    let relative = unique(relative, taken);
    let destination = local(output_root, &relative);
    temporary
        .persist(&destination)
        .map_err(|error| MediaError::io(format!("write {}", destination.display()), error.error))?;
    Ok(Encoded {
        relative,
        size,
        action,
    })
}

fn process_image(
    job: &Job,
    output_root: &Path,
    options: &BatchOptions,
    ffmpeg: Option<&Ffmpeg>,
    taken: &Mutex<HashSet<String>>,
) -> Result<Encoded, MediaError> {
    let extension = extension_of(&job.source);
    let bytes = fs::read(&job.source)
        .map_err(|error| MediaError::io(format!("read {}", job.source.display()), error))?;
    let decoded = decode_image(&bytes).ok();
    let has_alpha = decoded
        .as_ref()
        .is_some_and(|image| image.color().has_alpha());
    let action = options.profile.image_action(&extension, has_alpha);
    let (ImageAction::Encode { target, quality }, Some(image)) = (action, decoded) else {
        let (relative, size) = copy_original(job, output_root, taken)?;
        return Ok(Encoded {
            relative,
            size,
            action: "kept".into(),
        });
    };
    let encoded = encode_image(&image, target, quality, ffmpeg)?;
    let relative = with_extension(&job.relative, target.extension());
    let temporary = temporary_for(&local(output_root, &relative))?;
    fs::write(&temporary, &encoded)
        .map_err(|error| MediaError::io("write encoded image", error))?;
    let label = match target {
        crate::media::image::ImageTarget::WebpLossless => "webp-lossless".to_string(),
        other => format!("{} q{quality}", other.extension()),
    };
    finish_encode(job, temporary, relative, label, output_root, options, taken)
}

fn process_audio(
    job: &Job,
    output_root: &Path,
    options: &BatchOptions,
    ffmpeg: Option<&Ffmpeg>,
    taken: &Mutex<HashSet<String>>,
) -> Result<Encoded, MediaError> {
    let extension = extension_of(&job.source);
    let AudioAction::Encode(settings) = options.profile.audio_action(&extension) else {
        let (relative, size) = copy_original(job, output_root, taken)?;
        return Ok(Encoded {
            relative,
            size,
            action: "kept".into(),
        });
    };
    let relative = with_extension(&job.relative, settings.codec.extension());
    let temporary = temporary_for(&local(output_root, &relative))?;
    let native_flac = if settings.codec == crate::media::audio::AudioCodec::Flac {
        let bytes = fs::read(&job.source)
            .map_err(|error| MediaError::io(format!("read {}", job.source.display()), error))?;
        crate::media::audio::wav_to_flac(&bytes)?
    } else {
        None
    };
    let label = if let Some((flac, _)) = native_flac {
        fs::write(&temporary, flac).map_err(|error| MediaError::io("write FLAC", error))?;
        "flac (native)".to_string()
    } else {
        let ffmpeg = ffmpeg.ok_or(MediaError::FfmpegMissing)?;
        transcode_audio(
            ffmpeg,
            &job.source,
            &temporary,
            settings,
            &|_| {},
            &AtomicBool::new(false),
        )?;
        format!("{:?} {}k", settings.codec, settings.kbps).to_lowercase()
    };
    finish_encode(job, temporary, relative, label, output_root, options, taken)
}

fn process_video(
    job: &Job,
    output_root: &Path,
    options: &BatchOptions,
    ffmpeg: Option<&Ffmpeg>,
    taken: &Mutex<HashSet<String>>,
    events: &(dyn Fn(&BatchEvent) + Sync),
) -> Result<Encoded, MediaError> {
    let VideoAction::Encode(settings) = options.profile.video_action() else {
        let (relative, size) = copy_original(job, output_root, taken)?;
        return Ok(Encoded {
            relative,
            size,
            action: "kept".into(),
        });
    };
    let ffmpeg = ffmpeg.ok_or(MediaError::FfmpegMissing)?;
    let relative = with_extension(&job.relative, settings.extension());
    let temporary = temporary_for(&local(output_root, &relative))?;
    let source = job.relative.as_str();
    let report = transcode_video(
        ffmpeg,
        &job.source,
        &temporary,
        &settings,
        &|fraction| events(&BatchEvent::VideoProgress { source, fraction }),
        &AtomicBool::new(false),
    )?;
    let label = format!("{} crf {}", report.encoder, settings.crf);
    finish_encode(job, temporary, relative, label, output_root, options, taken)
}

/// Processes every file under `input` into `output` (which must not exist or be empty).
pub fn process_directory(
    input: &Path,
    output: &Path,
    options: &BatchOptions,
    events: &(dyn Fn(&BatchEvent) + Sync),
) -> Result<BatchReport, MediaError> {
    let started = Instant::now();
    if output.exists()
        && fs::read_dir(output)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(true)
    {
        return Err(MediaError::Unsupported(format!(
            "output {} exists and is not empty",
            output.display()
        )));
    }
    let scan = scan_directory(input, Some(output))?;
    fs::create_dir_all(output)
        .map_err(|error| MediaError::io(format!("create {}", output.display()), error))?;
    let files = scan
        .manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == crate::archive::bundle::EntryKind::File);
    let jobs: Vec<Job> = scan
        .files
        .iter()
        .zip(files)
        .map(|(path, entry)| Job {
            source: path.clone(),
            relative: entry.path.clone(),
            kind: classify(path),
            size: entry.size,
        })
        .collect();
    for directory in scan
        .manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == crate::archive::bundle::EntryKind::Directory)
    {
        validate_relative_path(&directory.path)?;
        let path = local(output, &directory.path);
        fs::create_dir_all(&path)
            .map_err(|error| MediaError::io(format!("create {}", path.display()), error))?;
    }
    events(&BatchEvent::Started { total: jobs.len() });

    let ffmpeg = Ffmpeg::locate().ok();
    let ffmpeg = ffmpeg.as_ref();
    let taken = Mutex::new(HashSet::new());
    let results = Mutex::new(Vec::with_capacity(jobs.len()));
    let (videos, others): (Vec<&Job>, Vec<&Job>) =
        jobs.iter().partition(|job| job.kind == MediaKind::Video);
    let encoding_videos = !videos.is_empty() && options.profile.video_action() != VideoAction::Keep;
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    let workers = if options.threads > 0 {
        options.threads
    } else if encoding_videos {
        cores.saturating_sub(1).max(1)
    } else {
        cores
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(|error| MediaError::Unsupported(format!("thread pool: {error}")))?;

    let record = |job: &Job, outcome: Result<Encoded, MediaError>, elapsed_s: f64| {
        let item = match outcome {
            Ok(encoded) => BatchItem {
                source: job.relative.clone(),
                output: encoded.relative,
                kind: job.kind,
                action: encoded.action,
                input_size: job.size,
                output_size: encoded.size,
                elapsed_s,
                error: None,
            },
            Err(error) => {
                let fallback = copy_original(job, output, &taken);
                let (relative, size) = fallback.unwrap_or_else(|_| (String::new(), 0));
                BatchItem {
                    source: job.relative.clone(),
                    output: relative,
                    kind: job.kind,
                    action: "kept (error)".into(),
                    input_size: job.size,
                    output_size: size,
                    elapsed_s,
                    error: Some(error.to_string()),
                }
            }
        };
        events(&BatchEvent::ItemDone(&item));
        if let Ok(mut results) = results.lock() {
            results.push(item);
        }
    };

    std::thread::scope(|scope| {
        scope.spawn(|| {
            for job in &videos {
                let clock = Instant::now();
                let outcome = process_video(job, output, options, ffmpeg, &taken, events);
                record(job, outcome, clock.elapsed().as_secs_f64());
            }
        });
        pool.install(|| {
            others.par_iter().for_each(|job| {
                let clock = Instant::now();
                let outcome = match job.kind {
                    MediaKind::Image => process_image(job, output, options, ffmpeg, &taken),
                    MediaKind::Audio => process_audio(job, output, options, ffmpeg, &taken),
                    _ => copy_original(job, output, &taken).map(|(relative, size)| Encoded {
                        relative,
                        size,
                        action: "copied".into(),
                    }),
                };
                record(job, outcome, clock.elapsed().as_secs_f64());
            });
        });
    });

    let mut items = results.into_inner().unwrap_or_default();
    items.sort_by(|left, right| left.source.cmp(&right.source));
    let mut by_kind: BTreeMap<String, KindTotals> = BTreeMap::new();
    for item in &items {
        let totals = by_kind.entry(kind_name(item.kind).to_string()).or_default();
        totals.files += 1;
        totals.input_size += item.input_size;
        totals.output_size += item.output_size;
    }
    Ok(BatchReport {
        profile: options.profile,
        input_size: items.iter().map(|item| item.input_size).sum(),
        output_size: items.iter().map(|item| item.output_size).sum(),
        wall_s: started.elapsed().as_secs_f64(),
        failures: items.iter().filter(|item| item.error.is_some()).count(),
        by_kind,
        items,
    })
}
