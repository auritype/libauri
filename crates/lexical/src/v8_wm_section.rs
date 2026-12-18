//! M3：Wavelet Matrix / Rank-to-Lex AURILEX Section 包装。
//!
//! **禁止**重写 `range_quantile`——一律委托 [`crate::wavelet_matrix::WaveletMatrix`]。
//! 契约：`docs/governance/rfc/v8-m3-wm-packaging.md`。

use std::fmt;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use auri_static_store::aurilex::{
    validate_bytes, FileHeaderV1, SectionEntryV1, SEC_RANK_TO_LEX, SEC_WAVELET_BITS,
    SEC_WAVELET_META,
};
use memmap2::Mmap;

use crate::wavelet_matrix::{Layout, WaveletMatrix, WmError, MAGIC, MAGIC_INTERLEAVED};

pub const WAVELET_META_BYTES: usize = 48;
pub const ENC_WM_SEPARATED: u32 = 7;
pub const ENC_WM_INTERLEAVED: u32 = 8;
pub const META_VERSION: u32 = 1;
pub const META_ALIGN: u32 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveletMeta {
    pub layout: Layout,
    pub version: u32,
    pub bit_width: u32,
    pub n: u64,
    pub wm_bytes: u64,
    pub encoding: u32,
    pub align: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaError {
    TooShort(usize),
    BadMagic,
    BadVersion(u32),
    EncodingMismatch { layout: Layout, encoding: u32 },
    BadAlign(u32),
}

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MetaError::TooShort(n) => write!(f, "WAVELET_META too short: {n}"),
            MetaError::BadMagic => write!(f, "bad WAVELET_META magic"),
            MetaError::BadVersion(v) => write!(f, "unsupported WAVELET_META version {v}"),
            MetaError::EncodingMismatch { layout, encoding } => {
                write!(f, "layout {layout:?} vs encoding {encoding}")
            }
            MetaError::BadAlign(a) => write!(f, "align {a} != {META_ALIGN}"),
        }
    }
}

impl std::error::Error for MetaError {}

impl WaveletMeta {
    pub fn encode(&self) -> [u8; WAVELET_META_BYTES] {
        let magic = match self.layout {
            Layout::Separated => MAGIC.to_le_bytes(),
            Layout::Interleaved => MAGIC_INTERLEAVED.to_le_bytes(),
        };
        let mut out = [0u8; WAVELET_META_BYTES];
        out[0..8].copy_from_slice(&magic);
        out[8..12].copy_from_slice(&self.version.to_le_bytes());
        out[12..16].copy_from_slice(&self.bit_width.to_le_bytes());
        out[16..24].copy_from_slice(&self.n.to_le_bytes());
        out[24..32].copy_from_slice(&self.wm_bytes.to_le_bytes());
        out[32..36].copy_from_slice(&self.encoding.to_le_bytes());
        out[36..40].copy_from_slice(&self.align.to_le_bytes());
        out
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, MetaError> {
        if bytes.len() < WAVELET_META_BYTES {
            return Err(MetaError::TooShort(bytes.len()));
        }
        let b = &bytes[..WAVELET_META_BYTES];
        let mut magic = [0u8; 8];
        magic.copy_from_slice(&b[0..8]);
        let magic_u = u64::from_le_bytes(magic);
        let layout = match magic_u {
            MAGIC => Layout::Separated,
            MAGIC_INTERLEAVED => Layout::Interleaved,
            _ => return Err(MetaError::BadMagic),
        };
        let version = u32::from_le_bytes(b[8..12].try_into().unwrap());
        if version != META_VERSION {
            return Err(MetaError::BadVersion(version));
        }
        let bit_width = u32::from_le_bytes(b[12..16].try_into().unwrap());
        let n = u64::from_le_bytes(b[16..24].try_into().unwrap());
        let wm_bytes = u64::from_le_bytes(b[24..32].try_into().unwrap());
        let encoding = u32::from_le_bytes(b[32..36].try_into().unwrap());
        let align = u32::from_le_bytes(b[36..40].try_into().unwrap());
        if align != META_ALIGN {
            return Err(MetaError::BadAlign(align));
        }
        let expect_enc = match layout {
            Layout::Separated => ENC_WM_SEPARATED,
            Layout::Interleaved => ENC_WM_INTERLEAVED,
        };
        if encoding != expect_enc {
            return Err(MetaError::EncodingMismatch { layout, encoding });
        }
        Ok(Self {
            layout,
            version,
            bit_width,
            n,
            wm_bytes,
            encoding,
            align,
        })
    }
}

#[derive(Debug, Clone)]
pub struct WmSectionBytes {
    pub meta: WaveletMeta,
    pub meta_bytes: [u8; WAVELET_META_BYTES],
    pub bits: Vec<u8>,
    pub rank_to_lex: Vec<u32>,
}

/// Build section payloads from `rank_by_lex` using the existing WM builder only.
pub fn build_wm_sections(rank_by_lex: &[u32], layout: Layout) -> WmSectionBytes {
    let wm = match layout {
        Layout::Separated => WaveletMatrix::build(rank_by_lex),
        Layout::Interleaved => WaveletMatrix::build_interleaved(rank_by_lex),
    };
    let words = wm.as_words();
    let mut bits = Vec::with_capacity(words.len() * 8);
    for w in words {
        bits.extend_from_slice(&w.to_le_bytes());
    }
    let encoding = match layout {
        Layout::Separated => ENC_WM_SEPARATED,
        Layout::Interleaved => ENC_WM_INTERLEAVED,
    };
    let meta = WaveletMeta {
        layout,
        version: META_VERSION,
        bit_width: wm.bit_width() as u32,
        n: wm.len() as u64,
        wm_bytes: bits.len() as u64,
        encoding,
        align: META_ALIGN,
    };
    // Inverse: rank_by_lex[lex] = rank  ⇒  rank_to_lex[rank] = lex
    let mut rank_to_lex = vec![0u32; rank_by_lex.len()];
    for (lex, &rank) in rank_by_lex.iter().enumerate() {
        rank_to_lex[rank as usize] = lex as u32;
    }
    let meta_bytes = meta.encode();
    WmSectionBytes {
        meta,
        meta_bytes,
        bits,
        rank_to_lex,
    }
}

#[derive(Debug)]
pub enum OpenError {
    Meta(MetaError),
    Wm(WmError),
    BitsLen { meta: u64, actual: usize },
    RankLen { n: u64, actual: usize },
    UnalignedBits,
    LayoutMismatch,
    MissingSection(u32),
    SectionOutOfBounds(u32),
    Io(std::io::Error),
    Reject(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Meta(e) => write!(f, "meta: {e}"),
            OpenError::Wm(e) => write!(f, "wm: {e}"),
            OpenError::BitsLen { meta, actual } => {
                write!(f, "WAVELET_BITS len {actual} != meta.wm_bytes {meta}")
            }
            OpenError::RankLen { n, actual } => {
                write!(f, "RANK_TO_LEX len {actual} != n {n}")
            }
            OpenError::UnalignedBits => write!(f, "WAVELET_BITS not 8-byte sized/aligned"),
            OpenError::LayoutMismatch => write!(f, "opened WM layout/n != WAVELET_META"),
            OpenError::MissingSection(ty) => write!(f, "missing section 0x{ty:04x}"),
            OpenError::SectionOutOfBounds(ty) => write!(f, "section 0x{ty:04x} outside mapping"),
            OpenError::Io(e) => write!(f, "io: {e}"),
            OpenError::Reject(e) => write!(f, "segment rejected: {e}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Immutable segment image: a read-only file mapping or an owned, 8-byte aligned buffer.
pub enum SegmentBytes {
    Mapped(Mmap),
    Owned { words: Vec<u64>, len: usize },
}

impl SegmentBytes {
    pub fn from_vec(bytes: &[u8]) -> Self {
        let mut words = vec![0u64; bytes.len().div_ceil(8)];
        // SAFETY: `words` spans at least `bytes.len()` bytes; u8 has no alignment requirement.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                words.as_mut_ptr() as *mut u8,
                bytes.len(),
            );
        }
        SegmentBytes::Owned {
            words,
            len: bytes.len(),
        }
    }

    pub fn mmap(&self) -> Option<&Mmap> {
        match self {
            SegmentBytes::Mapped(m) => Some(m),
            SegmentBytes::Owned { .. } => None,
        }
    }
}

impl std::ops::Deref for SegmentBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            SegmentBytes::Mapped(m) => m,
            // SAFETY: `words` owns at least `len` initialized bytes.
            SegmentBytes::Owned { words, len } => unsafe {
                std::slice::from_raw_parts(words.as_ptr() as *const u8, *len)
            },
        }
    }
}

/// WM word storage: heap copy, or a zero-copy view into a shared segment image.
pub enum WmWords {
    Owned(Vec<u64>),
    Mapped {
        map: Arc<SegmentBytes>,
        offset: usize,
        words: usize,
    },
}

impl AsRef<[u64]> for WmWords {
    fn as_ref(&self) -> &[u64] {
        match self {
            WmWords::Owned(v) => v,
            // SAFETY: `open_mapped` checked 8-byte alignment, bounds, and little-endian host;
            // the `Arc<SegmentBytes>` keeps the image alive for the lifetime of `self`.
            WmWords::Mapped { map, offset, words } => unsafe {
                std::slice::from_raw_parts(map.as_ptr().add(*offset) as *const u64, *words)
            },
        }
    }
}

enum RankStore {
    Owned(Vec<u32>),
    Mapped {
        map: Arc<SegmentBytes>,
        offset: usize,
        n: usize,
    },
}

impl RankStore {
    fn as_slice(&self) -> &[u32] {
        match self {
            RankStore::Owned(v) => v,
            // SAFETY: same invariants as `WmWords::Mapped` (4-byte alignment).
            RankStore::Mapped { map, offset, n } => unsafe {
                std::slice::from_raw_parts(map.as_ptr().add(*offset) as *const u32, *n)
            },
        }
    }
}

fn words_from_le_bytes(bits: &[u8]) -> Result<WmWords, OpenError> {
    if bits.len() % 8 != 0 {
        return Err(OpenError::UnalignedBits);
    }
    let mut out = Vec::with_capacity(bits.len() / 8);
    for chunk in bits.chunks_exact(8) {
        out.push(u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    Ok(WmWords::Owned(out))
}

fn section_range(
    map: &[u8],
    sections: &[SectionEntryV1],
    ty: u32,
) -> Result<(usize, usize), OpenError> {
    let sec = sections
        .iter()
        .find(|s| s.section_type == ty)
        .ok_or(OpenError::MissingSection(ty))?;
    let start = sec.offset as usize;
    let len = sec.length as usize;
    if start.checked_add(len).map_or(true, |end| end > map.len()) {
        return Err(OpenError::SectionOutOfBounds(ty));
    }
    Ok((start, len))
}

/// Map and validate an AURILEX file (header + directory via the independent reader).
pub fn map_segment_file(
    path: &Path,
) -> Result<(Arc<SegmentBytes>, FileHeaderV1, Vec<SectionEntryV1>), OpenError> {
    let file = File::open(path).map_err(OpenError::Io)?;
    // SAFETY: read-only mapping; segment files are immutable once published.
    let map = unsafe { Mmap::map(&file) }.map_err(OpenError::Io)?;
    let (header, sections) = validate_bytes(&map).map_err(|e| OpenError::Reject(e.to_string()))?;
    Ok((Arc::new(SegmentBytes::Mapped(map)), header, sections))
}

/// Validate an in-memory image (built segments, tests) and copy it into aligned storage.
pub fn segment_from_bytes(
    image: &[u8],
) -> Result<(Arc<SegmentBytes>, FileHeaderV1, Vec<SectionEntryV1>), OpenError> {
    let (header, sections) = validate_bytes(image).map_err(|e| OpenError::Reject(e.to_string()))?;
    Ok((Arc::new(SegmentBytes::from_vec(image)), header, sections))
}

pub fn encode_rank_to_lex_bytes(rank_to_lex: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rank_to_lex.len() * 4);
    for x in rank_to_lex {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

pub struct SegmentWm {
    wm: WaveletMatrix<WmWords>,
    rank_to_lex: RankStore,
    meta: WaveletMeta,
}

impl SegmentWm {
    /// Zero-copy open: WM words and RANK_TO_LEX are read in place from the shared mapping.
    ///
    /// Falls back to [`SegmentWm::open`] (heap copy) on big-endian hosts.
    pub fn open_mapped(
        map: Arc<SegmentBytes>,
        sections: &[SectionEntryV1],
    ) -> Result<Self, OpenError> {
        Self::open_mapped_with(
            map,
            sections,
            [SEC_WAVELET_META, SEC_WAVELET_BITS, SEC_RANK_TO_LEX],
        )
    }

    /// [`open_mapped`](Self::open_mapped) over an explicit `[meta, bits, rank→ordinal]`
    /// section triple (the single-char sub-index uses its own).
    pub fn open_mapped_with(
        map: Arc<SegmentBytes>,
        sections: &[SectionEntryV1],
        types: [u32; 3],
    ) -> Result<Self, OpenError> {
        let (m_off, m_len) = section_range(&map, sections, types[0])?;
        let (b_off, b_len) = section_range(&map, sections, types[1])?;
        let (r_off, r_len) = section_range(&map, sections, types[2])?;
        if cfg!(target_endian = "big") {
            return Self::open(
                &map[m_off..m_off + m_len],
                &map[b_off..b_off + b_len],
                &map[r_off..r_off + r_len],
            );
        }
        let meta = WaveletMeta::parse(&map[m_off..m_off + m_len]).map_err(OpenError::Meta)?;
        if b_len as u64 != meta.wm_bytes {
            return Err(OpenError::BitsLen {
                meta: meta.wm_bytes,
                actual: b_len,
            });
        }
        let base = map.as_ptr() as usize;
        if b_len % 8 != 0 || (base + b_off) % 8 != 0 {
            return Err(OpenError::UnalignedBits);
        }
        if r_len % 4 != 0 || (base + r_off) % 4 != 0 || (r_len / 4) as u64 != meta.n {
            return Err(OpenError::RankLen {
                n: meta.n,
                actual: r_len / 4,
            });
        }
        let words = WmWords::Mapped {
            map: Arc::clone(&map),
            offset: b_off,
            words: b_len / 8,
        };
        let wm = WaveletMatrix::from_words(words).map_err(OpenError::Wm)?;
        if wm.layout() != meta.layout || wm.len() as u64 != meta.n {
            return Err(OpenError::LayoutMismatch);
        }
        Ok(Self {
            wm,
            rank_to_lex: RankStore::Mapped {
                map,
                offset: r_off,
                n: r_len / 4,
            },
            meta,
        })
    }

    /// Bytes this handle holds on the heap (0 for a mapped open, apart from level metadata).
    pub fn heap_payload_bytes(&self) -> usize {
        let wm = match self.wm.buffer() {
            WmWords::Owned(v) => v.len() * 8,
            WmWords::Mapped { .. } => 0,
        };
        let r2l = match &self.rank_to_lex {
            RankStore::Owned(v) => v.len() * 4,
            RankStore::Mapped { .. } => 0,
        };
        wm + r2l
    }

    pub fn is_mapped(&self) -> bool {
        matches!(self.wm.buffer(), WmWords::Mapped { .. })
    }

    /// Heap-copy open from raw section bytes (tests / non-mmap callers).
    pub fn open(
        meta_bytes: &[u8],
        bits: &[u8],
        rank_to_lex_bytes: &[u8],
    ) -> Result<Self, OpenError> {
        let meta = WaveletMeta::parse(meta_bytes).map_err(OpenError::Meta)?;
        if bits.len() as u64 != meta.wm_bytes {
            return Err(OpenError::BitsLen {
                meta: meta.wm_bytes,
                actual: bits.len(),
            });
        }
        if rank_to_lex_bytes.len() % 4 != 0 {
            return Err(OpenError::RankLen {
                n: meta.n,
                actual: rank_to_lex_bytes.len(),
            });
        }
        let rank_to_lex: Vec<u32> = rank_to_lex_bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        if rank_to_lex.len() as u64 != meta.n {
            return Err(OpenError::RankLen {
                n: meta.n,
                actual: rank_to_lex.len(),
            });
        }
        let words = words_from_le_bytes(bits)?;
        let wm = WaveletMatrix::from_words(words).map_err(OpenError::Wm)?;
        if wm.layout() != meta.layout || wm.len() as u64 != meta.n {
            return Err(OpenError::LayoutMismatch);
        }
        Ok(Self {
            wm,
            rank_to_lex: RankStore::Owned(rank_to_lex),
            meta,
        })
    }

    pub fn meta(&self) -> &WaveletMeta {
        &self.meta
    }

    pub fn wm(&self) -> &WaveletMatrix<WmWords> {
        &self.wm
    }

    pub fn rank_to_lex(&self) -> &[u32] {
        self.rank_to_lex.as_slice()
    }

    pub fn range_quantile(&self, left: usize, right: usize, k: usize) -> Option<u32> {
        self.wm.range_quantile(left, right, k)
    }

    /// Lex ordinals of the `k` highest-frequency records in `[lo, hi)` (WM min = highest freq).
    pub fn top_k_lex(&self, lo: usize, hi: usize, k: usize) -> Vec<u32> {
        let len = hi.saturating_sub(lo);
        let take = k.min(len);
        let mut out = Vec::with_capacity(take);
        for i in 0..take {
            let Some(rank) = self.wm.range_quantile(lo, hi, i) else {
                break;
            };
            out.push(self.rank_to_lex()[rank as usize]);
        }
        out
    }
}

/// Advise the kernel that RankHot sections (META / BITS / RANK_TO_LEX) will be needed.
///
/// Unix only (`madvise` / memmap2 `Advice`). Non-Unix: no-op success.
pub fn prefetch_rank_hot(mmap: &Mmap, sections: &[SectionEntryV1]) -> std::io::Result<()> {
    prefetch_sections(
        mmap,
        sections,
        &[SEC_WAVELET_META, SEC_WAVELET_BITS, SEC_RANK_TO_LEX],
    )
}

/// `madvise(WILLNEED)` is capped per call by the device readahead limit, so advise in 1 MiB
/// chunks to bring a whole section in.
const WILLNEED_CHUNK: usize = 1 << 20;

pub fn prefetch_sections(
    mmap: &Mmap,
    sections: &[SectionEntryV1],
    types: &[u32],
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use memmap2::Advice;
        for &ty in types {
            let Some(sec) = sections.iter().find(|s| s.section_type == ty) else {
                continue;
            };
            let start = sec.offset as usize;
            let end = start.saturating_add(sec.length as usize).min(mmap.len());
            let mut c = start;
            while c < end {
                let n = WILLNEED_CHUNK.min(end - c);
                mmap.advise_range(Advice::WillNeed, c, n)?;
                c += n;
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (mmap, sections, types);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/v8-wm-probe")
    }

    #[test]
    fn meta_roundtrip_both_layouts() {
        for layout in [Layout::Separated, Layout::Interleaved] {
            let encoding = match layout {
                Layout::Separated => ENC_WM_SEPARATED,
                Layout::Interleaved => ENC_WM_INTERLEAVED,
            };
            let m = WaveletMeta {
                layout,
                version: META_VERSION,
                bit_width: 5,
                n: 100,
                wm_bytes: 800,
                encoding,
                align: META_ALIGN,
            };
            let b = m.encode();
            assert_eq!(WaveletMeta::parse(&b).unwrap(), m);
        }
    }

    #[test]
    fn meta_matches_prepare_fixture_if_present() {
        let path = fixture_root().join("phase3/wavelet_meta.bin");
        if !path.is_file() {
            return;
        }
        let bytes = std::fs::read(&path).unwrap();
        let m = WaveletMeta::parse(&bytes).unwrap();
        assert_eq!(m.layout, Layout::Separated);
        assert_eq!(m.encoding, ENC_WM_SEPARATED);
        assert_eq!(m.n, 2_202_284);
        assert_eq!(m.wm_bytes, 7_618_008);
    }

    #[test]
    fn build_open_matches_memory_wm_both_layouts() {
        let rank_by_lex: Vec<u32> = (0..64u32).rev().collect();
        for layout in [Layout::Separated, Layout::Interleaved] {
            let sections = build_wm_sections(&rank_by_lex, layout);
            let mem = match layout {
                Layout::Separated => WaveletMatrix::build(&rank_by_lex),
                Layout::Interleaved => WaveletMatrix::build_interleaved(&rank_by_lex),
            };
            assert_eq!(sections.bits.len(), mem.size_bytes());
            let opened = SegmentWm::open(
                &sections.meta_bytes,
                &sections.bits,
                &encode_rank_to_lex_bytes(&sections.rank_to_lex),
            )
            .unwrap();
            assert_eq!(opened.wm().layout(), layout);
            for l in 0..64 {
                for r in l..=64 {
                    for k in 0..(r - l).min(8) {
                        assert_eq!(
                            opened.range_quantile(l, r, k),
                            mem.range_quantile(l, r, k),
                            "layout={layout:?} [{l},{r}) k={k}"
                        );
                    }
                }
            }
            for (lex, &rank) in rank_by_lex.iter().enumerate() {
                assert_eq!(opened.rank_to_lex()[rank as usize], lex as u32);
            }
        }
    }

    #[test]
    fn top_k_lex_orders_by_frequency() {
        let rank_by_lex = vec![0u32, 2, 1, 3];
        let sections = build_wm_sections(&rank_by_lex, Layout::Separated);
        let opened = SegmentWm::open(
            &sections.meta_bytes,
            &sections.bits,
            &encode_rank_to_lex_bytes(&sections.rank_to_lex),
        )
        .unwrap();
        assert_eq!(opened.top_k_lex(0, 4, 4), vec![0, 2, 1, 3]);
    }

    #[test]
    fn fixture_wm_opens_and_top20_matches_phase1_oracle() {
        let fx = fixture_root();
        let meta_path = fx.join("phase3/wavelet_meta.bin");
        let bits_path = fx.join("wm.bin");
        let r2l_path = fx.join("rank_to_lex.u32");
        if !(meta_path.is_file() && bits_path.is_file() && r2l_path.is_file()) {
            return;
        }
        let opened = SegmentWm::open(
            &std::fs::read(meta_path).unwrap(),
            &std::fs::read(bits_path).unwrap(),
            &std::fs::read(r2l_path).unwrap(),
        )
        .unwrap();
        assert_eq!(opened.meta().n, 2_202_284);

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
            let expect_ranks: Vec<u32> = v["top20"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["frequency_rank"].as_u64().unwrap() as u32)
                .collect();
            let got = opened.top_k_lex(lo, hi, expect.len());
            assert_eq!(got, expect, "prefix={pref} lex ordinals");
            for (i, &lex) in got.iter().enumerate() {
                let rank = opened.range_quantile(lo, hi, i).unwrap();
                assert_eq!(rank, expect_ranks[i], "prefix={pref} k={i}");
                assert_eq!(opened.rank_to_lex()[rank as usize], lex);
            }
        }
    }

    #[test]
    fn mapped_open_matches_owned_open_on_segment() {
        let image = fixture_root().join("phase3/segment.alx");
        if !image.is_file() {
            return;
        }
        let (map, _header, sections) = map_segment_file(&image).unwrap();
        let mapped = SegmentWm::open_mapped(Arc::clone(&map), &sections).unwrap();
        assert!(mapped.is_mapped());
        assert_eq!(mapped.heap_payload_bytes(), 0);

        let range = |ty: u32| {
            let s = sections.iter().find(|s| s.section_type == ty).unwrap();
            &map[s.offset as usize..s.end() as usize]
        };
        let owned = SegmentWm::open(
            range(SEC_WAVELET_META),
            range(SEC_WAVELET_BITS),
            range(SEC_RANK_TO_LEX),
        )
        .unwrap();
        assert!(!owned.is_mapped());
        assert!(owned.heap_payload_bytes() > 0);

        let n = mapped.wm().len();
        for (lo, hi) in [(0, n), (2_028_723, n), (0, 1000), (n / 2, n / 2 + 77)] {
            assert_eq!(mapped.top_k_lex(lo, hi, 50), owned.top_k_lex(lo, hi, 50));
        }
    }

    #[test]
    fn fixture_segment_alx_rankhot_prefetch_and_open() {
        let fx = fixture_root();
        let image = fx.join("phase3/segment.alx");
        if !image.is_file() {
            return;
        }
        let view = auri_static_store::aurilex::open_mapped(&image).unwrap();
        prefetch_rank_hot(&view.mmap, &view.sections).unwrap();

        let meta = view.section(SEC_WAVELET_META).unwrap();
        let bits = view.section(SEC_WAVELET_BITS).unwrap();
        let r2l = view.section(SEC_RANK_TO_LEX).unwrap();
        let opened = SegmentWm::open(view.bytes(meta), view.bytes(bits), view.bytes(r2l)).unwrap();
        assert_eq!(opened.wm().len(), 2_202_284);

        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(fx.join("oracle/top20_z.json")).unwrap())
                .unwrap();
        let lo = v["lo"].as_u64().unwrap() as usize;
        let hi = v["hi"].as_u64().unwrap() as usize;
        let expect: Vec<u32> = v["top20"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["lex_ordinal"].as_u64().unwrap() as u32)
            .collect();
        assert_eq!(opened.top_k_lex(lo, hi, 20), expect);
    }
}
