//! C interface for file and directory archives. See `include/janus_lib.h`.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, CStr, CString};
use std::path::{Path, PathBuf};

use crate::archive::fsio::ensure_report_path;
use crate::archive::{
    archive_mode, compress_file, decompress_file, pack_directory, unpack_directory, ArchiveError,
    BenchmarkLog, CompressOptions, ContainerMode, NoProgress,
};

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

static VERSION: &[u8] = concat!("Janus Engine v", env!("CARGO_PKG_VERSION"), "\0").as_bytes();

fn set_error(message: &str) {
    let sanitized = message.replace('\0', " ");
    let value = CString::new(sanitized).unwrap_or_default();
    LAST_ERROR.with(|slot| *slot.borrow_mut() = value);
}

unsafe fn path_arg(pointer: *const c_char, name: &str) -> Result<PathBuf, String> {
    if pointer.is_null() {
        return Err(format!("{name} is null"));
    }
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .map_err(|_| format!("{name} is not valid UTF-8"))?;
    if text.is_empty() {
        return Err(format!("{name} is empty"));
    }
    Ok(PathBuf::from(text))
}

fn run(operation: impl FnOnce() -> Result<(), String>) -> c_int {
    set_error("");
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)) {
        Ok(Ok(())) => 1,
        Ok(Err(message)) => {
            set_error(&message);
            0
        }
        Err(_) => {
            set_error("internal panic");
            0
        }
    }
}

unsafe fn optional_path(pointer: *const c_char, name: &str) -> Result<Option<PathBuf>, String> {
    if pointer.is_null() {
        Ok(None)
    } else {
        unsafe { path_arg(pointer, name) }.map(Some)
    }
}

fn check_log(log: &Option<PathBuf>, input: &Path, output: &Path) -> Result<(), String> {
    if let Some(log) = log {
        ensure_report_path(input, output, log).map_err(describe)?;
    }
    Ok(())
}

fn write_log(log: Option<PathBuf>, entry: BenchmarkLog) -> Result<(), String> {
    if let Some(path) = log {
        entry
            .write_to(&path)
            .map_err(|error| format!("output saved, but writing the log failed: {error}"))?;
    }
    Ok(())
}

fn threads_arg(thread_count: c_int) -> Result<usize, String> {
    match thread_count {
        0 => Ok(0),
        1..=16 => Ok(thread_count as usize),
        _ => Err("thread_count must be 0 (default) or 1..16".to_string()),
    }
}

fn describe(error: ArchiveError) -> String {
    error.to_string()
}

/// Compresses a file (or a directory, as a bundle). Returns 1 on success, 0 on error.
///
/// `log_path` may be null; `thread_count` is 0 for the default or 1..16.
///
/// # Safety
/// Pointer arguments must be null or valid NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn janus_compress_file(
    input_path: *const c_char,
    output_path: *const c_char,
    log_path: *const c_char,
    thread_count: c_int,
) -> c_int {
    run(|| {
        let input = unsafe { path_arg(input_path, "input_path") }?;
        let output = unsafe { path_arg(output_path, "output_path") }?;
        let log = unsafe { optional_path(log_path, "log_path") }?;
        let options = CompressOptions {
            threads: threads_arg(thread_count)?,
            ..CompressOptions::default()
        };
        check_log(&log, &input, &output)?;
        let report = if input.is_dir() {
            pack_directory(&input, &output, &options, &NoProgress)
                .map_err(describe)?
                .archive
        } else {
            compress_file(&input, &output, &options, &NoProgress).map_err(describe)?
        };
        let mut entry = BenchmarkLog::new(
            "compress",
            &input,
            report.original_size,
            report.compressed_size,
        );
        entry.compression_time_s = Some(report.elapsed_s);
        entry.segments = Some(report.segments);
        write_log(log, entry)
    })
}

/// Decompresses an archive; directory bundles are restored as a directory at `output_path`.
/// Returns 1 on success, 0 on error.
///
/// # Safety
/// Pointer arguments must be null or valid NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn janus_decompress_file(
    input_path: *const c_char,
    output_path: *const c_char,
    log_path: *const c_char,
) -> c_int {
    run(|| {
        let input = unsafe { path_arg(input_path, "input_path") }?;
        let output = unsafe { path_arg(output_path, "output_path") }?;
        let log = unsafe { optional_path(log_path, "log_path") }?;
        check_log(&log, &input, &output)?;
        let started = std::time::Instant::now();
        let (original, compressed) =
            if archive_mode(&input).map_err(describe)? == ContainerMode::DirectoryBundle {
                let report = unpack_directory(&input, &output, 0, &NoProgress).map_err(describe)?;
                let size = std::fs::metadata(&input)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                (report.data_bytes, size)
            } else {
                let report = decompress_file(&input, &output, 0, &NoProgress).map_err(describe)?;
                (report.original_size, report.compressed_size)
            };
        let mut entry = BenchmarkLog::new("decompress", &input, original, compressed);
        entry.decompression_time_s = Some(started.elapsed().as_secs_f64());
        write_log(log, entry)
    })
}

/// Last error message of the calling thread (empty string if none). Valid until the next call.
#[no_mangle]
pub extern "C" fn janus_last_error() -> *const c_char {
    LAST_ERROR.with(|slot| slot.borrow().as_ptr())
}

/// Static version string.
#[no_mangle]
pub extern "C" fn janus_version_string() -> *const c_char {
    VERSION.as_ptr().cast()
}
