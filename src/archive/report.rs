use std::path::Path;
use std::time::SystemTime;

use serde::Serialize;

use crate::archive::format::{Algorithm, Prefilter};
use crate::archive::fsio::write_atomically;
use crate::archive::ArchiveError;

/// Per-segment entry of a benchmark log.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SegmentLog {
    pub index: usize,
    pub payload_offset: u64,
    pub original_size: u64,
    pub compressed_size: u64,
    pub algorithm: Algorithm,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brotli_quality: Option<i32>,
    pub prefilter: Prefilter,
    pub notation_applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notation_style: Option<&'static str>,
    pub notation_size_before: u64,
    pub notation_size_after: u64,
    pub crc32: u32,
}

/// JSON benchmark log written by `--log` (same keys as Janus 0.2).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BenchmarkLog {
    pub timestamp: String,
    pub mode: String,
    pub input: String,
    pub original_size: u64,
    pub compressed_size: u64,
    pub ratio: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression_time_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decompression_time_s: Option<f64>,
    pub peak_memory_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<SegmentLog>>,
}

impl BenchmarkLog {
    pub fn new(mode: &str, input: &Path, original_size: u64, compressed_size: u64) -> Self {
        let ratio = if original_size > 0 {
            round_to(compressed_size as f64 / original_size as f64, 4)
        } else {
            0.0
        };
        Self {
            timestamp: utc_timestamp(SystemTime::now()),
            mode: mode.to_string(),
            input: input.display().to_string(),
            original_size,
            compressed_size,
            ratio,
            compression_time_s: None,
            decompression_time_s: None,
            peak_memory_bytes: peak_memory_bytes(),
            segments: None,
        }
    }

    /// Serialises the log as pretty JSON and writes it atomically.
    pub fn write_to(&self, path: &Path) -> Result<(), ArchiveError> {
        let json = serde_json::to_vec_pretty(self).map_err(|error| {
            ArchiveError::InvalidArgument(format!("cannot serialise log: {error}"))
        })?;
        write_atomically(path, |writer| writer.write_all_bytes(&json))
    }
}

pub(crate) fn round_to(value: f64, decimals: i32) -> f64 {
    let factor = 10f64.powi(decimals);
    (value * factor).round() / factor
}

/// Formats a timestamp as `YYYY-MM-DDTHH:MM:SSZ` without external time crates.
pub fn utc_timestamp(time: SystemTime) -> String {
    let seconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second_of_day / 3600,
        second_of_day % 3600 / 60,
        second_of_day % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Peak resident bytes for this process, excluding children. Zero if unavailable.
pub fn peak_memory_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmHWM:") {
                    let kilobytes: u64 = rest
                        .trim()
                        .trim_end_matches("kB")
                        .trim()
                        .parse()
                        .unwrap_or(0);
                    return kilobytes * 1024;
                }
            }
        }
        0
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::GetCurrentProcess,
        };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size,
            ..Default::default()
        };
        // SAFETY: the pseudo-handle is valid for this process and counters
        // is writable for exactly the number of bytes passed to the OS.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
        if ok != 0 {
            counters.PeakWorkingSetSize as u64
        } else {
            0
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: getrusage initialises the full structure on success.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0 {
            // Darwin reports ru_maxrss in bytes.
            unsafe { usage.assume_init() }.ru_maxrss.max(0) as u64
        } else {
            0
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

/// Human-readable byte count (`B`, `KB`, `MB`, `GB`), as printed by Janus 0.2.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamps_are_iso8601() {
        let moment = SystemTime::UNIX_EPOCH + Duration::from_secs(1_756_451_686);
        assert_eq!(utc_timestamp(moment), "2025-08-29T07:14:46Z");
        assert_eq!(
            utc_timestamp(SystemTime::UNIX_EPOCH),
            "1970-01-01T00:00:00Z"
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn peak_memory_is_reported() {
        assert!(peak_memory_bytes() > 0);
    }

    #[test]
    fn byte_formatting() {
        assert_eq!(format_bytes(512), "512.00 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.00 MB");
    }

    #[test]
    fn ratio_is_rounded() {
        let log = BenchmarkLog::new("test", Path::new("x"), 3, 1);
        assert_eq!(log.ratio, 0.3333);
        let json = serde_json::to_string(&log).unwrap();
        assert!(json.contains("\"mode\":\"test\""));
        assert!(!json.contains("segments"));
    }
}
