//! Open / validate AURILEX header + directory (M2 WP3/WP4).

use std::fs::File;
use std::path::Path;

use memmap2::Mmap;
use thiserror::Error;

use super::header::{
    parse_header, validate_header_identity, FileHeaderV1, HeaderError, HEADER_BYTES,
};
use super::section::{
    parse_directory, validate_layout, SectionEntryV1, SectionError, DIR_ENTRY_BYTES,
};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RejectReason {
    #[error("header: {0}")]
    Header(HeaderError),
    #[error("directory: {0}")]
    Directory(SectionError),
    #[error("identity: {0}")]
    Identity(HeaderError),
    #[error("file truncated: declared {declared}, actual {actual}")]
    Truncated { declared: u64, actual: u64 },
    #[error("section_count mismatch: header {header} vs directory {directory}")]
    SectionCount { header: u32, directory: usize },
}

#[derive(Debug, Error)]
pub enum OpenError {
    #[error(transparent)]
    Reject(#[from] RejectReason),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub struct SegmentView {
    pub mmap: Mmap,
    pub header: FileHeaderV1,
    pub sections: Vec<SectionEntryV1>,
}

impl SegmentView {
    pub fn section(&self, ty: u32) -> Option<&SectionEntryV1> {
        self.sections.iter().find(|s| s.section_type == ty)
    }

    pub fn bytes(&self, e: &SectionEntryV1) -> &[u8] {
        let start = e.offset as usize;
        let end = e.end() as usize;
        &self.mmap[start..end]
    }
}

pub fn open_mapped(path: &Path) -> Result<SegmentView, OpenError> {
    let file = File::open(path)?;
    let mmap = unsafe { Mmap::map(&file)? };
    let view = validate_bytes(&mmap)?;
    Ok(SegmentView {
        mmap,
        header: view.0,
        sections: view.1,
    })
}

/// Validate an in-memory image (also used by bad-sample tests).
pub fn validate_bytes(bytes: &[u8]) -> Result<(FileHeaderV1, Vec<SectionEntryV1>), RejectReason> {
    if bytes.len() < HEADER_BYTES {
        return Err(RejectReason::Header(HeaderError::TooShort(bytes.len())));
    }
    let header = parse_header(bytes).map_err(RejectReason::Header)?;
    validate_header_identity(&header).map_err(RejectReason::Identity)?;

    if (bytes.len() as u64) < header.file_size {
        return Err(RejectReason::Truncated {
            declared: header.file_size,
            actual: bytes.len() as u64,
        });
    }

    let dir_off = header.directory_offset as usize;
    let dir_len = header.section_count as usize * DIR_ENTRY_BYTES;
    if dir_off + dir_len > bytes.len() {
        return Err(RejectReason::Directory(SectionError::OutOfBounds {
            ty: 0,
            end: (dir_off + dir_len) as u64,
            file_size: bytes.len() as u64,
        }));
    }
    let sections = parse_directory(&bytes[dir_off..dir_off + dir_len]).map_err(|e| match e {
        SectionError::Retired { .. } => RejectReason::Directory(e),
        SectionError::Unknown { .. } => RejectReason::Directory(e),
        other => RejectReason::Directory(other),
    })?;

    if sections.len() != header.section_count as usize {
        return Err(RejectReason::SectionCount {
            header: header.section_count,
            directory: sections.len(),
        });
    }

    validate_layout(&sections, header.file_size, HEADER_BYTES as u64)
        .map_err(RejectReason::Directory)?;

    Ok((header, sections))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aurilex::header::{encode_header, FileHeaderV1, HeaderError};
    use crate::aurilex::section::{
        encode_directory, SectionEntryV1, SectionError, SEC_CODE_DICT_L0, SEC_FOOTER,
    };
    use crate::aurilex::writer::{write_segment, FixturePayloads, WriteOptions};
    use tempfile::tempdir;

    fn shell_image() -> Vec<u8> {
        let dir = tempdir().unwrap();
        let out = dir.path().join("t.alx");
        let l0 = vec![1u8; 8];
        let entries = vec![
            SectionEntryV1 {
                section_type: SEC_CODE_DICT_L0,
                section_version: 1,
                encoding: 14,
                offset: 8192,
                length: 8,
                item_count: 2,
                item_stride: 4,
                checksum_index: 0,
            },
            SectionEntryV1 {
                section_type: SEC_FOOTER,
                section_version: 1,
                encoding: 0,
                offset: 12288,
                length: 4096,
                item_count: 1,
                item_stride: 4096,
                checksum_index: 0,
            },
        ];
        let mut payloads = FixturePayloads::default();
        payloads.insert(SEC_CODE_DICT_L0, l0);
        let mut header = FileHeaderV1::default();
        header.record_count = 2;
        header.code_count = 2;
        write_segment(
            &out,
            &encode_directory(&entries),
            &payloads,
            WriteOptions {
                header,
                fill_checksum: false,
                fill_footer: true,
            },
        )
        .unwrap();
        std::fs::read(out).unwrap()
    }

    #[test]
    fn open_ok() {
        let bytes = shell_image();
        let (h, secs) = validate_bytes(&bytes).unwrap();
        assert_eq!(secs.len(), 2);
        assert_eq!(
            h.normalization_id,
            crate::aurilex::constants::NORM_PINYIN_SURFACE_V1
        );
    }

    #[test]
    fn reject_retired() {
        let mut bytes = shell_image();
        // Overwrite first directory entry type with retired 0x0200.
        let dir_off = 4096usize;
        bytes[dir_off..dir_off + 4].copy_from_slice(&0x0200u32.to_le_bytes());
        // Fix header CRC after mutation? Directory change doesn't affect header CRC.
        let err = validate_bytes(&bytes).unwrap_err();
        assert!(matches!(
            err,
            RejectReason::Directory(SectionError::Retired { .. })
        ));
    }

    #[test]
    fn reject_unknown() {
        let mut bytes = shell_image();
        let dir_off = 4096usize;
        bytes[dir_off..dir_off + 4].copy_from_slice(&0xDEADu32.to_le_bytes());
        let err = validate_bytes(&bytes).unwrap_err();
        assert!(matches!(
            err,
            RejectReason::Directory(SectionError::Unknown { .. })
        ));
    }

    #[test]
    fn reject_truncated() {
        let mut bytes = shell_image();
        let header_fs = u64::from_le_bytes(bytes[132..140].try_into().unwrap());
        // Shrink buffer below declared file_size.
        bytes.truncate((header_fs as usize).saturating_sub(100));
        // Header CRC still valid; truncation caught after identity.
        let err = validate_bytes(&bytes).unwrap_err();
        assert!(matches!(err, RejectReason::Truncated { .. }));
    }

    #[test]
    fn reject_misaligned() {
        let mut bytes = shell_image();
        // Move L0 to an unaligned offset inside its page while keeping length.
        let dir_off = 4096usize;
        // entry 0 offset field at +8
        let new_off = 8193u64;
        bytes[dir_off + 8..dir_off + 16].copy_from_slice(&new_off.to_le_bytes());
        let err = validate_bytes(&bytes).unwrap_err();
        assert!(matches!(
            err,
            RejectReason::Directory(SectionError::Misaligned { .. })
        ));
    }

    #[test]
    fn reject_bad_codec() {
        let mut h = FileHeaderV1::default();
        h.codec_uuid = [0; 16];
        h.section_count = 0;
        h.file_size = HEADER_BYTES as u64;
        h.directory_offset = HEADER_BYTES as u64;
        let mut bytes = encode_header(&h).to_vec();
        bytes.resize(HEADER_BYTES, 0);
        // empty directory at end — section_count 0
        let err = validate_bytes(&bytes).unwrap_err();
        assert!(matches!(
            err,
            RejectReason::Identity(HeaderError::BadCodecUuid)
        ));
    }

    #[test]
    fn mapped_open_is_page_size_agnostic_for_16k_and_64k_hosts() {
        // LoongArch64 / Android 15+ / Apple Silicon use 16 KiB pages and some ARM64
        // Xinchuang kernels use 64 KiB pages. AURILEX files are mapped from offset 0
        // and validated purely by internal 64-byte/4096-byte section alignment without
        // assuming host PAGE_SIZE == 4096.
        let bytes = shell_image();
        assert!(
            bytes.len() % 65536 != 0,
            "fixture size ({}) should not be a 64 KiB page multiple",
            bytes.len()
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("non-page-multiple.alx");
        std::fs::write(&path, &bytes).unwrap();
        let seg =
            open_mapped(&path).expect("open_mapped must succeed regardless of host page size");
        assert_eq!(seg.mmap.len(), bytes.len());
        assert_eq!(seg.sections.len(), 2);
    }
}
