use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Instant;

use clap::{Parser, Subcommand};
use janus::archive::fsio::ensure_distinct;
use janus::media::audio::{flac_to_wav, transcode_audio, wav_to_flac, AudioCodec, AudioSettings};
use janus::media::batch::{process_directory, BatchEvent, BatchOptions};
use janus::media::ffmpeg::Ffmpeg;
use janus::media::image::{decode_image, transcode_image_file, ImageTarget};
use janus::media::pack::{pack_media_directory, MediaPackOptions};
use janus::media::profile::MediaProfile;
use janus::media::quality::compare;
use janus::media::video::{transcode_video, Speed, VideoCodec, VideoSettings};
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

fn write_log(path: Option<&Path>, log: BenchmarkLog) {
    if let Some(path) = path {
        match log.write_to(path) {
            Ok(()) => println!("{TAG} Log: {}", path.display()),
            Err(_) => println!("{TAG} Warning: Could not write log file {}", path.display()),
        }
    }
}

fn check_log(log: Option<&Path>, paths: &[&Path]) -> Result<(), ArchiveError> {
    if let Some(log) = log {
        for path in paths {
            ensure_distinct(path, log)?;
        }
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
    check_log(log, &[input, output])?;
    let progress = ConsoleProgress::new("Compressing", quiet);
    let (report, extra) = if input.is_dir() {
        let packed = pack_directory(input, output, options, &progress);
        progress.clear();
        let packed = packed?;
        for skipped in &packed.skipped {
            println!(
                "{TAG} Warning: skipped non-regular file {}",
                skipped.display()
            );
        }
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
    print_summary(
        "Compression finished.",
        output,
        &lines,
        report.original_size,
        report.elapsed_s,
    );
    write_log(log, compression_log(input, report));
    Ok(())
}

fn run_decompress(
    input: &Path,
    output: &Path,
    threads: usize,
    log: Option<&Path>,
    quiet: bool,
    require_bundle: bool,
) -> Result<(), ArchiveError> {
    check_log(log, &[input, output])?;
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
    print_summary("Decompression finished.", output, &lines, original, elapsed);
    let mut entry = BenchmarkLog::new("decompress", input, original, compressed);
    entry.decompression_time_s = Some(elapsed);
    write_log(log, entry);
    Ok(())
}

fn run_raw(
    codec: RawCodec,
    decompress: bool,
    input: &Path,
    output: &Path,
    log: Option<&Path>,
) -> Result<(), ArchiveError> {
    check_log(log, &[input, output])?;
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
        write_log(log, entry);
    }
    Ok(())
}

fn usage() {
    println!("Janus Engine v{}", janus::VERSION);
    println!("Usage:");
    println!("  Compress:   janus -c <file_or_directory> [output_path] [--log <log.json>] [--threads N] [--trial]");
    println!("  Decompress: janus -d <input_path> [output_path] [--log <log.json>] [--threads N]");
    println!("  Options:    --threads N  (1..16 workers, default: up to 2)");
    println!("              --trial      try both Brotli and LZMA per segment, keep the smaller");
    println!("  Directories: janus pack <dir> [-o out.jan] | janus unpack <archive> [-o dir]");
    println!("               janus list <archive> | janus inspect <archive> [--json]");
    println!("  Debug / benchmark (hidden):");
    println!("    janus --raw-brotli <input_path> <output_path> [--log <log.json>]");
    println!("    janus --raw-brotli -d <input_path> <output_path>");
    println!("    janus --raw-lzma <input_path> <output_path> [--log <log.json>]");
    println!("    janus --raw-lzma -d <input_path> <output_path>");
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

fn legacy_main(arguments: &[OsString]) -> Result<bool, String> {
    let mode = arguments[1].to_string_lossy().to_string();
    let mut raw_decompress = false;
    let mut log = None;
    let mut threads = 0usize;
    let mut trial = false;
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
        } else if argument == "--trial" {
            trial = true;
        } else if argument == "--quiet" {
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
    let input = positional[0].clone();
    let log = log.as_deref();
    let report = |result: Result<(), ArchiveError>| match result {
        Ok(()) => true,
        Err(error) => {
            println!("{TAG} Error: {error}");
            false
        }
    };
    let options = CompressOptions {
        threads,
        selection: if trial {
            EngineSelection::Trial
        } else {
            EngineSelection::Heuristic
        },
        ..CompressOptions::default()
    };
    Ok(match mode.as_str() {
        "-c" => {
            let output = positional
                .get(1)
                .cloned()
                .unwrap_or_else(|| with_suffix(&input, ".jan"));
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
    about = "Janus Engine: adaptive Brotli/LZMA compressor with directory bundles"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pack a directory into one .jan file.
    Pack {
        directory: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long, value_parser = parse_threads)]
        threads: Option<usize>,
        #[arg(long)]
        trial: bool,
        #[arg(long)]
        log: Option<PathBuf>,
        #[arg(short, long)]
        quiet: bool,
        /// Media-aware packing: lossless (pixel/sample exact), balanced or small.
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
    /// List the files stored in a directory bundle.
    List {
        archive: PathBuf,
        #[arg(long)]
        json: bool,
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
        #[arg(long)]
        max_height: Option<u32>,
        /// Always re-encode audio to Opus/AAC instead of copying it.
        #[arg(long)]
        reencode_audio: bool,
        #[arg(long, default_value_t = 128)]
        audio_kbps: u32,
        /// Measure PSNR / SSIM against the input afterwards (slow).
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
        #[arg(long, default_value_t = 128)]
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
        /// Write the JSON report to this file.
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

fn modern_main(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Command::Media(command) => Ok(media_main(command)?),
        command => Ok(archive_main(command)?),
    }
}

fn archive_main(command: Command) -> Result<(), ArchiveError> {
    match command {
        Command::Pack {
            directory,
            output,
            threads,
            trial,
            log,
            quiet,
            media,
        } => {
            if !directory.is_dir() {
                return Err(ArchiveError::InvalidArgument(format!(
                    "{} is not a directory",
                    directory.display()
                )));
            }
            let trimmed = directory.components().as_path().to_path_buf();
            let output = output.unwrap_or_else(|| with_suffix(&trimmed, ".jan"));
            let options = CompressOptions {
                threads: threads.unwrap_or(0),
                selection: if trial {
                    EngineSelection::Trial
                } else {
                    EngineSelection::Heuristic
                },
                ..CompressOptions::default()
            };
            if let Some(profile) = media {
                return run_media_pack(&directory, &output, profile, options, quiet);
            }
            run_compress(&directory, &output, &options, log.as_deref(), quiet)
        }
        Command::Unpack {
            archive,
            output,
            threads,
            quiet,
        } => {
            let output = output.unwrap_or_else(|| default_unpack_target(&archive));
            run_decompress(&archive, &output, threads.unwrap_or(0), None, quiet, true)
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
            Ok(())
        }
        Command::Media(_) => Err(ArchiveError::InvalidArgument("media command".into())),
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
            Ok(())
        }
    }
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
                usage();
                return ExitCode::SUCCESS;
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
            match modern_main(cli) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    println!("{TAG} Error: {error}");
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

fn file_size(path: &Path) -> Result<u64, MediaError> {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| MediaError::Io {
            context: format!("stat {}", path.display()),
            source: error,
        })
}

fn decode_any(path: &Path, ffmpeg: Option<&Ffmpeg>) -> Result<image::DynamicImage, MediaError> {
    let bytes = std::fs::read(path).map_err(|error| MediaError::Io {
        context: format!("read {}", path.display()),
        source: error,
    })?;
    if let Ok(image) = decode_image(&bytes) {
        return Ok(image);
    }
    let ffmpeg = ffmpeg.ok_or(MediaError::FfmpegMissing)?;
    let directory = tempfile::tempdir().map_err(|error| MediaError::Io {
        context: "create temporary directory".into(),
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
            let ffmpeg = Ffmpeg::locate()?;
            let info = ffmpeg.probe(&file)?;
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
            let ffmpeg = Ffmpeg::locate().ok();
            let started = Instant::now();
            let encoded = transcode_image_file(&input, target, quality, ffmpeg.as_ref())?;
            write_output(&output, &encoded)?;
            let input_size = file_size(&input)?;
            let score = if measure {
                let reference = decode_any(&input, ffmpeg.as_ref())?;
                let distorted = decode_any(&output, ffmpeg.as_ref())?;
                Some(compare(&reference, &distorted)?)
            } else {
                None
            };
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
                    "{TAG} {} -> {} : {} -> {} ({:.1}% smaller)",
                    input.display(),
                    output.display(),
                    format_bytes(input_size),
                    format_bytes(encoded.len() as u64),
                    percent(input_size, encoded.len() as u64)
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
            let ffmpeg = Ffmpeg::locate()?;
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
            let report = transcode_video(&ffmpeg, &input, &output, &settings, &progress, &never)?;
            if !json {
                println!();
            }
            let quality = if measure {
                Some(ffmpeg.measure_video(&input, &output)?)
            } else {
                None
            };
            if json {
                let summary = serde_json::json!({ "report": report, "settings": settings, "quality": quality });
                println!("{}", media_json(&summary)?);
            } else {
                println!(
                    "{TAG} {} ({}): {} -> {} ({:.1}% smaller) in {:.1} s",
                    output.display(),
                    report.encoder,
                    format_bytes(report.input_size),
                    format_bytes(report.output_size),
                    percent(report.input_size, report.output_size),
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
            } else if input_extension == "flac" && output_extension == "wav" {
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
                let ffmpeg = Ffmpeg::locate()?;
                transcode_audio(
                    &ffmpeg,
                    &input,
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
                    "{TAG} {} ({encoder}): {} -> {} ({:.1}% smaller)",
                    output.display(),
                    format_bytes(input_size),
                    format_bytes(output_size),
                    percent(input_size, output_size)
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
            if let Some(path) = report {
                write_output(&path, media_json(&summary)?.as_bytes())?;
            }
            println!(
                "{TAG} {} -> {} ({:.1}% smaller) in {:.1} s, {} failures",
                format_bytes(summary.input_size),
                format_bytes(summary.output_size),
                percent(summary.input_size, summary.output_size),
                summary.wall_s,
                summary.failures
            );
            if bundle {
                let archive = with_suffix(&output, ".jan");
                let options = CompressOptions {
                    store_incompressible: true,
                    ..CompressOptions::default()
                };
                let report = pack_directory(
                    &output,
                    &archive,
                    &options,
                    &ConsoleProgress::new("Packing", quiet),
                )?;
                println!(
                    "{TAG} bundle {}: {}",
                    archive.display(),
                    format_bytes(report.archive.compressed_size)
                );
            }
            Ok(())
        }
    }
}

fn run_media_pack(
    directory: &Path,
    output: &Path,
    profile: MediaProfile,
    compress: CompressOptions,
    quiet: bool,
) -> Result<(), ArchiveError> {
    ensure_distinct(directory, output)?;
    let started = Instant::now();
    let options = MediaPackOptions {
        profile,
        compress,
        media_threads: 0,
    };
    let progress = ConsoleProgress::new("Packing", quiet);
    let report =
        pack_media_directory(directory, output, &options, &progress).map_err(
            |error| match error {
                MediaError::Archive(error) => error,
                other => ArchiveError::InvalidArgument(other.to_string()),
            },
        )?;
    progress.clear();
    for file in &report.encoded {
        if !quiet {
            println!(
                "  {} [{}] {} -> {}",
                file.path,
                file.codec,
                format_bytes(file.original_size),
                format_bytes(file.encoded_size)
            );
        }
    }
    let compressed = report.pack.archive.compressed_size;
    println!(
        "{TAG} {} ({} profile): {} files, {} -> {} ({:.1}% smaller) in {:.1} s",
        output.display(),
        profile.name(),
        report.pack.files,
        format_bytes(report.source_bytes),
        format_bytes(compressed),
        percent(report.source_bytes, compressed),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
