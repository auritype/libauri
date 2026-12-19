//! Production static lexicon: one AURILEX lexicon-profile segment behind the query surface
//! the decoder consumes (prefix / exact / single-char / filtered / initials Top-K).
//!
//! Every Top-K is a Wavelet Matrix `range_quantile` walk over the lex range, so results are
//! exact in `cmp_rank_fields` order without scanning. Prefix windows go through [`HotCache`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use auri_static_store::aurilex::constants::CMP_FREQ_LEN_CHARS_TEXT_CODE_V1;
use auri_static_store::aurilex::release::{resolve_release, ReleaseError};
use auri_static_store::aurilex::{
    encoding, SEC_CHAR_LEX, SEC_CHAR_RANK_TO_POS, SEC_CHAR_WM_BITS, SEC_CHAR_WM_META, SEC_INITIALS,
    SEC_RANK_TO_LEX, SEC_READING_POOL, SEC_WAVELET_BITS, SEC_WAVELET_META,
};

use crate::hot_cache::{HotCache, HotCandidate, LexicalWindowPolicy, SelectionClass};
use crate::v8_segment_build::{
    BuildOptions, LexEntry, INITIALS_MAGIC, INITIALS_VERSION, INITIAL_MAX_KEY_LEN,
    INITIAL_MIN_KEY_LEN, INITIAL_TOP_N, NO_READING,
};
use crate::v8_segment_query::{QueryError, QueryStats, V8Segment};
use crate::v8_wm_section::{prefetch_sections, SegmentWm};

/// Recall quality of a Top-K answer (ADR-0009).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryQuality {
    /// Full Top-K: K rows, or every row in range.
    Exact,
    /// True Top-j prefix (j < K).
    PartialExact(usize),
    /// A better row may be missing (scan budget exhausted).
    Degraded,
}

impl QueryQuality {
    pub fn weakest(self, other: Self) -> Self {
        if self == QueryQuality::Exact && other == QueryQuality::Exact {
            QueryQuality::Exact
        } else {
            QueryQuality::Degraded
        }
    }
}

#[derive(Debug)]
pub enum LexiconError {
    Release(ReleaseError),
    Query(QueryError),
    Profile(String),
    NotFound(PathBuf),
}

impl fmt::Display for LexiconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LexiconError::Release(e) => write!(f, "release: {e}"),
            LexiconError::Query(e) => write!(f, "segment: {e}"),
            LexiconError::Profile(m) => write!(f, "not a lexicon-profile segment: {m}"),
            LexiconError::NotFound(p) => write!(f, "no lexicon at {}", p.display()),
        }
    }
}

impl std::error::Error for LexiconError {}

impl From<QueryError> for LexiconError {
    fn from(e: QueryError) -> Self {
        LexiconError::Query(e)
    }
}

/// Ordinary Top-N exact query: blocks up to this many rows use record-direct sort;
/// larger blocks fall back to WM quantiles. **Not** the Atomic full-enumeration path.
/// Independent of [`SINGLE_SYLLABLE_ENUM_LIMIT`] (same numeric value today; do not `#define` one from the other).
pub const EXACT_DIRECT_MAX_ROWS: u32 = 4096;
/// Product cap for Atomic complete enumeration (`exact_block_top(k=block_len)`).
/// Independent of [`EXACT_DIRECT_MAX_ROWS`]. Must stay ≤ verified `exact_block_top` workset.
pub const SINGLE_SYLLABLE_ENUM_LIMIT: usize = 4096;
/// Distinct homophone blocks kept materialized (one keystroke touches a handful of syllables).
const EXACT_CACHE_CAPACITY: usize = 512;

/// Result of Atomic exact-block enumeration (LexicalEnumerationOrder + completeness).
#[derive(Clone, Debug)]
pub struct ExactBlockEnumeration {
    pub candidates: Vec<HotCandidate>,
    /// `Complete` only when `block_len ≤ ENUM` and full-block `exact_block_top` succeeded.
    pub complete: bool,
    pub limit_exceeded: bool,
    pub raw_block_count: usize,
    pub valid_record_count: usize,
    pub duplicate_surface_count: usize,
    pub materialized_candidate_count: usize,
}
const MAX_PREFIX_RESULT: usize = LexicalWindowPolicy::DEFAULT.max_prefix_result;
const FILTERED_SCAN_ROW_BUDGET: usize = LexicalWindowPolicy::DEFAULT.filtered_scan_budget;

/// Shared decode of one static row: keep sees the same py/text that materialize owns.
///
/// Discipline (ISSUE `v8-prefix-filtered-reject-all` / ranking-correctness rule):
/// - one authoritative decode path — never peek then `candidate(lex)` again;
/// - [`Self::materialize_view`] must consume this view (no second code/text decode);
/// - reading (units/alt) is filled only at materialize time.
#[derive(Debug)]
struct CandidateView<'a> {
    #[allow(dead_code)] // identity for tests / future diagnostics
    lex: u32,
    pinyin: String,
    text: &'a str,
    freq: u16,
    aux: u32,
}

impl<'a> CandidateView<'a> {
    #[inline]
    fn pinyin(&self) -> &str {
        &self.pinyin
    }
    #[inline]
    fn text(&self) -> &str {
        self.text
    }
}

/// Counters for filtered prefix walks (microbench / tests; no user text).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilteredScanStats {
    pub logical_rows_scanned: usize,
    pub keep_called: usize,
    pub keep_accepted: usize,
    pub views_decoded: usize,
    pub candidates_materialized: usize,
}

#[inline]
fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
#[inline]
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn is_query(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase())
}

/// Segment path for `path`: a `.alx` file, or a release root (`manifest.json` → segment).
pub fn resolve_segment_path(path: &Path) -> Result<PathBuf, LexiconError> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    if path
        .join(auri_static_store::aurilex::release::MANIFEST_FILE)
        .is_file()
    {
        return resolve_release(path)
            .map(|(_, p)| p)
            .map_err(LexiconError::Release);
    }
    Err(LexiconError::NotFound(path.to_path_buf()))
}

pub struct V8Lexicon {
    seg: V8Segment,
    path: Option<PathBuf>,
    chars: SegmentWm,
    char_lex: (usize, usize),
    initials: (usize, usize, usize),
    readings: (usize, usize),
    generation: u64,
    hot_cache: Mutex<HotCache>,
    /// Homophone blocks, kept apart from `hot_cache` so an exact block never answers a prefix query.
    exact_cache: Mutex<HotCache>,
}

impl V8Lexicon {
    /// Open a segment file or release root and start RankHot prefetch.
    pub fn open(path: &Path) -> Result<Self, LexiconError> {
        let seg_path = resolve_segment_path(path)?;
        let seg = V8Segment::open(&seg_path)?;
        let mut lex = Self::from_segment(seg)?;
        if let Some(m) = lex.seg.map().mmap() {
            let _ = prefetch_sections(
                m,
                lex.seg.sections(),
                &[
                    SEC_WAVELET_META,
                    SEC_WAVELET_BITS,
                    SEC_RANK_TO_LEX,
                    SEC_CHAR_LEX,
                    SEC_CHAR_WM_META,
                    SEC_CHAR_WM_BITS,
                    SEC_CHAR_RANK_TO_POS,
                ],
            );
        }
        lex.path = Some(seg_path);
        Ok(lex)
    }

    pub fn from_image(image: &[u8]) -> Result<Self, LexiconError> {
        Self::from_segment(V8Segment::from_image(image)?)
    }

    pub fn from_entries(entries: Vec<LexEntry>) -> Result<Self, LexiconError> {
        let built = crate::v8_segment_build::build_segment(entries, &BuildOptions::default())
            .map_err(|e| LexiconError::Profile(e.to_string()))?;
        Self::from_image(&built.image)
    }

    fn from_segment(seg: V8Segment) -> Result<Self, LexiconError> {
        let h = seg.header();
        if h.comparator_id != CMP_FREQ_LEN_CHARS_TEXT_CODE_V1 {
            return Err(LexiconError::Profile(format!(
                "comparator_id {}",
                h.comparator_id
            )));
        }
        if seg.record_encoding() != encoding::RECORD_ROW_V2 {
            return Err(LexiconError::Profile(format!(
                "record encoding {}",
                seg.record_encoding()
            )));
        }
        let span = |ty: u32| {
            seg.section(ty)
                .map(|s| (s.offset as usize, s.length as usize))
                .ok_or_else(|| LexiconError::Profile(format!("missing section 0x{ty:04x}")))
        };
        let char_lex = span(SEC_CHAR_LEX)?;
        let readings = span(SEC_READING_POOL)?;
        let (i_off, i_len) = span(SEC_INITIALS)?;
        let chars = SegmentWm::open_mapped_with(
            Arc::clone(seg.map()),
            seg.sections(),
            [SEC_CHAR_WM_META, SEC_CHAR_WM_BITS, SEC_CHAR_RANK_TO_POS],
        )
        .map_err(|e| LexiconError::Query(QueryError::Open(e)))?;
        if chars.wm().len() != char_lex.1 / 4 {
            return Err(LexiconError::Profile(
                "CHAR_LEX / CHAR_WM length mismatch".into(),
            ));
        }
        let map: &[u8] = seg.map();
        let ini = &map[i_off..i_off + i_len];
        if i_len < 16 || &ini[0..8] != INITIALS_MAGIC || rd_u32(ini, 8) != INITIALS_VERSION {
            return Err(LexiconError::Profile("bad INITIALS header".into()));
        }
        let i_count = rd_u32(ini, 12) as usize;
        if 16 + i_count * 4 > i_len {
            return Err(LexiconError::Profile(
                "INITIALS directory out of bounds".into(),
            ));
        }
        let generation = u64::from_le_bytes(h.segment_uuid[0..8].try_into().unwrap())
            ^ h.generation.rotate_left(32);
        Ok(Self {
            seg,
            path: None,
            chars,
            char_lex,
            initials: (i_off, i_len, i_count),
            readings,
            generation,
            hot_cache: Mutex::new(HotCache::with_default_capacity()),
            exact_cache: Mutex::new(HotCache::new(EXACT_CACHE_CAPACITY)),
        })
    }

    pub fn segment(&self) -> &V8Segment {
        &self.seg
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn entry_count(&self) -> usize {
        self.seg.len()
    }

    /// Cache identity: changes with every distinct segment.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn bytes(&self) -> &[u8] {
        self.seg.map()
    }

    fn reading(&self, off: u32) -> (Vec<u8>, Vec<u8>) {
        if off == NO_READING {
            return (Vec::new(), Vec::new());
        }
        let (base, len) = self.readings;
        let o = off as usize;
        if o + 3 > len {
            return (Vec::new(), Vec::new());
        }
        let b = &self.bytes()[base..base + len];
        let ul = b[o] as usize;
        let al = rd_u16(b, o + 1) as usize;
        let s = o + 3;
        if s + ul + al > len {
            return (Vec::new(), Vec::new());
        }
        (b[s..s + ul].to_vec(), b[s + ul..s + ul + al].to_vec())
    }

    /// Borrowed reading-unit bytes for `aux` offset (no allocation).
    ///
    /// Section layout: `[n_units: u8][alt_len: u16][units…][alt…]`. One unit byte per
    /// syllable: `len | tone << 4 | alt << 7`, and `Σlen == code.len()`.
    /// Empty slice = row carries no readable segmentation (callers must not guess).
    fn reading_units(&self, off: u32) -> &[u8] {
        if off == NO_READING {
            return &[];
        }
        let (base, len) = self.readings;
        let o = off as usize;
        if o + 3 > len {
            return &[];
        }
        let b = &self.bytes()[base..base + len];
        let ul = b[o] as usize;
        let al = rd_u16(b, o + 1) as usize;
        let s = o + 3;
        if s + ul + al > len {
            return &[];
        }
        &b[s..s + ul]
    }

    /// Surface text of row `lex` (lex order = code order).
    pub fn text(&self, lex: u32) -> Option<&str> {
        self.seg
            .record_with(lex, &mut QueryStats::default())
            .ok()
            .map(|c| c.text)
    }

    /// Authoritative decode of one static row for keep + materialize (single path).
    ///
    /// `pinyin` / `text` are the same normative strings that end up on [`HotCandidate`].
    /// Reading bytes are deferred until [`Self::materialize_view`] so reject paths skip
    /// units/alt allocation — not a second decoder.
    fn candidate_view(&self, lex: u32) -> Option<CandidateView<'_>> {
        let code = String::from_utf8(self.seg.code(lex)?).ok()?;
        self.candidate_view_with_code(lex, code)
    }

    fn candidate_view_with_code(&self, lex: u32, code: String) -> Option<CandidateView<'_>> {
        let c = self.seg.record_with(lex, &mut QueryStats::default()).ok()?;
        Some(CandidateView {
            lex,
            pinyin: code,
            text: c.text,
            freq: c.frequency_q.min(u16::MAX as u32) as u16,
            aux: c.aux,
        })
    }

    /// Consume a view into [`HotCandidate`] without re-resolving `lex` for py/text.
    fn materialize_view(&self, view: CandidateView<'_>) -> HotCandidate {
        let (units, alt) = self.reading(view.aux);
        HotCandidate::from_static_row(view.text.to_string(), view.pinyin, view.freq, units, alt)
    }

    /// Materialize one static row (view → HotCandidate on the same decode).
    pub fn candidate(&self, lex: u32) -> Option<HotCandidate> {
        Some(self.materialize_view(self.candidate_view(lex)?))
    }

    /// Materialize a row whose code the caller already knows (skips the code-dictionary decode).
    fn candidate_with_code(&self, lex: u32, code: String) -> Option<HotCandidate> {
        Some(self.materialize_view(self.candidate_view_with_code(lex, code)?))
    }

    fn materialize(&self, lex: impl IntoIterator<Item = u32>) -> Vec<HotCandidate> {
        lex.into_iter().filter_map(|l| self.candidate(l)).collect()
    }

    fn top_in(&self, lo: u32, hi: u32, k: usize) -> Vec<HotCandidate> {
        self.materialize(
            self.seg
                .snapshot()
                .wm()
                .top_k_lex(lo as usize, hi as usize, k),
        )
    }

    /// `pinyin` is some row's exact code.
    pub fn contains_exact(&self, pinyin: &str) -> bool {
        if !is_query(pinyin) {
            return false;
        }
        let (lo, hi) = self.seg.exact_range(pinyin.as_bytes());
        lo < hi
    }

    /// Prefix Top-`n` (`n` capped at 2048), cached per `(prefix, n)`.
    pub fn query_prefix_quality_n(
        &self,
        prefix: &str,
        n: usize,
    ) -> (Vec<HotCandidate>, QueryQuality) {
        if !is_query(prefix) {
            return (Vec::new(), QueryQuality::Exact);
        }
        let k = n.min(MAX_PREFIX_RESULT);
        if k == 0 {
            return (Vec::new(), QueryQuality::Exact);
        }
        if let Some(hit) = self.hot_cache.lock().unwrap().get_class(
            self.generation,
            0,
            prefix,
            SelectionClass::Any,
            k,
        ) {
            return (hit, QueryQuality::Exact);
        }
        let (lo, hi) = self.seg.prefix_range(prefix.as_bytes());
        let out = self.top_in(lo, hi, k);
        self.hot_cache.lock().unwrap().insert_class(
            self.generation,
            0,
            prefix,
            SelectionClass::Any,
            k,
            out.clone(),
        );
        (out, QueryQuality::Exact)
    }

    /// Homophone block of `pinyin` (exact code), Top-`n`, cached per `(pinyin, n)`.
    ///
    /// Ordinary Top-N path: may use WM when `block_len > EXACT_DIRECT_MAX_ROWS`.
    /// Atomic complete enumeration must use [`enumerate_exact_block`] instead.
    pub fn query_exact_quality_n(
        &self,
        pinyin: &str,
        n: usize,
    ) -> (Vec<HotCandidate>, QueryQuality) {
        let k = n;
        if k == 0 || !is_query(pinyin) {
            return (Vec::new(), QueryQuality::Exact);
        }
        // Short-circuit nonexistent keys straight against mmap before taking
        // `exact_cache`'s lock or polluting its 512-entry LRU with empty rows.
        let (lo, hi) = self.seg.exact_range(pinyin.as_bytes());
        if lo >= hi {
            return (Vec::new(), QueryQuality::Exact);
        }
        if let Some(hit) = self.exact_cache.lock().unwrap().get_class(
            self.generation,
            0,
            pinyin,
            SelectionClass::Any,
            k,
        ) {
            return (hit, QueryQuality::Exact);
        }
        let out = self.exact_top_in(lo, hi, pinyin, k);
        self.exact_cache.lock().unwrap().insert_class(
            self.generation,
            0,
            pinyin,
            SelectionClass::Any,
            k,
            out.clone(),
        );
        (out, QueryQuality::Exact)
    }

    /// Atomic complete enumeration: `exact_block_top(k=block_len)`, never WM.
    ///
    /// Dedup key = exact UTF-8 surface (first occurrence in LexicalEnumerationOrder kept).
    /// Multi-character rows in the exact block are retained.
    pub fn enumerate_exact_block(&self, pinyin: &str) -> ExactBlockEnumeration {
        self.enumerate_exact_block_with_limit(pinyin, SINGLE_SYLLABLE_ENUM_LIMIT)
    }

    /// 与 [`enumerate_exact_block`](Self::enumerate_exact_block) 相同，但由调用方给定
    /// 完整性上限；用于验证截断行为和诊断异常大块。
    pub fn enumerate_exact_block_with_limit(
        &self,
        pinyin: &str,
        limit: usize,
    ) -> ExactBlockEnumeration {
        let empty = |complete: bool, limit_exceeded: bool, raw: usize| ExactBlockEnumeration {
            candidates: Vec::new(),
            complete,
            limit_exceeded,
            raw_block_count: raw,
            valid_record_count: 0,
            duplicate_surface_count: 0,
            materialized_candidate_count: 0,
        };
        if !is_query(pinyin) {
            return empty(false, false, 0);
        }
        let (lo, hi) = self.seg.exact_range(pinyin.as_bytes());
        if lo >= hi {
            return empty(true, false, 0);
        }
        let raw = (hi - lo) as usize;
        if raw > limit {
            return empty(false, true, raw);
        }
        // Complete path: full-block direct order — independent of DIRECT/WM switch.
        let lex_ids = self.exact_block_top(lo, hi, raw);
        let mut valid = 0usize;
        let mut dup = 0usize;
        let mut seen = std::collections::HashSet::new();
        let mut candidates = Vec::with_capacity(lex_ids.len());
        for l in lex_ids {
            let Some(c) = self.candidate_with_code(l, pinyin.to_string()) else {
                continue;
            };
            valid += 1;
            if !seen.insert(c.text.clone()) {
                dup += 1;
                continue;
            }
            candidates.push(c);
        }
        let materialized = candidates.len();
        ExactBlockEnumeration {
            candidates,
            complete: true,
            limit_exceeded: false,
            raw_block_count: raw,
            valid_record_count: valid,
            duplicate_surface_count: dup,
            materialized_candidate_count: materialized,
        }
    }

    /// Exact-code row count `[lo, hi)` without materializing.
    pub fn exact_block_len(&self, pinyin: &str) -> usize {
        if !is_query(pinyin) {
            return 0;
        }
        let (lo, hi) = self.seg.exact_range(pinyin.as_bytes());
        hi.saturating_sub(lo) as usize
    }

    fn exact_top(&self, pinyin: &str, k: usize) -> Vec<HotCandidate> {
        let (lo, hi) = self.seg.exact_range(pinyin.as_bytes());
        if lo >= hi {
            return Vec::new();
        }
        self.exact_top_in(lo, hi, pinyin, k)
    }

    fn exact_top_in(&self, lo: u32, hi: u32, pinyin: &str, k: usize) -> Vec<HotCandidate> {
        let lex = if hi - lo <= EXACT_DIRECT_MAX_ROWS {
            self.exact_block_top(lo, hi, k)
        } else {
            self.seg
                .snapshot()
                .wm()
                .top_k_lex(lo as usize, hi as usize, k)
        };
        lex.into_iter()
            .filter_map(|l| self.candidate_with_code(l, pinyin.to_string()))
            .collect()
    }

    /// Top-`k` of one exact-code block `[lo, hi)` in LexicalEnumerationOrder (`(!freq, chars, text)`).
    ///
    /// Frequency decides almost every comparison, so only the `k` most frequent rows (plus the
    /// k-th row's frequency ties) get the full `(chars, text)` key.
    pub fn exact_block_top(&self, lo: u32, hi: u32, k: usize) -> Vec<u32> {
        let mut by_freq: Vec<(u32, u32)> = (lo..hi)
            .filter_map(|l| Some((!self.seg.frequency_q(l)?, l)))
            .collect();
        if by_freq.len() > k {
            by_freq.select_nth_unstable(k - 1);
            let cut = by_freq[k - 1].0;
            let mut keep = k;
            for i in k..by_freq.len() {
                if by_freq[i].0 == cut {
                    by_freq.swap(keep, i);
                    keep += 1;
                }
            }
            by_freq.truncate(keep);
        }
        let mut st = QueryStats::default();
        let mut rows: Vec<(u32, u32, &str, u32)> = by_freq
            .into_iter()
            .filter_map(|(f, l)| {
                let text = self.seg.record_with(l, &mut st).ok()?.text;
                Some((f, text.chars().count() as u32, text, l))
            })
            .collect();
        rows.sort_unstable_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
        rows.truncate(k);
        rows.into_iter().map(|r| r.3).collect()
    }

    fn single_chars(&self, prefix: &str, k: usize) -> Vec<HotCandidate> {
        let (lo, hi) = self.seg.prefix_range(prefix.as_bytes());
        let (base, len) = self.char_lex;
        let b = &self.bytes()[base..base + len];
        let at = |i: usize| rd_u32(b, i * 4);
        let lb = |x: u32| {
            let (mut a, mut z) = (0usize, len / 4);
            while a < z {
                let m = (a + z) / 2;
                if at(m) < x {
                    a = m + 1;
                } else {
                    z = m;
                }
            }
            a
        };
        let (a, z) = (lb(lo), lb(hi));
        let pos = self.chars.top_k_lex(a, z, k);
        self.materialize(pos.into_iter().map(|p| at(p as usize)))
    }

    /// Complete single-character enumeration for one exact syllable code via `SEC_CHAR_LEX`.
    ///
    /// Binary-searches `SEC_CHAR_LEX` for `[lo, hi)` so multi-character homophone phrases are
    /// never touched, while returning the exact complete single-char set in `(!freq, text)` order.
    pub fn enumerate_single_chars_for_syllable(&self, pinyin: &str) -> Vec<HotCandidate> {
        if !is_query(pinyin) {
            return Vec::new();
        }
        let (lo, hi) = self.seg.exact_range(pinyin.as_bytes());
        if lo >= hi {
            return Vec::new();
        }
        let (base, len) = self.char_lex;
        let b = &self.bytes()[base..base + len];
        let at = |i: usize| rd_u32(b, i * 4);
        let lb = |x: u32| {
            let (mut a, mut z) = (0usize, len / 4);
            while a < z {
                let m = (a + z) / 2;
                if at(m) < x {
                    a = m + 1;
                } else {
                    z = m;
                }
            }
            a
        };
        let (a, z) = (lb(lo), lb(hi));
        let mut out: Vec<HotCandidate> = (a..z)
            .filter_map(|i| self.candidate_with_code(at(i), pinyin.to_string()))
            .collect();
        out.sort_by(|x, y| y.freq.cmp(&x.freq).then_with(|| x.text.cmp(&y.text)));
        let mut seen = std::collections::HashSet::with_capacity(out.len());
        out.retain(|c| seen.insert(c.text.clone()));
        out
    }

    /// Zero-cache Top-`n` distinct single-character rows whose code starts with
    /// `prefix` and passes `keep(pinyin, text)`, streamed directly from mmap'd
    /// `SEC_CHAR_LEX` / `SEC_CHAR_WM` in `(!freq, code.len(), text)` order.
    pub fn query_single_chars_top_n<F>(
        &self,
        prefix: &str,
        n: usize,
        mut keep: F,
    ) -> Vec<HotCandidate>
    where
        F: FnMut(&str, &str) -> bool,
    {
        if n == 0 || !is_query(prefix) {
            return Vec::new();
        }
        let (lo, hi) = self.seg.prefix_range(prefix.as_bytes());
        if lo >= hi {
            return Vec::new();
        }
        let (base, len) = self.char_lex;
        let b = &self.bytes()[base..base + len];
        let at = |i: usize| rd_u32(b, i * 4);
        let lb = |x: u32| {
            let (mut a, mut z) = (0usize, len / 4);
            while a < z {
                let m = (a + z) / 2;
                if at(m) < x {
                    a = m + 1;
                } else {
                    z = m;
                }
            }
            a
        };
        let (a, z) = (lb(lo), lb(hi));
        let span = z.saturating_sub(a);
        let mut out = Vec::with_capacity(n.min(span));
        let mut seen = std::collections::HashSet::with_capacity(n.min(span));
        let r2l = self.chars.rank_to_lex();
        for i in 0..span {
            let Some(rank) = self.chars.range_quantile(a, z, i) else {
                break;
            };
            let pos = r2l[rank as usize] as usize;
            let lex = at(pos);
            let Some(view) = self.candidate_view(lex) else {
                continue;
            };
            if !keep(&view.pinyin, view.text) || !seen.insert(view.text.to_string()) {
                continue;
            }
            out.push(self.materialize_view(view));
            if out.len() >= n {
                break;
            }
        }
        out
    }

    /// Prefix Top-`n` restricted to a selection class, cached per `(prefix, class, k)`.
    pub fn query_prefix_class(
        &self,
        prefix: &str,
        n: usize,
        class: SelectionClass,
    ) -> Vec<HotCandidate> {
        if !is_query(prefix) {
            return Vec::new();
        }
        let k = n.max(HotCache::OVERFETCH_COUNT).min(MAX_PREFIX_RESULT);
        if let Some(hit) =
            self.hot_cache
                .lock()
                .unwrap()
                .get_ref_class(self.generation, 0, prefix, class, k)
        {
            return hit.iter().take(n).cloned().collect();
        }
        let out = match class {
            SelectionClass::SingleChar => self.single_chars(prefix, k),
            SelectionClass::Any => self.query_prefix_quality_n(prefix, k).0,
        };
        self.hot_cache.lock().unwrap().insert_class(
            self.generation,
            0,
            prefix,
            class,
            k,
            out.clone(),
        );
        out.into_iter().take(n).collect()
    }

    /// Ranked prefix walk keeping rows where `keep(pinyin, text, units)`; at most
    /// [`FILTERED_SCAN_ROW_BUDGET`] rows are visited (`Degraded` when cut short).
    ///
    /// `units` is the row's borrowed syllable segmentation (one byte per syllable,
    /// `len | tone << 4 | alt << 7`, `Σlen == pinyin.len()`); empty = unitless row.
    /// It is a zero-copy slice, so rejected rows still pay only the view decode.
    /// Accepted rows materialize from the **same** view — never a second `candidate(lex)`.
    pub fn query_prefix_filtered_quality<F>(
        &self,
        prefix: &str,
        n: usize,
        keep: F,
    ) -> (Vec<HotCandidate>, QueryQuality)
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        self.query_prefix_filtered_quality_stats(prefix, n, keep).0
    }

    /// Same as [`Self::query_prefix_filtered_quality`], plus scan counters (microbench / tests).
    pub fn query_prefix_filtered_quality_stats<F>(
        &self,
        prefix: &str,
        n: usize,
        keep: F,
    ) -> ((Vec<HotCandidate>, QueryQuality), FilteredScanStats)
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        self.query_prefix_filtered_quality_stats_capped(prefix, n, FILTERED_SCAN_ROW_BUDGET, keep)
    }

    /// Like [`Self::query_prefix_filtered_quality_stats`], but visit at most
    /// `max_scan.min(FILTERED_SCAN_ROW_BUDGET)` rows. Side-car callers (ROW3
    /// prefix completion) pass a soft cap; the main-path constant is unchanged.
    pub fn query_prefix_filtered_quality_stats_capped<F>(
        &self,
        prefix: &str,
        n: usize,
        max_scan: usize,
        mut keep: F,
    ) -> ((Vec<HotCandidate>, QueryQuality), FilteredScanStats)
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        let mut stats = FilteredScanStats::default();
        if n == 0 || !is_query(prefix) {
            return ((Vec::new(), QueryQuality::Exact), stats);
        }
        let (lo, hi) = self.seg.prefix_range(prefix.as_bytes());
        let (lo, hi) = (lo as usize, hi as usize);
        let wm = self.seg.snapshot().wm();
        let r2l = wm.rank_to_lex();
        let mut out = Vec::new();
        let total = hi - lo;
        let visit = total.min(max_scan.min(FILTERED_SCAN_ROW_BUDGET));
        for i in 0..visit {
            let Some(rank) = wm.range_quantile(lo, hi, i) else {
                break;
            };
            stats.logical_rows_scanned += 1;
            let Some(view) = self.candidate_view(r2l[rank as usize]) else {
                continue;
            };
            stats.views_decoded += 1;
            stats.keep_called += 1;
            let units = self.reading_units(view.aux);
            if !keep(view.pinyin(), view.text(), units) {
                continue;
            }
            stats.keep_accepted += 1;
            out.push(self.materialize_view(view));
            stats.candidates_materialized += 1;
            if out.len() >= n {
                return ((out, QueryQuality::Exact), stats);
            }
        }
        let q = if visit < total {
            QueryQuality::Degraded
        } else {
            QueryQuality::Exact
        };
        ((out, q), stats)
    }

    /// Reference oracle: materialize every visited row then keep (pre–shared-view cost model).
    ///
    /// Result set / order / quality MUST match [`Self::query_prefix_filtered_quality`].
    #[cfg(test)]
    fn query_prefix_filtered_reference<F>(
        &self,
        prefix: &str,
        n: usize,
        mut keep: F,
    ) -> (Vec<HotCandidate>, QueryQuality)
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        if n == 0 || !is_query(prefix) {
            return (Vec::new(), QueryQuality::Exact);
        }
        let (lo, hi) = self.seg.prefix_range(prefix.as_bytes());
        let (lo, hi) = (lo as usize, hi as usize);
        let wm = self.seg.snapshot().wm();
        let r2l = wm.rank_to_lex();
        let mut out = Vec::new();
        let total = hi - lo;
        let visit = total.min(FILTERED_SCAN_ROW_BUDGET);
        for i in 0..visit {
            let Some(rank) = wm.range_quantile(lo, hi, i) else {
                break;
            };
            let Some(c) = self.candidate(r2l[rank as usize]) else {
                continue;
            };
            if keep(&c.pinyin, &c.text, &c.units) {
                out.push(c);
                if out.len() >= n {
                    return (out, QueryQuality::Exact);
                }
            }
        }
        let q = if visit < total {
            QueryQuality::Degraded
        } else {
            QueryQuality::Exact
        };
        (out, q)
    }

    /// Abbreviation → Top-N whole words (`None` = key length outside the index policy).
    pub fn query_abbrev_wholes_index(&self, abbrev: &str, n: usize) -> Option<Vec<HotCandidate>> {
        if n == 0 {
            return Some(Vec::new());
        }
        if !(INITIAL_MIN_KEY_LEN..=INITIAL_MAX_KEY_LEN).contains(&abbrev.len()) {
            return None;
        }
        let n = n.min(INITIAL_TOP_N);
        let Some(rows) = self.initials_rows(abbrev) else {
            // 2–4 and 8–16 letter keys are complete; only unindexed 5–7 letter keys fall back.
            return if (5..=7).contains(&abbrev.len()) {
                None
            } else {
                Some(Vec::new())
            };
        };
        Some(
            self.materialize(rows)
                .into_iter()
                .filter(|c| c.text.chars().count() >= 2)
                .take(n)
                .collect(),
        )
    }

    fn initials_rows(&self, abbrev: &str) -> Option<Vec<u32>> {
        let (base, len, count) = self.initials;
        // An empty/malformed INITIALS section must not index past its record table.
        if count == 0 || 16 + count.saturating_mul(4) > len {
            return None;
        }
        let b = &self.bytes()[base..base + len];
        let rec = |i: usize| -> Option<(&[u8], usize)> {
            let off = rd_u32(b, 16 + i * 4) as usize;
            let kl = *b.get(off)? as usize;
            Some((b.get(off + 1..off + 1 + kl)?, off + 1 + kl))
        };
        let key = abbrev.as_bytes();
        let (mut lo, mut hi) = (0usize, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if rec(mid)?.0 < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= count {
            return None;
        }
        let (k, rows_at) = rec(lo)?;
        if k != key {
            return None;
        }
        let rows = rd_u16(b, rows_at) as usize;
        let start = rows_at + 2;
        if start + rows * 4 > len {
            return None;
        }
        Some((0..rows).map(|i| rd_u32(b, start + i * 4)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex() -> V8Lexicon {
        V8Lexicon::from_entries(vec![
            LexEntry::new("ni", "你", 900).with_syllables(&[2]),
            LexEntry::new("nin", "您", 500).with_syllables(&[3]),
            LexEntry::new("nide", "你的", 950).with_syllables(&[2, 2]),
            LexEntry::new("nihao", "你好", 940).with_syllables(&[2, 3]),
            LexEntry::new("neirong", "内容", 930).with_syllables(&[3, 4]),
            LexEntry::new("na", "那", 920).with_units(vec![0x02 | (4 << 4) | 0x80], vec![1, 3]),
        ])
        .unwrap()
    }

    #[test]
    fn prefix_exact_class_filtered_and_initials() {
        let l = lex();
        let top: Vec<String> = l
            .query_prefix_quality_n("n", 3)
            .0
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(top, vec!["你的", "你好", "内容"]);
        let ex = l.query_exact_quality_n("ni", 10).0;
        assert_eq!(ex.len(), 1);
        assert_eq!(
            (ex[0].text.as_str(), ex[0].pinyin.as_str(), ex[0].freq),
            ("你", "ni", 900)
        );
        assert_eq!(ex[0].units, vec![2]);
        let singles: Vec<String> = l
            .query_prefix_class("n", 3, SelectionClass::SingleChar)
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(singles, vec!["那", "你", "您"]);
        let na = l.query_exact_quality_n("na", 1).0.remove(0);
        assert_eq!(
            (na.units, na.alt),
            (vec![0x02 | (4 << 4) | 0x80], vec![1, 3])
        );
        let (two, q) = l.query_prefix_filtered_quality("ni", 5, |_, t, _| t.chars().count() == 2);
        assert_eq!(q, QueryQuality::Exact);
        assert_eq!(
            two.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["你的", "你好"]
        );
        let nh = l.query_abbrev_wholes_index("nh", 16).unwrap();
        assert_eq!(
            nh.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["你好"]
        );
        assert_eq!(l.query_abbrev_wholes_index("qq", 16).unwrap().len(), 0);
        assert!(l.query_abbrev_wholes_index("abcde", 16).is_none());
        assert!(l.contains_exact("nin") && !l.contains_exact("nix"));
        assert!(l.query_prefix_quality_n("N", 3).0.is_empty());
    }

    #[test]
    fn empty_initials_section_does_not_panic() {
        let lex = V8Lexicon::from_entries(vec![LexEntry::new("a", "工", 1)]).unwrap();
        assert!(lex.query_abbrev_wholes_index("ab", 16).unwrap().is_empty());
    }

    #[test]
    fn exact_block_order_matches_wm_rank_order() {
        let texts = ["一", "以", "已", "意义", "衣衣", "亿", "乙", "依依", "伊"];
        let entries: Vec<LexEntry> = texts
            .iter()
            .enumerate()
            .map(|(i, t)| LexEntry::new("yi", *t, [700, 700, 500, 700, 500, 900, 500, 700, 500][i]))
            .chain([
                LexEntry::new("yin", "因", 999),
                LexEntry::new("ya", "压", 999),
            ])
            .collect();
        let l = V8Lexicon::from_entries(entries).unwrap();
        let (lo, hi) = l.seg.exact_range(b"yi");
        for k in 1..=texts.len() + 1 {
            let wm = l.seg.snapshot().wm().top_k_lex(lo as usize, hi as usize, k);
            assert_eq!(l.exact_block_top(lo, hi, k), wm, "k={k}");
        }
        let top: Vec<String> = l
            .query_exact_quality_n("yi", 4)
            .0
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(top, vec!["亿", "一", "以", "依依"]);
        // Full-list Atomic enumeration must match LexicalEnumerationOrder end-to-end.
        let full = l.enumerate_exact_block("yi");
        assert!(full.complete && !full.limit_exceeded);
        assert_eq!(full.raw_block_count, texts.len());
        let expected: Vec<String> = l
            .exact_block_top(lo, hi, texts.len())
            .into_iter()
            .filter_map(|id| l.candidate_with_code(id, "yi".into()).map(|c| c.text))
            .collect();
        let got: Vec<String> = full.candidates.iter().map(|c| c.text.clone()).collect();
        assert_eq!(got, expected);
        assert_eq!(
            &got[..4],
            &["亿".to_string(), "一".into(), "以".into(), "依依".into()]
        );
        assert!(
            got.iter().any(|t| t == "意义"),
            "multi-char rows participate"
        );
    }

    #[test]
    fn enumerate_keeps_multi_char_and_order() {
        // Builder may collapse identical (code, text); use distinct surfaces.
        let l = V8Lexicon::from_entries(vec![
            LexEntry::new("yi", "一", 900),
            LexEntry::new("yi", "以", 700),
            LexEntry::new("yi", "意义", 600), // multi-char retained
            LexEntry::new("yi", "衣", 500),
        ])
        .unwrap();
        let e = l.enumerate_exact_block("yi");
        assert!(e.complete && !e.limit_exceeded);
        assert_eq!(e.raw_block_count, 4);
        assert_eq!(e.materialized_candidate_count, 4);
        let texts: Vec<_> = e.candidates.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["一", "以", "意义", "衣"]);
    }

    #[test]
    fn enumerate_with_limit_reports_truncation() {
        let l = V8Lexicon::from_entries(vec![
            LexEntry::new("yi", "一", 900),
            LexEntry::new("yi", "以", 700),
            LexEntry::new("yi", "已", 500),
            LexEntry::new("yi", "衣", 300),
        ])
        .unwrap();
        let truncated = l.enumerate_exact_block_with_limit("yi", 2);
        assert!(truncated.limit_exceeded && !truncated.complete);
        assert_eq!(truncated.raw_block_count, 4);
        assert!(truncated.candidates.is_empty());
        let full = l.enumerate_exact_block_with_limit("yi", 4);
        assert!(full.complete && !full.limit_exceeded);
        assert_eq!(full.candidates.len(), 4);
    }

    #[test]
    fn enumerate_empty_key_is_complete_empty() {
        let l = lex();
        let e = l.enumerate_exact_block("qqqq");
        assert!(e.complete && !e.limit_exceeded);
        assert_eq!(e.raw_block_count, 0);
        assert!(e.candidates.is_empty());
    }

    fn hot_eq(a: &HotCandidate, b: &HotCandidate) -> bool {
        a.text == b.text
            && a.pinyin == b.pinyin
            && a.freq == b.freq
            && a.units == b.units
            && a.alt == b.alt
            && a.provenance.is_user() == b.provenance.is_user()
    }

    fn assert_filtered_matches_oracle<F>(l: &V8Lexicon, prefix: &str, n: usize, keep: F)
    where
        F: FnMut(&str, &str, &[u8]) -> bool + Clone,
    {
        let (opt, q_opt) = l.query_prefix_filtered_quality(prefix, n, keep.clone());
        let (refer, q_ref) = l.query_prefix_filtered_reference(prefix, n, keep);
        assert_eq!(q_opt, q_ref, "quality prefix={prefix:?} n={n}");
        assert_eq!(opt.len(), refer.len(), "len prefix={prefix:?} n={n}");
        for (i, (a, b)) in opt.iter().zip(refer.iter()).enumerate() {
            assert!(
                hot_eq(a, b),
                "cand[{i}] prefix={prefix:?}: opt=({} / {}) ref=({} / {})",
                a.text,
                a.pinyin,
                b.text,
                b.pinyin
            );
        }
    }

    #[test]
    fn candidate_view_py_text_match_materialize() {
        let l = lex();
        for lex in 0..l.entry_count() as u32 {
            let Some(view) = l.candidate_view(lex) else {
                continue;
            };
            let py = view.pinyin().to_string();
            let text = view.text().to_string();
            let hot = l.materialize_view(view);
            assert_eq!(hot.pinyin, py);
            assert_eq!(hot.text, text);
            let full = l.candidate(lex).unwrap();
            assert!(hot_eq(&hot, &full));
        }
    }

    #[test]
    fn filtered_view_path_matches_reference_oracle() {
        let l = lex();
        assert_filtered_matches_oracle(&l, "n", 8, |_, t, _| t.chars().count() >= 2);
        assert_filtered_matches_oracle(&l, "n", 8, |_, t, _| t.chars().count() == 1);
        assert_filtered_matches_oracle(&l, "ni", 5, |_, t, _| t.chars().count() == 2);
        assert_filtered_matches_oracle(&l, "n", 8, |py, t, _| {
            t.chars().count() >= 2 && py.ends_with("zzzz")
        });
        assert_filtered_matches_oracle(&l, "n", 1, |_, _, _| true);
        assert_filtered_matches_oracle(&l, "n", 8, |_, _, _| false);
        // Sparse accept: only exact code "nin".
        assert_filtered_matches_oracle(&l, "n", 8, |py, _, _| py == "nin");
        // Mid accept by text.
        assert_filtered_matches_oracle(&l, "n", 8, |_, t, _| t == "内容");
    }

    #[test]
    fn filtered_reject_all_stats_skip_full_materialize() {
        let l = lex();
        let ((out, q), st) = l.query_prefix_filtered_quality_stats("n", 8, |py, t, _| {
            t.chars().count() >= 2 && py.ends_with("zzzz")
        });
        assert!(out.is_empty());
        assert_eq!(q, QueryQuality::Exact); // tiny fixture: budget covers whole range
        assert_eq!(st.keep_accepted, 0);
        assert_eq!(st.candidates_materialized, 0);
        assert_eq!(st.keep_called, st.views_decoded);
        assert!(st.logical_rows_scanned >= st.views_decoded);
    }

    #[test]
    fn filtered_early_stop_materializes_only_hits() {
        let l = lex();
        let ((out, q), st) =
            l.query_prefix_filtered_quality_stats("n", 2, |_, t, _| t.chars().count() >= 2);
        assert_eq!(q, QueryQuality::Exact);
        assert_eq!(out.len(), 2);
        assert_eq!(st.keep_accepted, 2);
        assert_eq!(st.candidates_materialized, 2);
        assert!(st.views_decoded >= 2);
        assert!(st.views_decoded <= l.entry_count());
    }

    #[test]
    fn single_chars_top_n_matches_full_syllable_enum() {
        let entries = vec![
            LexEntry::new("za", "咋", 100),
            LexEntry::new("za", "杂", 500),
            LexEntry::new("zhe", "这", 900),
            LexEntry::new("zhe", "着", 400),
            LexEntry::new("zhao", "着", 700),
            LexEntry::new("zhong", "中", 800),
            LexEntry::new("zhong", "种", 600),
            LexEntry::new("zhongguo", "中国", 9999),
            LexEntry::new("z", "自", 9500),
            LexEntry::new("zxx", "错", 9400),
        ];
        let l = V8Lexicon::from_entries(entries).unwrap();
        let keep = |py: &str, _: &str| matches!(py, "za" | "zhe" | "zhao" | "zhong");

        let mut oracle: Vec<HotCandidate> = ["za", "zhe", "zhao", "zhong"]
            .into_iter()
            .flat_map(|s| l.enumerate_single_chars_for_syllable(s))
            .collect();
        oracle.sort_by(|a, b| {
            b.freq
                .cmp(&a.freq)
                .then_with(|| a.pinyin.len().cmp(&b.pinyin.len()))
                .then_with(|| a.text.cmp(&b.text))
        });
        let mut seen = std::collections::HashSet::new();
        oracle.retain(|e| seen.insert(e.text.clone()));

        for n in [0, 1, 3, 5, 16] {
            let got = l.query_single_chars_top_n("z", n, keep);
            let want: Vec<&HotCandidate> = oracle.iter().take(n).collect();
            assert_eq!(got.len(), want.len(), "n={n}");
            for (i, (a, b)) in got.iter().zip(want.iter()).enumerate() {
                assert!(hot_eq(a, b), "n={n} idx={i}: got={a:?} want={b:?}");
            }
        }
    }
}
