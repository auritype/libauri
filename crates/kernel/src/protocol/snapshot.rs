//! LexicalSnapshot / CompositeCursor — canonical definitions live in `auri-protocol`.

pub use auri_protocol::snapshots::{CompositeCursor, LexicalSnapshot};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_value_semantics() {
        let s = LexicalSnapshot::new(10, 31, 32, 0, 1);
        assert_eq!(s.static_generation, 10);
        assert_eq!(s.delta_generation, 31);
        assert_eq!(s.user_generation, 32);
        assert_eq!(s.snapshot_epoch, 1);
        assert!(s.is_coherent());
    }

    #[test]
    fn mixed_generation_is_detectable_by_fields() {
        let snap_a = LexicalSnapshot::new(10, 31, 32, 0, 1);
        let snap_b = LexicalSnapshot::new(10, 32, 32, 0, 2);
        assert_ne!(snap_a, snap_b);
        assert!(snap_a.snapshot_epoch < snap_b.snapshot_epoch);
    }

    #[test]
    fn snapshot_serde_roundtrip() {
        let s = LexicalSnapshot::new(1, 2, 3, 4, 5);
        let json = serde_json::to_string(&s).unwrap();
        let back: LexicalSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn g3_composite_cursor_pins_sources_and_rejects_cross_generation() {
        let snap = LexicalSnapshot::new(10, 31, 32, 0, 1);
        let cursor = CompositeCursor::new(snap);
        assert!(cursor.is_coherent());
        assert_eq!(cursor.epoch(), 1);
        assert!(cursor.requires_rebuild(&LexicalSnapshot::new(10, 32, 32, 0, 2)));
        assert!(cursor.requires_rebuild(&LexicalSnapshot::new(11, 31, 32, 0, 2)));
        assert!(cursor.requires_rebuild(&LexicalSnapshot::new(10, 31, 33, 0, 2)));
        assert!(!cursor.requires_rebuild(&LexicalSnapshot::new(10, 31, 32, 0, 3)));
    }
}
