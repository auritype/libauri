//! Build a complete AURILEX lexicon segment from lexicon entries.
//!
//! Single build path for the converter, tests and the CI-4 reproducibility gate. Section
//! bytes follow ADR-0014 r3 (L0, short-prefix rows, V8FCDIC2, WM, RANK_TO_LEX) plus the
//! lexicon profile sections (RECORD_ROW_V2, READING_POOL, single-char WM, INITIALS).
//!
//! Rank order is `cmp_rank_fields` (frequency DESC, code length, char count, text, code), so
//! `range_quantile` over any prefix range yields exactly the ranked Top-K.

use std::collections::HashMap;
use std::fmt;

use auri_protocol::lexical::rank::cmp_rank_fields;
use auri_static_store::aurilex::constants::{
    CMP_FREQ_LEN_CHARS_TEXT_CODE_V1, CODEC_UUID_FULL_PINYIN_V1, FEATURE_FLAGS_LEXICON_V1,
    NORM_PINYIN_SURFACE_V1, ORDER_STATIC_FREQ_V1,
};
use auri_static_store::aurilex::{
    assemble_segment, encoding as enc, FileHeaderV1, PlannedSection, PAGE_ALIGN, SEC_CHAR_LEX,
    SEC_CHAR_RANK_TO_POS, SEC_CHAR_WM_BITS, SEC_CHAR_WM_META, SEC_CODE_DICT, SEC_CODE_DICT_L0,
    SEC_INITIALS, SEC_RANK_TO_LEX, SEC_READING_POOL, SEC_RECORD_TABLE, SEC_SHORT_PREFIX_ROWS,
    SEC_SHORT_PREFIX_ROW_OFF, SEC_SHORT_PREFIX_SLOT, SEC_TEXT_POOL, SEC_WAVELET_BITS,
    SEC_WAVELET_META,
};

use crate::v8_wm_section::{build_wm_sections, encode_rank_to_lex_bytes};
use crate::wavelet_matrix::{Layout, WaveletMatrix};

pub const CODE_DICT_BLOCK: u32 = 32;
pub const FIRST_SCREEN_K: usize = 20;
const MAX_SHORT_PREFIX_ROWS: usize = 255;
const SLOT_ABSENT: u8 = 0xFF;
const FC_HEADER_BYTES: usize = 72;

/// `RECORD_ROW_V2.flags`: text is exactly one Unicode scalar.
pub const FLAG_SINGLE_CHAR: u16 = 1 << 0;
/// `RECORD_ROW_V2.flags`: the reading carries an `alt` extension.
pub const FLAG_HAS_ALT: u16 = 1 << 1;
/// `RECORD_ROW_V2.reading_offset` for rows without a unit table.
pub const NO_READING: u32 = u32::MAX;

/// Initials index (abbreviation → Top-N whole words).
pub const INITIAL_TOP_N: usize = 16;
pub const INITIAL_MIN_KEY_LEN: usize = 2;
pub const INITIAL_MAX_KEY_LEN: usize = 16;
/// 5–7 letter keys keep only multi-candidate keys or frequent unique words.
pub const INITIAL_LONG_KEY_MIN_ROWS: u32 = 2;
pub const INITIAL_LONG_UNIQUE_MIN_FREQ: u16 = 11_000;
pub const INITIALS_MAGIC: &[u8; 8] = b"AURIINIT";
pub const INITIALS_VERSION: u32 = 2;

/// One lexicon row. `units` are reading unit bytes (`len | tone << 4 | alt << 7`, Σlen =
/// code length); `alt` is `[n_readings][tones…]`. Both empty = no reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexEntry {
    pub code: String,
    pub text: String,
    pub freq: u16,
    pub units: Vec<u8>,
    pub alt: Vec<u8>,
}

impl LexEntry {
    pub fn new(code: impl Into<String>, text: impl Into<String>, freq: u16) -> Self {
        Self {
            code: code.into(),
            text: text.into(),
            freq,
            units: Vec::new(),
            alt: Vec::new(),
        }
    }

    /// Unit bytes from syllable lengths (tone unknown).
    pub fn with_syllables(mut self, lens: &[usize]) -> Self {
        self.units = lens.iter().map(|&l| (l as u8) & 0x0F).collect();
        self
    }

    pub fn with_units(mut self, units: Vec<u8>, alt: Vec<u8>) -> Self {
        self.units = units;
        self.alt = alt;
        self
    }

    /// Primary reading `(len, tone)` per unit plus alternative tone sequences
    /// (each as long as `units`); sets the alt bit on `units[0]` when alternatives exist.
    pub fn with_readings(mut self, units: &[(u8, u8)], alts: &[Vec<u8>]) -> Self {
        let has_alt = !alts.is_empty();
        self.units = units
            .iter()
            .enumerate()
            .map(|(i, &(len, tone))| encode_unit(len, tone, has_alt && i == 0))
            .collect();
        self.alt.clear();
        if has_alt {
            self.alt.push(alts.len().min(u8::MAX as usize) as u8);
            for a in alts.iter().take(u8::MAX as usize) {
                self.alt.extend_from_slice(a);
            }
        }
        self
    }
}

/// Unit byte: `len | tone << 4 | alt << 7` (`len` 1..=15, `tone` 0..=7; alt only on `units[0]`).
pub const fn encode_unit(len: u8, tone: u8, alt: bool) -> u8 {
    (len & 0x0F) | ((tone & 0x07) << 4) | if alt { 0x80 } else { 0 }
}

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub generation: u64,
    pub build_timestamp: u64,
    /// Segment normalization id; defaults to the pinyin surface profile.
    pub normalization_id: u32,
    /// Segment codec uuid; defaults to the full-pinyin profile.
    pub codec_uuid: [u8; 16],
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            generation: 1,
            build_timestamp: 0,
            normalization_id: NORM_PINYIN_SURFACE_V1,
            codec_uuid: CODEC_UUID_FULL_PINYIN_V1,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct BuildStats {
    pub records: usize,
    pub duplicates_merged: usize,
    pub short_prefix_slots: usize,
    pub single_chars: usize,
    pub initials_keys: usize,
    pub readings_distinct: usize,
    pub file_size: u64,
}

pub struct BuiltSegment {
    pub header: FileHeaderV1,
    pub image: Vec<u8>,
    pub stats: BuildStats,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    Empty,
    BadEntry(String),
    Layout(String),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::Empty => write!(f, "lexicon has no entries"),
            BuildError::BadEntry(m) => write!(f, "bad entry: {m}"),
            BuildError::Layout(m) => write!(f, "layout: {m}"),
        }
    }
}

impl std::error::Error for BuildError {}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn align_up(v: usize) -> usize {
    v.div_ceil(PAGE_ALIGN) * PAGE_ALIGN
}
fn lcp(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// `lower_bound` of `a..z,'{'` then `aa..zz` over the sorted code column.
fn build_l0(codes: &[&[u8]]) -> Vec<u8> {
    let lb = |p: &[u8]| codes.partition_point(|c| *c < p) as u32;
    let mut out = Vec::with_capacity((27 + 676) * 4);
    for x in 0..27u8 {
        put_u32(&mut out, lb(&[b'a' + x]));
    }
    for x in 0..26u8 {
        for y in 0..26u8 {
            put_u32(&mut out, lb(&[b'a' + x, b'a' + y]));
        }
    }
    out
}

/// V8FCDIC2 (ADR-0014 r3): front-coded blocks confined to one BODY page each.
fn build_code_dict(codes: &[&[u8]], b: usize) -> Result<Vec<u8>, BuildError> {
    let n = codes.len();
    let blocks = n.div_ceil(b);
    let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(blocks);
    for j in 0..blocks {
        let (s, e) = (j * b, ((j + 1) * b).min(n));
        let mut chunk = Vec::new();
        for i in s + 1..e {
            let l = lcp(codes[i - 1], codes[i]);
            let suf = &codes[i][l..];
            if l < 15 && suf.len() < 16 {
                chunk.push(((l as u8) << 4) | suf.len() as u8);
            } else {
                if l > 255 || suf.len() > 255 {
                    return Err(BuildError::Layout(format!(
                        "CODE_DICT block {j}: lcp/suffix > 255"
                    )));
                }
                chunk.extend_from_slice(&[0xFF, l as u8, suf.len() as u8]);
            }
            chunk.extend_from_slice(suf);
        }
        if chunk.len() >= PAGE_ALIGN {
            return Err(BuildError::Layout(format!(
                "CODE_DICT block {j}: {} B ≥ one page",
                chunk.len()
            )));
        }
        encoded.push(chunk);
    }

    let mut body = Vec::new();
    let mut body_off = Vec::with_capacity(blocks);
    for chunk in &encoded {
        let rem = PAGE_ALIGN - body.len() % PAGE_ALIGN;
        if body.len() % PAGE_ALIGN != 0 && rem < chunk.len() {
            body.resize(body.len() + rem, 0);
        }
        body_off.push(body.len() as u32);
        body.extend_from_slice(chunk);
    }

    let mut heads = Vec::new();
    let mut first_block = Vec::new();
    let mut j = 0;
    while j < blocks {
        let start = j;
        let mut used = 2;
        let mut entries: Vec<(u32, &[u8])> = Vec::new();
        while j < blocks {
            let h = codes[j * b];
            let need = 2 + 4 + 1 + h.len();
            if used + need > PAGE_ALIGN {
                break;
            }
            used += need;
            entries.push((body_off[j], h));
            j += 1;
        }
        if entries.is_empty() {
            return Err(BuildError::Layout(
                "CODE_DICT head does not fit a page".into(),
            ));
        }
        let mut page = vec![0u8; PAGE_ALIGN];
        let cnt = entries.len();
        page[0..2].copy_from_slice(&(cnt as u16).to_le_bytes());
        let mut pos = 2 + 2 * cnt;
        for (k, (bo, h)) in entries.iter().enumerate() {
            page[2 + 2 * k..4 + 2 * k].copy_from_slice(&(pos as u16).to_le_bytes());
            page[pos..pos + 4].copy_from_slice(&bo.to_le_bytes());
            page[pos + 4] = h.len() as u8;
            page[pos + 5..pos + 5 + h.len()].copy_from_slice(h);
            pos += 5 + h.len();
        }
        heads.extend_from_slice(&page);
        first_block.push(start as u32);
    }
    let head_pages = first_block.len();

    let mut l1 = Vec::new();
    put_u32(&mut l1, head_pages as u32);
    let mut blob = Vec::new();
    for &fb in &first_block {
        put_u32(&mut l1, fb);
        put_u32(&mut l1, blob.len() as u32);
        let h = codes[fb as usize * b];
        blob.push(h.len() as u8);
        blob.extend_from_slice(h);
    }
    l1.extend_from_slice(&blob);

    let l1_off = PAGE_ALIGN;
    let heads_off = align_up(l1_off + l1.len());
    let body_sec = heads_off + heads.len();
    let total = align_up(body_sec + body.len());
    let mut out = vec![0u8; total];
    out[0..8].copy_from_slice(b"V8FCDIC2");
    let mut hdr = Vec::with_capacity(FC_HEADER_BYTES - 8);
    put_u64(&mut hdr, n as u64);
    put_u32(&mut hdr, b as u32);
    put_u32(&mut hdr, blocks as u32);
    put_u32(&mut hdr, head_pages as u32);
    put_u32(&mut hdr, 0);
    for v in [l1_off, l1.len(), heads_off, body_sec, body.len()] {
        put_u64(&mut hdr, v as u64);
    }
    out[8..FC_HEADER_BYTES].copy_from_slice(&hdr);
    out[l1_off..l1_off + l1.len()].copy_from_slice(&l1);
    out[heads_off..heads_off + heads.len()].copy_from_slice(&heads);
    out[body_sec..body_sec + body.len()].copy_from_slice(&body);
    Ok(out)
}

struct ShortPrefix {
    slot: Vec<u8>,
    row_off: Vec<u8>,
    rows: Vec<u8>,
    slots: usize,
}

/// FirstScreenReady rows: Top-K inline `{rank, lex, len, utf8}` per present 1–2 letter prefix.
fn build_short_prefix(
    codes: &[&[u8]],
    texts: &[&str],
    wm: &WaveletMatrix<Vec<u64>>,
    rank_to_lex: &[u32],
) -> ShortPrefix {
    let lb = |p: &[u8]| codes.partition_point(|c| *c < p);
    let mut one = Vec::new();
    let mut two = Vec::new();
    for x in b'a'..=b'z' {
        let (lo, hi) = (lb(&[x]), lb(&[x + 1]));
        if lo < hi {
            one.push(vec![x]);
        }
        for y in b'a'..=b'z' {
            if lb(&[x, y]) < lb(&[x, y + 1]) {
                two.push(vec![x, y]);
            }
        }
    }
    let mut slot = vec![SLOT_ABSENT; 26 + 676];
    let mut rows: Vec<u8> = Vec::new();
    let mut row_off: Vec<u16> = Vec::new();
    for p in one.iter().chain(two.iter()) {
        if row_off.len() >= MAX_SHORT_PREFIX_ROWS {
            break;
        }
        let mut succ = p.clone();
        *succ.last_mut().unwrap() += 1;
        let (lo, hi) = (lb(p), lb(&succ));
        let mut row = Vec::new();
        let mut inline = true;
        for k in 0..FIRST_SCREEN_K.min(hi - lo) {
            let rank = wm.range_quantile(lo, hi, k).expect("k < hi - lo");
            let lex = rank_to_lex[rank as usize];
            let t = texts[lex as usize].as_bytes();
            if t.len() > 255 {
                inline = false;
                break;
            }
            put_u32(&mut row, rank);
            put_u32(&mut row, lex);
            row.push(t.len() as u8);
            row.extend_from_slice(t);
        }
        if !inline || row.len() > PAGE_ALIGN {
            continue;
        }
        let mut off = rows.len();
        if off / PAGE_ALIGN != (off + row.len() - 1) / PAGE_ALIGN {
            off = align_up(off);
        }
        if off + row.len() > u16::MAX as usize {
            break;
        }
        rows.resize(off, 0);
        let idx = if p.len() == 1 {
            (p[0] - b'a') as usize
        } else {
            26 + (p[0] - b'a') as usize * 26 + (p[1] - b'a') as usize
        };
        slot[idx] = row_off.len() as u8;
        row_off.push(off as u16);
        rows.extend_from_slice(&row);
    }
    let slots = row_off.len();
    row_off.push(rows.len() as u16);
    let mut row_off_bytes = Vec::with_capacity(row_off.len() * 2);
    for o in row_off {
        put_u16(&mut row_off_bytes, o);
    }
    ShortPrefix {
        slot,
        row_off: row_off_bytes,
        rows,
        slots,
    }
}

/// Abbreviation key: first byte of each reading unit (`zhongguo` + [5,3] → `zg`).
pub fn initials_for(code: &[u8], units: &[u8]) -> Option<String> {
    if units.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(units.len());
    let mut pos = 0usize;
    for &u in units {
        let len = (u & 0x0F) as usize;
        if len == 0 || pos + len > code.len() {
            return None;
        }
        let syl = &code[pos..pos + len];
        if !syl.iter().all(u8::is_ascii_lowercase) {
            return None;
        }
        out.push(syl[0] as char);
        pos += len;
    }
    (pos == code.len() && !out.is_empty()).then_some(out)
}

/// `AURIINIT` v2: `magic, version, key_count, offset[key_count], {key_len u8, key, n u16, lex u32[n]}`.
fn build_initials(codes: &[&[u8]], entries: &[LexEntry], rank_to_lex: &[u32]) -> (Vec<u8>, usize) {
    let mut key_ids: HashMap<String, u32> = HashMap::new();
    let mut keys: Vec<String> = Vec::new();
    let mut counts: Vec<u32> = Vec::new();
    let mut best: Vec<u16> = Vec::new();
    let mut lex_key = vec![u32::MAX; entries.len()];
    for (lex, e) in entries.iter().enumerate() {
        if e.text.chars().count() < 2 {
            continue;
        }
        let Some(k) = initials_for(codes[lex], &e.units)
            .filter(|k| (INITIAL_MIN_KEY_LEN..=INITIAL_MAX_KEY_LEN).contains(&k.len()))
        else {
            continue;
        };
        let id = *key_ids.entry(k.clone()).or_insert_with(|| {
            keys.push(k);
            counts.push(0);
            best.push(0);
            (keys.len() - 1) as u32
        });
        counts[id as usize] += 1;
        best[id as usize] = best[id as usize].max(e.freq);
        lex_key[lex] = id;
    }
    let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); keys.len()];
    for &lex in rank_to_lex {
        let id = lex_key[lex as usize];
        if id != u32::MAX && buckets[id as usize].len() < INITIAL_TOP_N {
            buckets[id as usize].push(lex);
        }
    }
    let mut table: Vec<(String, Vec<u32>)> = keys
        .into_iter()
        .zip(buckets)
        .zip(counts.into_iter().zip(best))
        .filter(|((key, rows), (count, freq))| {
            !rows.is_empty()
                && !((5..=7).contains(&key.len())
                    && *count < INITIAL_LONG_KEY_MIN_ROWS
                    && *freq < INITIAL_LONG_UNIQUE_MIN_FREQ)
        })
        .map(|(kr, _)| kr)
        .collect();
    table.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let count = table.len();
    let data_start = 16 + count * 4;
    let mut records = Vec::new();
    let mut offsets = Vec::with_capacity(count);
    for (key, rows) in &table {
        offsets.push((data_start + records.len()) as u32);
        records.push(key.len() as u8);
        records.extend_from_slice(key.as_bytes());
        put_u16(&mut records, rows.len() as u16);
        for &r in rows {
            put_u32(&mut records, r);
        }
    }
    let mut out = Vec::with_capacity(data_start + records.len());
    out.extend_from_slice(INITIALS_MAGIC);
    put_u32(&mut out, INITIALS_VERSION);
    put_u32(&mut out, count as u32);
    for o in offsets {
        put_u32(&mut out, o);
    }
    out.extend_from_slice(&records);
    (out, count)
}

fn validate(e: &LexEntry) -> Result<(), BuildError> {
    if e.code.is_empty() || e.code.len() > 255 || e.code.bytes().any(|b| b == 0) {
        return Err(BuildError::BadEntry(format!("code {:?}", e.code)));
    }
    if e.text.is_empty() || e.text.len() > u16::MAX as usize {
        return Err(BuildError::BadEntry(format!("text of {:?}", e.code)));
    }
    if e.units.len() > 255 || e.alt.len() > u16::MAX as usize {
        return Err(BuildError::BadEntry(format!("reading of {:?}", e.code)));
    }
    Ok(())
}

/// Build a segment image. Duplicate `(code, text)` keys keep the highest-frequency row.
pub fn build_segment(
    mut entries: Vec<LexEntry>,
    opts: &BuildOptions,
) -> Result<BuiltSegment, BuildError> {
    for e in &entries {
        validate(e)?;
    }
    entries.sort_by(|a, b| {
        a.code
            .cmp(&b.code)
            .then_with(|| a.text.cmp(&b.text))
            .then_with(|| b.freq.cmp(&a.freq))
    });
    let before = entries.len();
    entries.dedup_by(|later, kept| later.code == kept.code && later.text == kept.text);
    let n = entries.len();
    if n == 0 {
        return Err(BuildError::Empty);
    }
    if n as u64 > u32::MAX as u64 {
        return Err(BuildError::Layout("more than u32::MAX records".into()));
    }
    let codes: Vec<&[u8]> = entries.iter().map(|e| e.code.as_bytes()).collect();
    let texts: Vec<&str> = entries.iter().map(|e| e.text.as_str()).collect();
    let chars: Vec<u32> = entries
        .iter()
        .map(|e| e.text.chars().count() as u32)
        .collect();

    let mut order: Vec<u32> = (0..n as u32).collect();
    order.sort_unstable_by(|&a, &b| {
        let (a, b) = (a as usize, b as usize);
        cmp_rank_fields(
            entries[a].freq,
            codes[a].len() as u32,
            chars[a],
            texts[a],
            codes[a],
            entries[b].freq,
            codes[b].len() as u32,
            chars[b],
            texts[b],
            codes[b],
        )
    });
    let mut rank_by_lex = vec![0u32; n];
    for (rank, &lex) in order.iter().enumerate() {
        rank_by_lex[lex as usize] = rank as u32;
    }
    let wm_sec = build_wm_sections(&rank_by_lex, Layout::Separated);
    let words: Vec<u64> = wm_sec
        .bits
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let wm = WaveletMatrix::from_words(words).map_err(|e| BuildError::Layout(format!("{e:?}")))?;

    let l0 = build_l0(&codes);
    let sp = build_short_prefix(&codes, &texts, &wm, &wm_sec.rank_to_lex);
    let code_dict = build_code_dict(&codes, CODE_DICT_BLOCK as usize)?;

    // RECORD_ROW_V2 + TEXT_POOL + READING_POOL.
    let mut records = Vec::with_capacity(n * 16);
    let mut text_pool = Vec::new();
    let mut reading_pool = Vec::new();
    let mut reading_ids: HashMap<(&[u8], &[u8]), u32> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        if text_pool.len() as u64 > u32::MAX as u64 {
            return Err(BuildError::Layout("TEXT_POOL exceeds 4 GiB".into()));
        }
        let reading = if e.units.is_empty() {
            NO_READING
        } else {
            *reading_ids
                .entry((e.units.as_slice(), e.alt.as_slice()))
                .or_insert_with(|| {
                    let off = reading_pool.len() as u32;
                    reading_pool.push(e.units.len() as u8);
                    reading_pool.extend_from_slice(&(e.alt.len() as u16).to_le_bytes());
                    reading_pool.extend_from_slice(&e.units);
                    reading_pool.extend_from_slice(&e.alt);
                    off
                })
        };
        let mut flags = 0u16;
        if chars[i] == 1 {
            flags |= FLAG_SINGLE_CHAR;
        }
        if !e.alt.is_empty() {
            flags |= FLAG_HAS_ALT;
        }
        put_u32(&mut records, reading);
        put_u32(&mut records, text_pool.len() as u32);
        put_u16(&mut records, e.text.len() as u16);
        put_u16(&mut records, flags);
        put_u32(&mut records, e.freq as u32);
        text_pool.extend_from_slice(e.text.as_bytes());
    }
    let readings_distinct = reading_ids.len();

    // Single-char sub-index: positions in lex order, values = dense rank among single chars.
    let char_lex: Vec<u32> = (0..n as u32).filter(|&l| chars[l as usize] == 1).collect();
    let mut char_by_rank: Vec<u32> = (0..char_lex.len() as u32).collect();
    char_by_rank.sort_unstable_by_key(|&p| rank_by_lex[char_lex[p as usize] as usize]);
    let mut char_rank_by_pos = vec![0u32; char_lex.len()];
    for (r, &p) in char_by_rank.iter().enumerate() {
        char_rank_by_pos[p as usize] = r as u32;
    }
    let char_wm = build_wm_sections(&char_rank_by_pos, Layout::Separated);

    let (initials, initials_keys) = build_initials(&codes, &entries, &wm_sec.rank_to_lex);

    let sec = |ty, encoding, item_count: usize, item_stride, packed, bytes| PlannedSection {
        section_type: ty,
        encoding,
        item_count: item_count as u64,
        item_stride,
        packed,
        bytes,
    };
    let meta_len = wm_sec.meta_bytes.len() as u32;
    let char_meta_len = char_wm.meta_bytes.len() as u32;
    let planned = vec![
        sec(
            SEC_CODE_DICT_L0,
            enc::LB_TABLE_V1,
            l0.len() / 4,
            4,
            false,
            l0,
        ),
        sec(
            SEC_SHORT_PREFIX_SLOT,
            enc::U8,
            sp.slot.len(),
            1,
            true,
            sp.slot,
        ),
        sec(
            SEC_SHORT_PREFIX_ROW_OFF,
            enc::U16_LE,
            sp.row_off.len() / 2,
            2,
            true,
            sp.row_off,
        ),
        sec(
            SEC_SHORT_PREFIX_ROWS,
            enc::SHORT_ROW_INLINE_V1,
            sp.slots,
            0,
            false,
            sp.rows,
        ),
        sec(SEC_CODE_DICT, enc::FC_DICT_V2, n, 0, false, code_dict),
        sec(
            SEC_WAVELET_META,
            enc::NONE,
            1,
            meta_len,
            false,
            wm_sec.meta_bytes.to_vec(),
        ),
        sec(
            SEC_WAVELET_BITS,
            enc::WM_SEPARATED,
            n,
            0,
            false,
            wm_sec.bits,
        ),
        sec(
            SEC_RANK_TO_LEX,
            enc::U32_LE,
            n,
            4,
            false,
            encode_rank_to_lex_bytes(&wm_sec.rank_to_lex),
        ),
        sec(
            SEC_CHAR_LEX,
            enc::U32_LE,
            char_lex.len(),
            4,
            false,
            encode_rank_to_lex_bytes(&char_lex),
        ),
        sec(
            SEC_CHAR_WM_META,
            enc::NONE,
            1,
            char_meta_len,
            false,
            char_wm.meta_bytes.to_vec(),
        ),
        sec(
            SEC_CHAR_WM_BITS,
            enc::WM_SEPARATED,
            char_lex.len(),
            0,
            false,
            char_wm.bits,
        ),
        sec(
            SEC_CHAR_RANK_TO_POS,
            enc::U32_LE,
            char_lex.len(),
            4,
            false,
            encode_rank_to_lex_bytes(&char_wm.rank_to_lex),
        ),
        sec(
            SEC_INITIALS,
            enc::INITIALS_V2,
            initials_keys,
            0,
            false,
            initials,
        ),
        sec(SEC_RECORD_TABLE, enc::RECORD_ROW_V2, n, 16, false, records),
        sec(SEC_TEXT_POOL, enc::UTF8_POOL, n, 0, false, text_pool),
        sec(
            SEC_READING_POOL,
            enc::READING_POOL_V1,
            readings_distinct,
            0,
            false,
            reading_pool,
        ),
    ];

    let header = FileHeaderV1 {
        feature_flags: FEATURE_FLAGS_LEXICON_V1,
        order_policy_id: ORDER_STATIC_FREQ_V1,
        comparator_id: CMP_FREQ_LEN_CHARS_TEXT_CODE_V1,
        generation: opts.generation,
        record_count: n as u64,
        code_count: n as u64,
        build_timestamp: opts.build_timestamp,
        normalization_id: opts.normalization_id,
        codec_uuid: opts.codec_uuid,
        ..FileHeaderV1::default()
    };
    let (header, image) =
        assemble_segment(header, planned).map_err(|e| BuildError::Layout(e.to_string()))?;
    let stats = BuildStats {
        records: n,
        duplicates_merged: before - n,
        short_prefix_slots: sp.slots,
        single_chars: char_lex.len(),
        initials_keys,
        readings_distinct,
        file_size: header.file_size,
    };
    Ok(BuiltSegment {
        header,
        image,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_segment_query::{QueryStats, V8Segment};

    fn sample() -> Vec<LexEntry> {
        vec![
            LexEntry::new("zhongguo", "中国", 9000).with_syllables(&[5, 3]),
            LexEntry::new("zhong", "中", 8000).with_syllables(&[5]),
            LexEntry::new("zhong", "种", 7000).with_syllables(&[5]),
            LexEntry::new("zhongguoren", "中国人", 6000).with_syllables(&[5, 3, 3]),
            LexEntry::new("zg", "中国", 10),
            LexEntry::new("ni", "你", 9000).with_syllables(&[2]),
            LexEntry::new("nihao", "你好", 9000).with_syllables(&[2, 3]),
            LexEntry::new("a", "啊", 100).with_syllables(&[1]),
            LexEntry::new("zhong", "中", 1),
        ]
    }

    #[test]
    fn built_segment_opens_and_ranks_by_cmp_rank_fields() {
        let built = build_segment(sample(), &BuildOptions::default()).unwrap();
        assert_eq!(built.stats.records, 8);
        assert_eq!(built.stats.duplicates_merged, 1);
        let seg = V8Segment::from_image(&built.image).unwrap();
        assert_eq!(seg.len(), 8);
        let (top, _) = seg.top_k(b"n", 10).unwrap();
        let texts: Vec<&str> = top.iter().map(|c| c.text).collect();
        // Equal freq 9000: shorter code first.
        assert_eq!(texts, vec!["你", "你好"]);
        let (top, _) = seg.top_k(b"zhong", 10).unwrap();
        let texts: Vec<&str> = top.iter().map(|c| c.text).collect();
        assert_eq!(texts, vec!["中国", "中", "种", "中国人"]);
        assert_eq!(seg.exact_range(b"zhong").1 - seg.exact_range(b"zhong").0, 2);
        assert_eq!(seg.code(0).unwrap(), b"a");
        let fs = seg
            .first_screen(b"z", &mut QueryStats::default())
            .unwrap()
            .unwrap();
        assert_eq!(
            fs.iter().map(|c| c.text).collect::<Vec<_>>(),
            vec!["中国", "中", "种", "中国人", "中国"]
        );
    }

    #[test]
    fn rebuild_is_byte_identical_and_initials_index_whole_words() {
        let a = build_segment(sample(), &BuildOptions::default()).unwrap();
        let b = build_segment(sample(), &BuildOptions::default()).unwrap();
        assert_eq!(a.image, b.image);
        assert_eq!(a.header.segment_uuid, b.header.segment_uuid);
        assert_eq!(a.stats.initials_keys, 3, "zg, zgr, nh");
        assert_eq!(a.stats.single_chars, 4);
        assert_eq!(initials_for(b"zhongguo", &[5, 3]).as_deref(), Some("zg"));
        assert_eq!(initials_for(b"changsha", &[5, 3]).as_deref(), Some("cs"));
        assert_eq!(initials_for(b"nihao", &[2, 2]), None);
    }

    #[test]
    fn build_options_write_codec_identity() {
        let opts = BuildOptions {
            normalization_id: auri_static_store::aurilex::constants::NORM_TABLE_SURFACE_V1,
            codec_uuid: auri_static_store::aurilex::constants::CODEC_UUID_WUBI86_V1,
            ..BuildOptions::default()
        };
        let built = build_segment(vec![LexEntry::new("a", "工", 100)], &opts).unwrap();
        assert_eq!(
            built.header.normalization_id,
            auri_static_store::aurilex::constants::NORM_TABLE_SURFACE_V1
        );
        assert_eq!(
            built.header.codec_uuid,
            auri_static_store::aurilex::constants::CODEC_UUID_WUBI86_V1
        );
    }

    #[test]
    fn empty_and_bad_entries_rejected() {
        assert_eq!(
            build_segment(vec![], &BuildOptions::default()).err(),
            Some(BuildError::Empty)
        );
        assert!(matches!(
            build_segment(vec![LexEntry::new("", "x", 1)], &BuildOptions::default()),
            Err(BuildError::BadEntry(_))
        ));
    }
}
