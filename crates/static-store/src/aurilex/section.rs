//! Section Directory + type registry (ADR-0014 / encoding registry).

use std::collections::BTreeMap;

use thiserror::Error;

pub const DIR_ENTRY_BYTES: usize = 40;
pub const PAGE_ALIGN: usize = 4096;

pub const SEC_SHORT_PREFIX_SLOT: u32 = 0x0110;
pub const SEC_SHORT_PREFIX_ROW_OFF: u32 = 0x0111;
pub const SEC_SHORT_PREFIX_ROWS: u32 = 0x0112;
pub const SEC_CODE_DICT_L0: u32 = 0x0310;
pub const SEC_CODE_DICT: u32 = 0x0311;
pub const SEC_WAVELET_META: u32 = 0x0400;
pub const SEC_WAVELET_BITS: u32 = 0x0401;
pub const SEC_RANK_TO_LEX: u32 = 0x0402;
pub const SEC_CHAR_LEX: u32 = 0x0420;
pub const SEC_CHAR_WM_META: u32 = 0x0421;
pub const SEC_CHAR_WM_BITS: u32 = 0x0422;
pub const SEC_CHAR_RANK_TO_POS: u32 = 0x0423;
pub const SEC_RECORD_TABLE: u32 = 0x0500;
pub const SEC_TEXT_POOL: u32 = 0x0501;
pub const SEC_READING_POOL: u32 = 0x0502;
pub const SEC_INITIALS: u32 = 0x0600;
pub const SEC_BLOCK_CHECKSUM: u32 = 0x0700;
pub const SEC_FOOTER: u32 = 0x0F00;

/// Section payload encodings (`SectionEntryV1::encoding`).
pub mod encoding {
    pub const NONE: u16 = 0;
    pub const U16_LE: u16 = 1;
    pub const U32_LE: u16 = 2;
    pub const U64_LE: u16 = 3;
    /// `group_id u32, text_offset u32, text_length u16, flags u16, frequency_q u32`.
    pub const RECORD_ROW_V1: u16 = 5;
    pub const UTF8_POOL: u16 = 6;
    pub const WM_SEPARATED: u16 = 7;
    pub const WM_INTERLEAVED: u16 = 8;
    pub const CRC32C_BLOCKS: u16 = 9;
    pub const U8: u16 = 11;
    pub const SHORT_ROW_INLINE_V1: u16 = 12;
    pub const FC_DICT_V2: u16 = 13;
    pub const LB_TABLE_V1: u16 = 14;
    /// Per reading: `unit_len u8, alt_len u16, units[unit_len], alt[alt_len]`.
    pub const READING_POOL_V1: u16 = 15;
    /// `AURIINIT` v2: sorted initials keys → Top-N lex ordinals.
    pub const INITIALS_V2: u16 = 16;
    /// `reading_offset u32 (u32::MAX = none), text_offset u32, text_length u16, flags u16,
    /// frequency_q u32`.
    pub const RECORD_ROW_V2: u16 = 17;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionEntryV1 {
    pub section_type: u32,
    pub section_version: u16,
    pub encoding: u16,
    pub offset: u64,
    pub length: u64,
    pub item_count: u64,
    pub item_stride: u32,
    pub checksum_index: u32,
}

impl SectionEntryV1 {
    pub fn end(&self) -> u64 {
        self.offset + self.length
    }

    pub fn encode(&self) -> [u8; DIR_ENTRY_BYTES] {
        let mut b = [0u8; DIR_ENTRY_BYTES];
        b[0..4].copy_from_slice(&self.section_type.to_le_bytes());
        b[4..6].copy_from_slice(&self.section_version.to_le_bytes());
        b[6..8].copy_from_slice(&self.encoding.to_le_bytes());
        b[8..16].copy_from_slice(&self.offset.to_le_bytes());
        b[16..24].copy_from_slice(&self.length.to_le_bytes());
        b[24..32].copy_from_slice(&self.item_count.to_le_bytes());
        b[32..36].copy_from_slice(&self.item_stride.to_le_bytes());
        b[36..40].copy_from_slice(&self.checksum_index.to_le_bytes());
        b
    }

    pub fn decode(c: &[u8; DIR_ENTRY_BYTES]) -> Self {
        Self {
            section_type: u32::from_le_bytes(c[0..4].try_into().unwrap()),
            section_version: u16::from_le_bytes(c[4..6].try_into().unwrap()),
            encoding: u16::from_le_bytes(c[6..8].try_into().unwrap()),
            offset: u64::from_le_bytes(c[8..16].try_into().unwrap()),
            length: u64::from_le_bytes(c[16..24].try_into().unwrap()),
            item_count: u64::from_le_bytes(c[24..32].try_into().unwrap()),
            item_stride: u32::from_le_bytes(c[32..36].try_into().unwrap()),
            checksum_index: u32::from_le_bytes(c[36..40].try_into().unwrap()),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SectionError {
    #[error("directory length {0} is not a multiple of {DIR_ENTRY_BYTES}")]
    BadDirectoryLength(usize),
    #[error("entry {index}: retired section type 0x{ty:04x} ({name})")]
    Retired {
        index: usize,
        ty: u32,
        name: &'static str,
    },
    #[error("entry {index}: unknown section type 0x{ty:04x}")]
    Unknown { index: usize, ty: u32 },
    #[error("duplicate section type 0x{0:04x}")]
    Duplicate(u32),
    #[error("section 0x{ty:04x} misaligned at offset {offset}")]
    Misaligned { ty: u32, offset: u64 },
    #[error("section 0x{ty:04x} out of bounds: end {end} > file_size {file_size}")]
    OutOfBounds { ty: u32, end: u64, file_size: u64 },
}

pub fn retired_section_types() -> &'static [(u32, &'static str)] {
    &[
        (0x0100, "SHORT_PREFIX_INDEX"),
        (0x0101, "SHORT_PREFIX_LOOKUP"),
        (0x0102, "SHORT_PREFIX_ROWS_R1"),
        (0x0200, "PREFIX_RADIX"),
        (0x0300, "CODE_LABELS"),
        (0x0301, "CODE_OFFSETS"),
    ]
}

pub fn known_section_types() -> BTreeMap<u32, &'static str> {
    BTreeMap::from([
        (SEC_SHORT_PREFIX_SLOT, "SHORT_PREFIX_SLOT"),
        (SEC_SHORT_PREFIX_ROW_OFF, "SHORT_PREFIX_ROW_OFF"),
        (SEC_SHORT_PREFIX_ROWS, "SHORT_PREFIX_ROWS"),
        (SEC_CODE_DICT_L0, "CODE_DICT_L0"),
        (SEC_CODE_DICT, "CODE_DICT"),
        (SEC_WAVELET_META, "WAVELET_META"),
        (SEC_WAVELET_BITS, "WAVELET_BITS"),
        (SEC_RANK_TO_LEX, "RANK_TO_LEX"),
        (SEC_CHAR_LEX, "CHAR_LEX"),
        (SEC_CHAR_WM_META, "CHAR_WM_META"),
        (SEC_CHAR_WM_BITS, "CHAR_WM_BITS"),
        (SEC_CHAR_RANK_TO_POS, "CHAR_RANK_TO_POS"),
        (SEC_RECORD_TABLE, "RECORD_TABLE"),
        (SEC_TEXT_POOL, "TEXT_POOL"),
        (SEC_READING_POOL, "READING_POOL"),
        (SEC_INITIALS, "INITIALS"),
        (SEC_BLOCK_CHECKSUM, "BLOCK_CHECKSUM"),
        (SEC_FOOTER, "FOOTER"),
    ])
}

pub fn encode_directory(entries: &[SectionEntryV1]) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len() * DIR_ENTRY_BYTES);
    for e in entries {
        out.extend_from_slice(&e.encode());
    }
    out
}

pub fn parse_directory(bytes: &[u8]) -> Result<Vec<SectionEntryV1>, SectionError> {
    if !bytes.len().is_multiple_of(DIR_ENTRY_BYTES) {
        return Err(SectionError::BadDirectoryLength(bytes.len()));
    }
    let known = known_section_types();
    let retired = retired_section_types();
    let mut out = Vec::new();
    let mut seen = BTreeMap::new();
    for (i, chunk) in bytes.chunks_exact(DIR_ENTRY_BYTES).enumerate() {
        let mut arr = [0u8; DIR_ENTRY_BYTES];
        arr.copy_from_slice(chunk);
        let e = SectionEntryV1::decode(&arr);
        if let Some((_, name)) = retired.iter().find(|(t, _)| *t == e.section_type) {
            return Err(SectionError::Retired {
                index: i,
                ty: e.section_type,
                name,
            });
        }
        if !known.contains_key(&e.section_type) {
            return Err(SectionError::Unknown {
                index: i,
                ty: e.section_type,
            });
        }
        if seen.insert(e.section_type, ()).is_some() {
            return Err(SectionError::Duplicate(e.section_type));
        }
        out.push(e);
    }
    Ok(out)
}

/// Validate offsets against file size. Packed sections (offset == previous end) may be unaligned.
pub fn validate_layout(
    entries: &[SectionEntryV1],
    file_size: u64,
    header_bytes: u64,
) -> Result<(), SectionError> {
    let mut prev_end = header_bytes;
    for (i, e) in entries.iter().enumerate() {
        let packed = i > 0 && e.offset == entries[i - 1].end();
        if !packed && e.offset % PAGE_ALIGN as u64 != 0 {
            return Err(SectionError::Misaligned {
                ty: e.section_type,
                offset: e.offset,
            });
        }
        if e.offset < prev_end {
            return Err(SectionError::Misaligned {
                ty: e.section_type,
                offset: e.offset,
            });
        }
        if e.end() > file_size {
            return Err(SectionError::OutOfBounds {
                ty: e.section_type,
                end: e.end(),
                file_size,
            });
        }
        prev_end = e.end();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_roundtrip() {
        let e = SectionEntryV1 {
            section_type: SEC_CODE_DICT_L0,
            section_version: 1,
            encoding: 14,
            offset: 8192,
            length: 2812,
            item_count: 703,
            item_stride: 4,
            checksum_index: 0,
        };
        let bytes = encode_directory(&[e]);
        let parsed = parse_directory(&bytes).unwrap();
        assert_eq!(parsed, vec![e]);
    }

    #[test]
    fn retired_rejected() {
        let e = SectionEntryV1 {
            section_type: 0x0200,
            section_version: 1,
            encoding: 0,
            offset: 8192,
            length: 0,
            item_count: 0,
            item_stride: 0,
            checksum_index: 0,
        };
        let err = parse_directory(&encode_directory(&[e])).unwrap_err();
        assert!(matches!(err, SectionError::Retired { .. }));
    }

    #[test]
    fn unknown_rejected() {
        let e = SectionEntryV1 {
            section_type: 0xDEAD,
            section_version: 1,
            encoding: 0,
            offset: 8192,
            length: 0,
            item_count: 0,
            item_stride: 0,
            checksum_index: 0,
        };
        let err = parse_directory(&encode_directory(&[e])).unwrap_err();
        assert!(matches!(err, SectionError::Unknown { .. }));
    }

    #[test]
    fn out_of_bounds_rejected() {
        let e = SectionEntryV1 {
            section_type: SEC_CODE_DICT_L0,
            section_version: 1,
            encoding: 14,
            offset: 8192,
            length: 1000,
            item_count: 1,
            item_stride: 0,
            checksum_index: 0,
        };
        let err = validate_layout(&[e], 8500, 256).unwrap_err();
        assert!(matches!(err, SectionError::OutOfBounds { .. }));
    }
}
