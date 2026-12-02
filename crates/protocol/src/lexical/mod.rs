//! v6.3 Lexical Contract — unique comparator and positioning types.
//!
//! Frozen protocol types for Static Store / CompositeCursor. No store
//! implementation lives here. The comparator in `key` is the only production
//! ordering function.

pub mod cursor;
pub mod evidence;
pub mod key;
pub mod preference;
pub mod provenance;
pub mod rank;
pub mod record;

pub use cursor::{LexicalBatch, LexicalPrefixQuery, LexicalRow};
pub use evidence::{
    LexicalRecordView, LexicalRef, LexicalSnapshotId, LexicalStorageOrigin, LexicalVisibility,
};
pub use key::{
    in_prefix_range, is_valid_pinyin, is_valid_prefix_key, lexical_key_cmp, prefix_upper_bound,
    LexicalKey, PrefixKey,
};
pub use preference::{PreferenceKind, PreferenceScope, PreferenceSource, UserPreferenceEvidence};
pub use provenance::Provenance;
pub use rank::{cmp_rank, cmp_rank_fields, RankEntry, RANK_VERSION};
pub use record::{LexicalRecordRef, PageInterval};
