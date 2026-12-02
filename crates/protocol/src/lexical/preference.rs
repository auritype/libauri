//! Read-only user preference evidence (P2-B3a).
//!
//! This is a *view*, not a store. Preferred evidence comes from the existing
//! segment-habit records; Learned evidence comes from input-history recent
//! usage. No UserDict provenance is converted into preference here.

use crate::snapshots::InputScheme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceKind {
    Pinned,
    Preferred,
    Learned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferenceScope {
    Key {
        scheme: InputScheme,
        canonical_key: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceSource {
    ExplicitPin,
    ExplicitPrefer,
    LearnedCommit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserPreferenceEvidence {
    pub lexical_identity: String,
    pub preference_kind: PreferenceKind,
    pub scope: PreferenceScope,
    pub surface: String,
    /// Evidence strength only; never a BaseScorer input.
    pub score: f32,
    pub source: PreferenceSource,
    pub updated_at_ms: u64,
}

impl UserPreferenceEvidence {
    pub fn key_scope(&self) -> (&InputScheme, &str) {
        match &self.scope {
            PreferenceScope::Key {
                scheme,
                canonical_key,
            } => (scheme, canonical_key.as_str()),
        }
    }
}
