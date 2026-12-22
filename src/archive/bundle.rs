use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::archive::compare::{check_tree, compare_bytes, compare_restored, SourceComparison};
use crate::archive::container::{
    compress_source, CompressOptions, CompressReport, DecodedArchive, DecompressReport, NoProgress,
    ProgressObserver,
};
use crate::archive::error::IoContext;
use crate::archive::format::ContainerMode;
use crate::archive::source::SegmentSource;
use crate::archive::ArchiveError;

const MANIFEST_MAGIC: &[u8; 4] = b"JDIR";
const MANIFEST_VERSION: u8 = 1;
const MANIFEST_VERSION_ENCODED: u8 = 2;
const ENCODING_LEN: usize = 3 + 8;
const MAX_ENTRIES: u32 = 10_000_000;
const MAX_PATH_LEN: usize = 4096;
const ENTRY_FIXED_LEN: usize = 1 + 2 + 8 + 4 + 8;

/// Kind of a directory-bundle entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryKind {
    Directory,
    File,
    /// A file stored in a transformed representation (pixel- or sample-level coding)
    /// that is restored to its original format on extraction.
    Encoded,
}

impl EntryKind {
    fn to_byte(self) -> u8 {
        match self {
            EntryKind::Directory => 0,
            EntryKind::File => 1,
            EntryKind::Encoded => 2,
        }
    }

    fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(EntryKind::Directory),
            1 => Some(EntryKind::File),
            2 => Some(EntryKind::Encoded),
            _ => None,
        }
    }
}

/// Transform applied to an [`EntryKind::Encoded`] entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EntryEncoding {
    /// 1 = JPIX pixels, 2 = WebP lossless pixels, 3 = FLAC samples restored to WAV.
    pub codec: u8,
    /// Pixel layout (channel count) for image codecs, 0 otherwise.
    pub layout: u8,
    /// Restore container: raster format id for images, 0 for WAV.
    pub restore: u8,
    /// Size of the original file (restored WAV files match it byte for byte; restored
    /// images match it pixel for pixel but are re-encoded, so their size may differ).
    pub original_size: u64,
}

/// One file or directory stored in a bundle (paths use `/` separators).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BundleEntry {
    pub kind: EntryKind,
    pub path: String,
    /// Stored payload size (encoded size for encoded entries).
    pub size: u64,
    pub mode: u32,
    pub mtime: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<EntryEncoding>,
}

impl BundleEntry {
    /// Whether this entry produces a regular file on extraction.
    pub fn is_file(&self) -> bool {
        matches!(self.kind, EntryKind::File | EntryKind::Encoded)
    }

    /// Recorded source size. Re-encoding a raster can change its byte length.
    pub fn restored_size(&self) -> u64 {
        self.encoding
            .map(|encoding| encoding.original_size)
            .unwrap_or(self.size)
    }
}

/// Ordered list of bundle entries; file data follows the manifest in the same order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BundleManifest {
    pub entries: Vec<BundleEntry>,
}

impl BundleManifest {
    /// Total size of all file payloads.
    pub fn data_size(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size).sum()
    }

    /// Total recorded source size, before any raster re-encoding.
    pub fn restored_size(&self) -> u64 {
        self.entries.iter().map(BundleEntry::restored_size).sum()
    }

    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_file()).count()
    }

    pub fn encoded_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Encoded)
            .count()
    }

    pub fn directory_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Directory)
            .count()
    }

    /// Size of the manifest plus file data, before segment compression.
    pub fn stream_size(&self) -> u64 {
        self.entries.iter().fold(9u64, |total, entry| {
            let extra = if entry.kind == EntryKind::Encoded {
                ENCODING_LEN
            } else {
                0
            };
            total
                .saturating_add((ENTRY_FIXED_LEN + entry.path.len() + extra) as u64)
                .saturating_add(entry.size)
        })
    }

    /// Serialises the manifest (`JDIR`, version, count, entries).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(9 + self.entries.len() * (ENTRY_FIXED_LEN + 32));
        bytes.extend_from_slice(MANIFEST_MAGIC);
        let version = if self.encoded_count() > 0 {
            MANIFEST_VERSION_ENCODED
        } else {
            MANIFEST_VERSION
        };
        bytes.push(version);
        bytes.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for entry in &self.entries {
            bytes.push(entry.kind.to_byte());
            bytes.extend_from_slice(&(entry.path.len() as u16).to_le_bytes());
            bytes.extend_from_slice(entry.path.as_bytes());
            bytes.extend_from_slice(&entry.size.to_le_bytes());
            bytes.extend_from_slice(&entry.mode.to_le_bytes());
            bytes.extend_from_slice(&entry.mtime.to_le_bytes());
            if version == MANIFEST_VERSION_ENCODED && entry.kind == EntryKind::Encoded {
                let encoding = entry.encoding.unwrap_or(EntryEncoding {
                    codec: 0,
                    layout: 0,
                    restore: 0,
                    original_size: 0,
                });
                bytes.extend_from_slice(&[encoding.codec, encoding.layout, encoding.restore]);
                bytes.extend_from_slice(&encoding.original_size.to_le_bytes());
            }
        }
        bytes
    }

    /// Parses and validates a manifest from the start of a decoded bundle stream.
    pub fn read_from(reader: &mut impl Read) -> Result<Self, ArchiveError> {
        let corrupt = |message: &str| ArchiveError::CorruptBundle(message.to_string());
        let mut head = [0u8; 9];
        reader
            .read_exact(&mut head)
            .map_err(|_| corrupt("missing manifest header"))?;
        if &head[..4] != MANIFEST_MAGIC {
            return Err(corrupt("bad manifest magic"));
        }
        let version = head[4];
        if version != MANIFEST_VERSION && version != MANIFEST_VERSION_ENCODED {
            return Err(corrupt("unsupported manifest version"));
        }
        let count = u32::from_le_bytes([head[5], head[6], head[7], head[8]]);
        if count > MAX_ENTRIES {
            return Err(corrupt("too many entries"));
        }
        let mut entries = Vec::with_capacity(count.min(65_536) as usize);
        let mut seen = HashSet::new();
        let mut total_size = 0u64;
        let mut source_size = 0u64;
        for _ in 0..count {
            let mut prefix = [0u8; 3];
            reader
                .read_exact(&mut prefix)
                .map_err(|_| corrupt("truncated entry"))?;
            let kind =
                EntryKind::from_byte(prefix[0]).ok_or_else(|| corrupt("unknown entry kind"))?;
            let path_len = usize::from(u16::from_le_bytes([prefix[1], prefix[2]]));
            if path_len == 0 || path_len > MAX_PATH_LEN {
                return Err(corrupt("entry path length out of range"));
            }
            let mut path = vec![0u8; path_len];
            reader
                .read_exact(&mut path)
                .map_err(|_| corrupt("truncated entry path"))?;
            let path = String::from_utf8(path).map_err(|_| corrupt("entry path is not UTF-8"))?;
            validate_relative_path(&path)?;
            let mut fixed = [0u8; 20];
            reader
                .read_exact(&mut fixed)
                .map_err(|_| corrupt("truncated entry metadata"))?;
            let size = u64::from_le_bytes(fixed[0..8].try_into().map_err(|_| corrupt("size"))?);
            let mode = u32::from_le_bytes(fixed[8..12].try_into().map_err(|_| corrupt("mode"))?);
            let mtime = i64::from_le_bytes(fixed[12..20].try_into().map_err(|_| corrupt("mtime"))?);
            if kind == EntryKind::Directory && size != 0 {
                return Err(corrupt("directory entry with data"));
            }
            let encoding = if kind == EntryKind::Encoded {
                if version != MANIFEST_VERSION_ENCODED {
                    return Err(corrupt("encoded entry in a version 1 manifest"));
                }
                let mut extra = [0u8; ENCODING_LEN];
                reader
                    .read_exact(&mut extra)
                    .map_err(|_| corrupt("truncated entry encoding"))?;
                Some(EntryEncoding {
                    codec: extra[0],
                    layout: extra[1],
                    restore: extra[2],
                    original_size: u64::from_le_bytes(
                        extra[3..11].try_into().map_err(|_| corrupt("encoding"))?,
                    ),
                })
            } else {
                None
            };
            if let Some(format) = encoding {
                if size == 0 || format.original_size == 0 || !crate::media::valid_encoding(&format)
                {
                    return Err(corrupt(&format!("invalid encoding for {path}")));
                }
            }
            total_size = total_size
                .checked_add(size)
                .ok_or_else(|| corrupt("size overflow"))?;
            source_size = source_size
                .checked_add(encoding.map_or(size, |e| e.original_size))
                .ok_or_else(|| corrupt("source size overflow"))?;
            if !seen.insert(path.clone()) {
                return Err(corrupt("duplicate entry path"));
            }
            entries.push(BundleEntry {
                kind,
                path,
                size,
                mode,
                mtime,
                encoding,
            });
        }
        drop(seen);
        let files: HashSet<_> = entries
            .iter()
            .filter(|e| e.is_file())
            .map(|e| e.path.as_str())
            .collect();
        for entry in &entries {
            if entry
                .path
                .match_indices('/')
                .any(|(end, _)| files.contains(&entry.path[..end]))
            {
                return Err(corrupt(&format!(
                    "file used as directory in {}",
                    entry.path
                )));
            }
        }
        Ok(Self { entries })
    }
}

/// Rejects absolute paths, `..`, empty components, backslashes and drive prefixes.
pub fn validate_relative_path(path: &str) -> Result<(), ArchiveError> {
    let unsafe_path = || ArchiveError::UnsafeBundlePath(path.to_string());
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.contains(':')
    {
        return Err(unsafe_path());
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

fn mtime_seconds(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn mode_bits(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode_bits(metadata: &fs::Metadata) -> u32 {
    if metadata.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

/// Result of scanning a directory for packing.
#[derive(Debug, Clone, Default)]
pub struct DirectoryScan {
    pub manifest: BundleManifest,
    pub files: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
}

/// Walks `root` deterministically (sorted by name); symlinks and special files are skipped.
pub fn scan_directory(root: &Path, exclude: Option<&Path>) -> Result<DirectoryScan, ArchiveError> {
    let metadata =
        fs::metadata(root).context(|| format!("cannot open directory {}", root.display()))?;
    if !metadata.is_dir() {
        return Err(ArchiveError::InvalidArgument(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    let exclude = exclude.filter(|path| path.exists());
    let mut scan = DirectoryScan::default();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((directory, prefix)) = stack.pop() {
        let mut children = fs::read_dir(&directory)
            .context(|| format!("cannot list {}", directory.display()))?
            .collect::<Result<Vec<_>, _>>()
            .context(|| format!("cannot list {}", directory.display()))?;
        children.sort_by_key(|entry| entry.file_name());
        let mut subdirectories = Vec::new();
        for child in children {
            let path = child.path();
            let name = child.file_name().into_string().map_err(|_| {
                ArchiveError::InvalidArgument(format!("non UTF-8 file name: {}", path.display()))
            })?;
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if relative.len() > MAX_PATH_LEN || scan.manifest.entries.len() >= MAX_ENTRIES as usize
            {
                return Err(ArchiveError::InvalidArgument(format!(
                    "bundle manifest limit exceeded at {}",
                    path.display()
                )));
            }
            let metadata = fs::symlink_metadata(&path)
                .context(|| format!("cannot stat {}", path.display()))?;
            // Only exclude the destination name. A hard link at another
            // path remains a separate member of the input tree.
            let excluded = exclude.is_some_and(|output| {
                output.file_name().is_some_and(|name| {
                    let child_name = child.file_name();
                    (name == child_name
                        || (cfg!(windows)
                            && name
                                .to_string_lossy()
                                .eq_ignore_ascii_case(&child_name.to_string_lossy())))
                        && same_file::is_same_file(
                            &directory,
                            output
                                .parent()
                                .filter(|parent| !parent.as_os_str().is_empty())
                                .unwrap_or(Path::new(".")),
                        )
                        .unwrap_or(false)
                        && same_file::is_same_file(&path, output).unwrap_or(false)
                })
            });
            if excluded {
                continue;
            }
            if metadata.is_dir() {
                validate_relative_path(&relative)?;
                scan.manifest.entries.push(BundleEntry {
                    kind: EntryKind::Directory,
                    path: relative.clone(),
                    size: 0,
                    mode: mode_bits(&metadata),
                    mtime: mtime_seconds(&metadata),
                    encoding: None,
                });
                subdirectories.push((path, relative));
            } else if metadata.is_file() {
                validate_relative_path(&relative)?;
                scan.manifest.entries.push(BundleEntry {
                    kind: EntryKind::File,
                    path: relative,
                    size: metadata.len(),
                    mode: mode_bits(&metadata),
                    mtime: mtime_seconds(&metadata),
                    encoding: None,
                });
                scan.files.push(path);
            } else {
                scan.skipped.push(path);
            }
        }
        stack.extend(subdirectories.into_iter().rev());
    }
    Ok(scan)
}

struct Piece {
    start: u64,
    length: u64,
    file: Option<PathBuf>,
}

/// Virtual byte stream `manifest || file_1 || file_2 || ...` read lazily from disk.
pub struct BundleSource {
    manifest: Vec<u8>,
    pieces: Vec<Piece>,
    total: u64,
}

impl BundleSource {
    pub fn new(scan: &DirectoryScan) -> Self {
        let manifest = scan.manifest.to_bytes();
        let mut pieces = vec![Piece {
            start: 0,
            length: manifest.len() as u64,
            file: None,
        }];
        let mut offset = manifest.len() as u64;
        let sizes = scan.manifest.entries.iter().filter(|entry| entry.is_file());
        for (path, entry) in scan.files.iter().zip(sizes) {
            if entry.size > 0 {
                pieces.push(Piece {
                    start: offset,
                    length: entry.size,
                    file: Some(path.clone()),
                });
            }
            offset += entry.size;
        }
        Self {
            manifest,
            pieces,
            total: offset,
        }
    }
}

impl SegmentSource for BundleSource {
    fn len(&self) -> u64 {
        self.total
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), ArchiveError> {
        let end = offset + buffer.len() as u64;
        if end > self.total {
            return Err(ArchiveError::Truncated("bundle source"));
        }
        let first = self
            .pieces
            .partition_point(|piece| piece.start + piece.length <= offset);
        let mut written = 0usize;
        for piece in &self.pieces[first..] {
            if written == buffer.len() {
                break;
            }
            let position = offset + written as u64;
            let within = position - piece.start;
            let take = ((piece.length - within) as usize).min(buffer.len() - written);
            let target = &mut buffer[written..written + take];
            match &piece.file {
                None => {
                    target.copy_from_slice(&self.manifest[within as usize..within as usize + take])
                }
                Some(path) => {
                    let mut file =
                        File::open(path).context(|| format!("cannot open {}", path.display()))?;
                    if file
                        .metadata()
                        .context(|| format!("cannot stat {}", path.display()))?
                        .len()
                        != piece.length
                    {
                        return Err(ArchiveError::InvalidArgument(format!(
                            "file changed while packing: {}",
                            path.display()
                        )));
                    }
                    file.seek(SeekFrom::Start(within))
                        .and_then(|_| file.read_exact(target))
                        .map_err(|_| {
                            ArchiveError::InvalidArgument(format!(
                                "file changed while packing: {}",
                                path.display()
                            ))
                        })?;
                }
            }
            written += take;
        }
        if written == buffer.len() {
            Ok(())
        } else {
            Err(ArchiveError::Truncated("bundle source"))
        }
    }
}

/// Summary of a directory pack.
#[derive(Debug, Clone, Serialize)]
pub struct PackReport {
    pub files: usize,
    pub directories: usize,
    pub skipped: Vec<PathBuf>,
    pub data_bytes: u64,
    pub archive: CompressReport,
}

pub(crate) fn scan_for_archive(root: &Path, output: &Path) -> Result<DirectoryScan, ArchiveError> {
    use crate::archive::fsio::{ensure_distinct, ensure_writable_destination};
    ensure_distinct(root, output)?;
    ensure_writable_destination(output)?;
    if output.exists() {
        let directory =
            fs::canonicalize(root).context(|| format!("cannot resolve {}", root.display()))?;
        let file =
            fs::canonicalize(output).context(|| format!("cannot resolve {}", output.display()))?;
        if file.starts_with(directory)
            && !matches!(
                crate::archive::archive_mode(output),
                Ok(ContainerMode::DirectoryBundle)
            )
        {
            return Err(ArchiveError::InvalidArgument(format!(
                "{} would replace a source file. Choose a new archive name or write outside the input directory",
                output.display()
            )));
        }
    }
    scan_directory(root, Some(output))
}

/// Packs the directory `root` into a single `.jan` container (mode `0x03`).
pub fn pack_directory(
    root: &Path,
    output: &Path,
    options: &CompressOptions,
    observer: &dyn ProgressObserver,
) -> Result<PackReport, ArchiveError> {
    let scan = scan_for_archive(root, output)?;
    let source = BundleSource::new(&scan);
    let archive = compress_source(
        &source,
        Path::new(""),
        ContainerMode::DirectoryBundle,
        output,
        options,
        observer,
    )?;
    Ok(PackReport {
        files: scan.manifest.file_count(),
        directories: scan.manifest.directory_count(),
        skipped: scan.skipped,
        data_bytes: scan.manifest.data_size(),
        archive,
    })
}

/// Summary of a directory unpack.
#[derive(Debug, Clone, Serialize)]
pub struct UnpackReport {
    pub destination: PathBuf,
    pub files: usize,
    pub directories: usize,
    pub data_bytes: u64,
}

fn prepare_destination(destination: &Path) -> Result<bool, ArchiveError> {
    match fs::symlink_metadata(destination) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ArchiveError::io(
            format!("cannot stat {}", destination.display()),
            error,
        )),
        Ok(metadata) if metadata.is_dir() => {
            let mut entries = fs::read_dir(destination)
                .context(|| format!("cannot list {}", destination.display()))?;
            if entries.next().is_some() {
                Err(ArchiveError::InvalidArgument(format!(
                    "destination {} exists and is not empty",
                    destination.display()
                )))
            } else {
                Ok(true)
            }
        }
        Ok(_) => Err(ArchiveError::InvalidDestination(destination.to_path_buf())),
    }
}

fn local_path(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for component in relative.split('/') {
        path.push(component);
    }
    path
}

fn entry_time(entry: &BundleEntry) -> Result<SystemTime, ArchiveError> {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(entry.mtime.max(0) as u64))
        .ok_or_else(|| ArchiveError::CorruptBundle(format!("invalid timestamp for {}", entry.path)))
}

fn finish_file(file: &File, entry: &BundleEntry) -> Result<(), ArchiveError> {
    // Reuse the writable handle. Reopening for read can be expensive on
    // Windows and a read-only handle may not be allowed to set timestamps.
    let _ignored = file.set_modified(entry_time(entry)?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(entry.mode & 0o777))
            .context(|| format!("cannot set permissions on {}", entry.path))?;
    }
    Ok(())
}

#[cfg(unix)]
fn finish_directory(path: &Path, entry: &BundleEntry) -> Result<(), ArchiveError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = (entry.mode & 0o777) | 0o700;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .context(|| format!("cannot set permissions on {}", path.display()))?;
    if let Ok(directory) = File::open(path) {
        let _ignored = directory.set_modified(entry_time(entry)?);
    }
    Ok(())
}

fn read_manifest(reader: &mut DecodedArchive<'_>) -> Result<BundleManifest, ArchiveError> {
    if reader.mode() != ContainerMode::DirectoryBundle {
        return Err(ArchiveError::WrongContainerKind {
            expected: "directory-bundle",
            found: "single-file",
        });
    }
    let manifest = BundleManifest::read_from(reader)?;
    if manifest.data_size() != reader.remaining() {
        return Err(ArchiveError::CorruptBundle(
            "manifest payload sizes do not match the decoded stream".into(),
        ));
    }
    Ok(manifest)
}

fn restore_entry(reader: &mut impl Read, entry: &BundleEntry) -> Result<Vec<u8>, ArchiveError> {
    let encoding = entry
        .encoding
        .ok_or_else(|| ArchiveError::CorruptBundle(format!("{} has no encoding", entry.path)))?;
    let mut data = Vec::new();
    reader
        .take(entry.size)
        .read_to_end(&mut data)
        .context(|| format!("cannot read data for {}", entry.path))?;
    if data.len() as u64 != entry.size {
        return Err(ArchiveError::CorruptBundle(format!(
            "data for {} is truncated",
            entry.path
        )));
    }
    let restored = crate::media::restore_bundle_entry(&encoding, &data)
        .map_err(|error| ArchiveError::CorruptBundle(format!("{}: {error}", entry.path)))?;
    if encoding.codec == crate::media::ENCODING_FLAC_WAV
        && restored.len() as u64 != encoding.original_size
    {
        return Err(ArchiveError::CorruptBundle(format!(
            "WAV size mismatch for {}",
            entry.path
        )));
    }
    Ok(restored)
}

enum Target<'a> {
    Extract(&'a Path),
    Verify,
    Compare { source: &'a Path, archive: &'a Path },
}

struct WalkResult {
    manifest: BundleManifest,
    restored_size: u64,
    comparison: Option<SourceComparison>,
}

/// All three operations restore the same stream. Only extraction writes files.
fn walk_bundle(
    reader: &mut DecodedArchive<'_>,
    target: Target<'_>,
) -> Result<WalkResult, ArchiveError> {
    let manifest = read_manifest(reader)?;
    let (root, source, comparison) = match target {
        Target::Extract(root) => (Some(root), None, None),
        Target::Verify => (None, None, None),
        Target::Compare { source, archive } => (
            None,
            Some(source),
            Some(check_tree(&manifest, source, archive)?),
        ),
    };
    let mut restored_size = 0u64;
    let mut created = HashSet::new();
    for entry in &manifest.entries {
        if !Path::new(&entry.path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(ArchiveError::UnsafeBundlePath(entry.path.clone()));
        }
        let path = root.map(|base| local_path(base, &entry.path));
        if entry.kind == EntryKind::Directory {
            if let Some(path) = path {
                fs::create_dir_all(&path)
                    .context(|| format!("cannot create {}", path.display()))?;
                created.insert(entry.path.as_str());
            }
            continue;
        }

        let mut output = if let Some(path) = &path {
            if let Some((parent, _)) = entry.path.rsplit_once('/') {
                if created.insert(parent) {
                    let directory = path
                        .parent()
                        .ok_or_else(|| ArchiveError::UnsafeBundlePath(entry.path.clone()))?;
                    fs::create_dir_all(directory)
                        .context(|| format!("cannot create {}", directory.display()))?;
                }
            }
            let file = File::options()
                .write(true)
                .create_new(true)
                .open(path)
                .context(|| format!("cannot create {}", path.display()))?;
            Some(BufWriter::with_capacity(64 * 1024, file))
        } else {
            None
        };
        let mut discard = std::io::sink();
        let writer: &mut dyn Write = match &mut output {
            Some(file) => file,
            None => &mut discard,
        };
        let copied = if entry.kind == EntryKind::Encoded {
            let bytes = restore_entry(reader, entry)?;
            if let Some(source) = source {
                compare_restored(entry, &local_path(source, &entry.path), &bytes)?;
            }
            writer
                .write_all(&bytes)
                .context(|| format!("cannot write {}", entry.path))?;
            bytes.len() as u64
        } else if let Some(source) = source {
            compare_bytes(reader, &local_path(source, &entry.path), entry.size)?;
            entry.size
        } else {
            let count = std::io::copy(&mut reader.take(entry.size), writer)
                .context(|| format!("cannot restore {}", entry.path))?;
            if count != entry.size {
                return Err(ArchiveError::CorruptBundle(format!(
                    "data for {} is truncated",
                    entry.path
                )));
            }
            count
        };
        restored_size = restored_size
            .checked_add(copied)
            .ok_or_else(|| ArchiveError::CorruptBundle("restored size overflow".into()))?;
        writer
            .flush()
            .context(|| format!("cannot flush {}", entry.path))?;
        if let Some(file) = output {
            finish_file(file.get_ref(), entry)?;
        }
    }

    #[cfg(unix)]
    if let Some(root) = root {
        for entry in manifest
            .entries
            .iter()
            .rev()
            .filter(|e| e.kind == EntryKind::Directory)
        {
            finish_directory(&local_path(root, &entry.path), entry)?;
        }
    }
    Ok(WalkResult {
        manifest,
        restored_size,
        comparison,
    })
}

/// Successful integrity check, including reconstruction of any encoded files.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub ok: bool,
    #[serde(flatten)]
    pub archive: DecompressReport,
    pub files: usize,
    pub directories: usize,
    pub encoded_files: usize,
    pub restored_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<SourceComparison>,
}

/// Decode and verify the whole archive without creating an output file or tree.
pub fn verify_archive(
    archive: &Path,
    threads: usize,
    observer: &dyn ProgressObserver,
) -> Result<VerifyReport, ArchiveError> {
    verify(archive, None, threads, observer)
}

/// Verify a file or bundle against its source. Raster entries stored as
/// pixels are compared by decoded sample values. All other files are exact.
pub fn verify_against(
    archive: &Path,
    source: &Path,
    threads: usize,
    observer: &dyn ProgressObserver,
) -> Result<VerifyReport, ArchiveError> {
    verify(archive, Some(source), threads, observer)
}

fn verify(
    archive: &Path,
    source: Option<&Path>,
    threads: usize,
    observer: &dyn ProgressObserver,
) -> Result<VerifyReport, ArchiveError> {
    let mut reader = DecodedArchive::open(archive, threads, observer)?;
    if reader.mode() == ContainerMode::DirectoryBundle {
        let target = source.map_or(Target::Verify, |source| Target::Compare { source, archive });
        let result = reader.read_with(|stream| walk_bundle(stream, target))?;
        return Ok(VerifyReport {
            ok: true,
            archive: reader.report(),
            files: result.manifest.file_count(),
            directories: result.manifest.directory_count(),
            encoded_files: result.manifest.encoded_count(),
            restored_bytes: result.restored_size,
            comparison: result.comparison,
        });
    }

    let size = reader.remaining();
    let comparison = if let Some(source) = source {
        if !source.is_file() {
            return Err(ArchiveError::InvalidArgument(format!(
                "expected a regular file: {}",
                source.display()
            )));
        }
        reader.read_with(|stream| compare_bytes(stream, source, size))?;
        Some(SourceComparison {
            byte_exact_files: 1,
            ..SourceComparison::default()
        })
    } else {
        reader.copy_to(&mut std::io::sink())?;
        None
    };
    Ok(VerifyReport {
        ok: true,
        archive: reader.report(),
        files: 1,
        directories: 0,
        encoded_files: 0,
        restored_bytes: size,
        comparison,
    })
}

/// Restores a directory bundle into `destination` (which must not exist or be empty).
///
/// Data is decoded into a staging directory next to the destination and renamed into
/// place only after every entry was verified, so failures never leave partial trees.
pub fn unpack_directory(
    archive: &Path,
    destination: &Path,
    threads: usize,
    observer: &dyn ProgressObserver,
) -> Result<UnpackReport, ArchiveError> {
    let mut reader = DecodedArchive::open(archive, threads, observer)?;
    if reader.mode() != ContainerMode::DirectoryBundle {
        return Err(ArchiveError::WrongContainerKind {
            expected: "directory-bundle",
            found: "single-file",
        });
    }
    let existing_empty = prepare_destination(destination)?;
    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&parent).context(|| format!("cannot create {}", parent.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(".janus-unpack-")
        .tempdir_in(&parent)
        .context(|| format!("cannot create staging directory in {}", parent.display()))?;
    let tree = staging.path().join("tree");
    fs::create_dir(&tree).context(|| format!("cannot create {}", tree.display()))?;
    let result = reader.read_with(|stream| walk_bundle(stream, Target::Extract(&tree)))?;
    let manifest = result.manifest;
    let data_bytes = result.restored_size;

    if existing_empty {
        fs::remove_dir(destination)
            .context(|| format!("cannot replace {}", destination.display()))?;
    }
    fs::rename(&tree, destination)
        .context(|| format!("cannot move into {}", destination.display()))?;
    Ok(UnpackReport {
        destination: destination.to_path_buf(),
        files: manifest.file_count(),
        directories: manifest.directory_count(),
        data_bytes,
    })
}

/// Read only the segments containing the manifest. Use [`verify_archive`] to
/// check payloads that follow it.
pub fn list_bundle(archive: &Path) -> Result<BundleManifest, ArchiveError> {
    let mut reader = DecodedArchive::open(archive, 1, &NoProgress)?;
    reader.read_with(read_manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_paths() {
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "./a",
            "a\\b",
            "C:/x",
            "a/",
        ] {
            assert!(validate_relative_path(path).is_err(), "{path:?}");
        }
        for path in ["a", "a/b.txt", "dir/sub/file.bin", ".hidden", "a..b"] {
            assert!(validate_relative_path(path).is_ok(), "{path:?}");
        }
    }

    #[test]
    fn manifest_round_trip() {
        let manifest = BundleManifest {
            entries: vec![
                BundleEntry {
                    kind: EntryKind::Directory,
                    path: "docs".into(),
                    size: 0,
                    mode: 0o755,
                    mtime: 100,
                    encoding: None,
                },
                BundleEntry {
                    kind: EntryKind::File,
                    path: "docs/readme.md".into(),
                    size: 42,
                    mode: 0o644,
                    mtime: -5,
                    encoding: None,
                },
            ],
        };
        let bytes = manifest.to_bytes();
        assert_eq!(manifest.stream_size(), bytes.len() as u64 + 42);
        assert_eq!(
            BundleManifest::read_from(&mut bytes.as_slice()).unwrap(),
            manifest
        );
        for cut in 0..bytes.len() {
            assert!(BundleManifest::read_from(&mut &bytes[..cut]).is_err());
        }
    }

    #[test]
    fn exclude_only_the_archive_path_even_for_same_named_hard_links() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("assets.jan");
        fs::write(&archive, b"old contents").unwrap();
        let sub = temp.path().join("snapshots");
        fs::create_dir(&sub).unwrap();
        let link = sub.join("assets.jan");
        if fs::hard_link(&archive, &link).is_err() {
            return; // Some temporary filesystems do not support hard links.
        }
        let scan = scan_directory(temp.path(), Some(&archive)).unwrap();
        assert_eq!(scan.files, [link]);
    }

    #[test]
    fn bundle_source_spans_pieces() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("a.txt"), b"hello").unwrap();
        fs::write(directory.path().join("b.bin"), b"").unwrap();
        fs::write(directory.path().join("c.txt"), b"world!").unwrap();
        let scan = scan_directory(directory.path(), None).unwrap();
        let source = BundleSource::new(&scan);
        let mut all = vec![0u8; source.len() as usize];
        source.read_at(0, &mut all).unwrap();
        assert!(all.ends_with(b"helloworld!"));
        let mut middle = [0u8; 4];
        source.read_at(source.len() - 8, &mut middle).unwrap();
        assert_eq!(&middle, b"lowo");
    }

    #[test]
    fn listing_stops_after_a_multisegment_manifest_but_verification_checks_the_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("input");
        fs::create_dir(&input).unwrap();
        for i in 0..5 {
            fs::write(input.join(format!("level-{i}.txt")), vec![b'a' + i; 120]).unwrap();
        }
        let output = tmp.path().join("project.jan");
        let options = CompressOptions {
            segment_size: 48,
            ..Default::default()
        };
        let report = pack_directory(&input, &output, &options, &NoProgress).unwrap();
        let manifest = list_bundle(&output).unwrap();
        assert!(manifest.to_bytes().len() > options.segment_size);
        assert_eq!(manifest.file_count(), 5);
        let count = report.archive.segments.len();
        let checked = verify_archive(&output, 3, &NoProgress).unwrap();
        assert_eq!(checked.archive.segment_count, count);
        assert_eq!(checked.restored_bytes, 600);
        let mut bytes = fs::read(&output).unwrap();
        // Change just the last stored CRC. All sizes and paths are intact.
        bytes[crate::archive::format::HEADER_LEN
            + count * crate::archive::format::DESCRIPTOR_LEN
            - 1] ^= 1;
        fs::write(&output, bytes).unwrap();
        assert_eq!(list_bundle(&output).unwrap(), manifest);
        for threads in [1, 3] {
            assert!(matches!(verify_archive(&output, threads, &NoProgress),
                 Err(ArchiveError::CrcMismatch { segment }) if segment == count));
            let dest = tmp.path().join("unpacked");
            assert!(unpack_directory(&output, &dest, threads, &NoProgress).is_err());
            assert!(!dest.exists());
        }
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
    }

    #[test]
    fn verification_rejects_bad_encoded_data_even_when_outer_crc_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("bad-media.jan");
        let mut manifest = BundleManifest {
            entries: vec![BundleEntry {
                path: "sprite.png".into(),
                kind: EntryKind::Encoded,
                mode: 0o644,
                mtime: 0,
                size: 5,
                encoding: Some(EntryEncoding {
                    codec: crate::media::ENCODING_JPIX,
                    layout: 4,
                    restore: 1,
                    original_size: 100,
                }),
            }],
        };
        let write = |m: &BundleManifest| {
            let mut stream = m.to_bytes();
            stream.extend_from_slice(b"wrong");
            compress_source(
                &crate::archive::source::MemorySource::new(&stream),
                Path::new(""),
                ContainerMode::DirectoryBundle,
                &output,
                &CompressOptions::default(),
                &NoProgress,
            )
            .unwrap();
        };
        write(&manifest);
        assert!(list_bundle(&output).is_ok());
        let err = verify_archive(&output, 1, &NoProgress).unwrap_err();
        assert!(err.to_string().contains("sprite.png"));
        manifest.entries[0].size += 1;
        write(&manifest);
        assert!(list_bundle(&output).is_err());
        assert!(verify_archive(&output, 1, &NoProgress).is_err());
    }

    #[test]
    fn empty_bundle_is_verifiable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("empty.jan");
        pack_directory(tmp.path(), &path, &CompressOptions::default(), &NoProgress).unwrap();
        let report = verify_archive(&path, 4, &NoProgress).unwrap();
        assert_eq!(
            (report.files, report.directories, report.restored_bytes),
            (0, 0, 0)
        );
        unpack_directory(&path, &tmp.path().join("restored"), 4, &NoProgress).unwrap();
    }

    #[test]
    fn pack_and_unpack_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("src");
        fs::create_dir_all(source.join("nested/deeper")).unwrap();
        fs::create_dir_all(source.join("empty")).unwrap();
        fs::write(source.join("top.txt"), "top level ".repeat(1000)).unwrap();
        fs::write(
            source.join("nested/data.bin"),
            (0..50_000u32).map(|v| (v % 251) as u8).collect::<Vec<_>>(),
        )
        .unwrap();
        fs::write(source.join("nested/deeper/zero.dat"), b"").unwrap();
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::options()
            .write(true)
            .open(source.join("top.txt"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let archive = root.path().join("bundle.jan");
        let options = CompressOptions {
            segment_size: 16 * 1024,
            threads: 2,
            ..CompressOptions::default()
        };
        let report = pack_directory(&source, &archive, &options, &NoProgress).unwrap();
        assert_eq!(report.files, 3);
        assert_eq!(report.directories, 3);

        let listed = list_bundle(&archive).unwrap();
        assert_eq!(listed.entries.len(), 6);

        let restored = root.path().join("restored");
        let unpacked = unpack_directory(&archive, &restored, 2, &NoProgress).unwrap();
        assert_eq!(unpacked.files, 3);
        for relative in ["top.txt", "nested/data.bin", "nested/deeper/zero.dat"] {
            assert_eq!(
                fs::read(source.join(relative)).unwrap(),
                fs::read(restored.join(relative)).unwrap()
            );
        }
        assert!(restored.join("empty").is_dir());
        assert_eq!(
            fs::metadata(restored.join("top.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            modified
        );
        assert!(unpack_directory(&archive, &restored, 1, &NoProgress).is_err());
        let leftovers: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".janus-"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
