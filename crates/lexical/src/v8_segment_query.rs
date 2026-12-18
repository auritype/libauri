//! M7: zero-copy segment query path (prefix range → WM Top-K → record decode).
//!
//! Ranges: `CODE_DICT_L0` for prefixes of length ≤ 2 over `a..z`, `CODE_DICT`
//! (V8FCDIC2 front-coded, ported from the Phase-3 probe) otherwise. Ordering and
//! paging delegate to [`SegmentSnapshot`] (M4); nothing here re-sorts candidates.
//!
//! Logical bytes are counted per design §10.3 "Logical Bytes Touched": file bytes
//! the code dereferences. One WM `rank1` reads exactly three `u64` words.

use std::path::Path;
use std::sync::Arc;

use crate::v8_page_cursor::{
    query_fingerprint, Page, PageCursorV1, PageError, SegmentSnapshot, SnapshotIdentity,
};
use crate::v8_wm_section::{
    map_segment_file, segment_from_bytes, OpenError, SegmentBytes, SegmentWm,
};
use auri_static_store::aurilex::{
    FileHeaderV1, SectionEntryV1, SEC_CODE_DICT, SEC_CODE_DICT_L0, SEC_RECORD_TABLE,
    SEC_SHORT_PREFIX_ROWS, SEC_SHORT_PREFIX_ROW_OFF, SEC_SHORT_PREFIX_SLOT, SEC_TEXT_POOL,
};

pub const RECORD_BYTES: usize = 16;
const L0_ENTRIES: usize = 27 + 676;
const SHORT_SLOTS: usize = 26 + 676;
const SLOT_ABSENT: u8 = 0xFF;
/// ADR-0014: inline rows carry `min(20, hi - lo)` entries (page padding follows).
pub const FIRST_SCREEN_K: usize = 20;
const CODE_DICT_PAGE: usize = 4096;
const WM_RANK_BYTES: u64 = 24;

#[inline]
fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
#[inline]
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
#[inline]
fn rd_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Smallest byte string greater than every string with prefix `p`; `None` = +∞.
pub fn prefix_successor(p: &[u8]) -> Option<Vec<u8>> {
    let mut out = p.to_vec();
    while let Some(last) = out.last_mut() {
        if *last != 0xFF {
            *last += 1;
            return Some(out);
        }
        out.pop();
    }
    None
}

/// Per-query accounting (design §10.3 Decoded Records / Logical Bytes Touched).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryStats {
    pub records_decoded: u32,
    pub wm_quantiles: u32,
    pub logical_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate<'a> {
    pub lex_ordinal: u32,
    pub frequency_q: u32,
    /// Bytes 0..4 of the record row: `group_id` (RECORD_ROW_V1) or `reading_offset` (V2).
    pub aux: u32,
    pub flags: u16,
    pub text: &'a str,
}

/// One `SHORT_PREFIX_ROWS` entry (ADR-0014 FirstScreenReady: inline text, no WM / payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineCandidate<'a> {
    pub rank: u32,
    pub lex_ordinal: u32,
    pub text: &'a str,
}

#[derive(Debug)]
pub enum QueryError {
    Open(OpenError),
    Page(PageError),
    CodeDict(&'static str),
    BadRecord(u32),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryError::Open(e) => write!(f, "open: {e}"),
            QueryError::Page(e) => write!(f, "page: {e}"),
            QueryError::CodeDict(m) => write!(f, "CODE_DICT: {m}"),
            QueryError::BadRecord(i) => write!(f, "record {i} out of bounds or not UTF-8"),
        }
    }
}

impl std::error::Error for QueryError {}

/// Owned V8FCDIC2 directory (L1 heads only; head pages and bodies stay in the map).
struct CodeDictIndex {
    base: usize,
    n: u32,
    b: u32,
    first_block: Vec<u32>,
    l1_heads: Vec<(u32, u8)>,
    l1_blob: Vec<u8>,
    heads_off: usize,
    body_off: usize,
}

impl CodeDictIndex {
    fn parse(s: &[u8], base: usize) -> Result<Self, QueryError> {
        if s.len() < 72 || &s[0..8] != b"V8FCDIC2" {
            return Err(QueryError::CodeDict("bad magic"));
        }
        let n = rd_u64(s, 8) as u32;
        let b = rd_u32(s, 16);
        let head_pages = rd_u32(s, 24) as usize;
        let l1_off = rd_u64(s, 32) as usize;
        let l1_len = rd_u64(s, 40) as usize;
        let heads_off = rd_u64(s, 48) as usize;
        let body_off = rd_u64(s, 56) as usize;
        let body_len = rd_u64(s, 64) as usize;
        if b == 0
            || head_pages == 0
            || l1_off + l1_len > s.len()
            || heads_off + head_pages * CODE_DICT_PAGE > s.len()
            || body_off + body_len > s.len()
        {
            return Err(QueryError::CodeDict("header offsets out of bounds"));
        }
        let l1 = &s[l1_off..l1_off + l1_len];
        if l1.len() < 4 + head_pages * 8 || rd_u32(l1, 0) as usize != head_pages {
            return Err(QueryError::CodeDict("L1 page count mismatch"));
        }
        let blob_base = 4 + head_pages * 8;
        let blob = &l1[blob_base..];
        let mut first_block = Vec::with_capacity(head_pages);
        let mut l1_heads = Vec::with_capacity(head_pages);
        for q in 0..head_pages {
            first_block.push(rd_u32(l1, 4 + q * 8));
            let so = rd_u32(l1, 8 + q * 8) as usize;
            let len = *blob
                .get(so)
                .ok_or(QueryError::CodeDict("L1 head out of bounds"))?;
            if so + 1 + len as usize > blob.len() {
                return Err(QueryError::CodeDict("L1 head out of bounds"));
            }
            l1_heads.push(((so + 1) as u32, len));
        }
        if first_block[0] != 0 || first_block.windows(2).any(|w| w[0] >= w[1]) {
            return Err(QueryError::CodeDict(
                "L1 first_block not strictly increasing",
            ));
        }
        Ok(Self {
            base,
            n,
            b,
            first_block,
            l1_heads,
            l1_blob: blob.to_vec(),
            heads_off,
            body_off,
        })
    }

    fn heap_bytes(&self) -> usize {
        self.first_block.len() * 4 + self.l1_heads.len() * 8 + self.l1_blob.len()
    }

    fn l1_head(&self, q: usize) -> &[u8] {
        let (o, l) = self.l1_heads[q];
        &self.l1_blob[o as usize..o as usize + l as usize]
    }

    fn entry<'p>(page: &'p [u8], k: usize, st: &mut QueryStats) -> (u32, &'p [u8]) {
        let o = rd_u16(page, 2 + 2 * k) as usize;
        let len = page[o + 4] as usize;
        st.logical_bytes += 2 + 5 + len as u64;
        (rd_u32(page, o), &page[o + 5..o + 5 + len])
    }

    /// lower_bound of `p` over the record-order code column.
    fn lb(&self, map: &[u8], p: &[u8], st: &mut QueryStats) -> u32 {
        let s = &map[self.base..];
        let (mut a, mut z) = (0usize, self.first_block.len());
        while a < z {
            let mid = (a + z) / 2;
            if self.l1_head(mid) < p {
                a = mid + 1;
            } else {
                z = mid;
            }
        }
        if a == 0 {
            return 0;
        }
        let qi = a - 1;
        let page =
            &s[self.heads_off + qi * CODE_DICT_PAGE..self.heads_off + (qi + 1) * CODE_DICT_PAGE];
        let count = rd_u16(page, 0) as usize;
        st.logical_bytes += 2;
        let (mut lo, mut hi) = (0usize, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if Self::entry(page, mid, st).1 < p {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let j = self.first_block[qi] + (lo.max(1) - 1) as u32;
        let (bo, head) = Self::entry(page, (j - self.first_block[qi]) as usize, st);
        let base = j * self.b;
        let cnt = (self.n - base).min(self.b);
        let mut cur = head.to_vec();
        if cur.as_slice() >= p {
            return base;
        }
        let mut pos = self.body_off + bo as usize;
        for t in 1..cnt {
            let h = s[pos];
            let (l, sl, hdr) = if h == 0xFF {
                (s[pos + 1] as usize, s[pos + 2] as usize, 3)
            } else {
                ((h >> 4) as usize, (h & 15) as usize, 1)
            };
            pos += hdr;
            cur.truncate(l);
            cur.extend_from_slice(&s[pos..pos + sl]);
            pos += sl;
            st.logical_bytes += (hdr + sl) as u64;
            if cur.as_slice() >= p {
                return base + t;
            }
        }
        ((j + 1) * self.b).min(self.n)
    }

    /// Code of record `i` (front-coded block decode).
    fn code_at(&self, map: &[u8], i: u32) -> Option<Vec<u8>> {
        if i >= self.n {
            return None;
        }
        let s = &map[self.base..];
        let j = i / self.b;
        let q = self.first_block.partition_point(|&fb| fb <= j) - 1;
        let page =
            &s[self.heads_off + q * CODE_DICT_PAGE..self.heads_off + (q + 1) * CODE_DICT_PAGE];
        let (bo, head) = Self::entry(
            page,
            (j - self.first_block[q]) as usize,
            &mut QueryStats::default(),
        );
        let mut cur = head.to_vec();
        let mut pos = self.body_off + bo as usize;
        for _ in 0..i % self.b {
            let h = s[pos];
            let (l, sl, hdr) = if h == 0xFF {
                (s[pos + 1] as usize, s[pos + 2] as usize, 3)
            } else {
                ((h >> 4) as usize, (h & 15) as usize, 1)
            };
            pos += hdr;
            cur.truncate(l);
            cur.extend_from_slice(&s[pos..pos + sl]);
            pos += sl;
        }
        Some(cur)
    }
}

/// One mapped AURILEX segment ready for prefix Top-K / paging.
pub struct V8Segment {
    map: Arc<SegmentBytes>,
    header: FileHeaderV1,
    sections: Vec<SectionEntryV1>,
    snapshot: Arc<SegmentSnapshot>,
    l0_off: usize,
    slot_off: usize,
    row_off_off: usize,
    row_off_count: usize,
    rows_off: usize,
    rows_len: usize,
    code_dict: CodeDictIndex,
    record_off: usize,
    record_count: usize,
    record_encoding: u16,
    text_off: usize,
    text_len: usize,
}

fn find(sections: &[SectionEntryV1], ty: u32) -> Result<&SectionEntryV1, QueryError> {
    sections
        .iter()
        .find(|s| s.section_type == ty)
        .ok_or(QueryError::Open(OpenError::MissingSection(ty)))
}

impl V8Segment {
    pub fn open(path: &Path) -> Result<Self, QueryError> {
        let (map, header, sections) = map_segment_file(path).map_err(QueryError::Open)?;
        Self::from_map(map, header, sections)
    }

    /// Open an in-memory image (built segments, tests).
    pub fn from_image(image: &[u8]) -> Result<Self, QueryError> {
        let (map, header, sections) = segment_from_bytes(image).map_err(QueryError::Open)?;
        Self::from_map(map, header, sections)
    }

    pub fn from_map(
        map: Arc<SegmentBytes>,
        header: FileHeaderV1,
        sections: Vec<SectionEntryV1>,
    ) -> Result<Self, QueryError> {
        let wm = Arc::new(
            SegmentWm::open_mapped(Arc::clone(&map), &sections).map_err(QueryError::Open)?,
        );
        let identity = SnapshotIdentity::new(
            header.segment_uuid,
            header.generation,
            header.order_policy_id,
            header.record_count,
        );
        let snapshot = SegmentSnapshot::from_wm(identity, wm)
            .map_err(QueryError::Page)?
            .pin();

        let l0 = find(&sections, SEC_CODE_DICT_L0)?;
        if (l0.length as usize) < L0_ENTRIES * 4 {
            return Err(QueryError::CodeDict("L0 too short"));
        }
        let slot = find(&sections, SEC_SHORT_PREFIX_SLOT)?;
        let row_off = find(&sections, SEC_SHORT_PREFIX_ROW_OFF)?;
        let rows = find(&sections, SEC_SHORT_PREFIX_ROWS)?;
        if (slot.length as usize) < SHORT_SLOTS || row_off.length < 2 {
            return Err(QueryError::CodeDict("short-prefix sections too short"));
        }
        let cd = find(&sections, SEC_CODE_DICT)?;
        let cd_range = cd.offset as usize..cd.end() as usize;
        let code_dict = CodeDictIndex::parse(&map[cd_range], cd.offset as usize)?;
        let rec = find(&sections, SEC_RECORD_TABLE)?;
        let text = find(&sections, SEC_TEXT_POOL)?;
        let record_count = rec.length as usize / RECORD_BYTES;
        if code_dict.n as u64 != header.record_count || record_count as u64 != header.record_count {
            return Err(QueryError::CodeDict(
                "record_count disagrees across sections",
            ));
        }
        Ok(Self {
            l0_off: l0.offset as usize,
            slot_off: slot.offset as usize,
            row_off_off: row_off.offset as usize,
            row_off_count: row_off.length as usize / 2,
            rows_off: rows.offset as usize,
            rows_len: rows.length as usize,
            code_dict,
            record_off: rec.offset as usize,
            record_count,
            record_encoding: rec.encoding,
            text_off: text.offset as usize,
            text_len: text.length as usize,
            map,
            header,
            sections,
            snapshot,
        })
    }

    pub fn map(&self) -> &Arc<SegmentBytes> {
        &self.map
    }
    pub fn record_encoding(&self) -> u16 {
        self.record_encoding
    }
    pub fn section(&self, ty: u32) -> Option<&SectionEntryV1> {
        self.sections.iter().find(|s| s.section_type == ty)
    }
    pub fn header(&self) -> &FileHeaderV1 {
        &self.header
    }
    pub fn sections(&self) -> &[SectionEntryV1] {
        &self.sections
    }
    pub fn snapshot(&self) -> &Arc<SegmentSnapshot> {
        &self.snapshot
    }
    pub fn len(&self) -> usize {
        self.record_count
    }
    pub fn is_empty(&self) -> bool {
        self.record_count == 0
    }

    /// Anonymous heap owned by this segment (excludes the mapping).
    pub fn heap_bytes(&self) -> usize {
        self.snapshot.wm().heap_payload_bytes() + self.code_dict.heap_bytes()
    }

    fn l0(&self, k: usize, st: &mut QueryStats) -> u32 {
        st.logical_bytes += 4;
        rd_u32(&self.map, self.l0_off + 4 * k)
    }

    fn short_lb(&self, p: &[u8], st: &mut QueryStats) -> u32 {
        match p {
            [] => 0,
            [x] => self.l0((x - b'a') as usize, st),
            [x, b'{'] => self.l0((x - b'a') as usize + 1, st),
            [x, y] => self.l0(27 + (x - b'a') as usize * 26 + (y - b'a') as usize, st),
            _ => unreachable!(),
        }
    }

    fn lb(&self, p: &[u8], st: &mut QueryStats) -> u32 {
        let short = p.len() <= 2
            && p.iter()
                .enumerate()
                .all(|(i, c)| c.is_ascii_lowercase() || (*c == b'{' && i + 1 == p.len()));
        if short {
            self.short_lb(p, st)
        } else {
            self.code_dict.lb(&self.map, p, st)
        }
    }

    /// Lex range `[lo, hi)` of codes with prefix `p`.
    pub fn prefix_range_with(&self, p: &[u8], st: &mut QueryStats) -> (u32, u32) {
        if p.is_empty() {
            return (0, self.record_count as u32);
        }
        let lo = self.lb(p, st);
        let hi = match prefix_successor(p) {
            Some(s) => self.lb(&s, st),
            None => self.record_count as u32,
        };
        (lo, hi.max(lo))
    }

    pub fn prefix_range(&self, p: &[u8]) -> (u32, u32) {
        self.prefix_range_with(p, &mut QueryStats::default())
    }

    /// FirstScreenReady path: inline Top-K row for a 1–2 letter `a..z` prefix.
    ///
    /// `None` = not a short prefix or no row (empty range); never touches WM or payload.
    pub fn first_screen(
        &self,
        p: &[u8],
        st: &mut QueryStats,
    ) -> Result<Option<Vec<InlineCandidate<'_>>>, QueryError> {
        let idx = match p {
            [x] if x.is_ascii_lowercase() => (x - b'a') as usize,
            [x, y] if x.is_ascii_lowercase() && y.is_ascii_lowercase() => {
                26 + (x - b'a') as usize * 26 + (y - b'a') as usize
            }
            _ => return Ok(None),
        };
        st.logical_bytes += 1;
        let slot = self.map[self.slot_off + idx];
        if slot == SLOT_ABSENT {
            return Ok(None);
        }
        let s = slot as usize;
        if s + 1 >= self.row_off_count {
            return Err(QueryError::CodeDict("short-prefix slot out of bounds"));
        }
        let ro = |k: usize| rd_u16(&self.map, self.row_off_off + 2 * k) as usize;
        let (start, end) = (ro(s), ro(s + 1));
        st.logical_bytes += 4;
        if start > end || end > self.rows_len {
            return Err(QueryError::CodeDict("short-prefix row out of bounds"));
        }
        let row = &self.map[self.rows_off + start..self.rows_off + end];
        let (lo, hi) = self.prefix_range_with(p, st);
        let count = FIRST_SCREEN_K.min((hi - lo) as usize);
        let mut out = Vec::with_capacity(count);
        let mut pos = 0;
        while out.len() < count {
            if pos + 9 > row.len() {
                return Err(QueryError::CodeDict("short-prefix row truncated"));
            }
            let len = row[pos + 8] as usize;
            let bytes = row
                .get(pos + 9..pos + 9 + len)
                .ok_or(QueryError::CodeDict("short-prefix text truncated"))?;
            out.push(InlineCandidate {
                rank: rd_u32(row, pos),
                lex_ordinal: rd_u32(row, pos + 4),
                text: std::str::from_utf8(bytes)
                    .map_err(|_| QueryError::CodeDict("short-prefix text not UTF-8"))?,
            });
            pos += 9 + len;
        }
        st.logical_bytes += pos as u64;
        Ok(Some(out))
    }

    pub fn code(&self, lex: u32) -> Option<Vec<u8>> {
        self.code_dict.code_at(&self.map, lex)
    }

    /// Lex range of records whose code equals `code` exactly.
    pub fn exact_range(&self, code: &[u8]) -> (u32, u32) {
        let mut st = QueryStats::default();
        let mut z = code.to_vec();
        z.push(0);
        let lo = self.code_dict.lb(&self.map, code, &mut st);
        let hi = self.code_dict.lb(&self.map, &z, &mut st);
        (lo, hi.max(lo))
    }

    /// EXACT_IDENTITY (code, text) → static lex ordinal (I1 resolver).
    pub fn resolve_identity(&self, code: &str, text: &str) -> Option<u32> {
        let (lo, hi) = self.exact_range(code.as_bytes());
        let mut st = QueryStats::default();
        (lo..hi).find(|&l| matches!(self.record_with(l, &mut st), Ok(c) if c.text == text))
    }

    pub fn record_with(&self, lex: u32, st: &mut QueryStats) -> Result<Candidate<'_>, QueryError> {
        let i = lex as usize;
        if i >= self.record_count {
            return Err(QueryError::BadRecord(lex));
        }
        let r =
            &self.map[self.record_off + i * RECORD_BYTES..self.record_off + (i + 1) * RECORD_BYTES];
        let aux = rd_u32(r, 0);
        let off = rd_u32(r, 4) as usize;
        let len = rd_u16(r, 8) as usize;
        let flags = rd_u16(r, 10);
        let frequency_q = rd_u32(r, 12);
        if off + len > self.text_len {
            return Err(QueryError::BadRecord(lex));
        }
        let bytes = &self.map[self.text_off + off..self.text_off + off + len];
        let text = std::str::from_utf8(bytes).map_err(|_| QueryError::BadRecord(lex))?;
        st.records_decoded += 1;
        st.logical_bytes += (RECORD_BYTES + len) as u64;
        Ok(Candidate {
            lex_ordinal: lex,
            frequency_q,
            aux,
            flags,
            text,
        })
    }

    /// Rank frequency of record `lex` (no text decode).
    pub fn frequency_q(&self, lex: u32) -> Option<u32> {
        let i = lex as usize;
        (i < self.record_count).then(|| rd_u32(&self.map, self.record_off + i * RECORD_BYTES + 12))
    }

    /// File extents a decode of `lex` reads: (record byte offset, text byte offset, text length).
    pub fn payload_extent(&self, lex: u32) -> Option<(usize, usize, usize)> {
        let i = lex as usize;
        if i >= self.record_count {
            return None;
        }
        let rec = self.record_off + i * RECORD_BYTES;
        let r = &self.map[rec..rec + RECORD_BYTES];
        Some((
            rec,
            self.text_off + rd_u32(r, 4) as usize,
            rd_u16(r, 8) as usize,
        ))
    }

    fn account_lex(&self, lex: &[u32], st: &mut QueryStats) {
        let levels = self.snapshot.wm().wm().bit_width() as u64;
        st.wm_quantiles += lex.len() as u32;
        st.logical_bytes += lex.len() as u64 * (levels * 2 * WM_RANK_BYTES + 4);
    }

    /// Top-K lex ordinals in static order (no payload decode).
    pub fn top_k_lex(&self, p: &[u8], k: usize, st: &mut QueryStats) -> Vec<u32> {
        let (lo, hi) = self.prefix_range_with(p, st);
        let out = self.snapshot.wm().top_k_lex(lo as usize, hi as usize, k);
        self.account_lex(&out, st);
        out
    }

    /// Top-K decoded candidates (design §4.5).
    pub fn top_k(
        &self,
        p: &[u8],
        k: usize,
    ) -> Result<(Vec<Candidate<'_>>, QueryStats), QueryError> {
        let mut st = QueryStats::default();
        let lex = self.top_k_lex(p, k, &mut st);
        let mut out = Vec::with_capacity(lex.len());
        for l in lex {
            out.push(self.record_with(l, &mut st)?);
        }
        Ok((out, st))
    }

    /// One page of decoded candidates under this segment's pinned snapshot (M4 cursor).
    pub fn read_page(
        &self,
        p: &[u8],
        limit: usize,
        cursor: Option<&PageCursorV1>,
    ) -> Result<(Vec<Candidate<'_>>, Option<PageCursorV1>, QueryStats), QueryError> {
        let mut st = QueryStats::default();
        let (lo, hi) = if cursor.is_none() {
            self.prefix_range_with(p, &mut st)
        } else {
            (0, 0)
        };
        let Page {
            lex_ordinals,
            next_cursor,
        } = self
            .snapshot
            .read_page(
                query_fingerprint(p),
                lo as usize,
                hi as usize,
                limit,
                cursor,
            )
            .map_err(QueryError::Page)?;
        self.account_lex(&lex_ordinals, &mut st);
        let mut out = Vec::with_capacity(lex_ordinals.len());
        for l in lex_ordinals {
            out.push(self.record_with(l, &mut st)?);
        }
        Ok((out, next_cursor, st))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/v8-wm-probe")
    }

    fn open_fixture() -> Option<V8Segment> {
        let p = fixture_root().join("phase3/segment.alx");
        p.is_file().then(|| V8Segment::open(&p).unwrap())
    }

    /// Sorted code column from the Phase-1 fixture (independent of CODE_DICT).
    fn fixture_codes() -> Vec<Vec<u8>> {
        let blob = std::fs::read(fixture_root().join("codes.nul")).unwrap();
        blob.split(|b| *b == 0)
            .take_while(|s| !s.is_empty())
            .map(|s| s.to_vec())
            .collect()
    }

    fn brute_range(codes: &[Vec<u8>], p: &[u8]) -> (u32, u32) {
        let lo = codes.partition_point(|c| c.as_slice() < p);
        let hi = match prefix_successor(p) {
            Some(s) => codes.partition_point(|c| c.as_slice() < s.as_slice()),
            None => codes.len(),
        };
        (lo as u32, hi as u32)
    }

    #[test]
    fn prefix_successor_edges() {
        assert_eq!(prefix_successor(b"az"), Some(b"a{".to_vec()));
        assert_eq!(prefix_successor(b"a\xFF"), Some(b"b".to_vec()));
        assert_eq!(prefix_successor(b"\xFF\xFF"), None);
        assert_eq!(prefix_successor(b""), None);
    }

    #[test]
    fn fixture_ranges_match_brute_force_all_short_and_sampled_long() {
        let Some(seg) = open_fixture() else { return };
        let codes = fixture_codes();
        assert_eq!(codes.len(), seg.len());
        // Every 1–2 letter prefix via L0 and CODE_DICT must agree with brute force.
        let mut prefixes: Vec<Vec<u8>> = (b'a'..=b'z').map(|c| vec![c]).collect();
        for x in b'a'..=b'z' {
            for y in b'a'..=b'z' {
                prefixes.push(vec![x, y]);
            }
        }
        for p in &prefixes {
            let want = brute_range(&codes, p);
            assert_eq!(
                seg.prefix_range(p),
                want,
                "L0 {:?}",
                String::from_utf8_lossy(p)
            );
            let mut st = QueryStats::default();
            let lo = seg.code_dict.lb(&seg.map, p, &mut st);
            let hi = seg
                .code_dict
                .lb(&seg.map, &prefix_successor(p).unwrap(), &mut st);
            assert_eq!((lo, hi), want, "CODE_DICT {:?}", String::from_utf8_lossy(p));
        }
        // Long prefixes: every 7919th code truncated to 3..=len, plus absent ones.
        for (i, c) in codes.iter().enumerate().step_by(7919) {
            for l in 3..=c.len() {
                let p = &c[..l];
                assert_eq!(seg.prefix_range(p), brute_range(&codes, p), "i={i} l={l}");
            }
        }
        for p in [
            &b"zzzzzz"[..],
            b"aaaaaaaaaaaa",
            b"qqq",
            b"vvv",
            b"zhongguoq",
        ] {
            assert_eq!(seg.prefix_range(p), brute_range(&codes, p));
        }
        assert_eq!(seg.prefix_range(b"zh"), (2_050_361, 2_165_669));
        assert_eq!(seg.prefix_range(b"zhong"), (2_119_887, 2_137_951));
    }

    #[test]
    fn fixture_top20_decoded_matches_oracle_and_stats_bounded() {
        let Some(seg) = open_fixture() else { return };
        assert_eq!(seg.snapshot().wm().heap_payload_bytes(), 0);
        for name in ["z", "zh"] {
            let v: serde_json::Value = serde_json::from_slice(
                &std::fs::read(fixture_root().join(format!("oracle/top20_{name}.json"))).unwrap(),
            )
            .unwrap();
            let (cands, st) = seg.top_k(name.as_bytes(), 20).unwrap();
            let want = v["top20"].as_array().unwrap();
            assert_eq!(cands.len(), want.len());
            for (c, w) in cands.iter().zip(want) {
                assert_eq!(c.lex_ordinal as u64, w["lex_ordinal"].as_u64().unwrap());
                assert_eq!(c.text, w["text"].as_str().unwrap());
            }
            assert_eq!(st.records_decoded, 20);
        }
        let (c50, st) = seg.top_k(b"z", 50).unwrap();
        assert_eq!(c50.len(), 50);
        assert_eq!(st.records_decoded, 50);
        assert!(st.logical_bytes <= 64 * 1024, "{st:?}");
        // Frequency monotone non-increasing (static order).
        assert!(c50.windows(2).all(|w| w[0].frequency_q >= w[1].frequency_q));
    }

    #[test]
    fn fixture_first_screen_matches_wm_top_k_for_every_short_prefix() {
        let Some(seg) = open_fixture() else { return };
        let mut rows = 0;
        for x in b'a'..=b'z' {
            for p in std::iter::once(vec![x]).chain((b'a'..=b'z').map(|y| vec![x, y])) {
                let (lo, hi) = seg.prefix_range(&p);
                let fs = seg.first_screen(&p, &mut QueryStats::default()).unwrap();
                let Some(fs) = fs else {
                    assert_eq!(lo, hi, "absent slot but non-empty {:?}", p);
                    continue;
                };
                rows += 1;
                let (want, _) = seg.top_k(&p, fs.len()).unwrap();
                assert_eq!(fs.len(), want.len().min(20));
                for (a, b) in fs.iter().zip(&want) {
                    assert_eq!((a.lex_ordinal, a.text), (b.lex_ordinal, b.text));
                }
            }
        }
        assert!(rows > 150);
        assert!(seg
            .first_screen(b"zho", &mut QueryStats::default())
            .unwrap()
            .is_none());
    }

    #[test]
    fn fixture_code_and_identity_roundtrip() {
        let Some(seg) = open_fixture() else { return };
        let codes = fixture_codes();
        for i in (0..codes.len()).step_by(997).chain([0, codes.len() - 1]) {
            let c = seg.code(i as u32).unwrap();
            assert_eq!(c, codes[i], "lex {i}");
            let text = seg
                .record_with(i as u32, &mut QueryStats::default())
                .unwrap()
                .text;
            let got = seg
                .resolve_identity(std::str::from_utf8(&c).unwrap(), text)
                .unwrap();
            // Same (code, text) may not repeat after dedup, so identity is unique.
            assert_eq!(got, i as u32);
        }
        assert_eq!(seg.code(seg.len() as u32), None);
        assert_eq!(seg.resolve_identity("zhege", "不存在的词"), None);
    }

    #[test]
    fn fixture_paging_stitches_to_top_k() {
        let Some(seg) = open_fixture() else { return };
        for p in [&b"zhong"[..], b"x", b"shi"] {
            let (want, _) = seg.top_k(p, 120).unwrap();
            let mut got = Vec::new();
            let mut cur = None;
            while got.len() < 120 {
                let (page, next, _) = seg.read_page(p, 25, cur.as_ref()).unwrap();
                got.extend(page.into_iter().map(|c| c.lex_ordinal));
                match next {
                    Some(n) => cur = Some(n),
                    None => break,
                }
            }
            got.truncate(120);
            assert_eq!(got, want.iter().map(|c| c.lex_ordinal).collect::<Vec<_>>());
        }
    }
}
