//! FileHeaderV1 — 256 B little-endian (M2 §5).

use super::crc32c::crc32c;
use auri_protocol::CodeSpace;
use thiserror::Error;

pub const HEADER_BYTES: usize = 256;
/// Bytes covered by `header_crc32c` (excludes CRC field and reserved).
pub const HEADER_CRC_RANGE: usize = 224;

pub mod constants {
    //! Identity / feature constants from M2 §5.1 / §6.

    pub const MAGIC: &[u8; 8] = b"AURILEX1";
    pub const FORMAT_MAJOR: u16 = 1;
    pub const FORMAT_MINOR: u16 = 3;
    pub const ENDIAN_TAG: u32 = 0x0102_0304;

    /// FNV-1a-32(`pinyin_surface_v1`) — must match protocol string id.
    pub const NORM_PINYIN_SURFACE_V1: u32 = 0xF357_2F90;
    /// FNV-1a-32(`table_surface_v1`) — precomputed because `fnv1a32` is not const.
    pub const NORM_TABLE_SURFACE_V1: u32 = 0x7D1A_CC5D;
    pub const CODEC_SCHEMA_V1: u32 = 1;
    pub const ORDER_STATIC_FREQ_V1: u32 = 1;
    pub const CMP_FREQ_Q_THEN_LEX_V1: u32 = 1;
    /// Lexicon profile rank order: `frequency_q DESC, code_len ASC, char_count ASC,
    /// text ASC, code ASC` (`auri_protocol::lexical::rank::cmp_rank_fields`).
    pub const CMP_FREQ_LEN_CHARS_TEXT_CODE_V1: u32 = 2;

    /// `a411e001-0001-4000-8000-000000000001` as 16 raw bytes (RFC 4122 layout).
    pub const CODEC_UUID_FULL_PINYIN_V1: [u8; 16] = [
        0xa4, 0x11, 0xe0, 0x01, 0x00, 0x01, 0x40, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01,
    ];

    /// `a411e001-0001-4000-8000-000000000002` (table codec, Wubi 86).
    pub const CODEC_UUID_WUBI86_V1: [u8; 16] = [
        0xa4, 0x11, 0xe0, 0x01, 0x00, 0x01, 0x40, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x02,
    ];
    /// `a411e001-0001-4000-8000-000000000003` (table codec, Wubi 98).
    pub const CODEC_UUID_WUBI98_V1: [u8; 16] = [
        0xa4, 0x11, 0xe0, 0x01, 0x00, 0x01, 0x40, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x03,
    ];

    pub const FEAT_HAS_SHORT_PREFIX_C: u64 = 1 << 0;
    pub const FEAT_HAS_CODE_DICT: u64 = 1 << 1;
    pub const FEAT_HAS_WAVELET_SEPARATED: u64 = 1 << 2;
    pub const FEAT_HAS_WAVELET_INTERLEAVED: u64 = 1 << 3;
    pub const FEAT_HAS_BLOCK_CHECKSUM: u64 = 1 << 4;
    pub const FEAT_CODE_DICT_IN_RANK_HOT_PREFETCH: u64 = 1 << 5;
    pub const FEAT_HAS_READINGS: u64 = 1 << 6;
    pub const FEAT_HAS_CHAR_INDEX: u64 = 1 << 7;
    pub const FEAT_HAS_INITIALS: u64 = 1 << 8;

    /// Runtime lexicon profile: M2 sections plus readings, single-char and initials indexes.
    pub const FEATURE_FLAGS_LEXICON_V1: u64 =
        FEATURE_FLAGS_M2_DEFAULT | FEAT_HAS_READINGS | FEAT_HAS_CHAR_INDEX | FEAT_HAS_INITIALS;

    /// Default M2 feature_flags (CODE_DICT not in RankHot prefetch).
    pub const FEATURE_FLAGS_M2_DEFAULT: u64 = FEAT_HAS_SHORT_PREFIX_C
        | FEAT_HAS_CODE_DICT
        | FEAT_HAS_WAVELET_SEPARATED
        | FEAT_HAS_BLOCK_CHECKSUM;

    pub fn fnv1a32(bytes: &[u8]) -> u32 {
        let mut h = 0x811c_9dc5u32;
        for &b in bytes {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
        h
    }
}

use constants::*;

/// Segment identity (normalization id, codec uuid) for a code space.
pub const fn identity_for(space: CodeSpace) -> (u32, [u8; 16]) {
    match space {
        CodeSpace::Pinyin => (NORM_PINYIN_SURFACE_V1, CODEC_UUID_FULL_PINYIN_V1),
        CodeSpace::Wubi86 => (NORM_TABLE_SURFACE_V1, CODEC_UUID_WUBI86_V1),
        CodeSpace::Wubi98 => (NORM_TABLE_SURFACE_V1, CODEC_UUID_WUBI98_V1),
    }
}

/// Reverse identity lookup. `None` means this pair is not a known code space.
pub fn code_space_of(normalization_id: u32, codec_uuid: [u8; 16]) -> Option<CodeSpace> {
    if normalization_id == NORM_PINYIN_SURFACE_V1
        && codec_uuid == CODEC_UUID_FULL_PINYIN_V1
    {
        return Some(CodeSpace::Pinyin);
    }
    if normalization_id == NORM_TABLE_SURFACE_V1 && codec_uuid == CODEC_UUID_WUBI86_V1 {
        return Some(CodeSpace::Wubi86);
    }
    if normalization_id == NORM_TABLE_SURFACE_V1 && codec_uuid == CODEC_UUID_WUBI98_V1 {
        return Some(CodeSpace::Wubi98);
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeaderV1 {
    pub format_major: u16,
    pub format_minor: u16,
    pub feature_flags: u64,
    pub segment_uuid: [u8; 16],
    pub dataset_uuid: [u8; 16],
    pub codec_uuid: [u8; 16],
    pub codec_schema: u32,
    pub order_policy_id: u32,
    pub comparator_id: u32,
    pub generation: u64,
    pub record_count: u64,
    pub code_count: u64,
    pub path_count: u64,
    pub section_count: u32,
    pub directory_offset: u64,
    pub file_size: u64,
    pub text_offset_width: u8,
    pub rank_width: u8,
    pub ordinal_width: u8,
    pub alignment_log2: u8,
    pub unicode_version: u32,
    pub normalization_id: u32,
    pub build_timestamp: u64,
    pub lexical_digest: [u8; 32],
    pub rank_digest: [u8; 32],
}

impl Default for FileHeaderV1 {
    fn default() -> Self {
        Self {
            format_major: FORMAT_MAJOR,
            format_minor: FORMAT_MINOR,
            feature_flags: FEATURE_FLAGS_M2_DEFAULT,
            segment_uuid: [0; 16],
            dataset_uuid: [0; 16],
            codec_uuid: CODEC_UUID_FULL_PINYIN_V1,
            codec_schema: CODEC_SCHEMA_V1,
            order_policy_id: ORDER_STATIC_FREQ_V1,
            comparator_id: CMP_FREQ_Q_THEN_LEX_V1,
            generation: 0,
            record_count: 0,
            code_count: 0,
            path_count: 0,
            section_count: 0,
            directory_offset: 4096,
            file_size: 0,
            text_offset_width: 4,
            rank_width: 4,
            ordinal_width: 4,
            alignment_log2: 12,
            unicode_version: 0,
            normalization_id: NORM_PINYIN_SURFACE_V1,
            build_timestamp: 0,
            lexical_digest: [0; 32],
            rank_digest: [0; 32],
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HeaderError {
    #[error("header too short: {0} < {HEADER_BYTES}")]
    TooShort(usize),
    #[error("bad magic")]
    BadMagic,
    #[error("unsupported format {major}.{minor}")]
    UnsupportedFormat { major: u16, minor: u16 },
    #[error("header_size {0} != {HEADER_BYTES}")]
    BadHeaderSize(u32),
    #[error("endian_tag mismatch")]
    BadEndian,
    #[error("header CRC32C mismatch")]
    BadCrc,
    #[error("reserved bytes must be zero")]
    NonZeroReserved,
    #[error("normalization_id 0x{got:08x} != expected 0x{expected:08x}")]
    BadNormalization { got: u32, expected: u32 },
    #[error("codec_uuid does not match full-pinyin V1")]
    BadCodecUuid,
    #[error("path_count must be 0 in M2")]
    NonZeroPathCount,
}

pub fn encode_header(h: &FileHeaderV1) -> [u8; HEADER_BYTES] {
    let mut out = [0u8; HEADER_BYTES];
    out[0..8].copy_from_slice(MAGIC);
    out[8..10].copy_from_slice(&h.format_major.to_le_bytes());
    out[10..12].copy_from_slice(&h.format_minor.to_le_bytes());
    out[12..16].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
    out[16..20].copy_from_slice(&ENDIAN_TAG.to_le_bytes());
    out[20..28].copy_from_slice(&h.feature_flags.to_le_bytes());
    out[28..44].copy_from_slice(&h.segment_uuid);
    out[44..60].copy_from_slice(&h.dataset_uuid);
    out[60..76].copy_from_slice(&h.codec_uuid);
    out[76..80].copy_from_slice(&h.codec_schema.to_le_bytes());
    out[80..84].copy_from_slice(&h.order_policy_id.to_le_bytes());
    out[84..88].copy_from_slice(&h.comparator_id.to_le_bytes());
    out[88..96].copy_from_slice(&h.generation.to_le_bytes());
    out[96..104].copy_from_slice(&h.record_count.to_le_bytes());
    out[104..112].copy_from_slice(&h.code_count.to_le_bytes());
    out[112..120].copy_from_slice(&h.path_count.to_le_bytes());
    out[120..124].copy_from_slice(&h.section_count.to_le_bytes());
    out[124..132].copy_from_slice(&h.directory_offset.to_le_bytes());
    out[132..140].copy_from_slice(&h.file_size.to_le_bytes());
    out[140] = h.text_offset_width;
    out[141] = h.rank_width;
    out[142] = h.ordinal_width;
    out[143] = h.alignment_log2;
    out[144..148].copy_from_slice(&h.unicode_version.to_le_bytes());
    out[148..152].copy_from_slice(&h.normalization_id.to_le_bytes());
    out[152..160].copy_from_slice(&h.build_timestamp.to_le_bytes());
    out[160..192].copy_from_slice(&h.lexical_digest);
    out[192..224].copy_from_slice(&h.rank_digest);
    let crc = crc32c(&out[..HEADER_CRC_RANGE]);
    out[224..228].copy_from_slice(&crc.to_le_bytes());
    // 228..256 reserved = 0
    out
}

pub fn parse_header(bytes: &[u8]) -> Result<FileHeaderV1, HeaderError> {
    if bytes.len() < HEADER_BYTES {
        return Err(HeaderError::TooShort(bytes.len()));
    }
    let b = &bytes[..HEADER_BYTES];
    if &b[0..8] != MAGIC {
        return Err(HeaderError::BadMagic);
    }
    let format_major = u16::from_le_bytes([b[8], b[9]]);
    let format_minor = u16::from_le_bytes([b[10], b[11]]);
    if format_major != FORMAT_MAJOR || format_minor != FORMAT_MINOR {
        return Err(HeaderError::UnsupportedFormat {
            major: format_major,
            minor: format_minor,
        });
    }
    let header_size = u32::from_le_bytes(b[12..16].try_into().unwrap());
    if header_size as usize != HEADER_BYTES {
        return Err(HeaderError::BadHeaderSize(header_size));
    }
    let endian = u32::from_le_bytes(b[16..20].try_into().unwrap());
    if endian != ENDIAN_TAG {
        return Err(HeaderError::BadEndian);
    }
    if b[228..HEADER_BYTES].iter().any(|&x| x != 0) {
        return Err(HeaderError::NonZeroReserved);
    }
    let stored_crc = u32::from_le_bytes(b[224..228].try_into().unwrap());
    let calc = crc32c(&b[..HEADER_CRC_RANGE]);
    if stored_crc != calc {
        return Err(HeaderError::BadCrc);
    }

    let mut segment_uuid = [0u8; 16];
    segment_uuid.copy_from_slice(&b[28..44]);
    let mut dataset_uuid = [0u8; 16];
    dataset_uuid.copy_from_slice(&b[44..60]);
    let mut codec_uuid = [0u8; 16];
    codec_uuid.copy_from_slice(&b[60..76]);
    let mut lexical_digest = [0u8; 32];
    lexical_digest.copy_from_slice(&b[160..192]);
    let mut rank_digest = [0u8; 32];
    rank_digest.copy_from_slice(&b[192..224]);

    Ok(FileHeaderV1 {
        format_major,
        format_minor,
        feature_flags: u64::from_le_bytes(b[20..28].try_into().unwrap()),
        segment_uuid,
        dataset_uuid,
        codec_uuid,
        codec_schema: u32::from_le_bytes(b[76..80].try_into().unwrap()),
        order_policy_id: u32::from_le_bytes(b[80..84].try_into().unwrap()),
        comparator_id: u32::from_le_bytes(b[84..88].try_into().unwrap()),
        generation: u64::from_le_bytes(b[88..96].try_into().unwrap()),
        record_count: u64::from_le_bytes(b[96..104].try_into().unwrap()),
        code_count: u64::from_le_bytes(b[104..112].try_into().unwrap()),
        path_count: u64::from_le_bytes(b[112..120].try_into().unwrap()),
        section_count: u32::from_le_bytes(b[120..124].try_into().unwrap()),
        directory_offset: u64::from_le_bytes(b[124..132].try_into().unwrap()),
        file_size: u64::from_le_bytes(b[132..140].try_into().unwrap()),
        text_offset_width: b[140],
        rank_width: b[141],
        ordinal_width: b[142],
        alignment_log2: b[143],
        unicode_version: u32::from_le_bytes(b[144..148].try_into().unwrap()),
        normalization_id: u32::from_le_bytes(b[148..152].try_into().unwrap()),
        build_timestamp: u64::from_le_bytes(b[152..160].try_into().unwrap()),
        lexical_digest,
        rank_digest,
    })
}

/// Reject segments that do not carry a known codec identity.
pub fn validate_header_identity(h: &FileHeaderV1) -> Result<(), HeaderError> {
    if code_space_of(h.normalization_id, h.codec_uuid).is_none() {
        return if h.normalization_id == NORM_PINYIN_SURFACE_V1
            || h.normalization_id == NORM_TABLE_SURFACE_V1
        {
            Err(HeaderError::BadCodecUuid)
        } else {
            Err(HeaderError::BadNormalization {
                got: h.normalization_id,
                expected: NORM_PINYIN_SURFACE_V1,
            })
        };
    }
    if h.path_count != 0 {
        return Err(HeaderError::NonZeroPathCount);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use auri_protocol::identity::SURFACE_CODE_NORMALIZATION_ID;

    #[test]
    fn offsets_match_m2_brief() {
        // Spot-check critical offsets used by the phase3 probe.
        let h = FileHeaderV1 {
            section_count: 12,
            directory_offset: 4096,
            file_size: 90_509_312,
            ..Default::default()
        };
        let b = encode_header(&h);
        assert_eq!(&b[0..8], MAGIC);
        assert_eq!(u16::from_le_bytes([b[8], b[9]]), 1);
        assert_eq!(u16::from_le_bytes([b[10], b[11]]), 3);
        assert_eq!(u32::from_le_bytes(b[120..124].try_into().unwrap()), 12);
        assert_eq!(u64::from_le_bytes(b[124..132].try_into().unwrap()), 4096);
        assert_eq!(
            u64::from_le_bytes(b[132..140].try_into().unwrap()),
            90_509_312
        );
        assert_eq!(
            u32::from_le_bytes(b[148..152].try_into().unwrap()),
            NORM_PINYIN_SURFACE_V1
        );
    }

    #[test]
    fn roundtrip_and_identity() {
        let mut h = FileHeaderV1::default();
        h.record_count = 100;
        h.code_count = 100;
        h.section_count = 12;
        h.file_size = 8192;
        h.generation = 7;
        let bytes = encode_header(&h);
        let parsed = parse_header(&bytes).unwrap();
        assert_eq!(parsed, h);
        validate_header_identity(&parsed).unwrap();
    }

    #[test]
    fn normalization_id_matches_protocol_string() {
        assert_eq!(
            constants::fnv1a32(SURFACE_CODE_NORMALIZATION_ID.as_bytes()),
            NORM_PINYIN_SURFACE_V1
        );
        assert_eq!(SURFACE_CODE_NORMALIZATION_ID, "pinyin_surface_v1");
    }

    #[test]
    fn table_normalization_matches_protocol_string() {
        assert_eq!(
            constants::fnv1a32(b"table_surface_v1"),
            NORM_TABLE_SURFACE_V1
        );
    }

    #[test]
    fn identity_roundtrips_for_all_code_spaces() {
        for space in [CodeSpace::Pinyin, CodeSpace::Wubi86, CodeSpace::Wubi98] {
            let (norm, uuid) = identity_for(space);
            assert_eq!(code_space_of(norm, uuid), Some(space));
        }
    }

    #[test]
    fn validate_accepts_table_identity() {
        let mut h = FileHeaderV1::default();
        h.normalization_id = NORM_TABLE_SURFACE_V1;
        h.codec_uuid = CODEC_UUID_WUBI86_V1;
        let bytes = encode_header(&h);
        let parsed = parse_header(&bytes).unwrap();
        validate_header_identity(&parsed).unwrap();
        assert_eq!(
            code_space_of(parsed.normalization_id, parsed.codec_uuid),
            Some(CodeSpace::Wubi86)
        );
    }

    #[test]
    fn reject_known_normalization_with_wrong_codec() {
        let mut h = FileHeaderV1::default();
        h.codec_uuid = CODEC_UUID_WUBI86_V1;
        let bytes = encode_header(&h);
        let parsed = parse_header(&bytes).unwrap();
        assert!(matches!(
            validate_header_identity(&parsed),
            Err(HeaderError::BadCodecUuid)
        ));
    }

    #[test]
    fn reject_bad_normalization() {
        let mut h = FileHeaderV1::default();
        h.normalization_id = 0;
        let bytes = encode_header(&h);
        let parsed = parse_header(&bytes).unwrap();
        assert!(matches!(
            validate_header_identity(&parsed),
            Err(HeaderError::BadNormalization { .. })
        ));
    }
}
