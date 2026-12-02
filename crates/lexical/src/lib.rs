//! auri-lexical —— L3 Lexical Substrate
//!
//! Authority: `runtime/docs/runtime-architecture.md`.
//! L3 split:
//! - `auri-protocol::lexical` — contract leaf (unique comparator / cursor types)
//! - `static-store::aurilex` — AURILEX segment format, writer, release protocol
//! - this crate — AURILEX segment builder + query engine (`DictHandle`), user lexicon
//!
//! 铁律：lexical **无 Ranking 语义**（A6）；只做高效结构访问。

/// Cursor / key contract — canonical definitions live in `auri-protocol`.
pub use auri_protocol::lexical::{
    cursor, in_prefix_range, is_valid_pinyin, is_valid_prefix_key, key, lexical_key_cmp,
    prefix_upper_bound, record, LexicalBatch, LexicalKey, LexicalPrefixQuery, LexicalRecordRef,
    LexicalRow, PageInterval, PrefixKey,
};
pub use auri_protocol::lexical::rank::cmp_rank_fields;

pub mod dict_handle;
pub mod hot_cache;
pub mod lexical_snapshot;
pub mod observability;
pub mod userdict;
pub mod v8_codec_path;
pub mod v8_lexicon;
pub mod v8_multisource; // M5：多源 / Visibility / Tombstone / Compaction（V-C）
pub mod v8_page_cursor; // M4：Top-N / PageCursor / Snapshot Pin
pub mod v8_segment_build;
pub mod v8_segment_query; // M6：Codec / 音节 DAG / Viterbi / K-best
pub mod v8_wm_section; // M3：WM / Rank-to-Lex Section 包装
pub mod wavelet_matrix;

pub use dict_handle::{clear_dict_cache, is_release_root, resolve_pinyin_dict_path, DictHandle};
pub use hot_cache::{HotCache, HotCandidate, LexicalWindowPolicy, SelectionClass};
pub use lexical_snapshot::LexicalSnapshotLease;
pub use observability::LexicalQueryReport;
pub use v8_lexicon::{
    ExactBlockEnumeration, FilteredScanStats, LexiconError, QueryQuality, V8Lexicon,
    EXACT_DIRECT_MAX_ROWS, SINGLE_SYLLABLE_ENUM_LIMIT,
};
pub use v8_segment_build::{build_segment, BuildOptions, BuiltSegment, LexEntry};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_contract_reexport_available() {
        let _k: LexicalKey<'static> = LexicalKey {
            pinyin: b"nihao",
            text: b"ni hao",
        };
    }
}
