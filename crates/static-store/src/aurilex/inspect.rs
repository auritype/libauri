//! Index Size analysis (design §10.3): per-section byte accounting by class.

use serde::Serialize;

use super::header::{FileHeaderV1, HEADER_BYTES};
use super::section::{
    known_section_types, SectionEntryV1, DIR_ENTRY_BYTES, SEC_BLOCK_CHECKSUM, SEC_CHAR_LEX,
    SEC_CHAR_RANK_TO_POS, SEC_CHAR_WM_BITS, SEC_CHAR_WM_META, SEC_CODE_DICT, SEC_CODE_DICT_L0,
    SEC_FOOTER, SEC_INITIALS, SEC_RANK_TO_LEX, SEC_READING_POOL, SEC_RECORD_TABLE,
    SEC_SHORT_PREFIX_ROWS, SEC_SHORT_PREFIX_ROW_OFF, SEC_SHORT_PREFIX_SLOT, SEC_TEXT_POOL,
    SEC_WAVELET_BITS, SEC_WAVELET_META,
};

/// Design §10.3 classes. `Index` is what the R1 `Index Size ≤ 32 MB` budget counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionClass {
    /// Prefix / code index, Wavelet Matrix, Rank directories, Rank-to-Lex.
    Index,
    /// First-screen rows (index slots + inline UTF-8); counted in Index Size, reported apart.
    HotFirstScreen,
    /// Record table + text pool (excluded from Index Size).
    Payload,
    Integrity,
    Unknown,
}

pub fn classify(section_type: u32) -> SectionClass {
    match section_type {
        SEC_CODE_DICT_L0 | SEC_CODE_DICT | SEC_WAVELET_META | SEC_WAVELET_BITS
        | SEC_RANK_TO_LEX | SEC_CHAR_LEX | SEC_CHAR_WM_META | SEC_CHAR_WM_BITS
        | SEC_CHAR_RANK_TO_POS | SEC_INITIALS => SectionClass::Index,
        SEC_SHORT_PREFIX_SLOT | SEC_SHORT_PREFIX_ROW_OFF | SEC_SHORT_PREFIX_ROWS => {
            SectionClass::HotFirstScreen
        }
        SEC_RECORD_TABLE | SEC_TEXT_POOL | SEC_READING_POOL => SectionClass::Payload,
        SEC_BLOCK_CHECKSUM | SEC_FOOTER => SectionClass::Integrity,
        _ => SectionClass::Unknown,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SectionSize {
    pub section_type: u32,
    pub name: &'static str,
    pub class: SectionClass,
    pub offset: u64,
    pub length: u64,
    pub pages_4k: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SizeReport {
    pub file_size: u64,
    pub header_directory_bytes: u64,
    /// R1 Index Size = Index + HotFirstScreen.
    pub index_size_bytes: u64,
    pub index_core_bytes: u64,
    pub hot_first_screen_bytes: u64,
    pub payload_bytes: u64,
    pub integrity_bytes: u64,
    /// Section-aligned padding (file_size − Σ section lengths − header/dir).
    pub padding_bytes: u64,
    pub index_data_ratio: f64,
    pub sections: Vec<SectionSize>,
}

pub fn size_report(header: &FileHeaderV1, sections: &[SectionEntryV1]) -> SizeReport {
    let names = known_section_types();
    let mut out = SizeReport {
        file_size: header.file_size,
        header_directory_bytes: (HEADER_BYTES + sections.len() * DIR_ENTRY_BYTES) as u64,
        index_size_bytes: 0,
        index_core_bytes: 0,
        hot_first_screen_bytes: 0,
        payload_bytes: 0,
        integrity_bytes: 0,
        padding_bytes: 0,
        index_data_ratio: 0.0,
        sections: Vec::with_capacity(sections.len()),
    };
    let mut sum = 0u64;
    for s in sections {
        let class = classify(s.section_type);
        match class {
            SectionClass::Index => out.index_core_bytes += s.length,
            SectionClass::HotFirstScreen => out.hot_first_screen_bytes += s.length,
            SectionClass::Payload => out.payload_bytes += s.length,
            SectionClass::Integrity => out.integrity_bytes += s.length,
            SectionClass::Unknown => {}
        }
        sum += s.length;
        out.sections.push(SectionSize {
            section_type: s.section_type,
            name: names.get(&s.section_type).copied().unwrap_or("UNKNOWN"),
            class,
            offset: s.offset,
            length: s.length,
            pages_4k: s.length.div_ceil(4096),
        });
    }
    out.index_size_bytes = out.index_core_bytes + out.hot_first_screen_bytes;
    out.padding_bytes = header
        .file_size
        .saturating_sub(sum + out.header_directory_bytes);
    if out.payload_bytes > 0 {
        out.index_data_ratio = out.index_size_bytes as f64 / out.payload_bytes as f64;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_cover_all_known_types() {
        for ty in known_section_types().keys() {
            assert_ne!(classify(*ty), SectionClass::Unknown, "0x{ty:04x}");
        }
        assert_eq!(classify(SEC_TEXT_POOL), SectionClass::Payload);
        assert_eq!(classify(SEC_WAVELET_BITS), SectionClass::Index);
    }
}
