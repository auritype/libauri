//! M6：Input Codec + 音节 DAG + Viterbi / K-best。
//!
//! 音节表复用 [`auri_input::syllables`]；双拼复用 [`auri_input::shuangpin`]。
//! 契约：`docs/governance/rfc/v8-m6-codec-path.md`。

use std::fmt;
use std::sync::OnceLock;

use auri_input::shuangpin;
use auri_input::syllables::{
    build_syllable_trie, strip_apostrophe_cuts, SyllableTrie, MAX_SYLLABLE_LEN,
};
use auri_protocol::snapshots::ShuangpinScheme;
use auri_static_store::aurilex::constants::CODEC_UUID_FULL_PINYIN_V1;

/// Double-pinyin codec UUID (distinct from full-pinyin Segment Header).
pub const CODEC_UUID_SHUANGPIN_V1: [u8; 16] = [
    0xa8, 0x3c, 0x1e, 0x5b, 0x9d, 0x42, 0x4f, 0x70, 0xb2, 0x16, 0x8e, 0x5a, 0x71, 0x0c, 0xd4, 0x3f,
];

pub const SCHEMA_PINYIN_V1: u32 = 1;
pub const SCHEMA_SHUANGPIN_V1: u32 = 1;

/// Default segmentation penalty λ (design §6.4 syllable-layer score).
pub const DEFAULT_SEGMENT_LAMBDA: i64 = 1;

fn syllable_trie() -> &'static SyllableTrie {
    static TRIE: OnceLock<SyllableTrie> = OnceLock::new();
    TRIE.get_or_init(build_syllable_trie)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    EmptyInput,
    NoValidSyllablePath,
    InvalidLimit,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::EmptyInput => write!(f, "empty input"),
            PathError::NoValidSyllablePath => write!(f, "NO_VALID_SYLLABLE_PATH"),
            PathError::InvalidLimit => write!(f, "invalid K / limit"),
        }
    }
}

impl std::error::Error for PathError {}

/// Arc in the syllable DAG (design §6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyllableArc {
    pub start: usize,
    pub end: usize,
    pub syllable: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyllableDag {
    /// Letter-only input length (apostrophes stripped).
    pub len: usize,
    pub arcs: Vec<SyllableArc>,
    /// Hard cut offsets into letter-only string (from `'`).
    pub cuts: Vec<usize>,
}

impl SyllableDag {
    pub fn arcs_from(&self, start: usize) -> impl Iterator<Item = &SyllableArc> {
        self.arcs.iter().filter(move |a| a.start == start)
    }
}

/// Build syllable DAG over normalized lowercase letters (+ optional `'` cuts).
pub fn build_syllable_dag(normalized: &str) -> Result<SyllableDag, PathError> {
    if normalized.is_empty() {
        return Err(PathError::EmptyInput);
    }
    let (letters, cuts) = strip_apostrophe_cuts(normalized);
    if letters.is_empty() {
        return Err(PathError::EmptyInput);
    }
    if !letters.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(PathError::NoValidSyllablePath);
    }
    let bytes = letters.as_bytes();
    let n = bytes.len();
    let trie = syllable_trie();
    let cut_set: std::collections::HashSet<usize> = cuts.iter().copied().collect();

    let mut arcs = Vec::new();
    let mut ends_buf = [0usize; MAX_SYLLABLE_LEN];
    for pos in 0..n {
        let count = trie.syllable_ends(bytes, pos, &mut ends_buf);
        for &end in ends_buf[..count].iter() {
            // Apostrophe hard cuts: cannot cross a cut interior.
            if cuts.iter().any(|&c| pos < c && c < end) {
                continue;
            }
            // If `pos` is after a cut, that's fine; arcs may start at cut boundaries.
            let _ = &cut_set;
            let syllable = letters[pos..end].to_string();
            arcs.push(SyllableArc {
                start: pos,
                end,
                syllable,
            });
        }
    }

    // Reachability from 0
    let mut reach = vec![false; n + 1];
    reach[0] = true;
    for pos in 0..n {
        if !reach[pos] {
            continue;
        }
        for a in arcs.iter().filter(|a| a.start == pos) {
            reach[a.end] = true;
        }
    }
    if !reach[n] {
        return Err(PathError::NoValidSyllablePath);
    }

    Ok(SyllableDag { len: n, arcs, cuts })
}

fn arc_score(arc: &SyllableArc, lambda: i64) -> i64 {
    let len = (arc.end - arc.start) as i64;
    len * len - lambda
}

/// One complete syllable path covering `[0, dag.len)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyllablePath {
    pub syllables: Vec<String>,
    pub score: i64,
}

impl SyllablePath {
    pub fn surface_code(&self) -> String {
        self.syllables.concat()
    }

    pub fn joined(&self, sep: &str) -> String {
        self.syllables.join(sep)
    }
}

#[derive(Clone)]
struct NodeBest {
    score: i64,
    /// Previous position + arc index into dag.arcs
    prev: Option<(usize, usize)>,
}

/// Single best path (Viterbi / DP).
pub fn viterbi_best(dag: &SyllableDag, lambda: i64) -> Result<SyllablePath, PathError> {
    let n = dag.len;
    let mut best: Vec<Option<NodeBest>> = vec![None; n + 1];
    best[0] = Some(NodeBest {
        score: 0,
        prev: None,
    });

    for pos in 0..n {
        let Some(ref nb) = best[pos] else { continue };
        let base = nb.score;
        for (ai, arc) in dag.arcs.iter().enumerate() {
            if arc.start != pos {
                continue;
            }
            let sc = base + arc_score(arc, lambda);
            let cell = &mut best[arc.end];
            let better = match cell {
                None => true,
                Some(cur) => {
                    sc > cur.score
                        || (sc == cur.score
                            && arc.syllable.as_str()
                                < dag
                                    .arcs
                                    .get(cur.prev.map(|(_, i)| i).unwrap_or(ai))
                                    .map(|a| a.syllable.as_str())
                                    .unwrap_or(""))
                }
            };
            if better {
                *cell = Some(NodeBest {
                    score: sc,
                    prev: Some((pos, ai)),
                });
            }
        }
    }

    let Some(end) = best[n].clone() else {
        return Err(PathError::NoValidSyllablePath);
    };
    let mut syllables = Vec::new();
    let mut cur = n;
    let mut guard = 0;
    while cur > 0 {
        guard += 1;
        if guard > n + 2 {
            return Err(PathError::NoValidSyllablePath);
        }
        let nb = best[cur].as_ref().ok_or(PathError::NoValidSyllablePath)?;
        let (prev, ai) = nb.prev.ok_or(PathError::NoValidSyllablePath)?;
        syllables.push(dag.arcs[ai].syllable.clone());
        cur = prev;
    }
    syllables.reverse();
    Ok(SyllablePath {
        syllables,
        score: end.score,
    })
}

#[derive(Clone)]
struct Hyp {
    score: i64,
    /// Arc indices from start to here (in order).
    arcs: Vec<usize>,
}

/// Top-K complete paths. `truncated=true` if more than K candidates were pruned at any node.
pub fn k_best_paths(
    dag: &SyllableDag,
    k: usize,
    lambda: i64,
) -> Result<(Vec<SyllablePath>, bool), PathError> {
    if k == 0 {
        return Err(PathError::InvalidLimit);
    }
    let n = dag.len;
    let mut beams: Vec<Vec<Hyp>> = vec![Vec::new(); n + 1];
    beams[0].push(Hyp {
        score: 0,
        arcs: Vec::new(),
    });
    let mut truncated = false;

    for pos in 0..n {
        if beams[pos].is_empty() {
            continue;
        }
        let outgoing: Vec<(usize, usize)> = dag
            .arcs
            .iter()
            .enumerate()
            .filter(|(_, a)| a.start == pos)
            .map(|(ai, a)| (ai, a.end))
            .collect();
        let mut extensions: Vec<(usize, Hyp)> = Vec::new();
        for hyp in &beams[pos] {
            for &(ai, end) in &outgoing {
                let mut next_arcs = hyp.arcs.clone();
                next_arcs.push(ai);
                extensions.push((
                    end,
                    Hyp {
                        score: hyp.score + arc_score(&dag.arcs[ai], lambda),
                        arcs: next_arcs,
                    },
                ));
            }
        }
        for (end, nh) in extensions {
            beams[end].push(nh);
        }
        for end in (pos + 1)..=n {
            if beams[end].len() > k {
                truncated = true;
                beams[end].sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.arcs.cmp(&b.arcs)));
                beams[end].truncate(k);
            }
        }
    }

    let mut finals = std::mem::take(&mut beams[n]);
    if finals.is_empty() {
        return Err(PathError::NoValidSyllablePath);
    }
    finals.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.arcs.cmp(&b.arcs)));
    if finals.len() > k {
        truncated = true;
        finals.truncate(k);
    }
    let paths = finals
        .into_iter()
        .map(|h| SyllablePath {
            score: h.score,
            syllables: h
                .arcs
                .iter()
                .map(|&ai| dag.arcs[ai].syllable.clone())
                .collect(),
        })
        .collect();
    Ok((paths, truncated))
}

/// Enumerate **all** complete paths (Exhaustive; for acceptance / small inputs).
pub fn all_paths(dag: &SyllableDag, lambda: i64) -> Vec<SyllablePath> {
    let mut out = Vec::new();
    let mut stack: Vec<(usize, Vec<usize>, i64)> = vec![(0, Vec::new(), 0)];
    while let Some((pos, arcs, score)) = stack.pop() {
        if pos == dag.len {
            out.push(SyllablePath {
                score,
                syllables: arcs
                    .iter()
                    .map(|&ai| dag.arcs[ai].syllable.clone())
                    .collect(),
            });
            continue;
        }
        for (ai, arc) in dag.arcs.iter().enumerate() {
            if arc.start == pos {
                let mut na = arcs.clone();
                na.push(ai);
                stack.push((arc.end, na, score + arc_score(arc, lambda)));
            }
        }
    }
    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.syllables.cmp(&b.syllables))
    });
    out
}

// ── Codecs ────────────────────────────────────────────────────────────

pub trait InputCodec {
    fn codec_uuid(&self) -> [u8; 16];
    fn schema_version(&self) -> u32;
    fn normalize_input(&self, raw: &str) -> String;
    fn decode_syllable_graph(&self, normalized: &str) -> Result<SyllableDag, PathError>;
    fn encode_surface_code(&self, tokens: &[&str]) -> String {
        tokens.concat()
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PinyinCodec;

impl InputCodec for PinyinCodec {
    fn codec_uuid(&self) -> [u8; 16] {
        CODEC_UUID_FULL_PINYIN_V1
    }

    fn schema_version(&self) -> u32 {
        SCHEMA_PINYIN_V1
    }

    fn normalize_input(&self, raw: &str) -> String {
        // Align with surface_code spirit: lowercase ASCII letters + keep `'` for cuts.
        raw.chars()
            .filter(|c| c.is_ascii_alphabetic() || *c == '\'')
            .map(|c| c.to_ascii_lowercase())
            .collect()
    }

    fn decode_syllable_graph(&self, normalized: &str) -> Result<SyllableDag, PathError> {
        build_syllable_dag(normalized)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ShuangpinCodec {
    pub scheme: ShuangpinScheme,
}

impl Default for ShuangpinCodec {
    fn default() -> Self {
        Self {
            scheme: ShuangpinScheme::Mspy,
        }
    }
}

impl InputCodec for ShuangpinCodec {
    fn codec_uuid(&self) -> [u8; 16] {
        CODEC_UUID_SHUANGPIN_V1
    }

    fn schema_version(&self) -> u32 {
        SCHEMA_SHUANGPIN_V1
    }

    fn normalize_input(&self, raw: &str) -> String {
        let keys: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphabetic() || *c == ';' || *c == '\'')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        shuangpin::normalize_with(&keys, self.scheme)
    }

    fn decode_syllable_graph(&self, normalized: &str) -> Result<SyllableDag, PathError> {
        // `normalized` here is already quanpin from normalize_input, or caller may pass quanpin.
        build_syllable_dag(normalized)
    }
}

impl ShuangpinCodec {
    /// Normalize keys then build DAG in one step.
    pub fn graph_from_keys(&self, raw_keys: &str) -> Result<SyllableDag, PathError> {
        let quanpin = self.normalize_input(raw_keys);
        self.decode_syllable_graph(&quanpin)
    }
}

/// Convenience: normalize + Viterbi with default λ.
pub fn best_path_pinyin(raw: &str) -> Result<SyllablePath, PathError> {
    let codec = PinyinCodec;
    let norm = codec.normalize_input(raw);
    let dag = codec.decode_syllable_graph(&norm)?;
    viterbi_best(&dag, DEFAULT_SEGMENT_LAMBDA)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zhongguorenmin_viterbi() {
        let path = best_path_pinyin("zhongguorenmin").unwrap();
        assert_eq!(path.syllables, vec!["zhong", "guo", "ren", "min"]);
    }

    #[test]
    fn kbest_contains_canonical_and_completeness_vs_all() {
        let codec = PinyinCodec;
        let dag = codec
            .decode_syllable_graph(&codec.normalize_input("xian"))
            .unwrap();
        let all = all_paths(&dag, DEFAULT_SEGMENT_LAMBDA);
        assert!(all.len() >= 2, "xian has xi|an and xian");
        let (kpaths, _trunc) = k_best_paths(&dag, all.len(), DEFAULT_SEGMENT_LAMBDA).unwrap();
        let all_set: Vec<_> = all.iter().map(|p| p.syllables.clone()).collect();
        let k_set: Vec<_> = kpaths.iter().map(|p| p.syllables.clone()).collect();
        assert_eq!(k_set, all_set);
        assert!(kpaths.iter().any(|p| p.syllables == ["xi", "an"]));
        assert!(kpaths.iter().any(|p| p.syllables == ["xian"]));
    }

    #[test]
    fn apostrophe_hard_cut_xian() {
        let codec = PinyinCodec;
        let dag = codec
            .decode_syllable_graph(&codec.normalize_input("xi'an"))
            .unwrap();
        let path = viterbi_best(&dag, DEFAULT_SEGMENT_LAMBDA).unwrap();
        assert_eq!(path.syllables, vec!["xi", "an"]);
        // Must not take single syllable "xian" across the cut.
        assert!(!dag.arcs.iter().any(|a| a.start == 0 && a.end == 4));
    }

    #[test]
    fn invalid_input_no_path() {
        let codec = PinyinCodec;
        let err = codec
            .decode_syllable_graph(&codec.normalize_input("zhongzzzz"))
            .unwrap_err();
        assert_eq!(err, PathError::NoValidSyllablePath);
        assert!(best_path_pinyin("").is_err());
        assert!(best_path_pinyin("@@@").is_err());
    }

    #[test]
    fn shuangpin_mspy_nihao() {
        let codec = ShuangpinCodec {
            scheme: ShuangpinScheme::Mspy,
        };
        assert_eq!(codec.normalize_input("nihk"), "nihao");
        let dag = codec.graph_from_keys("nihk").unwrap();
        let path = viterbi_best(&dag, DEFAULT_SEGMENT_LAMBDA).unwrap();
        assert_eq!(path.syllables, vec!["ni", "hao"]);
    }

    #[test]
    fn shuangpin_xiaohe_nihao() {
        let codec = ShuangpinCodec {
            scheme: ShuangpinScheme::Xiaohe,
        };
        assert_eq!(codec.normalize_input("nihc"), "nihao");
        let path = viterbi_best(
            &codec.graph_from_keys("nihc").unwrap(),
            DEFAULT_SEGMENT_LAMBDA,
        )
        .unwrap();
        assert_eq!(path.joined("|"), "ni|hao");
    }

    #[test]
    fn viterbi_matches_top_of_kbest() {
        let dag = PinyinCodec.decode_syllable_graph("beijing").unwrap();
        let best = viterbi_best(&dag, DEFAULT_SEGMENT_LAMBDA).unwrap();
        let (k, _) = k_best_paths(&dag, 5, DEFAULT_SEGMENT_LAMBDA).unwrap();
        assert_eq!(k[0].syllables, best.syllables);
        assert_eq!(k[0].score, best.score);
    }

    #[test]
    fn codec_uuids_stable() {
        assert_eq!(PinyinCodec.codec_uuid(), CODEC_UUID_FULL_PINYIN_V1);
        assert_ne!(
            ShuangpinCodec::default().codec_uuid(),
            PinyinCodec.codec_uuid()
        );
    }
}
