//! CoreConfig 三语义分类器（§4.4，P2）—— 配置热更新影响域判定
//!
//! 纯函数：给定旧 / 新 `CoreConfig`，逐字段比较 → [`ConfigImpact`]（三语义）。
//! 字段 → 影响域映射（§4.4 定义 + 本代码库语义）：
//!
//! - **CompositionSemantic**（§4.4：InputScheme / 双拼映射 / 切分策略 / 模糊解析语义）：
//!   `input_scheme` + `fuzzy_enabled` / `fuzzy_penalty` / `fuzzy_pairs`（模糊解析语义）+
//!   `correction_enabled` / `correction_penalty` / `correction_max_edit_distance` /
//!   `correction_max_transpositions`（P3-A 纠错解析语义）——变更**禁止**直接作用于
//!   旧 `CompositionState`，须 Re-decode 或 Deferred（§4.4）。
//! - **InferenceOnly**（推理域）：`max_syllable_beam` / `beam_width` / `max_candidates` /
//!   `ai_enabled` / `llm` / `fallback` / `privacy` + P3-B λ 运行时权重
//!   （`score_weight_freq` / `score_weight_bigram` / `score_weight_ctx_bonus` /
//!   `score_weight_unigram_bonus` / `score_word_boundary_penalty` /
//!   `score_weight_memory`，下一推理边界生效）+
//!   P3-C `neural_rerank`（神经重排策略，下一推理边界生效）——
//!   CompositionState 不变，下一推理边界生效。
//! - **NonSemantic**（UI / 呈现 / 超时 / 存储路径）：`length_norm_alpha`（前端 A/B 调参）/
//!   `frozen_slots` / `page_size` / `first_slot_override_threshold` / `max_override_latency_ms` /
//!   `continuation`（Ghost Text UI）/ `user_dict_path`（存储路径，非组合语义）。
//!
//! 判定优先级：任一组分语义字段变化 → `CompositionSemantic`（最高）；否则任推理域字段变化 →
//! `InferenceOnly`；否则 `NonSemantic`（含无变化）。分类偏保守（过判 CompositionSemantic 安全：
//! 仅推迟应用到组合清空，不产生畸形输入）。

/// Three-domain classifier. Canonical types live in `auri-protocol`.
pub use auri_protocol::{
    classify_engine_config_delta, has_composition_semantic_change, has_inference_only_change,
    has_output_only_change, ConfigImpact,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CoreConfig;

    fn base() -> CoreConfig {
        CoreConfig::default()
    }

    #[test]
    fn no_change_is_nonsemantic() {
        let c = base();
        assert_eq!(
            classify_engine_config_delta(&c, &c),
            ConfigImpact::NonSemantic
        );
    }

    #[test]
    fn output_script_change_is_output_only() {
        use auri_protocol::OutputScript;
        // 简 → 繁：OutputOnly（纯 re-render，不动 CompositionState）
        let mut new = base();
        new.output.output_script = OutputScript::Traditional;
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::OutputOnly,
            "output_script 变更 = 输出域（§4.4/§9.3）"
        );
        // 繁 → 简 同理
        let mut back = base();
        back.output.output_script = OutputScript::Traditional;
        let mut again = back.clone();
        again.output.output_script = OutputScript::Simplified;
        assert_eq!(
            classify_engine_config_delta(&back, &again),
            ConfigImpact::OutputOnly
        );
    }

    #[test]
    fn fuzzy_change_is_composition_semantic() {
        let mut new = base();
        new.fuzzy_enabled = !new.fuzzy_enabled;
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::CompositionSemantic,
            "fuzzy_enabled 变更 = 模糊解析语义"
        );

        let mut scheme = base();
        scheme.input_scheme = auri_protocol::InputScheme::Shuangpin;
        assert_eq!(
            classify_engine_config_delta(&base(), &scheme),
            ConfigImpact::CompositionSemantic,
            "input_scheme 变更 = 组合语义"
        );

        let mut layout = base();
        layout.shuangpin_scheme = auri_protocol::ShuangpinScheme::Xiaohe;
        assert_eq!(
            classify_engine_config_delta(&base(), &layout),
            ConfigImpact::CompositionSemantic,
            "shuangpin_scheme 变更 = 双拼键位语义"
        );

        let mut show_raw = base();
        show_raw.shuangpin_show_raw = true;
        assert_eq!(
            classify_engine_config_delta(&base(), &show_raw),
            ConfigImpact::OutputOnly,
            "shuangpin_show_raw 变更 = 组合窗呈现"
        );

        let mut new2 = base();
        new2.fuzzy_penalty = -3.0;
        assert_eq!(
            classify_engine_config_delta(&base(), &new2),
            ConfigImpact::CompositionSemantic,
            "fuzzy_penalty 变更 = 模糊解析语义"
        );

        let mut new3 = base();
        new3.fuzzy_pairs.push("j-q".into());
        assert_eq!(
            classify_engine_config_delta(&base(), &new3),
            ConfigImpact::CompositionSemantic,
            "fuzzy_pairs 变更 = 模糊解析语义"
        );
    }

    #[test]
    fn correction_change_is_composition_semantic() {
        // P3-A：纠错解析语义 = CompositionSemantic（与 fuzzy 同域，§4.4）
        let mut new = base();
        // CoreConfig::default() 已开启纠错；测试必须真的翻转该字段。
        new.correction_enabled = !base().correction_enabled;
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::CompositionSemantic,
            "correction_enabled 变更 = 纠错解析语义"
        );
        let mut new2 = base();
        new2.correction_penalty = -4.0;
        assert_eq!(
            classify_engine_config_delta(&base(), &new2),
            ConfigImpact::CompositionSemantic,
            "correction_penalty 变更 = 纠错解析语义"
        );
        let mut new3 = base();
        new3.correction_max_edit_distance = 2;
        assert_eq!(
            classify_engine_config_delta(&base(), &new3),
            ConfigImpact::CompositionSemantic,
            "correction_max_edit_distance 变更 = 纠错解析语义"
        );
        // 默认值即关停：无变化 → NonSemantic
        assert_eq!(
            classify_engine_config_delta(&base(), &base()),
            ConfigImpact::NonSemantic
        );
    }

    #[test]
    fn score_weights_change_is_inference_only() {
        // P3-B：λ 权重变更 = InferenceOnly（下一推理边界生效，非组合语义）
        let mut new = base();
        new.score_weight_freq = 0.4;
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::InferenceOnly,
            "score_weight_freq 变更 = 推理域"
        );
        let mut new2 = base();
        new2.score_word_boundary_penalty = 0.7;
        assert_eq!(
            classify_engine_config_delta(&base(), &new2),
            ConfigImpact::InferenceOnly,
            "score_word_boundary_penalty 变更 = 推理域"
        );
        let mut new3 = base();
        new3.score_weight_memory = 0.3;
        assert_eq!(
            classify_engine_config_delta(&base(), &new3),
            ConfigImpact::InferenceOnly,
            "score_weight_memory 变更 = 推理域"
        );
        // 默认值无变化 → NonSemantic
        assert_eq!(
            classify_engine_config_delta(&base(), &base()),
            ConfigImpact::NonSemantic
        );
    }

    #[test]
    fn neural_rerank_change_is_inference_only() {
        use auri_protocol::{NeuralMode, NeuralPolicy};
        // P3-C：neural_rerank 变更 = InferenceOnly（下一推理边界生效）
        let mut new = base();
        new.neural_rerank = NeuralPolicy {
            mode: NeuralMode::Opportunistic,
            ..NeuralPolicy::default()
        };
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::InferenceOnly,
            "neural_rerank 变更 = 推理域"
        );
        // 默认 Disabled 无变化 → NonSemantic
        assert_eq!(
            classify_engine_config_delta(&base(), &base()),
            ConfigImpact::NonSemantic
        );
    }

    #[test]
    fn inference_fields_are_inference_only() {
        // max_candidates
        let mut new = base();
        new.max_candidates += 4;
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::InferenceOnly
        );
        // beam_width
        let mut new2 = base();
        new2.beam_width += 16;
        assert_eq!(
            classify_engine_config_delta(&base(), &new2),
            ConfigImpact::InferenceOnly
        );
        // ai_enabled（默认 true → 切为 false 才是变更）
        let mut new3 = base();
        new3.ai_enabled = false;
        assert_eq!(
            classify_engine_config_delta(&base(), &new3),
            ConfigImpact::InferenceOnly
        );
        // llm 配置变更（推理域）
        let mut new4 = base();
        new4.llm.enabled = true;
        assert_eq!(
            classify_engine_config_delta(&base(), &new4),
            ConfigImpact::InferenceOnly
        );
    }

    #[test]
    fn page_size_change_is_nonsemantic() {
        let mut new = base();
        new.page_size = 3;
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::NonSemantic,
            "page_size 变更 = UI 翻页，不改组合语义"
        );
    }

    #[test]
    fn ui_and_output_fields_are_nonsemantic() {
        // length_norm_alpha（前端 A/B 调参）
        let mut new = base();
        new.length_norm_alpha = 0.9;
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::NonSemantic
        );
        // frozen_slots（UI）
        let mut new2 = base();
        new2.frozen_slots += 2;
        assert_eq!(
            classify_engine_config_delta(&base(), &new2),
            ConfigImpact::NonSemantic
        );
        // first_slot_override_threshold（提交/UI）
        let mut new3 = base();
        new3.first_slot_override_threshold = 0.5;
        assert_eq!(
            classify_engine_config_delta(&base(), &new3),
            ConfigImpact::NonSemantic
        );
        // user_dict_path（存储路径，非组合语义）
        let mut new4 = base();
        new4.user_dict_path = Some("/tmp/ud.ldb".into());
        assert_eq!(
            classify_engine_config_delta(&base(), &new4),
            ConfigImpact::NonSemantic
        );
        let mut new5 = base();
        new5.init_chinese = false;
        assert_eq!(
            classify_engine_config_delta(&base(), &new5),
            ConfigImpact::NonSemantic,
            "init_chinese 变更不改当前组合语义"
        );
        let mut new6 = base();
        new6.hotkey_punct_width = "ctrl+comma".into();
        assert_eq!(
            classify_engine_config_delta(&base(), &new6),
            ConfigImpact::NonSemantic
        );
    }

    #[test]
    fn composition_semantic_dominates_inference() {
        let mut new = base();
        new.fuzzy_enabled = false; // 与 default 不同（default true）→ CompositionSemantic
        new.max_candidates += 8; // InferenceOnly
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::CompositionSemantic,
            "组分语义字段优先"
        );
    }

    #[test]
    fn inference_dominates_nonsemantic() {
        let mut new = base();
        new.max_candidates += 8; // InferenceOnly
        new.frozen_slots += 1; // NonSemantic
        assert_eq!(
            classify_engine_config_delta(&base(), &new),
            ConfigImpact::InferenceOnly,
            "推理域优先于非语义"
        );
    }
}
