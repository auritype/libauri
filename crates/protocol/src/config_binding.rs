//! Composition config binding and migration values.
//!
//! - Invariant 8: `CompositionState.scheme == CompositionConfigSnapshot.scheme`.
//!   Otherwise a new KeyEvent MUST NOT be appended until migrate / defer / invalidate.
//! - CompositionSemantic changes require `Re-decode(raw_keys, new_config)`.
//! - NonSemantic / InferenceOnly swap ConfigSnapshot + ConfigEpoch; CompositionState stays.
//! - OutputOnly is a derived re-render only.

use serde::{Deserialize, Serialize};

use crate::config::CoreConfig;
use crate::identities::CompositionConfigEpoch;
use crate::snapshots::InputScheme;

/// RawInputBuffer — source of `PinyinQuery::raw` borrows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawKeyBuffer {
    pub bytes: Vec<u8>,
}

impl RawKeyBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, b: u8) {
        self.bytes.push(b);
    }

    pub fn pop(&mut self) -> Option<u8> {
        self.bytes.pop()
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// CompositionConfigBinding — `scheme · epoch`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CompositionConfigBinding {
    pub scheme: InputScheme,
    pub composition_config_epoch: CompositionConfigEpoch,
}

impl CompositionConfigBinding {
    pub const fn new(
        scheme: InputScheme,
        composition_config_epoch: CompositionConfigEpoch,
    ) -> Self {
        Self {
            scheme,
            composition_config_epoch,
        }
    }

    /// Invariant 8: binding compatible with the target semantic snapshot.
    pub fn is_compatible_with(&self, other: &Self) -> bool {
        self.scheme == other.scheme
            && self.composition_config_epoch == other.composition_config_epoch
    }
}

/// Config change impact — whether an existing CompositionState is touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConfigImpact {
    /// Composition-semantic change: must Re-decode; do not apply onto old state.
    CompositionSemantic,
    /// Inference-domain change: swap snapshot/epoch; CompositionState unchanged.
    InferenceOnly,
    /// Output-domain change: re-render only.
    OutputOnly,
    /// Non-semantic: immediate snapshot/epoch swap.
    NonSemantic,
}

/// Three-domain classifier for engine config deltas.
///
/// Priority: any composition-semantic field → `CompositionSemantic`; else any
/// inference field → `InferenceOnly`; else any output field → `OutputOnly`;
/// else `NonSemantic`. Over-classifying as CompositionSemantic is safe.
pub fn classify_engine_config_delta(old: &CoreConfig, new: &CoreConfig) -> ConfigImpact {
    if has_composition_semantic_change(old, new) {
        return ConfigImpact::CompositionSemantic;
    }
    if has_inference_only_change(old, new) {
        return ConfigImpact::InferenceOnly;
    }
    if has_output_only_change(old, new) {
        return ConfigImpact::OutputOnly;
    }
    ConfigImpact::NonSemantic
}

/// Whether composition-semantic fields changed (fuzzy / correction parse).
pub fn has_composition_semantic_change(old: &CoreConfig, new: &CoreConfig) -> bool {
    old.input_scheme != new.input_scheme
        || old.wubi.variant != new.wubi.variant
        || old.shuangpin_scheme != new.shuangpin_scheme
        || old.fuzzy_enabled != new.fuzzy_enabled
        || old.fuzzy_penalty != new.fuzzy_penalty
        || old.max_obs_penalty != new.max_obs_penalty
        || old.channel_soft_initial_nll != new.channel_soft_initial_nll
        || old.channel_soft_final_nll != new.channel_soft_final_nll
        || old.channel_hard_step_nll != new.channel_hard_step_nll
        || old.channel_cost_path != new.channel_cost_path
        || old.fuzzy_pairs != new.fuzzy_pairs
        || old.correction_enabled != new.correction_enabled
        || old.correction_penalty != new.correction_penalty
        || old.correction_max_edit_distance != new.correction_max_edit_distance
        || old.correction_max_transpositions != new.correction_max_transpositions
}

/// Whether inference-domain fields changed.
pub fn has_inference_only_change(old: &CoreConfig, new: &CoreConfig) -> bool {
    old.max_syllable_beam != new.max_syllable_beam
        || old.beam_width != new.beam_width
        || old.max_candidates != new.max_candidates
        || old.ai_enabled != new.ai_enabled
        || old.llm != new.llm
        || old.fallback != new.fallback
        || old.privacy != new.privacy
        || old.score_weight_freq != new.score_weight_freq
        || old.score_weight_bigram != new.score_weight_bigram
        || old.score_weight_ctx_bonus != new.score_weight_ctx_bonus
        || old.score_weight_unigram_bonus != new.score_weight_unigram_bonus
        || old.score_word_boundary_penalty != new.score_word_boundary_penalty
        || old.score_weight_memory != new.score_weight_memory
        || old.score_weight_neural != new.score_weight_neural
        || old.neural_rerank != new.neural_rerank
}

/// Whether output-domain fields changed (script / width / punct).
pub fn has_output_only_change(old: &CoreConfig, new: &CoreConfig) -> bool {
    old.output != new.output || old.shuangpin_show_raw != new.shuangpin_show_raw
}

/// Migration verdict when Re-decode fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CompositionMigrationResult {
    /// 成功迁移（新配置下重演完成）
    Migrated,
    /// 暂缓（保持旧绑定，延后到安全边界迁移）
    Deferred,
    /// 失效（无法在新配置下保留旧组合，作废）
    Invalidated,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_key_buffer_is_append_pop_source() {
        let mut buf = RawKeyBuffer::new();
        assert!(buf.is_empty());
        buf.push(b'z');
        buf.push(b'g');
        assert_eq!(buf.bytes.as_slice(), b"zg");
        assert_eq!(buf.pop(), Some(b'g'));
        buf.clear();
        assert!(buf.is_empty());
    }


    #[test]
    fn wubi_variant_is_composition_semantic_but_switches_are_not() {
        let old = CoreConfig::default();
        let mut variant = old.clone();
        variant.wubi.variant = crate::code_space::TableId::Wubi98;
        assert_eq!(
            classify_engine_config_delta(&old, &variant),
            ConfigImpact::CompositionSemantic
        );
        let mut switches = old.clone();
        switches.wubi.auto_commit_unique = false;
        switches.wubi.top_commit_on_overflow = false;
        switches.wubi.select_keys_enabled = false;
        switches.wubi.z_behavior = crate::config::ZBehavior::Repeat;
        assert_eq!(
            classify_engine_config_delta(&old, &switches),
            ConfigImpact::NonSemantic
        );
    }

    #[test]
    fn binding_invariant_8_compatibility() {
        let a = CompositionConfigBinding::new(InputScheme::FullPinyin, CompositionConfigEpoch(1));
        let same =
            CompositionConfigBinding::new(InputScheme::FullPinyin, CompositionConfigEpoch(1));
        let changed_scheme =
            CompositionConfigBinding::new(InputScheme::Shuangpin, CompositionConfigEpoch(1));
        let changed_epoch =
            CompositionConfigBinding::new(InputScheme::FullPinyin, CompositionConfigEpoch(2));

        assert!(a.is_compatible_with(&same));
        assert!(!a.is_compatible_with(&changed_scheme));
        assert!(!a.is_compatible_with(&changed_epoch));
    }

    #[test]
    fn config_impact_and_migration_result_roundtrip() {
        assert_ne!(ConfigImpact::CompositionSemantic, ConfigImpact::NonSemantic);
        assert_ne!(
            ConfigImpact::InferenceOnly,
            ConfigImpact::CompositionSemantic
        );

        let results = [
            CompositionMigrationResult::Migrated,
            CompositionMigrationResult::Deferred,
            CompositionMigrationResult::Invalidated,
        ];
        for r in results {
            let json = serde_json::to_string(&r).unwrap();
            let back: CompositionMigrationResult = serde_json::from_str(&json).unwrap();
            assert_eq!(r, back);
        }
    }
}
