//! Table (Wubi) exact multi-char surface scorer.
//!
//! Shares `SentenceModel` weights with the pinyin sync filter via
//! `FourMProvider::load_cached`, but keeps a dedicated `Reranker` and EWMA so
//! the key-path resume cache is never shared with sync/async consumers.
//!
//! Deadband starts at 0: the kernel slice then leaves the page unchanged until
//! a positive gap is measured on golden Wubi context and written here.

use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use auri_neural::FourMProvider;
use kernel::protocol::stage::TableSurfaceScorer;

/// Per-position cost bounds (µs); same clamp as `sync_filter.rs`.
const MIN_US_PER_POSITION: f64 = 150.0;
const MAX_US_PER_POSITION: f64 = 3_000.0;
const COST_ALPHA: f64 = 0.2;
const MIN_POSITIONS_FOR_SAMPLE: usize = 4;

/// Minimum mean-logprob gap to promote a later exact multi-char row.
///
/// Calibrated from `auri-neural-tools --bin table_surface_gaps` (release, 4M):
/// clear swaps ≥ ~2.17 (`今天天气` 很坏→很好); unwanted positive noise ≤ ~0.59
/// (`他` 说道/说话). `1.0` sits between them. Re-run the example after model
/// updates; if min clear swap collapses, set this back to `0.0`.
pub const TABLE_SURFACE_DEADBAND: f32 = 1.0;

const WARMUP_TEXTS: [&str; 2] = ["今天天气很好。", "今天天气不好。"];

struct ScorerState {
    provider: FourMProvider,
    us_per_position: f64,
}

/// Assembly-facing 4M scorer for `Scheduler::set_table_surface_scorer`.
pub struct TableFourMScorer {
    state: Mutex<ScorerState>,
    deadband: f32,
}

impl TableFourMScorer {
    /// Load with the sync-filter warm-up so the first key has an EWMA sample.
    /// Returns `None` when the model is missing/corrupt or deadband is not yet
    /// positive (fail-open: kernel leaves table order alone).
    pub fn new_verified(path: &str, expected_sha256: Option<&str>, deadband: f32) -> Option<Self> {
        if deadband <= 0.0 || path.is_empty() {
            return None;
        }
        let mut provider = FourMProvider::load_cached_verified(
            Path::new(path),
            "auri-rerank-4m",
            expected_sha256,
        )
        .ok()?;
        let positions = provider.planned_positions("", &WARMUP_TEXTS);
        let started = Instant::now();
        provider.log_probabilities("", &WARMUP_TEXTS);
        let us_per_position = (started.elapsed().as_micros() as f64 / positions.max(1) as f64)
            .clamp(MIN_US_PER_POSITION, MAX_US_PER_POSITION);
        Some(Self {
            state: Mutex::new(ScorerState {
                provider,
                us_per_position,
            }),
            deadband,
        })
    }
}

impl TableSurfaceScorer for TableFourMScorer {
    fn knows_all(&self, text: &str) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        state.provider.knows_all(text)
    }

    fn planned_positions(&self, context: &str, texts: &[&str]) -> usize {
        let Ok(state) = self.state.lock() else {
            return usize::MAX;
        };
        state.provider.planned_positions(context, texts)
    }

    fn estimate_us(&self, context: &str, texts: &[&str]) -> u64 {
        let Ok(state) = self.state.lock() else {
            return u64::MAX;
        };
        let planned = state.provider.planned_positions(context, texts);
        (planned as f64 * state.us_per_position).ceil() as u64
    }

    fn log_probabilities(&self, context: &str, texts: &[&str]) -> Vec<f32> {
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        let planned = state.provider.planned_positions(context, texts);
        let started = Instant::now();
        let scores = state.provider.log_probabilities(context, texts);
        let elapsed_us = started.elapsed().as_micros() as u64;
        if planned >= MIN_POSITIONS_FOR_SAMPLE {
            let sample = elapsed_us as f64 / planned as f64;
            state.us_per_position = ((1.0 - COST_ALPHA) * state.us_per_position
                + COST_ALPHA * sample)
                .clamp(MIN_US_PER_POSITION, MAX_US_PER_POSITION);
        }
        scores
    }

    fn score_deadband(&self) -> f32 {
        self.deadband
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::protocol::stage::TableSurfaceScorer;

    fn model_path() -> Option<std::path::PathBuf> {
        if let Ok(path) = std::env::var("AURI_4M_MODEL") {
            let path = std::path::PathBuf::from(path);
            if path.is_file() {
                return Some(path);
            }
        }
        let installed =
            std::path::PathBuf::from("/usr/share/auritype/models/auri-rerank-4m.safetensors");
        if installed.is_file() {
            return Some(installed);
        }
        eprintln!(
            "SKIP: set AURI_4M_MODEL or install /usr/share/auritype/models/auri-rerank-4m.safetensors"
        );
        None
    }

    #[test]
    fn deadband_is_positive_after_calibration() {
        assert!(
            TABLE_SURFACE_DEADBAND > 0.0,
            "production injection requires a calibrated positive deadband"
        );
    }

    #[test]
    fn real_4m_clear_swap_exceeds_deadband() {
        let Some(path) = model_path() else {
            return;
        };
        let scorer = TableFourMScorer::new_verified(
            path.to_str().unwrap(),
            None,
            TABLE_SURFACE_DEADBAND,
        )
        .expect("calibrated deadband must construct a scorer when the model exists");
        assert!(scorer.knows_all("很好") && scorer.knows_all("很坏"));
        let scores = scorer.log_probabilities("今天天气", &["很坏", "很好"]);
        let delta = scores[1] - scores[0];
        assert!(
            delta > scorer.score_deadband(),
            "今天天气 / 很坏→很好 delta {delta} must exceed deadband {}",
            scorer.score_deadband()
        );
    }

    #[test]
    fn real_4m_noise_gap_stays_inside_deadband() {
        let Some(path) = model_path() else {
            return;
        };
        let scorer = TableFourMScorer::new_verified(
            path.to_str().unwrap(),
            None,
            TABLE_SURFACE_DEADBAND,
        )
        .expect("scorer");
        let scores = scorer.log_probabilities("他", &["说道", "说话"]);
        let delta = scores[1] - scores[0];
        assert!(
            delta <= scorer.score_deadband(),
            "noise pair 说道/说话 delta {delta} must not exceed deadband {}",
            scorer.score_deadband()
        );
    }

    #[test]
    fn zero_deadband_disables_injection() {
        let Some(path) = model_path() else {
            return;
        };
        assert!(TableFourMScorer::new_verified(path.to_str().unwrap(), None, 0.0).is_none());
    }
}
