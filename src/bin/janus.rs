use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Instant;

use clap::{CommandFactory, Parser, Subcommand};
use janus::archive::fsio::{
    ensure_auxiliary_destination, ensure_distinct, ensure_report_path, ensure_writable_destination,
};
use janus::media::audio::{
    flac_to_wav, transcode_probed as transcode_audio, wav_to_flac, AudioCodec, AudioSettings,
};
use janus::media::batch::{process_directory, BatchEvent, BatchOptions};
use janus::media::ffmpeg::Ffmpeg;
use janus::media::image::{decode_image, encode_image, ImageTarget};
use janus::media::pack::{pack_media_directory, MediaPackOptions};
use janus::media::profile::MediaProfile;
use janus::media::quality::compare;
use janus::media::video::{transcode_with_metrics, Speed, VideoCodec, VideoSettings};
use janus::media::{classify, extension_of, MediaError};
use janus::{
    archive_mode, compress_file, decompress_file, format_bytes, inspect_archive, list_bundle,
    pack_directory, raw_compress_file, raw_decompress_file, unpack_directory, ArchiveError,
    BenchmarkLog, CompressOptions, CompressReport, ContainerMode, EngineSelection,
    ProgressObserver, RawCodec, SegmentLog,
};

const TAG: &str = "[Janus Engine]";

struct ConsoleProgress {
    label: &'static str,
    started: Instant,
    quiet: bool,
    lock: Mutex<()>,
}

impl ConsoleProgress {
    fn new(label: &'static str, quiet: bool) -> Self {
        Self {
            label,
            started: Instant::now(),
            quiet,
            lock: Mutex::new(()),
        }
    }

    fn clear(&self) {
        if !self.quiet {
            print!("\r{}\r", " ".repeat(80));
            let _ignored = std::io::stdout().flush();
        }
    }
}

impl ProgressObserver for ConsoleProgress {
    fn on_progress(&self, processed: u64, total: u64) {
        if self.quiet || total == 0 {
            return;
        }
        let _guard = self.lock.lock();
        let elapsed = self.started.elapsed().as_secs_f64();
        let speed = if elapsed > 0.0 {
            processed as f64 / 1_048_576.0 / elapsed
        } else {
            0.0
        };
        let eta = if speed > 0.0 {
            (total - processed) as f64 / 1_048_576.0 / speed
        } else {
            0.0
        };
        print!(
            "\r{} {:.1}% | {} / {} | {:.2} MB/s | ETA {:.1}s",
            self.label,
            processed as f64 * 100.0 / total as f64,
            format_bytes(processed),
            format_bytes(total),
            speed,
            eta
        );
        let _ignored = std::io::stdout().flush();
    }

    fn on_segment(&self, log: &SegmentLog) {
        if self.quiet || !log.notation_applied {
            return;
        }
        self.clear();
        println!(
            "{TAG} Notation prefilter applied to segment {}: {} -> {}",
            log.index + 1,
            format_bytes(log.notation_size_before),
            format_bytes(log.notation_size_after)
        );
    }
}

fn speed(bytes: u64, seconds: f64) -> f64 {
    if seconds > 0.0 {
        bytes as f64 / 1_048_576.0 / seconds
    } else {
        0.0
    }
}

fn print_summary(title: &str, output: &Path, lines: &[(&str, String)], bytes: u64, seconds: f64) {
    println!("{TAG} {title}");
    println!("{TAG} Output: {}", output.display());
    for (label, value) in lines {
        println!("{TAG} {label}: {value}");
    }
    println!("{TAG} Time: {seconds:.2}s");
    println!("{TAG} Speed: {:.2} MB/s", speed(bytes, seconds));
}

fn write_log(path: Option<&Path>, log: BenchmarkLog, quiet: bool) -> Result<(), ArchiveError> {
    if let Some(path) = path {
        log.write_to(path)?;
        if !quiet {
            println!("{TAG} Log: {}", path.display());
        }
    }
    Ok(())
}

fn check_log(log: Option<&Path>, input: &Path, output: &Path) -> Result<(), ArchiveError> {
    if let Some(log) = log {
        ensure_report_path(input, output, log)?;
    }
    Ok(())
}

fn compression_log(input: &Path, report: CompressReport) -> BenchmarkLog {
    let mut log = BenchmarkLog::new(
        "compress",
        input,
        report.original_size,
        report.compressed_size,
    );
    log.compression_time_s = Some(report.elapsed_s);
    log.segments = Some(report.segments);
    log
}

fn run_compress(
    input: &Path,
    output: &Path,
    options: &CompressOptions,
    log: Option<&Path>,
    quiet: bool,
) -> Result<(), ArchiveError> {
    check_log(log, input, output)?;
    let progress = ConsoleProgress::new("Compressing", quiet);
    let (report, extra) = if input.is_dir() {
        let packed = pack_directory(input, output, options, &progress);
        progress.clear();
        let packed = packed?;
        warn_skipped(&packed.skipped);
        let extra = vec![
            ("Files", packed.files.to_string()),
            ("Directories", packed.directories.to_string()),
        ];
        (packed.archive, extra)
    } else {
        let report = compress_file(input, output, options, &progress);
        progress.clear();
        (report?, Vec::new())
    };
    let mut lines = extra;
    lines.push(("Original", format_bytes(report.original_size)));
    lines.push(("Compressed", format_bytes(report.compressed_size)));
    if !quiet {
        print_summary(
            "Compression finished.",
            output,
            &lines,
            report.original_size,
            report.elapsed_s,
        );
    }
    write_log(log, compression_log(input, report), quiet)
}

fn run_decompress(
    input: &Path,
    output: &Path,
    threads: usize,
    log: Option<&Path>,
    quiet: bool,
    require_bundle: bool,
) -> Result<(), ArchiveError> {
    check_log(log, input, output)?;
    let started = Instant::now();
    let progress = ConsoleProgress::new("Decompressing", quiet);
    let mode = archive_mode(input)?;
    if require_bundle && mode != ContainerMode::DirectoryBundle {
        return Err(ArchiveError::WrongContainerKind {
            expected: "directory-bundle",
            found: "single-file",
        });
    }
    let (original, compressed, extra) = if mode == ContainerMode::DirectoryBundle {
        let result = unpack_directory(input, output, threads, &progress);
        progress.clear();
        let report = result?;
        let size = std::fs::metadata(input)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let extra = vec![
            ("Files", report.files.to_string()),
            ("Directories", report.directories.to_string()),
        ];
        (report.data_bytes, size, extra)
    } else {
        let result = decompress_file(input, output, threads, &progress);
        progress.clear();
        let report = result?;
        (report.original_size, report.compressed_size, Vec::new())
    };
    let elapsed = started.elapsed().as_secs_f64();
    let mut lines = extra;
    lines.push(("Size", format_bytes(original)));
    if !quiet {
        print_summary("Decompression finished.", output, &lines, original, elapsed);
    }
    let mut entry = BenchmarkLog::new("decompress", input, original, compressed);
    entry.decompression_time_s = Some(elapsed);
    write_log(log, entry, quiet)
}

fn run_raw(
    codec: RawCodec,
    decompress: bool,
    input: &Path,
    output: &Path,
    log: Option<&Path>,
) -> Result<(), ArchiveError> {
    check_log(log, input, output)?;
    let started = Instant::now();
    let name = match codec {
        RawCodec::Brotli => "Brotli",
        RawCodec::Lzma => "LZMA",
    };
    if decompress {
        let report = raw_decompress_file(codec, input, output)?;
        let elapsed = started.elapsed().as_secs_f64();
        print_summary(
            &format!("Raw {name} decompression finished."),
            output,
            &[("Size", format_bytes(report.original_size))],
            report.original_size,
            elapsed,
        );
    } else {
        let level = match codec {
            RawCodec::Brotli => "quality 11",
            RawCodec::Lzma => "level 9",
        };
        println!("{TAG} Raw {name} ({level}) compressing {}", input.display());
        let report = raw_compress_file(codec, input, output)?;
        let elapsed = started.elapsed().as_secs_f64();
        print_summary(
            &format!("Raw {name} compression finished."),
            output,
            &[
                ("Original", format_bytes(report.original_size)),
                ("Compressed", format_bytes(report.compressed_size)),
            ],
            report.original_size,
            elapsed,
        );
        let mode = match codec {
            RawCodec::Brotli => "raw-brotli",
            RawCodec::Lzma => "raw-lzma",
        };
        let mut entry =
            BenchmarkLog::new(mode, input, report.original_size, report.compressed_size);
        entry.compression_time_s = Some(elapsed);
        write_log(log, entry, false)?;
    }
    Ok(())
}

fn usage() {
    let _ = Cli::command().print_help();
}

fn parse_threads(value: &str) -> Result<usize, String> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("Invalid thread count".into());
    }
    match value.parse::<usize>() {
        Ok(count @ 1..=16) => Ok(count),
        _ => Err("Threads must be 1..16".into()),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut text = path.as_os_str().to_os_string();
    text.push(suffix);
    PathBuf::from(text)
}

fn default_archive_target(input: &Path, mode: ContainerMode) -> Result<PathBuf, ArchiveError> {
    let path = input.components().as_path();
    let resolved;
    let base = if path.file_name().is_none() {
        resolved = std::fs::canonicalize(path).map_err(|error| {
            ArchiveError::InvalidArgument(format!("cannot resolve {}: {error}", input.display()))
        })?;
        if resolved.file_name().is_none() {
            return Err(ArchiveError::InvalidArgument(
                "specify an archive name for a filesystem root".into(),
            ));
        }
        &resolved
    } else {
        path
    };
    let archive = with_suffix(base, ".jan");
    ensure_writable_destination(&archive)?;
    if archive.exists() && archive_mode(&archive).ok() != Some(mode) {
        return Err(ArchiveError::InvalidArgument(format!(
            "automatic output {} would replace an unrelated file. Specify a different destination",
            archive.display()
        )));
    }
    Ok(archive)
}

fn selection(fast: bool, trial: bool) -> EngineSelection {
    if fast {
        EngineSelection::Fast
    } else if trial {
        EngineSelection::Trial
    } else {
        EngineSelection::Heuristic
    }
}

fn legacy_main(arguments: &[OsString]) -> Result<bool, String> {
    let mode = arguments[1].to_string_lossy().to_string();
    let mut raw_decompress = false;
    let mut log = None;
    let mut threads = 0usize;
    let mut trial = false;
    let mut fast = false;
    let mut quiet = false;
    let mut positional = Vec::new();
    let mut index = 2;
    while index < arguments.len() {
        let argument = arguments[index].to_string_lossy().to_string();
        if argument == "--log" && index + 1 < arguments.len() {
            index += 1;
            log = Some(PathBuf::from(&arguments[index]));
        } else if argument == "--threads" && index + 1 < arguments.len() {
            index += 1;
            threads = parse_threads(&arguments[index].to_string_lossy())?;
        } else if argument == "--trial" && mode == "-c" {
            trial = true;
        } else if argument == "--fast" && mode == "-c" {
            fast = true;
        } else if argument == "--quiet" || argument == "-q" {
            quiet = true;
        } else if argument == "-d" && (mode == "--raw-brotli" || mode == "--raw-lzma") {
            raw_decompress = true;
        } else if argument.starts_with("--") {
            return Err(format!(
                "Unknown option or missing option value: {argument}"
            ));
        } else {
            positional.push(PathBuf::from(&arguments[index]));
        }
        index += 1;
    }
    if positional.is_empty() || positional.len() > 2 {
        println!("Missing input path.");
        return Ok(false);
    }
    if trial && fast {
        return Err("--fast and --trial cannot be combined".into());
    }
    let input = positional[0].clone();
    let log = log.as_deref();
    let report = |result: Result<(), ArchiveError>| match result {
        Ok(()) => true,
        Err(error) => {
            eprintln!("{TAG} Error: {error}");
            false
        }
    };
    let options = CompressOptions {
        threads,
        selection: selection(fast, trial),
        ..CompressOptions::default()
    };
    Ok(match mode.as_str() {
        "-c" => {
            let output = match positional.get(1) {
                Some(output) => output.clone(),
                None => {
                    let kind = if input.is_dir() {
                        ContainerMode::DirectoryBundle
                    } else {
                        ContainerMode::SingleFile
                    };
                    default_archive_target(&input, kind).map_err(|error| error.to_string())?
                }
            };
            report(run_compress(&input, &output, &options, log, quiet))
        }
        "-d" => {
            let output = positional
                .get(1)
                .cloned()
                .unwrap_or_else(|| with_suffix(&input, ".unjan"));
            report(run_decompress(&input, &output, threads, log, quiet, false))
        }
        "--raw-brotli" | "--raw-lzma" => {
            let Some(output) = positional.get(1) else {
                println!("Missing output path.");
                return Ok(false);
            };
            let codec = if mode == "--raw-brotli" {
                RawCodec::Brotli
            } else {
                RawCodec::Lzma
            };
            report(run_raw(codec, raw_decompress, &input, output, log))
        }
        _ => {
            println!("Unknown mode. Use -c for compression or -d for decompression.");
            false
        }
    })
}

#[derive(Parser)]
#[command(
    name = "janus",
    version,
    about = "Archive files and folders, with optional image, audio and video compression",
    after_help = "Single files and folders:\n  janus -c <input> [output.jan] [--threads N] [--fast|--trial] [--log FILE] [-q|--quiet]\n  janus -d <archive> [output] [--threads N] [--log FILE] [-q|--quiet]\n\nPlain pack preserves file bytes. Media profiles may change metadata or quality."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Preview how a folder will be packed. Reads metadata without writing an archive.
    Plan {
        directory: PathBuf,
        /// Preview lossless, balanced or small. Omit for byte-exact packing.
        #[arg(long, value_parser = parse_profile)]
        media: Option<MediaProfile>,
        /// Show aggregate counts only, without names or paths.
        #[arg(long)]
        summary: bool,
        #[arg(long)]
        json: bool,
    },
    /// Pack a directory into one .jan file.
    Pack {
        directory: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long, value_parser = parse_threads)]
        threads: Option<usize>,
        /// Compare filters, Brotli settings and LZMA. Slower, aimed at smaller archives.
        #[arg(long)]
        trial: bool,
        /// Use a faster archive encoder. Does not select a lossy media profile.
        #[arg(long, conflicts_with = "trial")]
        fast: bool,
        #[arg(long)]
        log: Option<PathBuf>,
        #[arg(short, long)]
        quiet: bool,
        /// lossless may rewrite image metadata. balanced and small may change formats and quality.
        /// Omit this option to preserve every regular file byte-for-byte.
        #[arg(long, value_parser = parse_profile)]
        media: Option<MediaProfile>,
    },
    /// Restore a directory bundle (destination must not exist or be empty).
    Unpack {
        archive: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long, value_parser = parse_threads)]
        threads: Option<usize>,
        #[arg(short, long)]
        quiet: bool,
    },
    /// Read the directory manifest. Use verify to check every segment.
    List {
        archive: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Check every segment and restore encoded entries in memory, without writing files.
    Verify {
        archive: PathBuf,
        /// Also compare with a source file or directory, including empty directories.
        #[arg(long, value_name = "SOURCE")]
        against: Option<PathBuf>,
        #[arg(long, value_parser = parse_threads)]
        threads: Option<usize>,
        #[arg(long)]
        json: bool,
        #[arg(short, long, conflicts_with = "json")]
        quiet: bool,
    },
    /// Show the container header and segment table.
    Inspect {
        archive: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Pixel/sample-level media tools (images, audio, video).
    #[command(subcommand)]
    Media(MediaCommand),
}

#[derive(Subcommand)]
enum MediaCommand {
    /// Show container, streams and codecs of a media file (needs ffprobe).
    Probe {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Re-encode an image: webp-lossless, webp, jpeg, avif, jxl, png.
    Image {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value = "webp-lossless", value_parser = parse_image_target)]
        target: ImageTarget,
        #[arg(long, default_value_t = 80, value_parser = clap::value_parser!(u8).range(0..=100))]
        quality: u8,
        /// Report PSNR / SSIM against the input.
        #[arg(long)]
        compare: bool,
        #[arg(long)]
        json: bool,
    },
    /// Re-encode a video with ffmpeg: h264, h265, av1, vp9.
    Video {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value = "h265", value_parser = parse_video_codec)]
        codec: VideoCodec,
        /// Constant rate factor (default: 23 for h264/h265, 34 for av1/vp9).
        #[arg(long)]
        crf: Option<u32>,
        #[arg(long, default_value = "medium", value_parser = parse_speed)]
        speed: Speed,
        /// Downscale only. A reduced height is rounded down to an even value.
        #[arg(long, value_parser = clap::value_parser!(u32).range(2..))]
        max_height: Option<u32>,
        /// Always re-encode audio to Opus instead of copying it.
        #[arg(long)]
        reencode_audio: bool,
        #[arg(long, default_value_t = 128, value_parser = clap::value_parser!(u32).range(1..))]
        audio_kbps: u32,
        /// Measure PSNR / SSIM against the source at the output resolution.
        #[arg(long)]
        measure: bool,
        #[arg(long)]
        json: bool,
    },
    /// Re-encode audio: flac (native for PCM WAV), opus, aac, mp3; flac input -> wav restores PCM.
    Audio {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value = "flac", value_parser = parse_audio_codec)]
        codec: AudioCodec,
        #[arg(long, default_value_t = 128, value_parser = clap::value_parser!(u32).range(1..))]
        kbps: u32,
        #[arg(long)]
        json: bool,
    },
    /// Compress a whole folder of mixed media (video lane + parallel image/audio lane).
    Batch {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, default_value = "balanced", value_parser = parse_profile)]
        profile: MediaProfile,
        #[arg(long, value_parser = parse_threads)]
        threads: Option<usize>,
        /// Keep encodes even when they are not at least 5 % smaller.
        #[arg(long)]
        keep_larger: bool,
        /// Write the JSON report outside the output directory.
        #[arg(long)]
        report: Option<PathBuf>,
        /// Also pack the output folder into OUTPUT.jan.
        #[arg(long)]
        bundle: bool,
        #[arg(short, long)]
        quiet: bool,
    },
}

fn parse_image_target(value: &str) -> Result<ImageTarget, String> {
    match value {
        "webp-lossless" => Ok(ImageTarget::WebpLossless),
        "webp" => Ok(ImageTarget::Webp),
        "jpeg" | "jpg" => Ok(ImageTarget::Jpeg),
        "avif" => Ok(ImageTarget::Avif),
        "jxl" => Ok(ImageTarget::Jxl),
        "png" => Ok(ImageTarget::Png),
        _ => Err("expected webp-lossless, webp, jpeg, avif, jxl or png".into()),
    }
}

fn parse_video_codec(value: &str) -> Result<VideoCodec, String> {
    match value {
        "h264" | "x264" | "avc" => Ok(VideoCodec::H264),
        "h265" | "x265" | "hevc" => Ok(VideoCodec::H265),
        "av1" => Ok(VideoCodec::Av1),
        "vp9" => Ok(VideoCodec::Vp9),
        _ => Err("expected h264, h265, av1 or vp9".into()),
    }
}

fn parse_speed(value: &str) -> Result<Speed, String> {
    match value {
        "fast" => Ok(Speed::Fast),
        "medium" => Ok(Speed::Medium),
        "slow" => Ok(Speed::Slow),
        _ => Err("expected fast, medium or slow".into()),
    }
}

fn parse_audio_codec(value: &str) -> Result<AudioCodec, String> {
    match value {
        "flac" => Ok(AudioCodec::Flac),
        "opus" => Ok(AudioCodec::Opus),
        "aac" => Ok(AudioCodec::Aac),
        "mp3" => Ok(AudioCodec::Mp3),
        _ => Err("expected flac, opus, aac or mp3".into()),
    }
}

fn parse_profile(value: &str) -> Result<MediaProfile, String> {
    match value {
        "lossless" => Ok(MediaProfile::Lossless),
        "balanced" => Ok(MediaProfile::Balanced),
        "small" => Ok(MediaProfile::Small),
        _ => Err("expected lossless, balanced or small".into()),
    }
}

fn default_unpack_target(archive: &Path) -> PathBuf {
    let name = archive
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = name
        .strip_suffix(".jan")
        .filter(|stem| !stem.is_empty())
        .map(str::to_string);
    match stem {
        Some(stem) => archive.with_file_name(stem),
        None => with_suffix(archive, ".unjan"),
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<String, ArchiveError> {
    serde_json::to_string_pretty(value)
        .map_err(|error| ArchiveError::InvalidArgument(error.to_string()))
}

fn run_plan(
    directory: &Path,
    media: Option<MediaProfile>,
    summary: bool,
    json: bool,
) -> Result<(), ArchiveError> {
    use janus::media::plan::{plan_directory, Preservation};
    let plan = plan_directory(directory, media).map_err(archive_error)?;
    let stats = &plan.summary;
    if json {
        let output = if summary {
            to_json(stats)?
        } else {
            to_json(&plan)?
        };
        println!("{output}");
        return Ok(());
    }
    let profile = media.map_or("byte-exact", MediaProfile::name);
    println!(
        "Pack preview ({profile})  {} files, {} directories, {} input",
        stats.files,
        stats.directories,
        format_bytes(stats.source_bytes)
    );
    if stats.plain_stream_bytes > stats.stream_limit_bytes {
        println!("Warning: files plus manifest exceed the 8 GiB stream limit for plain pack. Split the folder into smaller bundles.");
    }
    if !summary {
        for item in &plan.items {
            let target = item
                .target_extension
                .map_or_else(String::new, |ext| format!(" -> .{ext}"));
            println!(
                "  {:<7} {:>12}  {}{}  ({})",
                item.preservation.name(),
                format_bytes(item.size),
                item.path,
                target,
                item.action
            );
        }
        warn_skipped(&plan.skipped);
    }
    for (mode, group) in &stats.groups {
        println!(
            "{:<8} {:>5} files   {:>12}",
            mode.name(),
            group.files,
            format_bytes(group.bytes)
        );
    }
    if let Some(available) = stats.ffmpeg_available {
        println!(
            "FFmpeg and ffprobe: {}",
            if available {
                "available"
            } else {
                "unavailable"
            }
        );
    }
    if stats.unresolved != 0 || stats.skipped_count != 0 {
        println!(
            "{} unresolved media candidates, {} skipped entries",
            stats.unresolved, stats.skipped_count
        );
    }
    if stats.groups.keys().any(|mode| *mode != Preservation::Bytes) {
        println!("Candidates may fall back to original bytes. Use plain 'janus pack' for byte-exact files.");
    }
    println!("No files written. Output size depends on the actual encode.");
    Ok(())
}

fn archive_error(error: MediaError) -> ArchiveError {
    match error {
        MediaError::Archive(error) => error,
        MediaError::Cancelled => ArchiveError::Cancelled,
        other => ArchiveError::InvalidArgument(other.to_string()),
    }
}

fn run_command(command: Command) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::Plan {
            directory,
            media,
            summary,
            json,
        } => run_plan(&directory, media, summary, json)?,
        Command::Pack {
            directory,
            output,
            threads,
            trial,
            fast,
            log,
            quiet,
            media,
        } => {
            if !directory.is_dir() {
                return Err(ArchiveError::InvalidArgument(format!(
                    "{} is not a directory",
                    directory.display()
                ))
                .into());
            }
            let output = match output {
                Some(path) => path,
                None => default_archive_target(&directory, ContainerMode::DirectoryBundle)?,
            };
            let options = CompressOptions {
                threads: threads.unwrap_or(0),
                selection: selection(fast, trial),
                ..CompressOptions::default()
            };
            if let Some(profile) = media {
                run_media_pack(&directory, &output, profile, options, log.as_deref(), quiet)?;
            } else {
                run_compress(&directory, &output, &options, log.as_deref(), quiet)?;
            }
        }
        Command::Unpack {
            archive,
            output,
            threads,
            quiet,
        } => {
            let output = output.unwrap_or_else(|| default_unpack_target(&archive));
            run_decompress(&archive, &output, threads.unwrap_or(0), None, quiet, true)?;
        }
        Command::List { archive, json } => {
            let manifest = list_bundle(&archive)?;
            if json {
                println!("{}", to_json(&manifest)?);
            } else {
                for entry in &manifest.entries {
                    match entry.kind {
                        janus::EntryKind::Directory => println!("{:>12}  {}/", "<dir>", entry.path),
                        janus::EntryKind::File => println!("{:>12}  {}", entry.size, entry.path),
                        janus::EntryKind::Encoded => println!(
                            "{:>12}  {}  [{} -> {} stored]",
                            entry.restored_size(),
                            entry.path,
                            encoding_name(
                                entry.encoding.map(|encoding| encoding.codec).unwrap_or(0)
                            ),
                            entry.size
                        ),
                    }
                }
                println!(
                    "{} files, {} directories, {}",
                    manifest.file_count(),
                    manifest.directory_count(),
                    format_bytes(manifest.restored_size())
                );
            }
        }
        Command::Media(command) => media_main(command)?,
        Command::Verify {
            archive,
            against,
            threads,
            json,
            quiet,
        } => {
            let threads = threads.unwrap_or(0);
            let result = match against {
                Some(source) => {
                    janus::verify_against(&archive, &source, threads, &janus::NoProgress)
                }
                None => janus::verify_archive(&archive, threads, &janus::NoProgress),
            };
            if json {
                match &result {
                    Ok(report) => println!("{}", to_json(report)?),
                    Err(error) => println!(
                        "{}",
                        serde_json::json!({"ok":false, "error":error.to_string()})
                    ),
                }
            }
            let report = result?;
            if !json && !quiet {
                println!(
                    "OK  {}  ({} file{}, {} encoded, {} segment{}, {} restored)",
                    archive.display(),
                    report.files,
                    if report.files == 1 { "" } else { "s" },
                    report.encoded_files,
                    report.archive.segment_count,
                    if report.archive.segment_count == 1 {
                        ""
                    } else {
                        "s"
                    },
                    format_bytes(report.restored_bytes)
                );
                if let Some(comparison) = report.comparison {
                    println!(
                        "Source matches: {} byte-exact, {} pixel-exact, {} skipped links or special files",
                        comparison.byte_exact_files, comparison.pixel_exact_files, comparison.skipped_entries
                    );
                }
            }
        }
        Command::Inspect { archive, json } => {
            let info = inspect_archive(&archive)?;
            if json {
                println!("{}", to_json(&info)?);
            } else {
                println!("Archive:   {}", info.path.display());
                println!("Version:   {}", info.version);
                println!("Mode:      {:?}", info.mode);
                println!("Segments:  {}", info.segments.len());
                println!("Original:  {}", format_bytes(info.original_size));
                println!(
                    "Archive:   {} (overhead {} B)",
                    format_bytes(info.file_size),
                    info.overhead()
                );
                for segment in &info.segments {
                    println!(
                        "  #{:<4} {:>10} -> {:>10}  {:<10} {:<8} crc={:08x}",
                        segment.index + 1,
                        segment.original_size,
                        segment.compressed_size,
                        segment.algorithm.name(),
                        segment.prefilter.name(),
                        segment.crc32
                    );
                }
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = std::env::args_os().collect();
    let first = arguments
        .get(1)
        .map(|argument| argument.to_string_lossy().to_string());
    match first.as_deref() {
        None => {
            usage();
            ExitCode::SUCCESS
        }
        Some("-c" | "-d" | "--raw-brotli" | "--raw-lzma") => {
            if arguments.len() < 3 {
                eprintln!("Janus: missing input path. See janus --help.");
                return ExitCode::FAILURE;
            }
            match legacy_main(&arguments) {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(1),
                Err(message) => {
                    eprintln!("Janus: {message}");
                    ExitCode::from(1)
                }
            }
        }
        Some(_) => {
            let cli = match Cli::try_parse_from(&arguments) {
                Ok(cli) => cli,
                Err(error) => {
                    let _ignored = error.print();
                    return if error.use_stderr() {
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    };
                }
            };
            match run_command(cli.command) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("{TAG} Error: {error}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

fn encoding_name(codec: u8) -> &'static str {
    match codec {
        janus::media::ENCODING_JPIX => "jpix",
        janus::media::ENCODING_WEBP_LOSSLESS => "webp-lossless",
        janus::media::ENCODING_FLAC_WAV => "flac",
        _ => "unknown",
    }
}

fn media_json<T: serde::Serialize>(value: &T) -> Result<String, MediaError> {
    serde_json::to_string_pretty(value).map_err(|error| MediaError::Unsupported(error.to_string()))
}

fn write_output(path: &Path, bytes: &[u8]) -> Result<(), MediaError> {
    janus::archive::fsio::write_atomically(path, |writer| writer.write_all_bytes(bytes))
        .map_err(MediaError::from)
}

fn percent(input: u64, output: u64) -> f64 {
    if input == 0 {
        0.0
    } else {
        100.0 * (1.0 - output as f64 / input as f64)
    }
}

fn size_change(input: u64, output: u64) -> String {
    if output == input {
        "unchanged".into()
    } else if input == 0 {
        format!("{} larger", format_bytes(output))
    } else if output < input {
        format!("{:.1}% smaller", percent(input, output))
    } else {
        format!("{:.1}% larger", -percent(input, output))
    }
}

fn file_size(path: &Path) -> Result<u64, MediaError> {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| MediaError::Io {
            context: format!("stat {}", path.display()),
            source: error,
        })
}

fn decode_for_comparison(
    bytes: &[u8],
    target: ImageTarget,
    ffmpeg: Option<&Ffmpeg>,
) -> Result<image::DynamicImage, MediaError> {
    if let Ok(image) = decode_image(bytes) {
        return Ok(image);
    }
    let ffmpeg = ffmpeg.ok_or(MediaError::FfmpegMissing)?;
    let directory = tempfile::tempdir().map_err(|error| MediaError::Io {
        context: "create temporary directory".into(),
        source: error,
    })?;
    let path = directory
        .path()
        .join(format!("encoded.{}", target.extension()));
    std::fs::write(&path, bytes).map_err(|error| MediaError::Io {
        context: "stage encoded image for comparison".into(),
        source: error,
    })?;
    let png = directory.path().join("frame.png");
    let arguments: Vec<OsString> = vec![
        "-v".into(),
        "error".into(),
        "-i".into(),
        path.into(),
        "-frames:v".into(),
        "1".into(),
        png.clone().into(),
    ];
    ffmpeg.run(
        &arguments,
        None,
        &|_| {},
        &std::sync::atomic::AtomicBool::new(false),
    )?;
    let bytes = std::fs::read(&png).map_err(|error| MediaError::Io {
        context: "read decoded frame".into(),
        source: error,
    })?;
    decode_image(&bytes)
}

fn media_main(command: MediaCommand) -> Result<(), MediaError> {
    let never = std::sync::atomic::AtomicBool::new(false);
    match command {
        MediaCommand::Probe { file, json } => {
            let info = Ffmpeg::probe_file(&file)?;
            if json {
                println!("{}", media_json(&info)?);
            } else {
                println!(
                    "{}: {} ({:?}), {}, {:.2} s",
                    file.display(),
                    info.format,
                    classify(&file),
                    format_bytes(info.size),
                    info.duration_s.unwrap_or(0.0)
                );
                for stream in &info.streams {
                    let geometry = match (stream.width, stream.height) {
                        (Some(width), Some(height)) => format!(" {width}x{height}"),
                        _ => String::new(),
                    };
                    let rate = stream
                        .frame_rate
                        .map(|rate| format!(" {rate:.3} fps"))
                        .unwrap_or_default();
                    let audio = match (stream.sample_rate, stream.channels) {
                        (Some(rate), Some(channels)) => format!(" {rate} Hz x{channels}"),
                        _ => String::new(),
                    };
                    println!(
                        "  #{} {} {}{geometry}{rate}{audio}",
                        stream.index, stream.kind, stream.codec
                    );
                }
            }
            Ok(())
        }
        MediaCommand::Image {
            input,
            output,
            target,
            quality,
            compare: measure,
            json,
        } => {
            ensure_distinct(&input, &output)?;
            let ffmpeg = if matches!(target, ImageTarget::Avif | ImageTarget::Jxl) {
                Ffmpeg::locate().ok()
            } else {
                None
            };
            let started = Instant::now();
            let bytes = std::fs::read(&input).map_err(|error| MediaError::Io {
                context: format!("read {}", input.display()),
                source: error,
            })?;
            let input_size = bytes.len() as u64;
            let reference = decode_image(&bytes)?;
            drop(bytes);
            if reference.color().has_alpha()
                && matches!(target, ImageTarget::Jpeg | ImageTarget::Avif)
            {
                eprintln!("{TAG} Warning: this encoder discards the alpha channel.");
            }
            let encoded = encode_image(&reference, target, quality, ffmpeg.as_ref())?;
            let score = if measure {
                let distorted = decode_for_comparison(&encoded, target, ffmpeg.as_ref())?;
                Some(compare(&reference, &distorted)?)
            } else {
                None
            };
            write_output(&output, &encoded)?;
            let summary = serde_json::json!({
                "input": input, "output": output, "target": target, "quality": quality,
                "input_size": input_size, "output_size": encoded.len(),
                "saved_percent": percent(input_size, encoded.len() as u64),
                "elapsed_s": started.elapsed().as_secs_f64(),
                "psnr_db": score.map(|score| score.psnr_db), "ssim": score.map(|score| score.ssim),
            });
            if json {
                println!("{}", media_json(&summary)?);
            } else {
                println!(
                    "{TAG} {} -> {} : {} -> {} ({})",
                    input.display(),
                    output.display(),
                    format_bytes(input_size),
                    format_bytes(encoded.len() as u64),
                    size_change(input_size, encoded.len() as u64)
                );
                if let Some(score) = score {
                    println!("  PSNR {:.2} dB, SSIM {:.5}", score.psnr_db, score.ssim);
                }
            }
            Ok(())
        }
        MediaCommand::Video {
            input,
            output,
            codec,
            crf,
            speed,
            max_height,
            reencode_audio,
            audio_kbps,
            measure,
            json,
        } => {
            ensure_distinct(&input, &output)?;
            let (ffmpeg, info) = Ffmpeg::locate_and_probe(&input)?;
            let default_crf = match codec {
                VideoCodec::H264 | VideoCodec::H265 => 23,
                VideoCodec::Av1 | VideoCodec::Vp9 => 34,
            };
            let mut settings = VideoSettings::new(codec, crf.unwrap_or(default_crf), speed);
            settings.max_height = max_height;
            settings.copy_audio = !reencode_audio;
            settings.audio_kbps = audio_kbps;
            let last = Mutex::new(-1i64);
            let progress = |fraction: f64| {
                if json {
                    return;
                }
                let step = (fraction * 100.0) as i64;
                if let Ok(mut last) = last.lock() {
                    if step != *last {
                        *last = step;
                        print!("\r{TAG} encoding {step:>3}%");
                        let _ignored = std::io::stdout().flush();
                    }
                }
            };
            if let Some(reason) = info.conversion_risk() {
                eprintln!("{TAG} Warning: {reason}. Encoding the first video and at most one audio track as 8-bit YUV 4:2:0.");
            }
            let (report, quality) = transcode_with_metrics(
                &ffmpeg, &info, &output, &settings, &progress, &never, measure,
            )?;
            if !json {
                println!();
            }
            if json {
                let summary = serde_json::json!({ "report": report, "settings": settings, "quality": quality });
                println!("{}", media_json(&summary)?);
            } else {
                println!(
                    "{TAG} {} ({}): {} -> {} ({}) in {:.1} s",
                    output.display(),
                    report.encoder,
                    format_bytes(report.input_size),
                    format_bytes(report.output_size),
                    size_change(report.input_size, report.output_size),
                    report.elapsed_s
                );
                if let Some(quality) = quality {
                    println!("  PSNR {:.2} dB, SSIM {:.5}", quality.psnr_db, quality.ssim);
                }
            }
            Ok(())
        }
        MediaCommand::Audio {
            input,
            output,
            codec,
            kbps,
            json,
        } => {
            ensure_distinct(&input, &output)?;
            let started = Instant::now();
            let input_extension = extension_of(&input);
            let output_extension = extension_of(&output);
            let native = if codec == AudioCodec::Flac
                && matches!(input_extension.as_str(), "wav" | "wave")
            {
                let bytes = std::fs::read(&input).map_err(|error| MediaError::Io {
                    context: format!("read {}", input.display()),
                    source: error,
                })?;
                wav_to_flac(&bytes)?.map(|(flac, _)| flac)
            } else if codec == AudioCodec::Flac
                && input_extension == "flac"
                && output_extension == "wav"
            {
                let bytes = std::fs::read(&input).map_err(|error| MediaError::Io {
                    context: format!("read {}", input.display()),
                    source: error,
                })?;
                Some(flac_to_wav(&bytes)?)
            } else {
                None
            };
            let encoder = if let Some(bytes) = native {
                write_output(&output, &bytes)?;
                "native".to_string()
            } else {
                let (ffmpeg, info) = Ffmpeg::locate_and_probe(&input)?;
                if info.streams.len() != 1 || info.chapters != 0 {
                    eprintln!("{TAG} Warning: exporting only the first audio track.");
                }
                transcode_audio(
                    &ffmpeg,
                    &info,
                    &output,
                    AudioSettings { codec, kbps },
                    &|_| {},
                    &never,
                )?
                .encoder
            };
            let (input_size, output_size) = (file_size(&input)?, file_size(&output)?);
            if json {
                let summary = serde_json::json!({
                    "input": input, "output": output, "encoder": encoder,
                    "input_size": input_size, "output_size": output_size,
                    "elapsed_s": started.elapsed().as_secs_f64(),
                });
                println!("{}", media_json(&summary)?);
            } else {
                println!(
                    "{TAG} {} ({encoder}): {} -> {} ({})",
                    output.display(),
                    format_bytes(input_size),
                    format_bytes(output_size),
                    size_change(input_size, output_size)
                );
            }
            Ok(())
        }
        MediaCommand::Batch {
            input,
            output,
            profile,
            threads,
            keep_larger,
            report,
            bundle,
            quiet,
        } => {
            let archive = if bundle {
                let path = default_archive_target(&output, ContainerMode::DirectoryBundle)?;
                ensure_auxiliary_destination(&input, &path)?;
                Some(path)
            } else {
                None
            };
            if let Some(path) = report.as_deref() {
                ensure_report_path(&input, &output, path)?;
                if let Some(archive) = &archive {
                    ensure_distinct(archive, path)?;
                }
            }
            warn_profile(profile, true);
            let options = BatchOptions {
                profile,
                threads: threads.unwrap_or(0),
                keep_larger,
            };
            let events = |event: &BatchEvent| {
                if quiet {
                    return;
                }
                match event {
                    BatchEvent::Started { total } => {
                        println!("{TAG} {total} files, profile {}", profile.name())
                    }
                    BatchEvent::ItemDone(item) => println!(
                        "  [{:?}] {} -> {} : {} -> {} ({}){}",
                        item.kind,
                        item.source,
                        item.output,
                        format_bytes(item.input_size),
                        format_bytes(item.output_size),
                        item.action,
                        item.error
                            .as_ref()
                            .map(|error| format!(" error: {error}"))
                            .unwrap_or_default()
                    ),
                    BatchEvent::VideoProgress { .. } => {}
                }
            };
            let summary = process_directory(&input, &output, &options, &events)?;
            warn_skipped(&summary.skipped);
            warn_fallbacks(&summary);
            if let Some(path) = report {
                write_output(&path, media_json(&summary)?.as_bytes())?;
            }
            if !quiet {
                println!(
                    "{TAG} {} -> {} ({}) in {:.1} s, {} fallbacks",
                    format_bytes(summary.input_size),
                    format_bytes(summary.output_size),
                    size_change(summary.input_size, summary.output_size),
                    summary.wall_s,
                    summary.failures
                );
            }
            if let Some(archive) = archive {
                let options = CompressOptions {
                    threads: options.threads,
                    store_incompressible: true,
                    ..CompressOptions::default()
                };
                let report = pack_directory(
                    &output,
                    &archive,
                    &options,
                    &ConsoleProgress::new("Packing", quiet),
                )?;
                if !quiet {
                    println!(
                        "{TAG} bundle {}: {}",
                        archive.display(),
                        format_bytes(report.archive.compressed_size)
                    );
                }
            }
            Ok(())
        }
    }
}

fn warn_profile(profile: MediaProfile, batch: bool) {
    let message = match profile {
        MediaProfile::Lossless if batch => "lossless batch can change file formats and metadata",
        MediaProfile::Lossless => {
            "lossless preserves raster pixels, but image bytes and metadata may change"
        }
        MediaProfile::Balanced | MediaProfile::Small => {
            "lossy conversion can change quality, metadata and file names"
        }
    };
    eprintln!("{TAG} Warning: {message}. Use plain 'janus pack' for byte-exact files.");
}

fn warn_skipped(paths: &[PathBuf]) {
    for path in paths {
        eprintln!("{TAG} Warning: skipped non-regular file {}", path.display());
    }
}

fn warn_fallbacks(report: &janus::media::batch::BatchReport) {
    for item in &report.items {
        if let Some(error) = &item.error {
            eprintln!("{TAG} Warning: kept original {} ({error})", item.source);
        }
    }
}

fn run_media_pack(
    directory: &Path,
    output: &Path,
    profile: MediaProfile,
    compress: CompressOptions,
    log: Option<&Path>,
    quiet: bool,
) -> Result<(), ArchiveError> {
    ensure_distinct(directory, output)?;
    check_log(log, directory, output)?;
    warn_profile(profile, false);
    let started = Instant::now();
    let options = MediaPackOptions {
        profile,
        compress,
        media_threads: compress.threads,
    };
    let progress = ConsoleProgress::new("Packing", quiet);
    let report =
        pack_media_directory(directory, output, &options, &progress).map_err(archive_error)?;
    progress.clear();
    warn_skipped(&report.pack.skipped);
    for file in &report.retained {
        if file.error {
            eprintln!(
                "{TAG} Warning: kept original {} ({})",
                file.path, file.reason
            );
        }
    }
    if let Some(batch) = &report.batch {
        warn_fallbacks(batch);
    }
    if let Some(log) = log {
        let json = to_json(&report)?;
        janus::archive::fsio::write_atomically(log, |writer| {
            writer.write_all_bytes(json.as_bytes())
        })?;
    }
    if quiet {
        return Ok(());
    }
    for file in &report.encoded {
        println!(
            "  {} [{}] {} -> {}",
            file.path,
            file.codec,
            format_bytes(file.original_size),
            format_bytes(file.encoded_size)
        );
    }
    let compressed = report.pack.archive.compressed_size;
    println!(
        "{TAG} {} ({} profile): {} files, {} -> {} ({}) in {:.1} s",
        output.display(),
        profile.name(),
        report.pack.files,
        format_bytes(report.source_bytes),
        format_bytes(compressed),
        size_change(report.source_bytes, compressed),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
