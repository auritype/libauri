//! M4：Top-N、Page Cursor、Snapshot Pinning（单 Segment）。
//!
//! 委托 [`crate::v8_wm_section::SegmentWm`]；**禁止**重写 `range_quantile`。
//! 契约：`docs/governance/rfc/v8-m4-topn-cursor.md`。

use std::fmt;
use std::sync::Arc;

use crate::v8_wm_section::SegmentWm;

pub const CURSOR_VERSION: u32 = 1;
pub const MAX_PAGE_SIZE: usize = 256;
pub const ORDER_STATIC_FREQ_V1: u32 = 1;

/// Snapshot identity pinned into cursors (design §4.6 `snapshot_uuid` + order policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotIdentity {
    pub segment_uuid: [u8; 16],
    pub generation: u64,
    pub order_policy_id: u32,
    pub record_count: u64,
}

impl SnapshotIdentity {
    pub fn new(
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

/// FNV-1a 64 over prefix bytes — stable `query_fingerprint` for a prefix query.
pub fn query_fingerprint(prefix: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in prefix {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Opaque pagination cursor (value type; never mutated by snapshot switches).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PageCursorV1 {
    pub snapshot_uuid: [u8; 16],
    pub query_fingerprint: u64,
    pub order_policy_id: u32,
    pub lex_lo: u64,
    pub lex_hi: u64,
    pub next_k: u64,
    pub cursor_version: u32,
    pub integrity_tag: u64,
}

impl PageCursorV1 {
    fn encode_body(&self) -> [u8; 56] {
        let mut b = [0u8; 56];
        b[0..16].copy_from_slice(&self.snapshot_uuid);
        b[16..24].copy_from_slice(&self.query_fingerprint.to_le_bytes());
        b[24..28].copy_from_slice(&self.order_policy_id.to_le_bytes());
        b[28..36].copy_from_slice(&self.lex_lo.to_le_bytes());
        b[36..44].copy_from_slice(&self.lex_hi.to_le_bytes());
        b[44..52].copy_from_slice(&self.next_k.to_le_bytes());
        b[52..56].copy_from_slice(&self.cursor_version.to_le_bytes());
        b
    }

    pub fn seal(
        snapshot_uuid: [u8; 16],
        query_fingerprint: u64,
        order_policy_id: u32,
        lex_lo: u64,
        lex_hi: u64,
        next_k: u64,
    ) -> Self {
        let mut c = Self {
            snapshot_uuid,
            query_fingerprint,
            order_policy_id,
            lex_lo,
            lex_hi,
            next_k,
            cursor_version: CURSOR_VERSION,
            integrity_tag: 0,
        };
        c.integrity_tag = fnv1a64(&c.encode_body());
        c
    }

    pub fn verify_integrity(&self) -> bool {
        if self.cursor_version != CURSOR_VERSION {
            return false;
        }
        self.integrity_tag == fnv1a64(&self.encode_body())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub lex_ordinals: Vec<u32>,
    pub next_cursor: Option<PageCursorV1>,
}

impl Page {
    pub fn exhausted(&self) -> bool {
        self.next_cursor.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageError {
    InvalidLimit,
    StaleSnapshot,
    QueryMismatch,
    OrderMismatch,
    InvalidCursor,
    CorruptIndex,
    RangeOutOfBounds,
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PageError::InvalidLimit => write!(f, "invalid page limit"),
            PageError::StaleSnapshot => write!(f, "cursor snapshot_uuid != pinned snapshot"),
            PageError::QueryMismatch => write!(f, "cursor query_fingerprint mismatch"),
            PageError::OrderMismatch => write!(f, "cursor order_policy_id mismatch"),
            PageError::InvalidCursor => write!(f, "invalid or tampered cursor"),
            PageError::CorruptIndex => write!(f, "range_quantile failed (corrupt index)"),
            PageError::RangeOutOfBounds => write!(f, "lex range outside snapshot"),
        }
    }
}

impl std::error::Error for PageError {}

/// Pinned single-segment snapshot: identity + WM handle.
///
/// Switching the "current" snapshot means holding a different `Arc`; existing
/// cursors and older pins are unchanged value / Arc targets.
pub struct SegmentSnapshot {
    identity: SnapshotIdentity,
    wm: Arc<SegmentWm>,
}

impl SegmentSnapshot {
    pub fn from_wm(identity: SnapshotIdentity, wm: Arc<SegmentWm>) -> Result<Self, PageError> {
        if identity.record_count != wm.meta().n {
            return Err(PageError::RangeOutOfBounds);
        }
        Ok(Self { identity, wm })
    }

    pub fn pin(self) -> Arc<Self> {
        Arc::new(self)
    }

    pub fn identity(&self) -> &SnapshotIdentity {
        &self.identity
    }

    pub fn wm(&self) -> &SegmentWm {
        &self.wm
    }

    /// Design §4.5 `top_k`: lex ordinals for ranks `0..k` in `[lo, hi)`.
    pub fn top_k(&self, lo: usize, hi: usize, k: usize) -> Result<Vec<u32>, PageError> {
        self.check_range(lo, hi)?;
        Ok(self.wm.top_k_lex(lo, hi, k))
    }

    /// Design §4.6 `read_page`.
    ///
    /// First page: pass `cursor = None` and the query's `[lo, hi)`.
    /// Continuation: pass sealed cursor; `lo`/`hi` args are ignored (taken from cursor).
    pub fn read_page(
        &self,
        query_fp: u64,
        lo: usize,
        hi: usize,
        limit: usize,
        cursor: Option<&PageCursorV1>,
    ) -> Result<Page, PageError> {
        if limit == 0 || limit > MAX_PAGE_SIZE {
            return Err(PageError::InvalidLimit);
        }

        let (lex_lo, lex_hi, start) = if let Some(c) = cursor {
            if !c.verify_integrity() {
                return Err(PageError::InvalidCursor);
            }
            if c.snapshot_uuid != self.identity.segment_uuid {
                return Err(PageError::StaleSnapshot);
            }
            if c.query_fingerprint != query_fp {
                return Err(PageError::QueryMismatch);
            }
            if c.order_policy_id != self.identity.order_policy_id {
                return Err(PageError::OrderMismatch);
            }
            if c.lex_lo > c.lex_hi || c.lex_hi > self.identity.record_count {
                return Err(PageError::InvalidCursor);
            }
            let total = c.lex_hi - c.lex_lo;
            if c.next_k > total {
                return Err(PageError::InvalidCursor);
            }
            (c.lex_lo as usize, c.lex_hi as usize, c.next_k as usize)
        } else {
            self.check_range(lo, hi)?;
            (lo, hi, 0)
        };

        let total = lex_hi - lex_lo;
        let end = (start + limit).min(total);
        let mut lex_ordinals = Vec::with_capacity(end.saturating_sub(start));
        for k in start..end {
            let Some(rank) = self.wm.range_quantile(lex_lo, lex_hi, k) else {
                return Err(PageError::CorruptIndex);
            };
            lex_ordinals.push(self.wm.rank_to_lex()[rank as usize]);
        }

        let next_cursor = if end == total {
            None
        } else {
            Some(PageCursorV1::seal(
                self.identity.segment_uuid,
                query_fp,
                self.identity.order_policy_id,
                lex_lo as u64,
                lex_hi as u64,
                end as u64,
            ))
        };

        Ok(Page {
            lex_ordinals,
            next_cursor,
        })
    }

    fn check_range(&self, lo: usize, hi: usize) -> Result<(), PageError> {
        if lo > hi || hi as u64 > self.identity.record_count {
            return Err(PageError::RangeOutOfBounds);
        }
        Ok(())
    }
}

/// Drain all pages and concatenate lex ordinals (acceptance: stitch ≡ top_k).
pub fn collect_all_pages(
    snap: &SegmentSnapshot,
    query_fp: u64,
    lo: usize,
    hi: usize,
    page_size: usize,
) -> Result<Vec<u32>, PageError> {
    let mut out = Vec::new();
    let mut cursor: Option<PageCursorV1> = None;
    let mut first = true;
    loop {
        let page = if first {
            first = false;
            snap.read_page(query_fp, lo, hi, page_size, None)?
        } else {
            let c = cursor.as_ref().expect("continuation without cursor");
            snap.read_page(query_fp, 0, 0, page_size, Some(c))?
        };
        out.extend_from_slice(&page.lex_ordinals);
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_wm_section::{build_wm_sections, encode_rank_to_lex_bytes, SegmentWm};
    use crate::wavelet_matrix::Layout;
    use std::path::PathBuf;

    fn synth_snap(n: u32) -> Arc<SegmentSnapshot> {
        let rank_by_lex: Vec<u32> = (0..n).rev().collect();
        let sections = build_wm_sections(&rank_by_lex, Layout::Separated);
        let wm = Arc::new(
            SegmentWm::open(
                &sections.meta_bytes,
                &sections.bits,
                &encode_rank_to_lex_bytes(&sections.rank_to_lex),
            )
            .unwrap(),
        );
        let id = SnapshotIdentity::new([1u8; 16], 1, ORDER_STATIC_FREQ_V1, n as u64);
        SegmentSnapshot::from_wm(id, wm).unwrap().pin()
    }

    #[test]
    fn top_k_matches_segment_wm() {
        let snap = synth_snap(32);
        let expect = snap.wm().top_k_lex(0, 32, 10);
        assert_eq!(snap.top_k(0, 32, 10).unwrap(), expect);
    }

    #[test]
    fn pagination_stitches_to_full_top_k() {
        let snap = synth_snap(64);
        let fp = query_fingerprint(b"test");
        let full = snap.top_k(0, 64, 64).unwrap();
        for page_size in [1usize, 7, 16, 50] {
            let stitched = collect_all_pages(&snap, fp, 0, 64, page_size).unwrap();
            assert_eq!(stitched, full, "page_size={page_size}");
        }
        // Partial: first 3 pages of size 5 == top_k(15)
        let mut got = Vec::new();
        let p0 = snap.read_page(fp, 0, 64, 5, None).unwrap();
        got.extend(p0.lex_ordinals);
        let c1 = p0.next_cursor.unwrap();
        let p1 = snap.read_page(fp, 0, 0, 5, Some(&c1)).unwrap();
        got.extend(p1.lex_ordinals);
        let c2 = p1.next_cursor.unwrap();
        let p2 = snap.read_page(fp, 0, 0, 5, Some(&c2)).unwrap();
        got.extend(p2.lex_ordinals);
        assert_eq!(got, snap.top_k(0, 64, 15).unwrap());
    }

    #[test]
    fn switching_snapshot_leaves_old_cursor_unchanged_and_stale_on_new() {
        let old = synth_snap(32);
        let fp = query_fingerprint(b"z");
        let page = old.read_page(fp, 0, 32, 5, None).unwrap();
        let cursor = page.next_cursor.expect("more pages");
        let cursor_before = cursor.clone();

        // New snapshot: different uuid, same WM payload shape.
        let rank_by_lex: Vec<u32> = (0..32).rev().collect();
        let sections = build_wm_sections(&rank_by_lex, Layout::Separated);
        let wm = Arc::new(
            SegmentWm::open(
                &sections.meta_bytes,
                &sections.bits,
                &encode_rank_to_lex_bytes(&sections.rank_to_lex),
            )
            .unwrap(),
        );
        let new_id = SnapshotIdentity::new([2u8; 16], 2, ORDER_STATIC_FREQ_V1, 32);
        let new_snap = SegmentSnapshot::from_wm(new_id, wm).unwrap().pin();

        // Cursor value untouched by "switch".
        assert_eq!(cursor, cursor_before);

        assert_eq!(
            new_snap.read_page(fp, 0, 0, 5, Some(&cursor)),
            Err(PageError::StaleSnapshot)
        );

        // Old pin still serves the continuation; cursor still identical.
        let cont = old.read_page(fp, 0, 0, 5, Some(&cursor)).unwrap();
        assert_eq!(cursor, cursor_before);
        assert_eq!(cont.lex_ordinals, old.top_k(0, 32, 10).unwrap()[5..10]);
    }

    #[test]
    fn tampered_cursor_rejected() {
        let snap = synth_snap(16);
        let fp = query_fingerprint(b"a");
        let page = snap.read_page(fp, 0, 16, 4, None).unwrap();
        let mut bad = page.next_cursor.unwrap();
        bad.next_k = 99;
        assert_eq!(
            snap.read_page(fp, 0, 0, 4, Some(&bad)),
            Err(PageError::InvalidCursor)
        );
    }

    #[test]
    fn fixture_top20_via_top_k_and_first_page() {
        let fx = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/v8-wm-probe");
        let meta_path = fx.join("phase3/wavelet_meta.bin");
        let bits_path = fx.join("wm.bin");
        let r2l_path = fx.join("rank_to_lex.u32");
        let image = fx.join("phase3/segment.alx");
        if !(meta_path.is_file() && bits_path.is_file() && r2l_path.is_file()) {
            return;
        }
        let wm = Arc::new(
            SegmentWm::open(
                &std::fs::read(meta_path).unwrap(),
                &std::fs::read(bits_path).unwrap(),
                &std::fs::read(r2l_path).unwrap(),
            )
            .unwrap(),
        );
        let mut uuid = [0u8; 16];
        let mut generation = 1u64;
        let mut order_policy = ORDER_STATIC_FREQ_V1;
        if image.is_file() {
            let view = auri_static_store::aurilex::open_mapped(&image).unwrap();
            uuid = view.header.segment_uuid;
            generation = view.header.generation;
            order_policy = view.header.order_policy_id;
        }
        let id = SnapshotIdentity::new(uuid, generation, order_policy, wm.meta().n);
        let snap = SegmentSnapshot::from_wm(id, wm).unwrap().pin();

        for pref in ["z", "zh"] {
            let oracle_path = fx.join(format!("oracle/top20_{pref}.json"));
            if !oracle_path.is_file() {
                continue;
            }
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&oracle_path).unwrap()).unwrap();
            let lo = v["lo"].as_u64().unwrap() as usize;
            let hi = v["hi"].as_u64().unwrap() as usize;
            let expect: Vec<u32> = v["top20"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["lex_ordinal"].as_u64().unwrap() as u32)
                .collect();
            assert_eq!(snap.top_k(lo, hi, 20).unwrap(), expect);
            let fp = query_fingerprint(pref.as_bytes());
            let page = snap.read_page(fp, lo, hi, 20, None).unwrap();
            assert_eq!(page.lex_ordinals, expect);
        }
    }

}
