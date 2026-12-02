//! Read-only AURILEX query observability (P1-A).
//!
//! Reports counts/quality/stats only; it never stores the queried text and does
//! not participate in candidate ranking.

use auri_protocol::lexical::LexicalSnapshotId;

use crate::dict_handle::DictHandle;
use crate::v8_lexicon::{FilteredScanStats, QueryQuality};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexicalQueryReport {
    pub snapshot_id: LexicalSnapshotId,
    pub requested: usize,
    pub returned: usize,
    pub quality: QueryQuality,
    pub filtered: Option<FilteredScanStats>,
}

impl DictHandle {
    /// Observe an exact-pinyin query. Returned count is the recall window; no
    /// query text is retained in the report.
    pub fn observe_exact(&self, pinyin: &str, n: usize) -> LexicalQueryReport {
        let (rows, quality) = self.query_exact_quality(pinyin, n);
        LexicalQueryReport {
            snapshot_id: self.snapshot_id(),
            requested: n,
            returned: rows.len(),
            quality,
            filtered: None,
        }
    }

    /// Observe a prefix query. No query text is retained.
    pub fn observe_prefix(&self, prefix: &str, n: usize) -> LexicalQueryReport {
        let (rows, quality) = self.query_prefix_quality(prefix, n);
        LexicalQueryReport {
            snapshot_id: self.snapshot_id(),
            requested: n,
            returned: rows.len(),
            quality,
            filtered: None,
        }
    }

    /// Observe a filtered prefix walk, including row/scan counters.
    pub fn observe_prefix_filtered<F>(&self, prefix: &str, n: usize, keep: F) -> LexicalQueryReport
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        let (rows, stats) = self.query_prefix_filtered_stats(prefix, n, keep);
        LexicalQueryReport {
            snapshot_id: self.snapshot_id(),
            requested: n,
            returned: rows.len(),
            // The filtered helper exposes scan counters, not the quality enum;
            // callers must use the counters to judge budget degradation.
            quality: QueryQuality::Exact,
            filtered: Some(stats),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_segment_build::LexEntry;

    fn handle() -> std::sync::Arc<DictHandle> {
        DictHandle::from_entries(vec![
            LexEntry::new("sheji", "设计", 100).with_syllables(&[3, 2]),
            LexEntry::new("sheji", "涉及", 90).with_syllables(&[3, 2]),
            LexEntry::new("shiji", "事迹", 80).with_syllables(&[3, 2]),
        ])
        .unwrap()
    }

    #[test]
    fn exact_observation_reports_window_without_text() {
        let handle = handle();
        let report = handle.observe_exact("sheji", 5);
        assert_eq!(report.returned, 2);
        assert_eq!(report.requested, 5);
        assert_eq!(report.quality, QueryQuality::Exact);
        assert_eq!(report.snapshot_id, handle.snapshot_id());
        assert!(report.filtered.is_none());
    }

    #[test]
    fn filtered_observation_exposes_scan_stats() {
        let handle = handle();
        let report = handle.observe_prefix_filtered("shi", 5, |_text, _py, _units| true);
        assert!(report.returned > 0);
        let stats = report.filtered.expect("filtered stats");
        assert!(stats.logical_rows_scanned > 0);
        assert!(stats.candidates_materialized >= report.returned);
    }
}
