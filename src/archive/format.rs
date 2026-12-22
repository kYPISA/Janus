use std::fmt;

use crate::archive::ArchiveError;

pub const MAGIC: u32 = 0x5355_4E41;
pub const VERSION_V2: u8 = 0x02;
pub const VERSION_V3: u8 = 0x03;
pub const CURRENT_VERSION: u8 = VERSION_V3;

pub const MAX_SEGMENT_SIZE: usize = 16 * 1024 * 1024;
pub const MAX_NOTATION_SIZE: usize = 64 * 1024 * 1024;
pub const MAX_RAW_SIZE: usize = 128 * 1024 * 1024;
pub const MAX_OUTPUT_SIZE: u64 = 8 * 1024 * 1024 * 1024;
pub const DEFAULT_SEGMENT_SIZE: usize = 8 * 1024 * 1024;

pub const HEADER_LEN: usize = 8;
pub const DESCRIPTOR_LEN: usize = 14;
pub const LEGACY_DESCRIPTOR_LEN: usize = 30;
pub const LEGACY_TOTAL_SIZE_LEN: usize = 8;

/// Container payload kind stored in the header `container_mode` byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ContainerMode {
    /// A single file (mode `0x02`, the only mode written by Janus 0.2).
    SingleFile,
    /// A directory bundle (mode `0x03`, introduced in Janus 0.3).
    DirectoryBundle,
}

impl ContainerMode {
    pub fn to_byte(self) -> u8 {
        match self {
            ContainerMode::SingleFile => 0x02,
            ContainerMode::DirectoryBundle => 0x03,
        }
    }

    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            0x02 => Some(ContainerMode::SingleFile),
            0x03 => Some(ContainerMode::DirectoryBundle),
            _ => None,
        }
    }
}

/// Backend codec used for a segment payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Algorithm {
    Store,
    /// Wire identifier 1 stores a Brotli stream. Its quality is not in the header.
    #[serde(rename = "brotli", alias = "brotli-l11")]
    BrotliL11,
    LzmaUltra,
}

impl Algorithm {
    pub fn id(self) -> u8 {
        match self {
            Algorithm::Store => 0,
            Algorithm::BrotliL11 => 1,
            Algorithm::LzmaUltra => 2,
        }
    }

    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Algorithm::Store),
            1 => Some(Algorithm::BrotliL11),
            2 => Some(Algorithm::LzmaUltra),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Algorithm::Store => "store",
            Algorithm::BrotliL11 => "brotli",
            Algorithm::LzmaUltra => "lzma-ultra",
        }
    }
}

impl fmt::Display for Algorithm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Reversible transform applied to a segment before the backend codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Prefilter {
    None,
    Rle,
    Delta,
    Notation,
}

impl Prefilter {
    pub fn id(self) -> u8 {
        match self {
            Prefilter::None => 0,
            Prefilter::Rle => 1,
            Prefilter::Delta => 2,
            Prefilter::Notation => 3,
        }
    }

    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Prefilter::None),
            1 => Some(Prefilter::Rle),
            2 => Some(Prefilter::Delta),
            3 => Some(Prefilter::Notation),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Prefilter::None => "none",
            Prefilter::Rle => "rle",
            Prefilter::Delta => "delta",
            Prefilter::Notation => "notation",
        }
    }
}

impl fmt::Display for Prefilter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Fixed 8-byte container header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerHeader {
    pub version: u8,
    pub mode_byte: u8,
    pub segment_count: u16,
}

impl ContainerHeader {
    pub fn new(mode: ContainerMode, segment_count: u16) -> Self {
        Self {
            version: CURRENT_VERSION,
            mode_byte: mode.to_byte(),
            segment_count,
        }
    }

    pub fn to_bytes(self) -> [u8; HEADER_LEN] {
        let mut bytes = [0u8; HEADER_LEN];
        bytes[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[4] = self.version;
        bytes[5] = self.mode_byte;
        bytes[6..8].copy_from_slice(&self.segment_count.to_le_bytes());
        bytes
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, ArchiveError> {
        if bytes.len() < HEADER_LEN {
            return Err(ArchiveError::Truncated("container header"));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != MAGIC {
            return Err(ArchiveError::InvalidSignature);
        }
        Ok(Self {
            version: bytes[4],
            mode_byte: bytes[5],
            segment_count: u16::from_le_bytes([bytes[6], bytes[7]]),
        })
    }

    pub fn mode(self) -> Option<ContainerMode> {
        ContainerMode::from_byte(self.mode_byte)
    }
}

/// One 14-byte segment table entry (container v3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SegmentDescriptor {
    pub algorithm_id: u8,
    pub prefilter_id: u8,
    pub compressed_size: u32,
    pub original_size: u32,
    pub crc32: u32,
}

impl SegmentDescriptor {
    pub fn to_bytes(self) -> [u8; DESCRIPTOR_LEN] {
        let mut bytes = [0u8; DESCRIPTOR_LEN];
        bytes[0] = self.algorithm_id;
        bytes[1] = self.prefilter_id;
        bytes[2..6].copy_from_slice(&self.compressed_size.to_le_bytes());
        bytes[6..10].copy_from_slice(&self.original_size.to_le_bytes());
        bytes[10..14].copy_from_slice(&self.crc32.to_le_bytes());
        bytes
    }

    pub fn parse(bytes: &[u8]) -> Self {
        Self {
            algorithm_id: bytes[0],
            prefilter_id: bytes[1],
            compressed_size: read_u32(&bytes[2..6]),
            original_size: read_u32(&bytes[6..10]),
            crc32: read_u32(&bytes[10..14]),
        }
    }

    pub fn parse_legacy(bytes: &[u8]) -> Result<Self, ArchiveError> {
        let compressed_size = read_u64(&bytes[10..18]);
        let original_size = read_u64(&bytes[18..26]);
        let compressed_size =
            u32::try_from(compressed_size).map_err(|_| ArchiveError::SegmentTooLarge)?;
        let original_size =
            u32::try_from(original_size).map_err(|_| ArchiveError::SegmentTooLarge)?;
        Ok(Self {
            algorithm_id: bytes[8],
            prefilter_id: bytes[9],
            compressed_size,
            original_size,
            crc32: read_u32(&bytes[26..30]),
        })
    }

    pub fn algorithm(self) -> Option<Algorithm> {
        Algorithm::from_id(self.algorithm_id)
    }

    pub fn prefilter(self) -> Option<Prefilter> {
        Prefilter::from_id(self.prefilter_id)
    }
}

fn read_u32(bytes: &[u8]) -> u32 {
    let mut buffer = [0u8; 4];
    buffer.copy_from_slice(&bytes[..4]);
    u32::from_le_bytes(buffer)
}

fn read_u64(bytes: &[u8]) -> u64 {
    let mut buffer = [0u8; 8];
    buffer.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(buffer)
}

/// Standard CRC-32 (IEEE 802.3), identical to the checksum used by Janus 0.2.
pub fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trips_through_bytes() {
        let header = ContainerHeader::new(ContainerMode::SingleFile, 7);
        let parsed = ContainerHeader::parse(&header.to_bytes()).unwrap();
        assert_eq!(parsed, header);
        assert_eq!(&header.to_bytes()[0..4], b"ANUS");
    }

    #[test]
    fn descriptor_layout_matches_packed_c_struct() {
        let descriptor = SegmentDescriptor {
            algorithm_id: 1,
            prefilter_id: 3,
            compressed_size: 0x0102_0304,
            original_size: 0x0A0B_0C0D,
            crc32: 0xDEAD_BEEF,
        };
        let bytes = descriptor.to_bytes();
        assert_eq!(
            bytes,
            [1, 3, 4, 3, 2, 1, 0x0D, 0x0C, 0x0B, 0x0A, 0xEF, 0xBE, 0xAD, 0xDE]
        );
        assert_eq!(SegmentDescriptor::parse(&bytes), descriptor);
    }

    #[test]
    fn rejects_wrong_magic() {
        assert!(matches!(
            ContainerHeader::parse(b"NOPE\x03\x02\x01\x00"),
            Err(ArchiveError::InvalidSignature)
        ));
    }

    #[test]
    fn crc_matches_reference_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn ids_round_trip() {
        for algorithm in [Algorithm::Store, Algorithm::BrotliL11, Algorithm::LzmaUltra] {
            assert_eq!(Algorithm::from_id(algorithm.id()), Some(algorithm));
        }
        for prefilter in [
            Prefilter::None,
            Prefilter::Rle,
            Prefilter::Delta,
            Prefilter::Notation,
        ] {
            assert_eq!(Prefilter::from_id(prefilter.id()), Some(prefilter));
        }
        assert_eq!(Algorithm::from_id(3), None);
        assert_eq!(Prefilter::from_id(4), None);
    }
}
