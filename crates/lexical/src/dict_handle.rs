//! Shared static lexicon handle (AURILEX V8).
//!
//! Wraps one [`V8Lexicon`] (a release root or a bare `.alx` segment) behind the query API the
//! decoder consumes. The handle is read-only; share it as `Arc<DictHandle>`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use auri_protocol::CodeSpace;
use auri_static_store::aurilex::code_space_of;

use crate::hot_cache::{HotCandidate, SelectionClass};
use crate::v8_lexicon::{FilteredScanStats, LexiconError, QueryQuality, V8Lexicon};
use crate::v8_segment_build::LexEntry;

/// Process-wide cache: canonical path → weak handle, plus one warm strong handle.
///
/// IBus builds/destroys an engine on every focus change, so a pure weak cache would
/// unmap/re-warm on every focus. One warm slot keeps the active code space mapped;
/// other code spaces are released once no session holds them.
#[derive(Default)]
struct DictCache {
    handles: HashMap<PathBuf, Weak<DictHandle>>,
    warm: Option<Arc<DictHandle>>,
}

static DICT_CACHE: OnceLock<Mutex<DictCache>> = OnceLock::new();

fn dict_cache() -> &'static Mutex<DictCache> {
    DICT_CACHE.get_or_init(|| Mutex::new(DictCache::default()))
}

/// Drop every cached handle (tests that rebuild a lexicon in place).
pub fn clear_dict_cache() {
    let mut cache = dict_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.handles.clear();
    cache.warm = None;
}

pub struct DictHandle {
    lex: V8Lexicon,
}

impl DictHandle {
    /// Open a release root (directory with `manifest.json`) or a segment file, shared per process.
    pub fn open(path: impl AsRef<Path>) -> Result<Arc<Self>, LexiconError> {
        let p = path.as_ref();
        let key = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let mut cache = dict_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = cache.handles.get(&key).and_then(Weak::upgrade) {
            cache.warm = Some(Arc::clone(&h));
            return Ok(h);
        }
        let h = Self::open_uncached(p)?;
        cache.handles.insert(key, Arc::downgrade(&h));
        cache.warm = Some(Arc::clone(&h));
        Ok(h)
    }

    /// Open `<root>/<code_space>` and verify the segment header carries the same identity.
    pub fn open_code_space(
        root: impl AsRef<Path>,
        code_space: CodeSpace,
    ) -> Result<Arc<Self>, LexiconError> {
        let root = root.as_ref();
        let Some(path) = resolve_code_space_dir(root, code_space) else {
            return Err(LexiconError::NotFound(root.join(code_space.as_str())));
        };
        let handle = Self::open(&path)?;
        let header = handle.lex.segment().header();
        if code_space_of(header.normalization_id, header.codec_uuid) != Some(code_space) {
            // Do not leave a mismatched handle warm/cached after rejecting the directory.
            clear_dict_cache();
            return Err(LexiconError::Profile(format!(
                "code space mismatch: expected {}, header normalization 0x{:08x}",
                code_space.as_str(),
                header.normalization_id
            )));
        }
        Ok(handle)
    }

    pub fn open_uncached(path: impl AsRef<Path>) -> Result<Arc<Self>, LexiconError> {
        Ok(Arc::new(DictHandle {
            lex: V8Lexicon::open(path.as_ref())?,
        }))
    }

    /// In-memory lexicon built from `entries` (tests, fixtures, holdout dictionaries).
    pub fn from_entries(entries: Vec<LexEntry>) -> Result<Arc<Self>, LexiconError> {
        Ok(Arc::new(DictHandle {
            lex: V8Lexicon::from_entries(entries)?,
        }))
    }

    pub fn from_image(image: &[u8]) -> Result<Arc<Self>, LexiconError> {
        Ok(Arc::new(DictHandle {
            lex: V8Lexicon::from_image(image)?,
        }))
    }

    pub fn lexicon(&self) -> &V8Lexicon {
        &self.lex
    }

    /// Immutable snapshot identity for diagnostics/leases. Row ids are only
    /// meaningful together with this identity.
    pub fn snapshot_id(&self) -> auri_protocol::lexical::LexicalSnapshotId {
        let identity = self.lex.segment().snapshot().identity();
        auri_protocol::lexical::LexicalSnapshotId::new(
            identity.segment_uuid,
            identity.generation,
            identity.order_policy_id,
            identity.record_count,
        )
    }

    /// Rows whose code starts with `prefix`, Top-N.
    pub fn query_prefix(&self, prefix: &str, n: usize) -> Vec<HotCandidate> {
        self.lex.query_prefix_quality_n(prefix, n).0
    }

    /// Rows whose code equals `code`, Top-N.
    pub fn query_exact(&self, code: &str, n: usize) -> Vec<HotCandidate> {
        self.lex.query_exact_quality_n(code, n).0
    }

    pub fn query_prefix_quality(
        &self,
        prefix: &str,
        n: usize,
    ) -> (Vec<HotCandidate>, QueryQuality) {
        self.lex.query_prefix_quality_n(prefix, n)
    }

    pub fn query_exact_quality(&self, code: &str, n: usize) -> (Vec<HotCandidate>, QueryQuality) {
        self.lex.query_exact_quality_n(code, n)
    }

    /// Atomic complete enumeration (never WM). See [`V8Lexicon::enumerate_exact_block`].
    pub fn enumerate_exact_block(&self, pinyin: &str) -> crate::v8_lexicon::ExactBlockEnumeration {
        self.lex.enumerate_exact_block(pinyin)
    }

    /// Complete single-character enumeration for one exact syllable via `SEC_CHAR_LEX`.
    pub fn enumerate_single_chars_for_syllable(&self, pinyin: &str) -> Vec<HotCandidate> {
        self.lex.enumerate_single_chars_for_syllable(pinyin)
    }

    /// Zero-cache Top-`n` distinct single-character entries matching `prefix` and `keep`.
    pub fn query_single_chars_top_n<F>(&self, prefix: &str, n: usize, keep: F) -> Vec<HotCandidate>
    where
        F: FnMut(&str, &str) -> bool,
    {
        self.lex.query_single_chars_top_n(prefix, n, keep)
    }

    /// 调用方给定完整性上限；仅用于诊断/极端块降级，不改变默认产品上限。
    pub fn enumerate_exact_block_with_limit(
        &self,
        pinyin: &str,
        limit: usize,
    ) -> crate::v8_lexicon::ExactBlockEnumeration {
        self.lex.enumerate_exact_block_with_limit(pinyin, limit)
    }

    pub fn exact_block_len(&self, pinyin: &str) -> usize {
        self.lex.exact_block_len(pinyin)
    }

    /// Codes are normalized (no separators), so an initials query is a prefix query.
    pub fn query_initials(&self, initials: &str, n: usize) -> Vec<HotCandidate> {
        self.query_prefix(initials, n)
    }

    /// Abbreviation → Top-N whole words. `None` = key not covered by the index.
    pub fn query_abbrev_wholes_index(&self, abbrev: &str, n: usize) -> Option<Vec<HotCandidate>> {
        self.lex.query_abbrev_wholes_index(abbrev, n)
    }

    /// Ranked prefix Top-N keeping only rows where `keep(pinyin, text, units)`.
    ///
    /// `units` is the row's syllable segmentation (one byte per syllable,
    /// `len | tone << 4 | alt << 7`, `Σlen == pinyin.len()`; empty = unitless row).
    pub fn query_prefix_filtered<F>(&self, prefix: &str, n: usize, keep: F) -> Vec<HotCandidate>
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        self.lex.query_prefix_filtered_quality(prefix, n, keep).0
    }

    /// Filtered prefix walk plus scan counters (microbench / tests; no user text).
    pub fn query_prefix_filtered_stats<F>(
        &self,
        prefix: &str,
        n: usize,
        keep: F,
    ) -> (Vec<HotCandidate>, FilteredScanStats)
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        let ((cands, _), st) = self
            .lex
            .query_prefix_filtered_quality_stats(prefix, n, keep);
        (cands, st)
    }

    /// Side-car filtered prefix with an explicit visit soft-cap (never raises the
    /// main-path [`crate::v8_lexicon`] budget).
    pub fn query_prefix_filtered_capped<F>(
        &self,
        prefix: &str,
        n: usize,
        max_scan: usize,
        keep: F,
    ) -> Vec<HotCandidate>
    where
        F: FnMut(&str, &str, &[u8]) -> bool,
    {
        self.lex
            .query_prefix_filtered_quality_stats_capped(prefix, n, max_scan, keep)
            .0
             .0
    }

    /// Prefix Top-N within a selection class. Initial seeding must use
    /// [`SelectionClass::SingleChar`]: the plain prefix window for a high-frequency initial is
    /// filled by multi-char words and would push out single chars such as `您`.
    pub fn query_prefix_class(
        &self,
        prefix: &str,
        n: usize,
        class: SelectionClass,
    ) -> Vec<HotCandidate> {
        self.lex.query_prefix_class(prefix, n, class)
    }

    /// `pinyin` is some row's exact code (`false` means the query can be skipped).
    pub fn contains_exact(&self, pinyin: &str) -> bool {
        self.lex.contains_exact(pinyin)
    }

    pub fn entry_count(&self) -> usize {
        self.lex.entry_count()
    }

    /// Lexicon identity for decoder caches.
    pub fn base_generation(&self) -> u64 {
        self.lex.generation()
    }

    /// Static lexicons carry no overlay.
    pub fn delta_generation(&self) -> u64 {
        0
    }
}

/// Resolve `<root>/<code_space>` if it is a release root containing `manifest.json`.
pub fn resolve_code_space_dir(root: impl AsRef<Path>, code_space: CodeSpace) -> Option<PathBuf> {
    let path = root.as_ref().join(code_space.as_str());
    is_release_root(&path).then_some(path)
}

/// Pinyin lexicon for tests and benches.
///
/// 1. `AURI_LEXICON_ROOT` → `{root}/pinyin` (an explicit empty value disables lookup).
/// 2. Workspace-relative `../../data/lexicons/pinyin` (`scripts/fetch-lexicons.sh` output).
/// 3. Sibling `auritype-data` checkout's lexicons
///    (`../../../auritype-data/lexicons` from a crate dir, or
///    `../auritype-data/lexicons` from the workspace root) —
///    so a multi-repo development machine downloads each lexicon once.
/// 4. Installed system tree `/usr/share/auritype/lexicons`.
///
/// Auto-discovered fallback roots require `segments/base-1.alx` alongside
/// `manifest.json`, because `auritype-data/lexicons/*/manifest.json` is
/// tracked in Git even before `make fetch` downloads the `.alx` blobs.
///
/// Returns a release root containing `manifest.json`, or `None`.
pub fn resolve_pinyin_dict_path() -> Option<PathBuf> {
    if let Ok(root) = std::env::var("AURI_LEXICON_ROOT") {
        if root.is_empty() {
            return None;
        }
        if let Some(path) = resolve_code_space_dir(&root, CodeSpace::Pinyin) {
            return Some(path);
        }
    }
    for root in [
        "../../data/lexicons",
        "../../../auritype-data/lexicons",
        "../auritype-data/lexicons",
        "/usr/share/auritype/lexicons",
    ] {
        if let Some(path) = resolve_code_space_dir(root, CodeSpace::Pinyin) {
            if path.join("segments/base-1.alx").is_file() {
                return Some(path);
            }
        }
    }
    None
}

pub fn is_release_root(path: &Path) -> bool {
    path.join(auri_static_store::aurilex::release::MANIFEST_FILE)
        .is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_entries_round_trip_and_generation_identity() {
        let a = DictHandle::from_entries(vec![
            LexEntry::new("shi", "是", 900).with_syllables(&[3]),
            LexEntry::new("shijian", "时间", 800).with_syllables(&[3, 4]),
        ])
        .unwrap();
        let b =
            DictHandle::from_entries(vec![LexEntry::new("shi", "是", 900).with_syllables(&[3])])
                .unwrap();
        assert_eq!(a.entry_count(), 2);
        assert_eq!(a.query_prefix("shi", 5).len(), 2);
        assert_eq!(a.query_exact("shi", 5)[0].text, "是");
        assert_ne!(a.base_generation(), b.base_generation());
    }

    fn write_segment(
        dir: &Path,
        name: &str,
        entries: Vec<LexEntry>,
        opts: &crate::v8_segment_build::BuildOptions,
    ) -> PathBuf {
        let built = crate::v8_segment_build::build_segment(entries, opts).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, &built.image).unwrap();
        path
    }

    #[test]
    fn same_path_returns_shared_handle_and_warm_slot_keeps_one() {
        clear_dict_cache();
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![LexEntry::new("a", "工", 100)];
        let a = write_segment(
            dir.path(),
            "a.alx",
            entries.clone(),
            &crate::v8_segment_build::BuildOptions::default(),
        );
        let b = write_segment(
            dir.path(),
            "b.alx",
            entries,
            &crate::v8_segment_build::BuildOptions::default(),
        );
        let h1 = DictHandle::open(&a).unwrap();
        let h2 = DictHandle::open(&a).unwrap();
        assert!(Arc::ptr_eq(&h1, &h2));
        let old = Arc::downgrade(&h1);
        drop(h2);
        drop(h1);
        let h3 = DictHandle::open(&b).unwrap();
        assert!(
            old.upgrade().is_none(),
            "warm slot should release old handle"
        );
        drop(h3);
        clear_dict_cache();
    }

    #[test]
    fn open_code_space_rejects_directory_identity_mismatch() {
        clear_dict_cache();
        let Some(pinyin) = resolve_pinyin_dict_path().and_then(|p| p.canonicalize().ok()) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&pinyin, dir.path().join("pinyin")).unwrap();
        std::os::unix::fs::symlink(&pinyin, dir.path().join("wubi86")).unwrap();
        let ok = DictHandle::open_code_space(dir.path(), CodeSpace::Pinyin);
        assert!(ok.is_ok());
        let mismatch = DictHandle::open_code_space(dir.path(), CodeSpace::Wubi86);
        assert!(mismatch.is_err(), "pinyin header must not open as wubi86");
        clear_dict_cache();
    }

    /// ROW3 side-car soft-cap: visit budget is honored without raising main FILTERED budget.
    #[test]
    fn query_prefix_filtered_capped_bounds_visits() {
        let dict = DictHandle::from_entries(vec![
            LexEntry::new("gaoxing", "高兴", 900).with_syllables(&[3, 4]),
            LexEntry::new("gaoxingdi", "高兴地", 800).with_syllables(&[3, 4, 2]),
            LexEntry::new("gaoxingqilai", "高兴起来", 700).with_syllables(&[3, 4, 2, 3]),
            LexEntry::new("gaoxingwanle", "高兴完了", 600).with_syllables(&[3, 4, 3, 2]),
        ])
        .unwrap();
        let uncapped =
            dict.query_prefix_filtered("gaoxing", 8, |py, _, _| py.len() > "gaoxing".len());
        assert!(uncapped.len() >= 2);
        let soft = dict
            .query_prefix_filtered_capped("gaoxing", 8, 1, |py, _, _| py.len() > "gaoxing".len());
        assert!(
            soft.len() <= 1,
            "soft-cap=1 must bound materialization: got {}",
            soft.len()
        );
    }
}
