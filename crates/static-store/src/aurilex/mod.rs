//! AURILEX V8 single-Segment container (M2).
//!
//! Layout authority: ADR-0014 r3 + `docs/governance/rfc/v8-m2-implementation.md`.
//! Wavelet Matrix algorithms are **not** reimplemented here — only container I/O.

mod crc32c;
mod header;
pub mod inspect;
mod overlay;
mod reader;
pub mod release;
mod section;
mod writer;

pub use header::{
    code_space_of, encode_header, identity_for, parse_header, validate_header_identity,
    FileHeaderV1, HeaderError, HEADER_BYTES, HEADER_CRC_RANGE,
};
pub use overlay::UserRecordKey;
pub use reader::{open_mapped, validate_bytes, OpenError, RejectReason, SegmentView};
pub use section::{
    encode_directory, encoding, known_section_types, parse_directory, retired_section_types,
    validate_layout, SectionEntryV1, SectionError, DIR_ENTRY_BYTES, PAGE_ALIGN,
    SEC_BLOCK_CHECKSUM, SEC_CHAR_LEX, SEC_CHAR_RANK_TO_POS, SEC_CHAR_WM_BITS, SEC_CHAR_WM_META,
    SEC_CODE_DICT, SEC_CODE_DICT_L0, SEC_FOOTER, SEC_INITIALS, SEC_RANK_TO_LEX, SEC_READING_POOL,
    SEC_RECORD_TABLE, SEC_SHORT_PREFIX_ROWS, SEC_SHORT_PREFIX_ROW_OFF, SEC_SHORT_PREFIX_SLOT,
    SEC_TEXT_POOL, SEC_WAVELET_BITS, SEC_WAVELET_META,
};
pub use writer::{
    assemble_segment, content_identity, directory_bytes_stable, write_segment, FixturePayloads,
    PlannedSection, WriteError, WriteOptions,
};

pub use header::constants;
