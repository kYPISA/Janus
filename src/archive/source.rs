use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

use crate::archive::error::IoContext;
use crate::archive::fsio::open_input;
use crate::archive::ArchiveError;

/// Random-access byte source that the compressor splits into segments.
pub trait SegmentSource: Send + Sync {
    /// Total number of bytes.
    fn len(&self) -> u64;

    /// Returns true when the source is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `buffer` with bytes starting at `offset`.
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), ArchiveError>;
}

/// A regular file on disk.
pub struct FileSource {
    file: Mutex<File>,
    length: u64,
    label: String,
}

impl FileSource {
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let file = open_input(path)?;
        let length = file
            .metadata()
            .context(|| format!("cannot stat {}", path.display()))?
            .len();
        Ok(Self {
            file: Mutex::new(file),
            length,
            label: path.display().to_string(),
        })
    }
}

impl SegmentSource for FileSource {
    fn len(&self) -> u64 {
        self.length
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), ArchiveError> {
        let mut file = self
            .file
            .lock()
            .map_err(|_| ArchiveError::InvalidArgument("input file lock poisoned".into()))?;
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(buffer))
            .context(|| format!("cannot read {}", self.label))
    }
}

/// An in-memory buffer.
pub struct MemorySource<'data> {
    data: &'data [u8],
}

impl<'data> MemorySource<'data> {
    pub fn new(data: &'data [u8]) -> Self {
        Self { data }
    }
}

impl SegmentSource for MemorySource<'_> {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), ArchiveError> {
        let start =
            usize::try_from(offset).map_err(|_| ArchiveError::Truncated("memory source"))?;
        let end = start + buffer.len();
        let slice = self
            .data
            .get(start..end)
            .ok_or(ArchiveError::Truncated("memory source"))?;
        buffer.copy_from_slice(slice);
        Ok(())
    }
}
