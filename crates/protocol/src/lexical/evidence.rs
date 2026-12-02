//! Read-only lexical evidence contract (P0-A).
//!
//! These types locate a row and describe its storage origin/visibility without
//! exposing AURILEX internals or expanding the C ABI. They are deliberately
//! separate from `Provenance` (which names the storage layer) and from the
//! candidate's `CandidateOrigin` (which names how a candidate was produced).

use super::Provenance;

/// Stable identity of one immutable lexical snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LexicalSnapshotId {
    pub segment_uuid: [u8; 16],
    pub generation: u64,
    pub order_policy_id: u32,
    pub record_count: u64,
}

impl LexicalSnapshotId {
    pub const fn new(
        segment_uuid: [u8; 16],
        generation: u64,
        order_policy_id: u32,
        record_count: u64,
    ) -> Self {
        Self {
            segment_uuid,
            generation,
            order_policy_id,
            record_count,
        }
    }
}

/// Minimal locator. Interpretation belongs to a resolved snapshot lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LexicalRef {
    pub snapshot_id: LexicalSnapshotId,
    pub row_id: u32,
}

impl LexicalRef {
    pub const fn new(snapshot_id: LexicalSnapshotId, row_id: u32) -> Self {
        Self {
            snapshot_id,
            row_id,
        }
    }
}

/// Storage layer that supplied a visible lexical row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LexicalStorageOrigin {
    StaticCore,
    Delta,
    UserDict,
}

impl LexicalStorageOrigin {
    pub const fn from_provenance(provenance: Provenance) -> Option<Self> {
        match provenance {
            Provenance::StaticCore => Some(Self::StaticCore),
            Provenance::Delta => Some(Self::Delta),
            Provenance::UserDict => Some(Self::UserDict),
            // Tombstone is a masking state, not a live storage origin.
            Provenance::Tombstone => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LexicalVisibility {
    Live,
    Tombstoned,
}

/// Explained row view returned by a `LexicalSnapshotLease`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexicalRecordView {
    pub lexical_ref: LexicalRef,
    pub storage_origin: LexicalStorageOrigin,
    pub order_policy_id: u32,
    pub text: String,
    pub pinyin: String,
    pub frequency: u16,
    pub visibility: LexicalVisibility,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_origin_never_treats_tombstone_as_live() {
        assert_eq!(
            LexicalStorageOrigin::from_provenance(Provenance::StaticCore),
            Some(LexicalStorageOrigin::StaticCore)
        );
        assert_eq!(
            LexicalStorageOrigin::from_provenance(Provenance::Delta),
            Some(LexicalStorageOrigin::Delta)
        );
        assert_eq!(
            LexicalStorageOrigin::from_provenance(Provenance::UserDict),
            Some(LexicalStorageOrigin::UserDict)
        );
        assert_eq!(
            LexicalStorageOrigin::from_provenance(Provenance::Tombstone),
            None
        );
    }
}
