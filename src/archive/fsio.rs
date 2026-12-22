use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::archive::error::IoContext;
use crate::archive::ArchiveError;

/// Buffered writer over a temporary file that is renamed into place on success.
pub struct AtomicWriter {
    destination: PathBuf,
    inner: BufWriter<tempfile::NamedTempFile>,
}

impl AtomicWriter {
    /// Creates a temporary file next to `destination`.
    pub fn create(destination: &Path) -> Result<Self, ArchiveError> {
        ensure_writable_destination(destination)?;
        let parent = match destination.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let temporary = tempfile::Builder::new()
            .prefix(".janus-tmp-")
            .tempfile_in(&parent)
            .context(|| format!("cannot create temporary file in {}", parent.display()))?;
        Ok(Self {
            destination: destination.to_path_buf(),
            inner: BufWriter::with_capacity(1 << 20, temporary),
        })
    }

    pub fn write_all_bytes(&mut self, bytes: &[u8]) -> Result<(), ArchiveError> {
        self.inner
            .write_all(bytes)
            .context(|| format!("cannot write {}", self.destination.display()))
    }

    pub fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), ArchiveError> {
        let destination = self.destination.display().to_string();
        self.inner
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.inner.write_all(bytes))
            .context(|| format!("cannot write {destination}"))?;
        self.inner
            .seek(SeekFrom::End(0))
            .context(|| format!("cannot seek {destination}"))?;
        Ok(())
    }

    /// Flushes, syncs and atomically renames the file into place.
    pub fn commit(self) -> Result<(), ArchiveError> {
        let destination = self.destination;
        let temporary = self.inner.into_inner().map_err(|error| {
            ArchiveError::io(
                format!("cannot flush {}", destination.display()),
                error.into_error(),
            )
        })?;
        temporary
            .as_file()
            .sync_all()
            .context(|| format!("cannot sync {}", destination.display()))?;
        ensure_writable_destination(&destination)?;
        temporary.persist(&destination).map_err(|error| {
            ArchiveError::io(
                format!("cannot replace {}", destination.display()),
                error.error,
            )
        })?;
        Ok(())
    }
}

impl Write for AtomicWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Runs `fill` against an atomic writer and commits only if it succeeds.
pub fn write_atomically(
    destination: &Path,
    fill: impl FnOnce(&mut AtomicWriter) -> Result<(), ArchiveError>,
) -> Result<(), ArchiveError> {
    let mut writer = AtomicWriter::create(destination)?;
    fill(&mut writer)?;
    writer.commit()
}

/// Rejects destinations that are symlinks or existing non-regular files.
pub fn ensure_writable_destination(destination: &Path) -> Result<(), ArchiveError> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(ArchiveError::InvalidDestination(destination.to_path_buf()))
        }
        _ => Ok(()),
    }
}

/// Fails when `input` and `output` name the same file (including hard links).
pub fn ensure_distinct(input: &Path, output: &Path) -> Result<(), ArchiveError> {
    if input == output {
        return Err(ArchiveError::SamePath);
    }
    if let (Ok(left), Ok(right)) = (
        same_file::Handle::from_path(input),
        same_file::Handle::from_path(output),
    ) {
        if left == right {
            return Err(ArchiveError::SamePath);
        }
    }
    // Both names can be new (e.g. the archive and its log). Compare their
    // parents as well, so "out.jan" and "./out.jan" cannot overwrite each other.
    if let (Some(a), Some(b)) = (input.file_name(), output.file_name()) {
        let parent = |p: &Path| {
            fs::canonicalize(
                p.parent()
                    .filter(|v| !v.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )
        };
        let same_name = a == b
            || (cfg!(windows)
                && a.to_string_lossy()
                    .eq_ignore_ascii_case(&b.to_string_lossy()));
        if same_name {
            if let (Ok(left), Ok(right)) = (parent(input), parent(output)) {
                if left == right {
                    return Err(ArchiveError::SamePath);
                }
            }
        }
    }
    Ok(())
}

/// Side outputs such as reports and automatic batch bundles must not
/// replace any of the source files, even when written inside the tree.
pub fn ensure_auxiliary_destination(input: &Path, destination: &Path) -> Result<(), ArchiveError> {
    ensure_distinct(input, destination)?;
    ensure_writable_destination(destination)?;
    if input.is_dir() && destination.exists() {
        let root =
            fs::canonicalize(input).context(|| format!("cannot resolve {}", input.display()))?;
        let file = fs::canonicalize(destination)
            .context(|| format!("cannot resolve {}", destination.display()))?;
        if file.starts_with(root) {
            return Err(ArchiveError::InvalidArgument(format!(
                "{} would overwrite a file in the input directory",
                destination.display()
            )));
        }
    }
    Ok(())
}

/// A report must not replace a source file when operating on a directory.
pub fn ensure_report_path(input: &Path, output: &Path, report: &Path) -> Result<(), ArchiveError> {
    ensure_auxiliary_destination(input, report)?;
    ensure_distinct(output, report)?;
    let parent = report
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent)
        .context(|| format!("cannot resolve report directory {}", parent.display()))?;
    if !parent.is_dir() {
        return Err(ArchiveError::InvalidDestination(report.to_path_buf()));
    }
    if output.is_dir() {
        let root =
            fs::canonicalize(output).context(|| format!("cannot resolve {}", output.display()))?;
        if parent.starts_with(root) {
            return Err(ArchiveError::InvalidArgument(
                "choose a report path outside the output directory".into(),
            ));
        }
    }
    Ok(())
}

/// Opens an input file for reading with a contextual error.
pub fn open_input(path: &Path) -> Result<File, ArchiveError> {
    File::open(path).context(|| format!("cannot open input {}", path.display()))
}
