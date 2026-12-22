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
use std::time::Instant;

use rayon::prelude::*;
use serde::Serialize;

use crate::archive::bundle::{scan_directory, validate_relative_path, DirectoryScan};
use crate::media::audio::transcode_probed as transcode_audio;
use crate::media::image::{encode_image, ImageTarget};
use crate::media::plan::{conversion, Conversion, Tools};
use crate::media::profile::MediaProfile;
use crate::media::video::transcode_probed;
use crate::media::{classify, temporary_for, MediaError, MediaKind};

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
    pub skipped: Vec<PathBuf>,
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
    target: String,
    conversion: Result<Conversion, MediaError>,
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

fn unique(relative: String, taken: &mut HashSet<String>) -> String {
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

fn copy_original(job: &Job, output_root: &Path) -> Result<(String, u64), MediaError> {
    let destination = local(output_root, &job.relative);
    let temporary = temporary_for(&destination)?;
    let size = fs::copy(&job.source, &temporary)
        .map_err(|error| MediaError::io(format!("copy {}", job.source.display()), error))?;
    if size != job.size {
        return Err(MediaError::Corrupt(format!(
            "{} changed during copying",
            job.relative
        )));
    }
    temporary
        .persist_noclobber(&destination)
        .map_err(|error| MediaError::io(format!("write {}", destination.display()), error.error))?;
    Ok((job.relative.clone(), size))
}

struct Encoded {
    relative: String,
    size: u64,
    action: String,
}

fn process_job(
    job: &Job,
    choice: &Conversion,
    output_root: &Path,
    options: &BatchOptions,
    tools: &Tools,
    events: &(dyn Fn(&BatchEvent) + Sync),
) -> Result<Encoded, MediaError> {
    let keep = |action| {
        let (relative, size) = copy_original(job, output_root)?;
        Ok(Encoded {
            relative,
            size,
            action,
        })
    };
    if let Conversion::Keep(reason) = choice {
        return keep(if *reason == "original" {
            "copied".into()
        } else {
            format!("kept ({reason})")
        });
    }
    let destination = local(output_root, &job.target);
    let temporary = temporary_for(&destination)?;
    let read = || {
        let data = fs::read(&job.source)
            .map_err(|error| MediaError::io(format!("read {}", job.source.display()), error))?;
        if data.len() as u64 != job.size {
            return Err(MediaError::Corrupt(format!(
                "{} changed during conversion",
                job.relative
            )));
        }
        Ok(data)
    };
    let write = |bytes: &[u8]| {
        fs::write(&temporary, bytes).map_err(|error| MediaError::io("write encoded file", error))
    };
    let action = match choice {
        Conversion::Keep(_) => unreachable!(),
        Conversion::Image(target, quality) => {
            let bytes = read()?;
            let decoded = match image::ImageFormat::from_path(&job.source) {
                Ok(format) => image::load_from_memory_with_format(&bytes, format),
                Err(_) => image::load_from_memory(&bytes),
            }
            .map_err(|e| MediaError::Image(e.to_string()))?;
            let ffmpeg = if *target == ImageTarget::Avif {
                Some(tools.ffmpeg()?)
            } else {
                None
            };
            write(&encode_image(&decoded, *target, *quality, ffmpeg)?)?;
            match target {
                ImageTarget::WebpLossless => "webp-lossless".into(),
                other => format!("{} q{quality}", other.extension()),
            }
        }
        Conversion::NativeFlac => {
            let Some((flac, _)) = crate::media::audio::encode_wav(&read()?, false)? else {
                return keep("kept (unsupported WAV)".into());
            };
            write(&flac)?;
            "flac (native)".into()
        }
        Conversion::Audio(settings, info) => {
            transcode_audio(
                tools.ffmpeg()?,
                info,
                &temporary,
                *settings,
                &|_| {},
                &AtomicBool::new(false),
            )?
            .encoder
        }
        Conversion::Video(settings, info) => {
            let report = transcode_probed(
                tools.ffmpeg()?,
                info,
                &temporary,
                settings,
                &|fraction| {
                    events(&BatchEvent::VideoProgress {
                        source: &job.relative,
                        fraction,
                    })
                },
                &AtomicBool::new(false),
            )?;
            format!("{} crf {}", report.encoder, settings.crf)
        }
    };
    let size = fs::metadata(&temporary)
        .map_err(|error| MediaError::io("stat encoded output", error))?
        .len();
    if size == 0 || (!options.keep_larger && size as f64 > job.size as f64 * MIN_GAIN) {
        return keep(format!("kept (no gain from {action})"));
    }
    temporary
        .persist_noclobber(&destination)
        .map_err(|error| MediaError::io(format!("write {}", destination.display()), error.error))?;
    Ok(Encoded {
        relative: job.target.clone(),
        size,
        action,
    })
}

/// Processes every file under `input` into `output` (which must not exist or be empty).
pub fn process_directory(
    input: &Path,
    output: &Path,
    options: &BatchOptions,
    events: &(dyn Fn(&BatchEvent) + Sync),
) -> Result<BatchReport, MediaError> {
    crate::archive::fsio::ensure_distinct(input, output)?;
    if output
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(MediaError::Unsupported(
            "output directory is a symbolic link".into(),
        ));
    }
    let scan = scan_directory(input, Some(output))?;
    process_scan(&scan, output, options, events)
}

pub(crate) fn process_scan(
    scan: &DirectoryScan,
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
    fs::create_dir_all(output)
        .map_err(|error| MediaError::io(format!("create {}", output.display()), error))?;
    events(&BatchEvent::Started {
        total: scan.files.len(),
    });
    let tools = Tools::default();
    // Reserve fallback paths first, then assign output names in scan order.
    // The same names win collisions regardless of which worker finishes first.
    let mut taken: HashSet<_> = scan
        .manifest
        .entries
        .iter()
        .map(|e| e.path.to_ascii_lowercase())
        .collect();
    let files = scan.manifest.entries.iter().filter(|e| e.is_file());
    let jobs: Vec<Job> = scan
        .files
        .iter()
        .zip(files)
        .map(|(path, entry)| {
            let conversion = conversion(path, options.profile, &tools);
            let extension = match &conversion {
                Ok(Conversion::NativeFlac) => Some("flac"),
                Ok(Conversion::Audio(settings, _)) => Some(settings.codec.extension()),
                Ok(Conversion::Video(settings, _)) => Some(settings.extension()),
                Ok(Conversion::Image(target, _)) => Some(target.extension()),
                _ => None,
            };
            let target = extension
                .map(|ext| {
                    Path::new(&entry.path)
                        .with_extension(ext)
                        .to_string_lossy()
                        .into_owned()
                })
                .filter(|name| name != &entry.path)
                .map_or_else(|| entry.path.clone(), |name| unique(name, &mut taken));
            Job {
                source: path.clone(),
                relative: entry.path.clone(),
                target,
                conversion,
                kind: classify(path),
                size: entry.size,
            }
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
    let (videos, others): (Vec<&Job>, Vec<&Job>) =
        jobs.iter().partition(|job| job.kind == MediaKind::Video);
    let encoding_videos = videos
        .iter()
        .any(|job| matches!(job.conversion, Ok(Conversion::Video(_, _))));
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

    let process = |job: &Job| -> Result<BatchItem, MediaError> {
        let clock = Instant::now();
        let outcome = job
            .conversion
            .as_ref()
            .map_err(ToString::to_string)
            .and_then(|choice| {
                process_job(job, choice, output, options, &tools, events)
                    .map_err(|error| error.to_string())
            });
        let (encoded, error) = match outcome {
            Ok(encoded) => (encoded, None),
            Err(error) => {
                let (relative, size) = copy_original(job, output)?;
                (
                    Encoded {
                        relative,
                        size,
                        action: "kept (error)".into(),
                    },
                    Some(error),
                )
            }
        };
        let item = BatchItem {
            source: job.relative.clone(),
            output: encoded.relative,
            kind: job.kind,
            action: encoded.action,
            input_size: job.size,
            output_size: encoded.size,
            elapsed_s: clock.elapsed().as_secs_f64(),
            error,
        };
        events(&BatchEvent::ItemDone(&item));
        Ok(item)
    };

    let mut items = std::thread::scope(|scope| -> Result<Vec<BatchItem>, MediaError> {
        let lane = scope.spawn(|| {
            videos
                .into_iter()
                .map(&process)
                .collect::<Result<Vec<_>, _>>()
        });
        let mut items = pool.install(|| {
            others
                .into_par_iter()
                .map(&process)
                .collect::<Result<Vec<_>, _>>()
        })?;
        items.extend(lane.join().expect("video worker panicked")?);
        Ok(items)
    })?;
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
        skipped: scan.skipped.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_names_are_independent_of_worker_order() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("source");
        fs::create_dir(&input).unwrap();
        let red = image::RgbImage::from_pixel(32, 32, image::Rgb([255, 0, 0]));
        let blue = image::RgbImage::from_pixel(32, 32, image::Rgb([0, 0, 255]));
        red.save(input.join("icon.bmp")).unwrap();
        blue.save(input.join("icon.png")).unwrap();
        fs::write(input.join("icon.webp"), b"original").unwrap();
        for threads in [1, 4] {
            let target = tmp.path().join(threads.to_string());
            let options = BatchOptions {
                threads,
                keep_larger: true,
                ..Default::default()
            };
            let report = process_directory(&input, &target, &options, &|_| {}).unwrap();
            assert_eq!(report.failures, 0);
            assert_eq!(fs::read(target.join("icon.webp")).unwrap(), b"original");
            assert_eq!(
                image::open(target.join("icon-1.webp")).unwrap().to_rgb8(),
                red
            );
            assert_eq!(
                image::open(target.join("icon-2.webp")).unwrap().to_rgb8(),
                blue
            );
        }
    }

    #[test]
    fn a_failed_fallback_is_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("input");
        fs::create_dir(&input).unwrap();
        let path = input.join("missing.png");
        fs::write(&path, b"placeholder").unwrap();
        let result = process_directory(
            &input,
            &tmp.path().join("output"),
            &BatchOptions::default(),
            &|event| {
                if matches!(event, BatchEvent::Started { .. }) {
                    fs::remove_file(&path).unwrap();
                }
            },
        );
        assert!(result.unwrap_err().to_string().contains("missing.png"));
    }
}
