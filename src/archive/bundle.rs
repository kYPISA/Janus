use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::archive::container::{
    archive_mode, compress_source, decompress_to_writer, CompressOptions, CompressReport,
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

    /// Size of the file after extraction.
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

    /// Total size of all files after extraction.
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
            let metadata = fs::symlink_metadata(&path)
                .context(|| format!("cannot stat {}", path.display()))?;
            let excluded = exclude
                .is_some_and(|excluded| same_file::is_same_file(&path, excluded).unwrap_or(false));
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

/// Packs the directory `root` into a single `.jan` container (mode `0x03`).
pub fn pack_directory(
    root: &Path,
    output: &Path,
    options: &CompressOptions,
    observer: &dyn ProgressObserver,
) -> Result<PackReport, ArchiveError> {
    let scan = scan_directory(root, Some(output))?;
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

fn apply_metadata(path: &Path, entry: &BundleEntry) -> Result<(), ArchiveError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if entry.kind == EntryKind::Directory {
            (entry.mode & 0o777) | 0o700
        } else {
            entry.mode & 0o777
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .context(|| format!("cannot set permissions on {}", path.display()))?;
    }
    let time = if entry.mtime >= 0 {
        UNIX_EPOCH + Duration::from_secs(entry.mtime as u64)
    } else {
        SystemTime::UNIX_EPOCH
    };
    if entry.is_file() || cfg!(unix) {
        if let Ok(file) = File::options().read(true).open(path) {
            let _ignored = file.set_modified(time);
        }
    }
    Ok(())
}

fn extract_stream(
    reader: &mut impl Read,
    root: &Path,
) -> Result<(BundleManifest, u64), ArchiveError> {
    let manifest = BundleManifest::read_from(reader)?;
    for entry in &manifest.entries {
        let path = local_path(root, &entry.path);
        if !Path::new(&entry.path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(ArchiveError::UnsafeBundlePath(entry.path.clone()));
        }
        match entry.kind {
            EntryKind::Directory => {
                fs::create_dir_all(&path)
                    .context(|| format!("cannot create {}", path.display()))?;
            }
            EntryKind::Encoded => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .context(|| format!("cannot create {}", parent.display()))?;
                }
                let encoding = entry.encoding.ok_or_else(|| {
                    ArchiveError::CorruptBundle(format!("{} has no encoding", entry.path))
                })?;
                let size = usize::try_from(entry.size)
                    .map_err(|_| ArchiveError::CorruptBundle("encoded entry too large".into()))?;
                let mut data = Vec::new();
                data.try_reserve_exact(size)
                    .map_err(|_| ArchiveError::CorruptBundle("encoded entry too large".into()))?;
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
                let restored =
                    crate::media::restore_bundle_entry(&encoding, &data).map_err(|error| {
                        ArchiveError::CorruptBundle(format!("{}: {error}", entry.path))
                    })?;
                drop(data);
                let mut file = File::options()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .context(|| format!("cannot create {}", path.display()))?;
                file.write_all(&restored)
                    .context(|| format!("cannot write {}", path.display()))?;
                drop(file);
                apply_metadata(&path, entry)?;
            }
            EntryKind::File => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .context(|| format!("cannot create {}", parent.display()))?;
                }
                let file = File::options()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .context(|| format!("cannot create {}", path.display()))?;
                let mut writer = BufWriter::with_capacity(1 << 20, file);
                let copied = std::io::copy(&mut reader.take(entry.size), &mut writer)
                    .context(|| format!("cannot write {}", path.display()))?;
                if copied != entry.size {
                    return Err(ArchiveError::CorruptBundle(format!(
                        "data for {} is truncated",
                        entry.path
                    )));
                }
                writer
                    .flush()
                    .context(|| format!("cannot write {}", path.display()))?;
                apply_metadata(&path, entry)?;
            }
        }
    }
    let mut trailing = [0u8; 1];
    if reader
        .read(&mut trailing)
        .context(|| "cannot read bundle".to_string())?
        != 0
    {
        return Err(ArchiveError::CorruptBundle(
            "trailing data after the last entry".into(),
        ));
    }
    for entry in manifest
        .entries
        .iter()
        .rev()
        .filter(|entry| entry.kind == EntryKind::Directory)
    {
        apply_metadata(&local_path(root, &entry.path), entry)?;
    }
    let size = manifest.restored_size();
    Ok((manifest, size))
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
    if archive_mode(archive)? != ContainerMode::DirectoryBundle {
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
    let stream_path = staging.path().join("stream.bin");
    let tree = staging.path().join("tree");
    fs::create_dir(&tree).context(|| format!("cannot create {}", tree.display()))?;

    {
        let file = File::create(&stream_path)
            .context(|| format!("cannot create {}", stream_path.display()))?;
        let mut writer = BufWriter::with_capacity(1 << 20, file);
        decompress_to_writer(archive, &mut writer, threads, observer)?;
    }
    let file =
        File::open(&stream_path).context(|| format!("cannot open {}", stream_path.display()))?;
    let (manifest, data_bytes) =
        extract_stream(&mut BufReader::with_capacity(1 << 20, file), &tree)?;
    fs::remove_file(&stream_path).context(|| format!("cannot remove {}", stream_path.display()))?;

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

/// Lists the entries of a directory bundle without extracting files.
pub fn list_bundle(archive: &Path) -> Result<BundleManifest, ArchiveError> {
    if archive_mode(archive)? != ContainerMode::DirectoryBundle {
        return Err(ArchiveError::WrongContainerKind {
            expected: "directory-bundle",
            found: "single-file",
        });
    }
    let directory =
        tempfile::tempdir().context(|| "cannot create temporary directory".to_string())?;
    let stream_path = directory.path().join("stream.bin");
    {
        let file = File::create(&stream_path)
            .context(|| format!("cannot create {}", stream_path.display()))?;
        let mut writer = BufWriter::new(file);
        decompress_to_writer(
            archive,
            &mut writer,
            0,
            &crate::archive::container::NoProgress,
        )?;
    }
    let file =
        File::open(&stream_path).context(|| format!("cannot open {}", stream_path.display()))?;
    BundleManifest::read_from(&mut BufReader::new(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::container::NoProgress;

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
        assert_eq!(
            BundleManifest::read_from(&mut bytes.as_slice()).unwrap(),
            manifest
        );
        for cut in 0..bytes.len() {
            assert!(BundleManifest::read_from(&mut &bytes[..cut]).is_err());
        }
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
        assert!(unpack_directory(&archive, &restored, 1, &NoProgress).is_err());
        let leftovers: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".janus-"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
