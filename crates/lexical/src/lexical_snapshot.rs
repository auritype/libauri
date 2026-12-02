//! Read-only AURILEX snapshot lease (P0-A).
//!
//! The lease keeps the immutable `DictHandle` alive and resolves a minimal
//! `LexicalRef` only when the caller's snapshot identity matches. It does not
//! expose mutable storage, ranking, or the C ABI.

use std::sync::Arc;

use auri_protocol::lexical::{
    LexicalRecordView, LexicalRef, LexicalSnapshotId, LexicalStorageOrigin, LexicalVisibility,
};

use crate::dict_handle::DictHandle;

/// Owns the backing AURILEX handle for as long as frame/suggestion code holds
/// the lease. A ref alone never guarantees that its mmap is still valid.
pub struct LexicalSnapshotLease {
    handle: Arc<DictHandle>,
    snapshot_id: LexicalSnapshotId,
}

impl LexicalSnapshotLease {
    pub fn new(handle: Arc<DictHandle>) -> Self {
        let identity = handle.lexicon().segment().snapshot().identity();
        let snapshot_id = LexicalSnapshotId::new(
            identity.segment_uuid,
            identity.generation,
            identity.order_policy_id,
            identity.record_count,
        );
        Self {
            handle,
            snapshot_id,
        }
    }

    pub fn snapshot_id(&self) -> LexicalSnapshotId {
        self.snapshot_id
    }

    /// Resolve a ref only inside this lease's snapshot. A valid row ordinal from
    /// another generation is rejected rather than silently reinterpreted.
    pub fn resolve(&self, reference: &LexicalRef) -> Option<LexicalRecordView> {
        if reference.snapshot_id != self.snapshot_id {
            return None;
        }
        if u64::from(reference.row_id) >= self.snapshot_id.record_count {
            return None;
        }
        let row = self.handle.lexicon().candidate(reference.row_id)?;
        let storage_origin = LexicalStorageOrigin::from_provenance(row.provenance)?;
        Some(LexicalRecordView {
            lexical_ref: *reference,
            storage_origin,
            order_policy_id: self.snapshot_id.order_policy_id,
            text: row.text,
            pinyin: row.pinyin,
            frequency: row.freq,
            visibility: LexicalVisibility::Live,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_segment_build::LexEntry;

    fn lease() -> LexicalSnapshotLease {
        let handle = DictHandle::from_entries(vec![
            LexEntry::new("sheji", "设计", 100).with_syllables(&[3, 2]),
            LexEntry::new("sheji", "涉及", 90).with_syllables(&[3, 2]),
        ])
        .unwrap();
        LexicalSnapshotLease::new(handle)
    }

    #[test]
    fn lease_resolves_rows_inside_its_snapshot() {
        let lease = lease();
        let views: Vec<LexicalRecordView> = (0..2)
            .filter_map(|row_id| lease.resolve(&LexicalRef::new(lease.snapshot_id(), row_id)))
            .collect();
        assert_eq!(views.len(), 2);
        let design = views
            .iter()
            .find(|view| view.text == "设计")
            .expect("设计 must resolve");
        assert_eq!(design.pinyin, "sheji");
        assert_eq!(design.frequency, 100);
        assert_eq!(design.storage_origin, LexicalStorageOrigin::StaticCore);
        assert_eq!(design.visibility, LexicalVisibility::Live);
        assert_eq!(design.order_policy_id, lease.snapshot_id().order_policy_id);
    }

    #[test]
    fn lease_rejects_another_snapshot_identity() {
        let lease = lease();
        let mut other = lease.snapshot_id();
        other.generation = other.generation.wrapping_add(1);
        let reference = LexicalRef::new(other, 0);
        assert!(lease.resolve(&reference).is_none());
    }

    #[test]
    fn lease_rejects_out_of_range_row() {
        let lease = lease();
        let reference = LexicalRef::new(lease.snapshot_id(), u32::MAX);
        assert!(lease.resolve(&reference).is_none());
    }
}
