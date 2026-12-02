//! BaseProjectionApply — second synchronous phase of one Session Actor transaction.
//!
//! `FactTransition` produces an unpublished FactState. The bounded Base Pipeline
//! returns a `BaseProjection`. This module writes that projection onto the fact
//! state. The Session Actor then publishes the result once.
//!
//! INV-05: a new Composition Fact MUST NOT pair with an older candidate set.
//! Budget miss or an empty pipeline writes an empty current-revision projection.
//! This never restores a previous projection.

use crate::state::{CandidateEntry, CompositionState};

/// Bounded Base Pipeline result for the current CompositionRevision.
#[derive(Debug, Clone, Default)]
pub struct BaseProjection {
    pub candidates: Vec<CandidateEntry>,
}

impl BaseProjection {
    pub fn empty() -> Self {
        Self {
            candidates: Vec::new(),
        }
    }
}

/// Consumed Native composition/conversion runs the bounded Base Pipeline.
/// Direct, precomposition, per-char selecting, and IME-suppressed keep FactTransition as-is.
pub fn should_run_base_pipeline(fact: &CompositionState, consumed: bool) -> bool {
    consumed && fact.is_composing()
}

/// Write current-revision CandidateProjection. Sole writer of base candidate fields.
///
/// - Always advances `candidate_generation` (projection refresh).
/// - Advances `candidate_set_revision` only when surface content changes.
/// - Empty `projection` clears stale candidates rather than keeping the previous set.
pub fn base_projection_apply(
    fact: CompositionState,
    projection: BaseProjection,
) -> CompositionState {
    let generation = fact.candidate.next_generation();
    let content_changed = fact.candidates().len() != projection.candidates.len()
        || fact
            .candidates()
            .iter()
            .zip(projection.candidates.iter())
            .any(|(a, b)| a.text != b.text);
    let cs_revision = if content_changed {
        fact.candidate.next_set_revision()
    } else {
        fact.candidate_set_revision()
    };
    fact.with_candidates(projection.candidates)
        .with_candidate_generation(generation)
        .with_candidate_set_revision(cs_revision)
        .cleared_overlay()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> CandidateEntry {
        CandidateEntry::new(text, 1, 0)
    }

    fn composing_with_stale() -> CompositionState {
        let mut s = CompositionState::new();
        s.preedit.push_back('n');
        s.preedit.push_back('i');
        s.revision = 1;
        s.candidate
            .set_candidates(std::sync::Arc::from(vec![entry("旧词")]));
        s.candidate.set_candidate_generation(3);
        s.candidate.set_candidate_set_revision(2);
        s
    }

    #[test]
    fn empty_projection_clears_stale_candidates() {
        let fact = composing_with_stale();
        let out = base_projection_apply(fact, BaseProjection::empty());
        assert!(out.candidates().is_empty());
        assert_eq!(out.preedit_str(), "ni");
        assert_eq!(out.candidate_generation(), 4);
        assert_eq!(out.candidate_set_revision(), 3);
    }

    #[test]
    fn same_surface_does_not_bump_candidate_set_revision() {
        let fact = composing_with_stale();
        let out = base_projection_apply(
            fact,
            BaseProjection {
                candidates: vec![entry("旧词")],
            },
        );
        assert_eq!(out.candidates()[0].text, "旧词");
        assert_eq!(out.candidate_generation(), 4);
        assert_eq!(out.candidate_set_revision(), 2);
    }

    #[test]
    fn new_surface_bumps_candidate_set_revision() {
        let fact = composing_with_stale();
        let out = base_projection_apply(
            fact,
            BaseProjection {
                candidates: vec![entry("你"), entry("尼")],
            },
        );
        assert_eq!(out.candidates().len(), 2);
        assert_eq!(out.candidates()[0].text, "你");
        assert_eq!(out.candidate_generation(), 4);
        assert_eq!(out.candidate_set_revision(), 3);
        assert_eq!(out.current_page(), 0);
    }

    #[test]
    fn base_projection_clears_stale_overlay() {
        let mut fact = composing_with_stale();
        fact.candidate
            .set_refinement_overlay(vec![entry("overlay")]);
        fact.candidate.set_speculative_slot(Some(entry("ghost")));
        let out = base_projection_apply(
            fact,
            BaseProjection {
                candidates: vec![entry("你")],
            },
        );
        assert!(out.refinement_overlay().is_empty());
        assert!(out.speculative_slot().is_none());
        assert_eq!(out.candidates()[0].text, "你");
    }

    #[test]
    fn passed_through_and_idle_skip_pipeline() {
        let idle = CompositionState::new();
        assert!(!should_run_base_pipeline(&idle, true));
        assert!(!should_run_base_pipeline(&idle, false));

        let mut composing = CompositionState::new();
        composing.preedit.push_back('a');
        assert!(should_run_base_pipeline(&composing, true));
        assert!(!should_run_base_pipeline(&composing, false));
    }

    #[test]
    fn candidate_generation_rules() {
        let fact = composing_with_stale();
        let same = base_projection_apply(
            fact.clone(),
            BaseProjection {
                candidates: fact.candidates().to_vec(),
            },
        );
        assert_eq!(same.candidate_generation(), fact.candidate_generation() + 1);
        assert_eq!(
            same.candidate_set_revision(),
            fact.candidate_set_revision(),
            "same surface must not bump set revision"
        );

        let changed = base_projection_apply(
            fact.clone(),
            BaseProjection {
                candidates: vec![entry("新词")],
            },
        );
        assert_eq!(
            changed.candidate_generation(),
            fact.candidate_generation() + 1
        );
        assert_eq!(
            changed.candidate_set_revision(),
            fact.candidate_set_revision() + 1
        );

        let empty = base_projection_apply(fact.clone(), BaseProjection::empty());
        assert_eq!(
            empty.candidate_generation(),
            fact.candidate_generation() + 1
        );
        assert!(empty.candidates().is_empty());
    }

    #[test]
    fn candidate_set_revision_rules() {
        use crate::state::CandidateState;

        let mut cs = CandidateState::default();
        assert_eq!(cs.next_generation(), 1);
        assert_eq!(cs.advance_generation(), 1);
        assert_eq!(cs.next_generation(), 2);
        assert_eq!(cs.next_set_revision(), 1);
        assert_eq!(cs.advance_set_revision(), 1);
        assert_eq!(cs.next_set_revision(), 2);

        // 饱和，不 panic。
        cs.set_generation(u64::MAX);
        assert_eq!(cs.advance_generation(), u64::MAX);
        cs.set_candidate_set_revision(u64::MAX);
        assert_eq!(cs.advance_set_revision(), u64::MAX);
    }
}
