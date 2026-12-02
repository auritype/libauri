//! Table (Wubi86/98) decode service.
//!
//! One code space per session: `load_lexicons` opens only the active table's
//! AURILEX release. There is no syllable trie, bigram model, or edit cache.
//! The user dictionary is the shared runtime, opened on this table's code space.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use auri_lexical::DictHandle;
use auri_protocol::{CodeSpace, TableId};
use kernel::foundation::candidate::{Candidate, CandidateSource};
use kernel::protocol::config::CoreConfig;
use kernel::protocol::stage::{DecodeRequest, DecodeService};

use crate::user_dict_runtime::UserDictRuntime;

/// Table decode service bound to exactly one Wubi code space.
pub struct TableDecodeService {
    root: PathBuf,
    table: RwLock<TableId>,
    /// Wildcard letter for table queries; Wubi uses `z`.
    wildcard: Option<char>,
    dict: RwLock<Option<Arc<DictHandle>>>,
    userdict_root: RwLock<Option<String>>,
    userdict: UserDictRuntime,
}

impl TableDecodeService {
    pub fn new(root: impl Into<PathBuf>, table: TableId) -> Self {
        Self {
            root: root.into(),
            table: RwLock::new(table),
            wildcard: Some('z'),
            dict: RwLock::new(None),
            userdict_root: RwLock::new(None),
            userdict: UserDictRuntime::new(None),
        }
    }

    /// Test/diagnostic constructor over an in-memory lexicon.
    pub fn from_handle(root: impl Into<PathBuf>, table: TableId, dict: Arc<DictHandle>) -> Self {
        Self {
            root: root.into(),
            table: RwLock::new(table),
            wildcard: Some('z'),
            dict: RwLock::new(Some(dict)),
            userdict_root: RwLock::new(None),
            userdict: UserDictRuntime::new(None),
        }
    }

    pub fn table(&self) -> TableId {
        *self.table.read().unwrap()
    }

    fn candidate_limit(&self, requested: u32, cfg: &CoreConfig) -> usize {
        let limit = if requested == 0 {
            cfg.max_candidates.min(32)
        } else {
            requested as usize
        };
        limit.max(1)
    }

    fn query(&self, code: &str, limit: usize) -> Vec<Candidate> {
        let dict = self.dict.read().unwrap();
        let Some(dict) = dict.as_ref() else {
            return Vec::new();
        };
        let exact = dict.query_exact(code, limit);
        let mut seen = HashSet::with_capacity(limit);
        let mut out = Vec::with_capacity(limit);
        for row in exact {
            if !seen.insert(row.text.clone()) {
                continue;
            }
            out.push(candidate_from_row(&row, code));
        }
        if out.len() >= limit {
            out.truncate(limit);
            return out;
        }
        let cap = limit - out.len();
        let mut prefix = dict.query_prefix(code, limit);
        prefix.retain(|row| row.pinyin != code && !seen.contains(&row.text));
        prefix.sort_by(|a, b| b.freq.cmp(&a.freq));
        for row in prefix.into_iter().take(cap) {
            out.push(candidate_from_row(&row, code).with_table_tier(1));
        }
        out
    }

    /// Wildcard query: expand each wildcard position to a–y, collect exact
    /// rows first, then fill with prefix rows. This deliberately keeps the
    /// exact group sorted by frequency instead of by expansion order.
    fn query_wildcard(&self, pattern: &str, limit: usize) -> Vec<Candidate> {
        const MAX_EXPANSIONS: usize = 100;
        let Some(wildcard) = self.wildcard else {
            return Vec::new();
        };
        if !pattern.contains(wildcard) {
            return self.query(pattern, limit);
        }
        let dict = self.dict.read().unwrap();
        let Some(dict) = dict.as_ref() else {
            return Vec::new();
        };

        let mut codes = Vec::new();
        let mut stack: Vec<(String, usize)> = vec![(String::new(), 0)];
        while let Some((prefix, pos)) = stack.pop() {
            if codes.len() >= MAX_EXPANSIONS {
                break;
            }
            if pos == pattern.len() {
                codes.push(prefix);
                continue;
            }
            let ch = pattern[pos..].chars().next().unwrap_or('\0');
            let next = pos + ch.len_utf8();
            if ch == wildcard {
                for letter in b'a'..=b'y' {
                    stack.push((format!("{prefix}{}", letter as char), next));
                }
            } else {
                stack.push((format!("{prefix}{ch}"), next));
            }
        }

        let mut exact: Vec<auri_lexical::HotCandidate> = Vec::new();
        for code in &codes {
            exact.extend(dict.query_exact(code, limit));
        }
        exact.sort_by(|a, b| b.freq.cmp(&a.freq));
        let mut seen = HashSet::with_capacity(limit);
        let mut out = Vec::with_capacity(limit);
        for row in exact {
            if out.len() >= limit {
                break;
            }
            if seen.insert(row.text.clone()) {
                out.push(candidate_from_row(&row, pattern));
            }
        }
        if out.len() >= limit {
            return out;
        }

        // Prefix fill is budgeted per concrete code; never run 25 full scans.
        let remaining = limit - out.len();
        let per_code = (remaining / codes.len().max(1)).max(1);
        let mut prefix: Vec<auri_lexical::HotCandidate> = Vec::new();
        for code in &codes {
            prefix.extend(
                dict.query_prefix(code, per_code)
                    .into_iter()
                    .filter(|row| row.pinyin != *code),
            );
        }
        prefix.sort_by(|a, b| b.freq.cmp(&a.freq));
        for row in prefix {
            if out.len() >= limit {
                break;
            }
            if seen.insert(row.text.clone()) {
                out.push(candidate_from_row(&row, pattern).with_table_tier(1));
            }
        }
        out
    }
}
fn candidate_from_row(row: &auri_lexical::HotCandidate, code: &str) -> Candidate {
    Candidate::new(
        row.text.clone(),
        row.freq as f32,
        CandidateSource::Viterbi,
        0,
    )
    .with_consumed_end(code.len())
    .with_word_count(1)
    .with_multi_char_word(row.text.chars().count() > 1)
    .with_syllable_ends(Vec::new())
}

impl DecodeService for TableDecodeService {
    fn load_dict(&self, _path: &str) -> Result<(), String> {
        Err("TableDecodeService uses load_lexicons (root/<code-space>)".to_string())
    }

    fn load_lexicons(&self, root: &str) -> Result<(), String> {
        let table = self.table();
        let handle = DictHandle::open_code_space(root, table.code_space())
            .map_err(|e| format!("open {}: {e}", table.as_str()))?;
        *self.dict.write().unwrap() = Some(handle);
        Ok(())
    }

    fn entry_count(&self) -> usize {
        self.dict
            .read()
            .unwrap()
            .as_ref()
            .map(|d| d.entry_count())
            .unwrap_or(0)
    }

    fn decode(&self, req: &DecodeRequest, cfg: &CoreConfig, _context: &[String]) -> Vec<Candidate> {
        let code: String = req
            .preedit
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if code.is_empty() {
            return Vec::new();
        }
        let limit = self.candidate_limit(req.candidate_limit, cfg);
        if self
            .wildcard
            .is_some_and(|wildcard| code.contains(wildcard))
        {
            self.query_wildcard(&code, limit)
        } else {
            self.query(&code, limit)
        }
    }

    fn apply_config(&self, cfg: &CoreConfig) {
        let changed = {
            let mut table = self.table.write().unwrap();
            if *table == cfg.wubi.variant {
                false
            } else {
                *table = cfg.wubi.variant;
                true
            }
        };
        if changed {
            let root = self.root.to_string_lossy().to_string();
            if let Err(e) = self.load_lexicons(&root) {
                tracing::warn!("table variant reopen failed (root={root}): {e}");
            }
            self.rebind_user_dict(cfg.wubi.variant.code_space());
        }
    }

    fn set_user_dict_path(&self, dir: &str) {
        self.bind_user_dict(dir, self.table().code_space());
    }

    fn bind_user_dict(&self, root: &str, space: CodeSpace) {
        *self.userdict_root.write().unwrap() = Some(root.to_string());
        let space = match space {
            CodeSpace::Pinyin => self.table().code_space(),
            other => other,
        };
        self.userdict.bind(root, space);
    }

    fn flush_user_dict(&self) -> Result<(), String> {
        self.userdict.flush()
    }

    fn user_words_exact(&self, key: &str) -> Vec<(String, u32)> {
        self.userdict.exact(key)
    }
}

impl TableDecodeService {
    fn rebind_user_dict(&self, space: CodeSpace) {
        let Some(root) = self.userdict_root.read().unwrap().clone() else {
            return;
        };
        self.userdict.bind(&root, space);
    }
}

impl TableDecodeService {
    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auri_lexical::v8_segment_build::LexEntry;
    use auri_protocol::InputScheme;
    use kernel::protocol::stage::DecodeRequest;

    fn service() -> TableDecodeService {
        let entries = vec![
            LexEntry::new("a", "工", 4000),
            LexEntry::new("a", "戈", 3000),
            LexEntry::new("aa", "式", 5000),
            LexEntry::new("aa", "戒", 1000),
            LexEntry::new("aaa", "工", 4000),
            LexEntry::new("ynka", "甲", 10),
            LexEntry::new("ynkb", "乙", 20),
        ];
        let handle = DictHandle::from_entries(entries).unwrap();
        TableDecodeService::from_handle("/tmp/wubi-test", TableId::Wubi86, handle)
    }

    fn req(preedit: &str, limit: u32) -> DecodeRequest {
        DecodeRequest {
            scheme: InputScheme::Table(TableId::Wubi86),
            mode: kernel::protocol::mode::InputMode::Native,
            preedit: preedit.to_string(),
            quanpin: Vec::new(),
            jianpin: false,
            correction_policy: kernel::protocol::query::CorrectionPolicy::default(),
            candidate_limit: limit,
            config_epoch: kernel::protocol::epoch::ConfigEpoch::default(),
            latency_budget_us: 0,
        }
    }

    #[test]
    fn exact_group_precedes_prefix_group() {
        let svc = service();
        let out = svc.decode(&req("a", 8), &CoreConfig::default(), &[]);
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["工", "戈", "式", "戒"]
        );
        assert_eq!(out[0].consumed_end, 1);
        assert_eq!(out[2].source, CandidateSource::Viterbi);
        assert!(out[2].syllable_ends.is_empty());
        assert!(out[2].reading.is_none());
    }

    #[test]
    fn exact_rows_are_table_exact_prefix_rows_are_not() {
        let svc = service();
        let out = svc.decode(&req("a", 8), &CoreConfig::default(), &[]);
        let exact: Vec<_> = out.iter().filter(|c| c.table_tier.is_none()).collect();
        let prefix: Vec<_> = out.iter().filter(|c| c.table_tier == Some(1)).collect();
        assert!(!exact.is_empty());
        assert!(!prefix.is_empty());
        assert!(exact.iter().all(|c| c.is_table_exact()));
        assert!(prefix.iter().all(|c| !c.is_table_exact()));
        assert!(exact.iter().all(|c| c.source == CandidateSource::Viterbi));
        assert!(prefix.iter().all(|c| c.source == CandidateSource::Viterbi));
    }

    #[test]
    fn zero_limit_uses_table_default_and_prefix_freq_order() {
        let svc = service();
        let out = svc.decode(&req("a", 0), &CoreConfig::default(), &[]);
        assert!(out.len() >= 4);
        let aaa = svc.decode(&req("aaa", 8), &CoreConfig::default(), &[]);
        assert_eq!(aaa[0].text, "工");
    }

    #[test]
    fn config_switch_updates_variant_without_touching_entries() {
        let svc = service();
        let mut cfg = CoreConfig::default();
        cfg.wubi.variant = TableId::Wubi98;
        svc.apply_config(&cfg);
        assert_eq!(svc.table(), TableId::Wubi98);
        assert_eq!(svc.entry_count(), 7);
    }

    #[test]
    #[ignore = "requires data/lexicons/wubi86; run: cargo test -p auri-decoder --release --lib real_wubi_wildcard_p99 -- --ignored --nocapture"]
    fn real_wubi_wildcard_p99_under_1ms() {
        use std::time::Instant;
        let root = Path::new("../../data/lexicons");
        let svc = TableDecodeService::new(root, TableId::Wubi86);
        svc.load_lexicons(&root.to_string_lossy()).unwrap();
        let cfg = CoreConfig::default();
        let mut sample = svc.decode(&req("ynkz", 0), &cfg, &[]);
        assert!(!sample.is_empty(), "ynkz wildcard should find candidates");
        sample.truncate(8);
        let mut timings = Vec::with_capacity(500);
        for _ in 0..500 {
            let t = Instant::now();
            let _ = svc.decode(&req("ynkz", 0), &cfg, &[]);
            timings.push(t.elapsed().as_nanos() as u64);
        }
        timings.sort_unstable();
        let p99_us = timings[495] as f64 / 1000.0;
        eprintln!(
            "wubi wildcard warm_p99={p99_us:.1}us first={} rows",
            sample.len()
        );
        assert!(p99_us < 1000.0, "wildcard warm P99 {p99_us}us >= 1ms");
    }

    #[test]
    #[ignore = "requires data/lexicons/wubi86; run: cargo test -p auri-decoder --release --lib real_wubi_warm_p99 -- --ignored --nocapture"]
    fn real_wubi_warm_p99_under_1ms() {
        use std::time::Instant;
        let root = Path::new("../../data/lexicons");
        let svc = TableDecodeService::new(root, TableId::Wubi86);
        svc.load_lexicons(&root.to_string_lossy()).unwrap();
        let mut cfg = CoreConfig::default();
        cfg.max_candidates = 32;
        let codes = ["a", "aa", "aaa", "aadj", "wqiy"];
        let mut cold = 0u128;
        for i in 0..2000 {
            let code = codes[i % codes.len()];
            let t = Instant::now();
            let out = svc.decode(&req(code, 0), &cfg, &[]);
            let us = t.elapsed().as_micros();
            if i == 0 {
                cold = us;
            }
            assert!(out.len() <= 32, "1-code prefix scan must stay capped");
        }
        let mut timings = Vec::with_capacity(1000);
        for i in 0..1000 {
            let code = codes[i % codes.len()];
            let t = Instant::now();
            let _ = svc.decode(&req(code, 0), &cfg, &[]);
            timings.push(t.elapsed().as_nanos() as u64);
        }
        timings.sort_unstable();
        let p99_us = timings[990] as f64 / 1000.0;
        eprintln!("wubi table cold_first={cold}us warm_p99={p99_us:.1}us");
        assert!(p99_us < 1000.0, "warm P99 {p99_us}us >= 1ms");
    }

    #[test]
    fn wildcard_sorts_exact_group_by_frequency() {
        let svc = service();
        let out = svc.decode(&req("ynkz", 8), &CoreConfig::default(), &[]);
        assert_eq!(
            out.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["乙", "甲"],
            "exact wildcard rows must be frequency-sorted, not a..y ordered"
        );
        assert!(out.iter().all(|c| c.table_tier.is_none()));
    }

    #[test]
    fn wildcard_leading_z_stays_capped_and_prefix_tiered() {
        let svc = service();
        let out = svc.decode(&req("z", 8), &CoreConfig::default(), &[]);
        assert!(out.len() <= 8);
        assert!(out.iter().any(|c| c.text == "工"));
        // `aa` is a longer code and must be a prefix-tier row.
        let aa = out.iter().find(|c| c.text == "式").expect("prefix row");
        assert_eq!(aa.table_tier, Some(1));
    }

    #[test]
    fn uppercase_and_syllable_separators_are_filtered() {
        let svc = service();
        // "A-A" filters to "aa"; separators never reach the table query.
        let out = svc.decode(&req("A-A", 8), &CoreConfig::default(), &[]);
        assert_eq!(out[0].text, "式");
    }
}
