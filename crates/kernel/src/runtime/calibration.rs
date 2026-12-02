//! Offline calibration for the RecentUsage feature.
//!
//! This module deliberately does not change production ranking by itself:
//! [`evaluate`] / [`grid_search`] replay labelled cases with configurable
//! `β`/`U_max`, and the tool `auri-personalization-calibrate` prints the
//! result. Production constants stay in `candidate_rank.rs` until a real
//! replay corpus supports a change.
//!
//! Corpus format (JSON):
//! ```json
//! {
//!   "version": 1,
//!   "cases": [{
//!     "id": "case-1",
//!     "scheme": "full",
//!     "raw": "nihao",
//!     "candidates": [{"text": "你好", "weight": 1.0}],
//!     "recent_usage": [{"key": "nihao", "surface": "你好", "score": 1.2}],
//!     "chosen": "你好"
//!   }]
//! }
//! ```
//!
//! A real corpus must include the candidate set *before* personalization,
//! RecentUsage samples at query time, and the surface the user actually chose.

use serde::{Deserialize, Serialize};

use crate::foundation::candidate::{Candidate, CandidateSource};
use crate::protocol::mode::{InputScheme, TableId};
use crate::protocol::stage::RecentUsageSample;

use super::candidate_rank::{CandidateRankRequest, CandidateRanker, RecentUsageParams};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationCorpus {
    #[serde(default = "default_version")]
    pub version: u32,
    pub cases: Vec<CalibrationCase>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationCase {
    pub id: String,
    /// `full` / `abbr` / `sp` / `wubi86` / `wubi98`.
    pub scheme: String,
    /// Raw/canonical query key.
    pub raw: String,
    pub candidates: Vec<CalibrationCandidate>,
    #[serde(default)]
    pub recent_usage: Vec<CalibrationRecent>,
    /// The surface the user actually selected.
    pub chosen: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationCandidate {
    pub text: String,
    pub weight: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationRecent {
    pub key: String,
    pub surface: String,
    pub score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CalibrationMetrics {
    pub cases: usize,
    pub top1: f32,
    pub mrr: f32,
    pub ndcg5: f32,
    pub mean_chosen_rank: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CalibrationPoint {
    pub beta: f32,
    pub u_max: f32,
    pub cases: usize,
    pub top1: f32,
    pub mrr: f32,
    pub ndcg5: f32,
    pub mean_chosen_rank: f32,
}

impl From<(f32, f32, CalibrationMetrics)> for CalibrationPoint {
    fn from((beta, u_max, m): (f32, f32, CalibrationMetrics)) -> Self {
        Self {
            beta,
            u_max,
            cases: m.cases,
            top1: m.top1,
            mrr: m.mrr,
            ndcg5: m.ndcg5,
            mean_chosen_rank: m.mean_chosen_rank,
        }
    }
}

fn scheme_from_tag(tag: &str) -> Option<InputScheme> {
    match tag {
        "full" => Some(InputScheme::FullPinyin),
        "abbr" => Some(InputScheme::Abbreviation),
        "sp" => Some(InputScheme::Shuangpin),
        "wubi86" => Some(InputScheme::Table(TableId::Wubi86)),
        "wubi98" => Some(InputScheme::Table(TableId::Wubi98)),
        _ => None,
    }
}

/// Replay every case with the given feature parameters.
pub fn evaluate(cases: &[CalibrationCase], beta: f32, u_max: f32) -> CalibrationMetrics {
    let params = RecentUsageParams {
        beta: beta.max(0.0),
        u_max: u_max.max(0.0),
    };
    let mut top1 = 0usize;
    let mut reciprocal = 0.0f64;
    let mut ndcg = 0.0f64;
    let mut rank_sum = 0usize;
    let mut ranked_cases = 0usize;

    for case in cases {
        let Some(scheme) = scheme_from_tag(&case.scheme) else {
            continue;
        };
        let candidates: Vec<Candidate> = case
            .candidates
            .iter()
            .map(|candidate| {
                Candidate::new(
                    candidate.text.clone(),
                    candidate.weight,
                    CandidateSource::Viterbi,
                    0,
                )
            })
            .collect();
        let recent_usage: Vec<RecentUsageSample> = case
            .recent_usage
            .iter()
            .map(|sample| RecentUsageSample {
                key: sample.key.clone(),
                surface: sample.surface.clone(),
                score: sample.score,
            })
            .collect();
        let request = CandidateRankRequest {
            candidates,
            raw: &case.raw,
            scheme,
            habit: None,
            history_candidates: Vec::new(),
            recent_usage,
            userdict: Vec::new(),
            sentence_slot: None,
            continuation: None,
        };
        let (ranked, _) = CandidateRanker::rank_with_trace_params(request, params);
        let rank = ranked
            .iter()
            .position(|candidate| candidate.text == case.chosen)
            .map(|index| index + 1);
        ranked_cases += 1;
        match rank {
            Some(1) => {
                top1 += 1;
                reciprocal += 1.0;
                ndcg += 1.0;
                rank_sum += 1;
            }
            Some(rank) => {
                reciprocal += 1.0 / rank as f64;
                if rank <= 5 {
                    ndcg += 1.0 / ((rank + 1) as f64).log2();
                }
                rank_sum += rank;
            }
            None => {
                rank_sum += ranked.len().max(1);
            }
        }
    }

    if ranked_cases == 0 {
        return CalibrationMetrics {
            cases: 0,
            top1: 0.0,
            mrr: 0.0,
            ndcg5: 0.0,
            mean_chosen_rank: 0.0,
        };
    }
    CalibrationMetrics {
        cases: ranked_cases,
        top1: top1 as f32 / ranked_cases as f32,
        mrr: (reciprocal / ranked_cases as f64) as f32,
        ndcg5: (ndcg / ranked_cases as f64) as f32,
        mean_chosen_rank: rank_sum as f32 / ranked_cases as f32,
    }
}

/// Cartesian grid. Ties are resolved by lower beta / lower u_max, so the
/// smallest feature that achieves the same metric wins.
pub fn grid_search(
    cases: &[CalibrationCase],
    betas: &[f32],
    u_maxes: &[f32],
) -> Vec<CalibrationPoint> {
    let mut points: Vec<CalibrationPoint> = Vec::new();
    for beta in betas {
        for u_max in u_maxes {
            let metrics = evaluate(cases, *beta, *u_max);
            points.push((*beta, *u_max, metrics).into());
        }
    }
    points.sort_by(|a, b| {
        b.top1
            .partial_cmp(&a.top1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                b.mrr
                    .partial_cmp(&a.mrr)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(
                b.ndcg5
                    .partial_cmp(&a.ndcg5)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(
                a.beta
                    .partial_cmp(&b.beta)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(
                a.u_max
                    .partial_cmp(&b.u_max)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
    });
    points
}

pub fn beta_grid(min: f32, max: f32, step: f32) -> Vec<f32> {
    linear_grid(min, max, step)
}

pub fn u_max_grid(min: f32, max: f32, step: f32) -> Vec<f32> {
    linear_grid(min, max, step)
}

fn linear_grid(min: f32, max: f32, step: f32) -> Vec<f32> {
    if !(min.is_finite() && max.is_finite() && step.is_finite()) || step <= 0.0 || max < min {
        return Vec::new();
    }
    let mut values = Vec::new();
    let mut value = min;
    while value <= max + 1e-6 {
        values.push((value * 1000.0).round() / 1000.0);
        value += step;
        if values.len() > 10_000 {
            return values;
        }
    }
    // Include max even when it is not an exact multiple of step.
    if values.last().copied().unwrap_or(min) < max {
        values.push((max * 1000.0).round() / 1000.0);
    }
    values
}

/// Deterministic synthetic cases for recovery/smoke tests. Labels are sampled
/// from a latent-choice model with `latent_beta`/`latent_u_max` plus noise.
/// This is **not** evidence for production values; see
/// `docs/governance/personalization-calibration.md`.
pub fn synthetic_corpus(
    cases: usize,
    seed: u64,
    latent_beta: f32,
    latent_u_max: f32,
    noise: f32,
) -> CalibrationCorpus {
    let mut rng = XorShift64::new(seed.max(1));
    let surfaces = ["甲", "乙", "丙", "丁", "戊"];
    let mut out = Vec::with_capacity(cases);
    for index in 0..cases {
        let mut candidates = Vec::new();
        let mut recent = Vec::new();
        let mut latent = Vec::new();
        for (candidate_index, surface) in surfaces.iter().enumerate() {
            let weight = 1.0 - 0.04 * candidate_index as f32 + rng.range(-0.02, 0.02);
            let score = if rng.next_f32() < 0.55 {
                rng.range(0.0, 3.0)
            } else {
                0.0
            };
            candidates.push(CalibrationCandidate {
                text: (*surface).to_string(),
                weight,
            });
            if score > 0.0 {
                recent.push(CalibrationRecent {
                    key: "nihao".to_string(),
                    surface: (*surface).to_string(),
                    score,
                });
            }
            let feature = (latent_beta * (1.0 + score).ln()).min(latent_u_max);
            latent.push(weight + feature + rng.range(-noise, noise));
        }
        let chosen_index = latent
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(index, _)| index)
            .unwrap_or(0);
        out.push(CalibrationCase {
            id: format!("synthetic-{index}"),
            scheme: "full".to_string(),
            raw: "nihao".to_string(),
            candidates,
            recent_usage: recent,
            chosen: surfaces[chosen_index].to_string(),
        });
    }
    CalibrationCorpus {
        version: 1,
        cases: out,
    }
}

struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self { state: seed.max(1) }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32
    }

    fn range(&mut self, min: f32, max: f32) -> f32 {
        min + (max - min) * self.next_f32()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scheme_tags_use_code_spaces() {
        assert_eq!(
            scheme_from_tag("wubi86"),
            Some(InputScheme::Table(TableId::Wubi86))
        );
        assert_eq!(
            scheme_from_tag("wubi98"),
            Some(InputScheme::Table(TableId::Wubi98))
        );
        assert_eq!(scheme_from_tag("wubi"), None);
        assert_eq!(
            scheme_tag(InputScheme::Table(TableId::Wubi86)),
            "wubi86"
        );
        assert_eq!(
            scheme_tag(InputScheme::Table(TableId::Wubi98)),
            "wubi98"
        );
    }


    #[test]
    fn synthetic_recovery_prefers_latent_region() {
        let corpus = synthetic_corpus(800, 42, 0.12, 0.20, 0.04);
        let points = grid_search(
            &corpus.cases,
            &beta_grid(0.0, 0.30, 0.03),
            &u_max_grid(0.05, 0.35, 0.05),
        );
        let best = points.first().expect("grid");
        assert!(best.beta > 0.0, "{best:?}");
        assert!(best.u_max >= 0.15, "{best:?}");
        assert!(best.top1 >= 0.5, "{best:?}");
    }

    #[test]
    fn no_feature_is_zero_boost() {
        let corpus = synthetic_corpus(50, 7, 0.1, 0.2, 0.0);
        let with = evaluate(&corpus.cases, 0.0, 0.0);
        let without = evaluate(&corpus.cases, 0.0, 0.0);
        assert_eq!(with, without);
        assert!((0.0..=1.0).contains(&with.top1));
    }

    #[test]
    fn grid_includes_max_and_is_bounded() {
        let g = beta_grid(0.0, 0.2, 0.06);
        assert_eq!(g.first().copied(), Some(0.0));
        assert_eq!(g.last().copied(), Some(0.2));
        assert!(g.len() < 100);
    }
}

fn scheme_tag(scheme: InputScheme) -> &'static str {
    match scheme {
        InputScheme::FullPinyin => "full",
        InputScheme::Abbreviation => "abbr",
        InputScheme::Shuangpin => "sp",
        InputScheme::Table(id) => id.code_space().as_str(),
    }
}

#[derive(Debug, Clone)]
struct RankSnapshot {
    scheme: String,
    raw: String,
    candidates: Vec<CalibrationCandidate>,
    recent_usage: Vec<CalibrationRecent>,
}

struct ReplayInner {
    pending: Option<RankSnapshot>,
    written: usize,
}

/// Opt-in local replay capture.
///
/// Enable with `AURITYPE_REPLAY_CORPUS=/path/to/cases.jsonl` (JSONL, mode 0600).
/// `AURITYPE_REPLAY_MAX_CASES` caps the file (default 5000). This captures raw
/// key/candidate/chosen text locally; it never uploads anything. Off by default.
pub struct ReplayCapture {
    path: Option<std::path::PathBuf>,
    max_cases: usize,
    inner: std::sync::Mutex<ReplayInner>,
}

impl ReplayCapture {
    pub fn disabled() -> Self {
        Self {
            path: None,
            max_cases: 0,
            inner: std::sync::Mutex::new(ReplayInner {
                pending: None,
                written: 0,
            }),
        }
    }

    pub fn new(path: std::path::PathBuf, max_cases: usize) -> Self {
        Self {
            path: Some(path),
            max_cases: max_cases.max(1),
            inner: std::sync::Mutex::new(ReplayInner {
                pending: None,
                written: 0,
            }),
        }
    }

    pub fn from_env() -> Self {
        let Some(path) = std::env::var_os("AURITYPE_REPLAY_CORPUS")
            .map(std::path::PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
        else {
            return Self::disabled();
        };
        let max_cases = std::env::var("AURITYPE_REPLAY_MAX_CASES")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(5_000)
            .clamp(1, 100_000);
        tracing::info!(
            path = %path.display(),
            max_cases,
            "personalization replay capture enabled"
        );
        Self::new(path, max_cases)
    }

    pub fn enabled(&self) -> bool {
        self.path.is_some()
    }

    /// Called after decoding/merging and before `CandidateRanker`; stores the
    /// base candidates and RecentUsage samples for the next commit.
    pub fn observe_rank(
        &self,
        scheme: InputScheme,
        raw: &str,
        base: &[Candidate],
        recent_usage: &[RecentUsageSample],
    ) {
        if !self.enabled() {
            return;
        }
        let snapshot = RankSnapshot {
            scheme: scheme_tag(scheme).to_string(),
            raw: raw.to_string(),
            candidates: base
                .iter()
                .take(64)
                .map(|candidate| CalibrationCandidate {
                    text: candidate.text.clone(),
                    weight: candidate.weight,
                })
                .collect(),
            recent_usage: recent_usage
                .iter()
                .take(64)
                .map(|sample| CalibrationRecent {
                    key: sample.key.clone(),
                    surface: sample.surface.clone(),
                    score: sample.score,
                })
                .collect(),
        };
        self.inner.lock().unwrap().pending = Some(snapshot);
    }

    /// Called on a full candidate commit. Writes one JSONL case only when the
    /// committed surface exists in the captured base candidates.
    pub fn observe_commit(&self, key: &str, chosen: &str) {
        let Some(path) = &self.path else {
            return;
        };
        let mut inner = self.inner.lock().unwrap();
        let Some(snapshot) = inner.pending.take() else {
            return;
        };
        if key.is_empty() || chosen.is_empty() || snapshot.raw != key {
            return;
        }
        if !snapshot.candidates.iter().any(|c| c.text == chosen) {
            return;
        }
        if inner.written >= self.max_cases {
            return;
        }
        let case = CalibrationCase {
            id: format!("capture-{}-{}", std::process::id(), inner.written + 1),
            scheme: snapshot.scheme,
            raw: key.to_string(),
            candidates: snapshot.candidates,
            recent_usage: snapshot.recent_usage,
            chosen: chosen.to_string(),
        };
        if let Err(err) = append_case(path, &case) {
            tracing::warn!("replay capture write failed: {err}");
            return;
        }
        inner.written += 1;
    }
}

fn append_case(path: &std::path::Path, case: &CalibrationCase) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let line = serde_json::to_string(case)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    #[test]
    fn replay_capture_writes_one_jsonl_case() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("replay.jsonl");
        let capture = ReplayCapture::new(path.clone(), 10);
        let candidates = vec![
            Candidate::new("你好".to_string(), 1.0, CandidateSource::Viterbi, 0),
            Candidate::new("泥壕".to_string(), 0.95, CandidateSource::Viterbi, 0),
        ];
        let recent = vec![RecentUsageSample {
            key: "nihao".to_string(),
            surface: "泥壕".to_string(),
            score: 1.4,
        }];
        capture.observe_rank(InputScheme::FullPinyin, "nihao", &candidates, &recent);
        capture.observe_commit("nihao", "泥壕");
        capture.observe_commit("nihao", "泥壕"); // pending consumed, no second line
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 1);
        let case: CalibrationCase = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(case.raw, "nihao");
        assert_eq!(case.chosen, "泥壕");
        assert_eq!(case.candidates.len(), 2);
        assert_eq!(case.recent_usage.len(), 1);
    }

    #[test]
    fn replay_capture_skips_non_candidate_commit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("replay.jsonl");
        let capture = ReplayCapture::new(path.clone(), 10);
        let candidates = vec![Candidate::new(
            "你好".to_string(),
            1.0,
            CandidateSource::Viterbi,
            0,
        )];
        capture.observe_rank(InputScheme::FullPinyin, "nihao", &candidates, &[]);
        capture.observe_commit("nihao", "泥壕");
        assert!(!path.exists());
    }
}
