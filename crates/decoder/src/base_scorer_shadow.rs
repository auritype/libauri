//! P2-A unified BaseScorer shadow (no production wiring).
//!
//! The score is split into:
//! - `base_ln`: bigram LM + channel
//! - `path_calibration`: segmentation/length terms
//! - `rank_ln`: base + calibration
//!
//! It deliberately does not inspect candidate origin/UserDict/History. Those
//! belong to CandidatePolicy/CommitAnchorSelector, not BaseScorer.

use crate::lattice::ScoreWeights;
use crate::ngram::BigramModel;

#[derive(Debug, Clone, PartialEq)]
pub struct ShadowPathScore {
    pub unigram_ln: f64,
    pub bigram_ln: f64,
    pub bigram_delta_ln: f64,
    pub path_calibration: f64,
    pub channel_cost: f64,
    pub base_ln: f64,
    pub rank_ln: f64,
    pub transitions: usize,
    pub seen_transitions: usize,
    pub coverage: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowCalibrationPoint {
    pub rank_ln: f64,
    pub base_ln: f64,
    /// `rank_ln - base_ln`; path calibration must stay explicit.
    pub path_delta: f64,
    pub confidence: f64,
}

impl ShadowPathScore {
    /// Calibration view: no source/origin input; only the explicit score layers.
    pub fn calibration_point(&self) -> ShadowCalibrationPoint {
        ShadowCalibrationPoint {
            rank_ln: self.rank_ln,
            base_ln: self.base_ln,
            path_delta: self.rank_ln - self.base_ln,
            confidence: 1.0 / (1.0 + (-self.rank_ln).exp()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShadowAlternativeScore {
    pub text: String,
    pub words: Vec<String>,
    /// Legacy decoder score (`top.score - 1e-3`) retained only for comparison.
    pub legacy_score: f64,
    pub score: ShadowPathScore,
}

/// Score one path with the same LM/channel/calibration shape for every
/// candidate. `channel_cost` is the decoder's positive NLL; it is subtracted.
pub fn score_words(
    model: &BigramModel,
    weights: ScoreWeights,
    words: &[&str],
    channel_cost: f64,
) -> Option<ShadowPathScore> {
    if words.is_empty() {
        return None;
    }
    let mut unigram_ln = 0.0;
    let mut bigram_ln = model.ln_unigram(words[0]);
    let mut seen = 0usize;
    for word in words {
        unigram_ln += model.ln_unigram(word);
    }
    for pair in words.windows(2) {
        if model.is_seen(pair[0], pair[1]) {
            seen += 1;
        }
        bigram_ln += model.ln_prob(pair[0], pair[1]);
    }
    let transitions = words.len().saturating_sub(1);
    let coverage = if transitions == 0 {
        0.0
    } else {
        seen as f64 / transitions as f64
    };
    let path_calibration = -weights.word_boundary_penalty * transitions as f64
        + if transitions > 0 { 0.3 } else { 0.0 };
    let base_ln = bigram_ln - channel_cost;
    Some(ShadowPathScore {
        unigram_ln,
        bigram_ln,
        bigram_delta_ln: bigram_ln - unigram_ln,
        path_calibration,
        channel_cost,
        base_ln,
        rank_ln: base_ln + path_calibration,
        transitions,
        seen_transitions: seen,
        coverage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> BigramModel {
        BigramModel::from_counts(&[("爱", "滑冰", 8), ("设计", "方案", 5)])
    }

    #[test]
    fn every_path_uses_the_same_base_and_calibration_shape() {
        let model = model();
        let seen = score_words(&model, ScoreWeights::default(), &["爱", "滑冰"], 0.0).unwrap();
        let unseen = score_words(&model, ScoreWeights::default(), &["唉", "滑冰"], 0.0).unwrap();
        assert_eq!(seen.transitions, 1);
        assert_eq!(seen.seen_transitions, 1);
        assert_eq!(unseen.seen_transitions, 0);
        assert!(seen.bigram_ln > unseen.bigram_ln);
        assert!(seen.bigram_delta_ln > unseen.bigram_delta_ln);
        assert!((seen.rank_ln - (seen.base_ln + seen.path_calibration)).abs() < 1e-12);
    }

    #[test]
    fn calibration_exposes_path_delta_and_confidence() {
        let model = model();
        let scored = score_words(&model, ScoreWeights::default(), &["爱", "滑冰"], 1.0).unwrap();
        let point = scored.calibration_point();
        assert!((point.path_delta - scored.path_calibration).abs() < 1e-12);
        assert!((point.confidence - (1.0 / (1.0 + (-scored.rank_ln).exp()))).abs() < 1e-12);
    }

    #[test]
    fn channel_and_calibration_are_separate_from_lm() {
        let model = model();
        let scored = score_words(&model, ScoreWeights::default(), &["设计", "方案"], 2.0).unwrap();
        assert!((scored.base_ln - (scored.bigram_ln - 2.0)).abs() < 1e-12);
        assert!(scored.path_calibration < 0.0, "two-word boundary penalty");
        assert!((scored.rank_ln - (scored.base_ln + scored.path_calibration)).abs() < 1e-12);
    }
}
