//! P2-B3a read-only preference evidence resolver.
//!
//! Preferred is read from segment-habit; Learned is read from input-history
//! recent usage. This module never writes either store and never changes a
//! candidate order.

use crate::protocol::lexical::preference::{
    PreferenceKind, PreferenceScope, PreferenceSource, UserPreferenceEvidence,
};
use crate::protocol::mode::InputScheme;
use crate::protocol::stage::{InputHistoryService, SegmentHabitService};

pub struct PreferenceEvidenceResolver<'a> {
    pub habit: &'a dyn SegmentHabitService,
    pub history: &'a dyn InputHistoryService,
}

impl<'a> PreferenceEvidenceResolver<'a> {
    pub fn resolve(
        &self,
        scheme: InputScheme,
        key: &str,
        surfaces: &[&str],
        now_ms: u64,
    ) -> Vec<UserPreferenceEvidence> {
        let mut out = self.habit.preference_evidence_scoped(scheme, key, surfaces);
        for sample in self
            .history
            .recent_usage_for_scoped(scheme, now_ms, surfaces)
        {
            if !sample.score.is_finite() || sample.score <= 0.0 {
                continue;
            }
            out.push(UserPreferenceEvidence {
                lexical_identity: format!("{}#{}", sample.key, sample.surface),
                preference_kind: PreferenceKind::Learned,
                scope: PreferenceScope::Key {
                    scheme,
                    canonical_key: sample.key,
                },
                surface: sample.surface,
                score: sample.score,
                source: PreferenceSource::LearnedCommit,
                updated_at_ms: now_ms,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::candidate::Candidate;
    use crate::protocol::stage::RecentUsageSample;

    struct Habit;
    impl SegmentHabitService for Habit {
        fn record(&self, _key: &str, _surface: &str, _now_ms: u64) {}
        fn reorder(&self, _key: &str, _candidates: &mut Vec<Candidate>) {}
        fn preference_evidence_scoped(
            &self,
            scheme: InputScheme,
            key: &str,
            surfaces: &[&str],
        ) -> Vec<UserPreferenceEvidence> {
            surfaces
                .iter()
                .find(|surface| **surface == "甲")
                .map(|surface| UserPreferenceEvidence {
                    lexical_identity: format!("{key}#{surface}"),
                    preference_kind: PreferenceKind::Preferred,
                    scope: PreferenceScope::Key {
                        scheme,
                        canonical_key: key.to_string(),
                    },
                    surface: (*surface).to_string(),
                    score: 3.0,
                    source: PreferenceSource::ExplicitPrefer,
                    updated_at_ms: 10,
                })
                .into_iter()
                .collect()
        }
    }

    struct History;
    impl InputHistoryService for History {
        fn record(&self, _key: &str, _surface: &str, _now_ms: u64) {}
        fn inject(&self, _query: &str, _candidates: &mut Vec<Candidate>) {}
        fn recent_usage_for_scoped(
            &self,
            _scheme: InputScheme,
            _now_ms: u64,
            surfaces: &[&str],
        ) -> Vec<RecentUsageSample> {
            surfaces
                .iter()
                .filter(|surface| **surface == "乙")
                .map(|surface| RecentUsageSample {
                    key: "nihao".to_string(),
                    surface: (*surface).to_string(),
                    score: 0.5,
                })
                .collect()
        }
    }

    #[test]
    fn resolver_returns_preferred_and_learned_without_touching_candidates() {
        let habit = Habit;
        let history = History;
        let resolver = PreferenceEvidenceResolver {
            habit: &habit,
            history: &history,
        };
        let evidence = resolver.resolve(InputScheme::FullPinyin, "nihao", &["甲", "乙"], 100);
        assert!(evidence.iter().any(|e| {
            e.preference_kind == PreferenceKind::Preferred
                && e.source == PreferenceSource::ExplicitPrefer
                && e.surface == "甲"
        }));
        assert!(evidence.iter().any(|e| {
            e.preference_kind == PreferenceKind::Learned
                && e.source == PreferenceSource::LearnedCommit
                && e.surface == "乙"
        }));
    }
}
