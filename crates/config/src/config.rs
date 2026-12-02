//! Configuration Plane parse / validate over `auri-protocol` `CoreConfig`.
//!
//! Values live in `auri-protocol`. This module keeps `auri_config::CoreConfig`
//! as a re-export and adds TOML / JSON overlay (`CoreConfigParse`).

pub use auri_protocol::{
    AiContinuationConfig, AiFallbackConfig, CoreConfig, InputScheme, LlmConfig, NeuralMode,
    NeuralModelKind, OutputScript, PrivacyConfig, PunctWidth, RefinementMode, ShuangpinScheme,
    TableId, ZBehavior, DEFAULT_FUZZY_PAIR_KEYS, DEFAULT_PAGE_SIZE, PAGE_SIZE_MAX, PAGE_SIZE_MIN,
};
use serde::Deserialize;

/// CoreConfig 解析/校验扩展（Configuration Plane 逻辑；协议值类型只承载数据）
pub trait CoreConfigParse {
    /// 从 JSON 字符串解析（部分覆盖：缺省字段保持默认值）
    fn from_json(json: &str) -> Result<Self, serde_json::Error>
    where
        Self: Sized;

    /// 将配置合并进当前值：以 `other` 整体覆盖。
    fn merge(&mut self, other: Self);

    /// 序列化为 JSON（日志/调试）
    fn to_json(&self) -> String;

    /// 参数合法性校验（防 Viterbi 除零 / 候选异常）
    fn validate(&self) -> Result<(), &'static str>;

    /// 从 auri-config.toml 解析（部分覆盖：缺省字段保持 CoreConfig 默认值）
    fn from_toml_str(toml_str: &str) -> Result<Self, String>
    where
        Self: Sized;

    /// Overlay a TOML document onto `self` (unset keys keep the current value).
    fn overlay_toml_str(&mut self, toml_str: &str) -> Result<(), String>;
}

/// Parse `auri-config.toml` text without applying engine defaults.
pub fn parse_auri_config_file(toml_str: &str) -> Result<AuriConfigFile, String> {
    toml::from_str(toml_str).map_err(|e| format!("TOML 解析失败: {e}"))
}

/// Apply a parsed overlay onto `base`. Does not validate.
pub fn apply_auri_config_file(base: CoreConfig, file: AuriConfigFile) -> CoreConfig {
    let mut cfg = CoreConfig {
        max_syllable_beam: file
            .core
            .max_syllable_beam
            .unwrap_or(base.max_syllable_beam),
        beam_width: file.core.beam_width.unwrap_or(base.beam_width),
        length_norm_alpha: file
            .core
            .length_norm_alpha
            .unwrap_or(base.length_norm_alpha),
        replacement_first_char: file
            .core
            .replacement_first_char
            .unwrap_or(base.replacement_first_char),
        replacement_last_word: file
            .core
            .replacement_last_word
            .unwrap_or(base.replacement_last_word),
        replacement_cross: file
            .core
            .replacement_cross
            .unwrap_or(base.replacement_cross),
        true_alternative_score: file
            .core
            .true_alternative_score
            .unwrap_or(base.true_alternative_score),
        lexicon_root: if !file.dict.lexicon_root.is_empty() {
            file.dict.lexicon_root
        } else {
            base.lexicon_root
        },
        emoji_dict_path: if !file.emoji.path.is_empty() {
            file.emoji.path
        } else {
            base.emoji_dict_path
        },
        frozen_slots: file.ui.frozen_slots.unwrap_or(base.frozen_slots),
        max_candidates: file.ui.max_candidates.unwrap_or(base.max_candidates),
        // 三行面板：ROW2 固定 5；遗留 toml 值忽略。
        page_size: DEFAULT_PAGE_SIZE,
        init_chinese: file.ui.init_chinese.unwrap_or(base.init_chinese),
        page_prev_keys: file
            .ui
            .page_prev_keys
            .unwrap_or_else(|| base.page_prev_keys.clone()),
        page_next_keys: file
            .ui
            .page_next_keys
            .unwrap_or_else(|| base.page_next_keys.clone()),
        user_dict_path: file
            .userdict
            .path
            .filter(|p| !p.is_empty())
            .or(base.user_dict_path),
        user_learning_enabled: file
            .userdict
            .learning_enabled
            .unwrap_or(base.user_learning_enabled),
        user_dict_size_penalty: file
            .userdict
            .size_penalty
            .unwrap_or(base.user_dict_size_penalty),
        segment_habit_enabled: file
            .segment_habit
            .enabled
            .unwrap_or(base.segment_habit_enabled),
        segment_habit_path: file
            .segment_habit
            .path
            .filter(|p| !p.is_empty())
            .or(base.segment_habit_path),
        input_history_enabled: file
            .input_history
            .enabled
            .unwrap_or(base.input_history_enabled),
        input_history_path: file
            .input_history
            .path
            .filter(|p| !p.is_empty())
            .or(base.input_history_path),
        ..base
    };
    cfg.output.output_script = match file.ui.output_script {
        Some(1) => OutputScript::Traditional,
        Some(0) => OutputScript::Simplified,
        Some(_) => cfg.output.output_script,
        None => cfg.output.output_script,
    };
    cfg.output.punct_width = match file.ui.punct_width {
        Some(1) => PunctWidth::Full,
        Some(0) => PunctWidth::Half,
        Some(_) => cfg.output.punct_width,
        None => cfg.output.punct_width,
    };
    cfg.input_scheme = match file.pinyin.scheme {
        Some(1) => InputScheme::Shuangpin,
        Some(0) => InputScheme::FullPinyin,
        Some(other) => {
            tracing::warn!(
                value = other,
                "unknown [pinyin].scheme; falling back to full pinyin"
            );
            InputScheme::FullPinyin
        }
        None => cfg.input_scheme,
    };
    if let Some(layout) = file.pinyin.shuangpin_scheme {
        cfg.shuangpin_scheme = ShuangpinScheme::from_u8(layout);
    }
    if let Some(show_raw) = file.pinyin.show_raw {
        cfg.shuangpin_show_raw = show_raw;
    }
    if let Some(enabled) = file.pinyin.fuzzy_enabled {
        cfg.fuzzy_enabled = enabled;
    }
    if let Some(pairs) = file.pinyin.fuzzy_pairs {
        cfg.fuzzy_pairs = pairs;
    }
    if let Some(enabled) = file.pinyin.correction_enabled {
        cfg.correction_enabled = enabled;
    }
    if let Some(variant) = file.wubi.variant {
        cfg.wubi.variant = match variant {
            86 => TableId::Wubi86,
            98 => TableId::Wubi98,
            other => {
                tracing::warn!(value = other, "unknown [wubi].variant; keeping base");
                cfg.wubi.variant
            }
        };
    }
    if let Some(enabled) = file.wubi.auto_commit_unique {
        cfg.wubi.auto_commit_unique = enabled;
    }
    if let Some(enabled) = file.wubi.top_commit_on_overflow {
        cfg.wubi.top_commit_on_overflow = enabled;
    }
    if let Some(enabled) = file.wubi.select_keys_enabled {
        cfg.wubi.select_keys_enabled = enabled;
    }
    if let Some(raw) = file.wubi.z_behavior.as_deref() {
        cfg.wubi.z_behavior = match raw.trim().to_ascii_lowercase().as_str() {
            "passthrough" => ZBehavior::Passthrough,
            "repeat" => ZBehavior::Repeat,
            "wildcard" => ZBehavior::Wildcard,
            "commercial" => ZBehavior::Commercial,
            other => {
                tracing::warn!(value = other, "unknown [wubi].z_behavior; keeping base");
                cfg.wubi.z_behavior
            }
        };
    }
    if let Some(llm) = file.llm {
        cfg.llm.enabled = llm.enabled.unwrap_or(cfg.llm.enabled);
        cfg.llm.provider = llm.provider.unwrap_or(cfg.llm.provider);
        cfg.llm.api_url = llm.api_url.unwrap_or(cfg.llm.api_url);
        cfg.llm.model = llm.model.unwrap_or(cfg.llm.model);
        cfg.llm.timeout_secs = llm.timeout_secs.unwrap_or(cfg.llm.timeout_secs);
        cfg.llm.max_candidates = llm.max_candidates.unwrap_or(cfg.llm.max_candidates);
        cfg.llm.max_retries = llm.max_retries.unwrap_or(cfg.llm.max_retries);
        cfg.llm.retry_base_backoff_ms = llm
            .retry_base_backoff_ms
            .unwrap_or(cfg.llm.retry_base_backoff_ms);
        cfg.llm.retry_max_backoff_ms = llm
            .retry_max_backoff_ms
            .unwrap_or(cfg.llm.retry_max_backoff_ms);
        cfg.llm.rate_limit_rps = llm.rate_limit_rps.or(cfg.llm.rate_limit_rps);
        cfg.llm.circuit_open_after = llm.circuit_open_after.unwrap_or(cfg.llm.circuit_open_after);
        cfg.ai_enabled = cfg.llm.enabled;
    }
    if let Some(cont) = file.continuation {
        cfg.continuation.enabled = cont.enabled.unwrap_or(cfg.continuation.enabled);
        cfg.continuation.idle_trigger_ms = cont
            .idle_trigger_ms
            .unwrap_or(cfg.continuation.idle_trigger_ms);
        cfg.continuation.min_ghost_confidence = cont
            .min_ghost_confidence
            .unwrap_or(cfg.continuation.min_ghost_confidence);
        cfg.continuation.context_window_chars = cont
            .context_window_chars
            .unwrap_or(cfg.continuation.context_window_chars);
        cfg.continuation.anonymize_context = cont
            .anonymize_context
            .unwrap_or(cfg.continuation.anonymize_context);
        cfg.continuation.stream = cont.stream.unwrap_or(cfg.continuation.stream);
    }
    if let Some(policy) = file.policy {
        if let Some(privacy) = policy.privacy_mode {
            if privacy {
                cfg.privacy.allow_cloud = false;
                cfg.privacy.allow_local = true;
            }
        }
    }
    if let Some(fb) = file.fallback {
        cfg.fallback.prefer_local = fb.prefer_local.unwrap_or(cfg.fallback.prefer_local);
        cfg.fallback.local_model_path = fb
            .local_model_path
            .filter(|p| !p.is_empty())
            .or(cfg.fallback.local_model_path);
        if let Some(kind) = fb.local_model_kind.as_deref() {
            if let Some(parsed) = NeuralModelKind::parse(kind) {
                cfg.fallback.local_model_kind = parsed;
            }
        }
        cfg.fallback.local_timeout_ms =
            fb.local_timeout_ms.unwrap_or(cfg.fallback.local_timeout_ms);
        cfg.fallback.battery_threshold = fb
            .battery_threshold
            .unwrap_or(cfg.fallback.battery_threshold);
    }
    if let Some(n) = file.neural {
        if let Some(mode) = n.mode.as_deref() {
            cfg.neural_rerank.mode = match mode.trim().to_ascii_lowercase().as_str() {
                "opportunistic" => NeuralMode::Opportunistic,
                "disabled" => NeuralMode::Disabled,
                _ => cfg.neural_rerank.mode,
            };
        }
        if let Some(max_c) = n.max_candidates {
            cfg.neural_rerank.max_candidates = max_c;
        }
        if let Some(max_us) = n.max_latency_us {
            cfg.neural_rerank.max_latency_us = max_us;
        }
        if let Some(unfiltered) = n.experimental_unfiltered {
            cfg.neural_experimental_unfiltered = unfiltered;
        }
        if let Some(enabled) = n.cloud_sentence_enabled {
            cfg.neural_cloud_sentence_enabled = enabled;
        }
        if let Some(margin) = n.filter_margin {
            cfg.neural_filter_margin = margin;
        }
        if let Some(path) = n.fast_filter_model_path {
            cfg.fast_filter_model_path = path.is_empty().then_some(None).unwrap_or(Some(path));
        }
        if let Some(enabled) = n.sync_slot0_experiment {
            cfg.fast_filter_sync_slot0_experiment = enabled;
        }
        if let Some(margin) = n.fast_filter_margin {
            cfg.fast_filter_margin = margin;
        }
        if let Some(budget) = n.fast_filter_budget_us {
            cfg.fast_filter_budget_us = budget;
        }
        if let Some(margin) = n.fast_filter_stable_margin {
            cfg.fast_filter_stable_margin = margin;
        }
        if let Some(margin) = n.fast_filter_stable_first_char_margin {
            cfg.fast_filter_stable_first_char_margin = margin;
        }
        if let Some(margin) = n.fast_filter_stable_cross_margin {
            cfg.fast_filter_stable_cross_margin = margin;
        }
        if let Some(margin) = n.fast_filter_stable_prefix_margin {
            cfg.fast_filter_stable_prefix_margin = margin;
        }
        if let Some(margin) = n.fast_filter_first_char_margin {
            cfg.fast_filter_first_char_margin = margin;
        }
        if let Some(margin) = n.fast_filter_row_margin {
            cfg.fast_filter_row_margin = margin;
        }
        if let Some(margin) = n.fast_filter_local_margin {
            cfg.fast_filter_local_margin = margin;
        }
        if let Some(hash) = n.fast_filter_model_sha256 {
            cfg.fast_filter_model_sha256 = (!hash.is_empty()).then_some(hash);
        }
        // apply_mode 固定 RefinementOnly（架构硬约束）：精排不写槽 0。
        cfg.neural_rerank.apply_mode = RefinementMode::RefinementOnly;
        if let Some(path) = n.channel_cost_path {
            cfg.channel_cost_path = path;
        }
    }
    if let Some(spec) = file.hotkeys.punct_width {
        cfg.hotkey_punct_width = spec;
    }
    if let Some(spec) = file.hotkeys.output_script {
        cfg.hotkey_output_script = spec;
    }
    cfg
}

impl CoreConfigParse for CoreConfig {
    fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let mut cfg: Self = serde_json::from_str(json)?;
        cfg.page_size = DEFAULT_PAGE_SIZE;
        Ok(cfg)
    }

    fn merge(&mut self, other: Self) {
        *self = other;
    }

    fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.beam_width == 0 {
            return Err("beam_width must be > 0");
        }
        if self.max_candidates == 0 {
            return Err("max_candidates must be > 0");
        }
        // 三行面板：ROW2 固定 5；遗留配置读入后在 from_* 路径钳死。
        if self.page_size != DEFAULT_PAGE_SIZE {
            return Err("page_size must be 5 (ROW2 fixed)");
        }
        if self.max_syllable_beam == 0 {
            return Err("max_syllable_beam must be > 0");
        }
        // Phrase-only: Atomic 完整枚举可超过 max_candidates；本校验不约束 Atomic 路径。
        if self.frozen_slots > self.max_candidates {
            return Err("frozen_slots must be <= max_candidates");
        }
        if self.length_norm_alpha < 0.0 || self.length_norm_alpha > 1.5 {
            return Err("length_norm_alpha must be in [0.0, 1.5]");
        }
        if self.max_override_latency_ms > 500 {
            return Err("max_override_latency_ms must be <= 500");
        }
        if self.continuation.idle_trigger_ms > 2000 {
            return Err("idle_trigger_ms must be <= 2000");
        }
        if self.continuation.min_ghost_confidence < 0.0
            || self.continuation.min_ghost_confidence > 1.0
        {
            return Err("min_ghost_confidence must be in [0.0, 1.0]");
        }
        if self.fallback.battery_threshold < 0.0 || self.fallback.battery_threshold > 1.0 {
            return Err("battery_threshold must be in [0.0, 1.0]");
        }
        Ok(())
    }

    fn from_toml_str(toml_str: &str) -> Result<Self, String> {
        let mut cfg = CoreConfig::default();
        cfg.overlay_toml_str(toml_str)?;
        Ok(cfg)
    }

    fn overlay_toml_str(&mut self, toml_str: &str) -> Result<(), String> {
        let file = parse_auri_config_file(toml_str)?;
        *self = apply_auri_config_file(self.clone(), file);
        self.page_size = DEFAULT_PAGE_SIZE;
        self.validate().map_err(|e| format!("配置校验失败: {e}"))?;
        Ok(())
    }
}

/// auri-config.toml 文件结构（`config/auri-config.toml` 1:1；仅 Deserialize，Option 区分「未设置」）
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriConfigFile {
    pub dict: AuriDictSection,
    pub emoji: AuriEmojiSection,
    pub core: AuriCoreSection,
    pub userdict: AuriUserdictSection,
    pub segment_habit: AuriSegmentHabitSection,
    pub input_history: AuriInputHistorySection,
    pub llm: Option<AuriLlmSection>,
    pub continuation: Option<AuriContinuationSection>,
    pub policy: Option<AuriPolicySection>,
    pub fallback: Option<AuriFallbackSection>,
    pub neural: Option<AuriNeuralSection>,
    pub ui: AuriUiSection,
    pub pinyin: AuriPinyinSection,
    pub wubi: AuriWubiSection,
    pub hotkeys: AuriHotkeysSection,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriNeuralSection {
    /// `disabled` | `opportunistic`（缺省保持引擎默认 Disabled）
    pub mode: Option<String>,
    pub max_candidates: Option<u32>,
    pub max_latency_us: Option<u32>,
    /// 实验：放开候选池/模型自身过滤与 Speculative 准入。
    pub experimental_unfiltered: Option<bool>,
    /// Cloud-sentence suggestion role (async neural is cloud-plugin only).
    pub cloud_sentence_enabled: Option<bool>,
    /// 历史 M1 键：async admission 已不再删除基础候选（P0-B）。
    /// 当前仅作为同步 4M filter 的 margin 回退值。
    pub filter_margin: Option<f32>,
    /// 实验：按键同步 4M 过滤模型路径（空/缺省 = 关闭）。
    pub fast_filter_model_path: Option<String>,
    /// SyncSlot0 policy; v1.0.2 default true, false restores P0-B protection.
    pub sync_slot0_experiment: Option<bool>,
    /// 实验：同步 4M 过滤 margin。
    pub fast_filter_margin: Option<f32>,
    /// 实验：同步 4M 过滤 deadline（µs）。
    pub fast_filter_budget_us: Option<u64>,
    /// 实验：StableSlot 的同步过滤 margin。
    pub fast_filter_stable_margin: Option<f32>,
    /// StableSlot 族输给 FirstChar 对手时的阈值。
    pub fast_filter_stable_first_char_margin: Option<f32>,
    /// StableSlot 族输给 Cross 对手时的阈值。
    pub fast_filter_stable_cross_margin: Option<f32>,
    /// StableSlot 族输给 PrefixAnchor 对手时的阈值。
    pub fast_filter_stable_prefix_margin: Option<f32>,
    /// 实验：首字轴替代的同步过滤 margin。
    pub fast_filter_first_char_margin: Option<f32>,
    /// 实验：参照族内弱 LastWord 行的过滤 margin。
    pub fast_filter_row_margin: Option<f32>,
    /// 实验：替换边界局部 log-prob 落差阈值；0 = 关闭。
    pub fast_filter_local_margin: Option<f32>,
    /// 可选：同步 4M 模型 SHA-256；不匹配时禁用过滤。
    pub fast_filter_model_sha256: Option<String>,
    /// 音位信道代价矩阵。空或缺失 = 兼容回退（内建默认 + `fuzzy_penalty` 标定）。
    pub channel_cost_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriDictSection {
    #[serde(alias = "path")]
    pub lexicon_root: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriEmojiSection {
    /// Built `.bin` path; empty keeps the CoreConfig default.
    pub path: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriCoreSection {
    pub max_syllable_beam: Option<usize>,
    pub beam_width: Option<usize>,
    pub length_norm_alpha: Option<f64>,
    pub replacement_first_char: Option<bool>,
    pub replacement_last_word: Option<bool>,
    pub replacement_cross: Option<bool>,
    /// 首字替代使用统一 BaseScorer 真分；缺省沿用 CoreConfig（默认 false）。
    pub true_alternative_score: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriUserdictSection {
    pub path: Option<String>,
    pub learning_enabled: Option<bool>,
    /// 用户词典规模惩罚 F1；缺省沿用 CoreConfig（产品默认 true）。
    pub size_penalty: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriSegmentHabitSection {
    /// 缺省 true（与 CoreConfig 一致）。
    pub enabled: Option<bool>,
    /// 落盘目录；空 / 缺省 → ProfilePaths 默认。
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriInputHistorySection {
    pub enabled: Option<bool>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriLlmSection {
    pub enabled: Option<bool>,
    pub provider: Option<String>,
    pub api_url: Option<String>,
    pub model: Option<String>,
    pub timeout_secs: Option<u64>,
    pub max_candidates: Option<usize>,
    // E5-A：重试/限流/熔断（缺省保 LlmConfig 默认）
    pub max_retries: Option<u32>,
    pub retry_base_backoff_ms: Option<u64>,
    pub retry_max_backoff_ms: Option<u64>,
    pub rate_limit_rps: Option<f32>,
    pub circuit_open_after: Option<u32>,
}

/// Ghost Text / AI continuation overlay（缺省保持 `AiContinuationConfig` 默认：关闭）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriContinuationSection {
    pub enabled: Option<bool>,
    pub idle_trigger_ms: Option<u64>,
    pub min_ghost_confidence: Option<f32>,
    pub context_window_chars: Option<usize>,
    pub anonymize_context: Option<bool>,
    pub stream: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriPolicySection {
    pub max_latency_ms: Option<u64>,
    pub privacy_mode: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriFallbackSection {
    pub prefer_local: Option<bool>,
    pub local_model_path: Option<String>,
    /// `auri-rerank-4m`；未知值保留默认。
    pub local_model_kind: Option<String>,
    pub local_timeout_ms: Option<u64>,
    pub battery_threshold: Option<f32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriUiSection {
    pub frozen_slots: Option<usize>,
    pub max_candidates: Option<usize>,
    /// 候选栏每页条数（`PAGE_SIZE_MIN..=PAGE_SIZE_MAX`；缺省 `DEFAULT_PAGE_SIZE`）
    pub page_size: Option<usize>,
    /// 初始中/英：true=中文 Native，false=英文 Direct。缺省 true。
    pub init_chinese: Option<bool>,
    /// 输出脚本：0=简体 1=繁体（OutputPolicy；OutputOnly 影响域，纯 re-render）
    pub output_script: Option<u8>,
    /// 标点宽度：0=半角 1=全角（仅 Direct；Native 标点固定全角、字母数字固定半角）
    pub punct_width: Option<u8>,
    /// Extra previous-page keys besides PageUp (e.g. `["-"]`). Empty = builtin only.
    pub page_prev_keys: Option<Vec<String>>,
    /// Extra next-page keys besides PageDown (e.g. `["="]`). Empty = builtin only.
    pub page_next_keys: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriPinyinSection {
    /// 0=全拼 1=双拼。Abbreviation 不是用户选项。
    pub scheme: Option<u8>,
    /// 0微软 1自然码 2智能ABC 3紫光 4拼音加加 5小鹤。仅双拼时生效。
    pub shuangpin_scheme: Option<u8>,
    /// true = 组合窗显示双拼键码；false = 显示归一全拼。
    pub show_raw: Option<bool>,
    pub fuzzy_enabled: Option<bool>,
    pub fuzzy_pairs: Option<Vec<String>>,
    pub correction_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriWubiSection {
    /// 86 or 98. Unknown values keep the base variant.
    pub variant: Option<u8>,
    pub auto_commit_unique: Option<bool>,
    pub top_commit_on_overflow: Option<bool>,
    pub select_keys_enabled: Option<bool>,
    /// `passthrough|repeat|wildcard|commercial`; unknown keeps base.
    pub z_behavior: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuriHotkeysSection {
    /// 全/半角，默认 `shift+space`。空字符串 = 关闭。
    pub punct_width: Option<String>,
    /// 简/繁，默认 `ctrl+shift+f`。空字符串 = 关闭。
    pub output_script: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_partial_overlay() {
        let cfg = CoreConfig::from_json(
            r#"{"length_norm_alpha":0.6,"user_dict_path":"/tmp/ud.ldb","first_slot_override_threshold":0.9,"max_override_latency_ms":80}"#,
        )
        .unwrap();
        assert!((cfg.length_norm_alpha - 0.6).abs() < 1e-9);
        // 缺省字段保持默认
        assert_eq!(cfg.max_syllable_beam, 12);
        assert_eq!(cfg.beam_width, 64);
        assert_eq!(cfg.user_dict_path.as_deref(), Some("/tmp/ud.ldb"));
        // 首候选锁门限
        assert!((cfg.first_slot_override_threshold - 0.9).abs() < 1e-9);
        assert_eq!(cfg.max_override_latency_ms, 80);
    }

    #[test]
    fn test_invalid_json() {
        assert!(CoreConfig::from_json("not json").is_err());
    }

    /// 回归：JSON / TOML 部分覆盖缺 `page_size` 时必须与 `CoreConfig::default()` 同源。
    ///
    /// 历史缺陷：serde 缺省回调写死 5，而 `CoreConfig::default()` 是另一个字面量，
    /// 同一配置经不同入口解析出不同的每页条数。
    #[test]
    fn test_page_size_default_is_single_sourced() {
        assert_eq!(CoreConfig::default().page_size, DEFAULT_PAGE_SIZE);
        assert_eq!(
            CoreConfig::from_json("{}").unwrap().page_size,
            DEFAULT_PAGE_SIZE
        );
        assert_eq!(
            CoreConfig::from_toml_str("").unwrap().page_size,
            DEFAULT_PAGE_SIZE
        );
        assert_eq!(
            CoreConfig::from_json(r#"{"beam_width":128}"#)
                .unwrap()
                .page_size,
            DEFAULT_PAGE_SIZE,
            "部分覆盖未提及 page_size → 唯一默认值"
        );
        // 遗留覆写忽略，仍钉死为 5。
        assert_eq!(
            CoreConfig::from_toml_str("[ui]\npage_size = 3\n")
                .unwrap()
                .page_size,
            DEFAULT_PAGE_SIZE
        );
    }

    #[test]
    fn test_page_size_bounds_are_single_sourced() {
        let mut cfg = CoreConfig::default();
        cfg.page_size = DEFAULT_PAGE_SIZE;
        assert!(cfg.validate().is_ok());
        cfg.page_size = 7;
        assert!(cfg.validate().is_err());
        cfg.page_size = 1;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_from_toml_auri_config() {
        // E2-C：解析 config/auri-config.toml 同构 TOML → CoreConfig（部分覆盖 + 默认保底）
        let toml_str = r#"
[dict]
lexicon_root = "data/lexicons"

[core]
max_syllable_beam = 12
beam_width = 256
length_norm_alpha = 0.75

[userdict]
path = "/tmp/auri-ud"
learning_enabled = false
auto_flush_interval_sec = 30

[llm]
enabled = true
provider = "deepseek"
api_url = "https://api.deepseek.com/v1/chat/completions"
api_key = "synthetic-legacy-key"
model = "deepseek-chat"
timeout_secs = 5
max_candidates = 3

[policy]
max_latency_ms = 50
privacy_mode = false

[ui]
frozen_slots = 3
max_candidates = 9
"#;
        let cfg = CoreConfig::from_toml_str(toml_str).expect("TOML 应解析成功");
        assert_eq!(cfg.max_syllable_beam, 12);
        assert_eq!(cfg.beam_width, 256);
        assert!((cfg.length_norm_alpha - 0.75).abs() < 1e-9);
        assert_eq!(cfg.frozen_slots, 3);
        assert_eq!(cfg.max_candidates, 9);
        assert_eq!(cfg.user_dict_path.as_deref(), Some("/tmp/auri-ud"));
        assert!(!cfg.user_learning_enabled);
        assert_eq!(
            cfg.page_prev_keys,
            vec!["-".to_string()],
            "缺省 [ui] 翻页键保默认"
        );
        assert_eq!(cfg.page_next_keys, vec!["=".to_string()]);
        // llm 段 → llm + ai_enabled
        assert!(cfg.llm.enabled, "llm.enabled=true");
        assert_eq!(cfg.llm.provider, "deepseek");
        assert_eq!(
            cfg.llm.api_url,
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert!(
            !format!("{:?}", cfg.llm).contains("synthetic-legacy-key"),
            "legacy TOML key must not be loaded into runtime configuration"
        );
        assert!(
            !toml::to_string(&cfg.llm)
                .expect("LLM config serialization should succeed")
                .contains("synthetic-legacy-key"),
            "legacy TOML key must not be serialized from runtime configuration"
        );
        assert_eq!(cfg.llm.timeout_secs, 5);
        assert_eq!(cfg.llm.max_candidates, 3);
        assert!(cfg.ai_enabled, "llm.enabled → ai_enabled");
    }

    #[test]
    fn test_from_toml_partial_and_privacy() {
        // E2-C：部分 TOML（仅 [llm]）→ 其余保默认；privacy_mode=true → 禁云端
        let partial = r#"
[llm]
enabled = true
api_url = "https://x"
"#;
        let cfg = CoreConfig::from_toml_str(partial).unwrap();
        assert_eq!(cfg.beam_width, 64, "缺省字段保默认");
        assert_eq!(cfg.max_candidates, 200, "缺省 ui 段保 CoreConfig 默认(200)");
        assert!(cfg.llm.enabled);
        assert_eq!(cfg.llm.api_url, "https://x");

        let grok = r#"
[llm]
enabled = true
provider = "grok"
api_url = "https://api.x.ai/v1/chat/completions"
model = "grok-4.6"
"#;
        let cfg_g = CoreConfig::from_toml_str(grok).unwrap();
        assert_eq!(cfg_g.llm.provider, "grok");
        assert_eq!(cfg_g.llm.model, "grok-4.6");
        assert!(cfg_g.llm.is_ready());

        let custom = r#"
[llm]
enabled = true
provider = "vllm"
api_url = "http://127.0.0.1:8000/v1/chat/completions"
model = "qwen2.5"
"#;
        let cfg_c = CoreConfig::from_toml_str(custom).unwrap();
        assert_eq!(cfg_c.llm.provider, "vllm");
        assert!(cfg_c.llm.has_endpoint());
        assert!(cfg_c.llm.is_ready());

        let privacy = r#"
[policy]
privacy_mode = true
"#;
        let cfg2 = CoreConfig::from_toml_str(privacy).unwrap();
        assert!(!cfg2.privacy.allow_cloud, "privacy_mode → 禁云端");
        assert!(cfg2.privacy.allow_local, "privacy_mode → 仅本地");
    }

    #[test]
    fn test_from_toml_page_hotkeys() {
        let toml_str = r#"
[ui]
page_prev_keys = ["-", "[", ","]
page_next_keys = ["=", "]", "."]
"#;
        let cfg = CoreConfig::from_toml_str(toml_str).unwrap();
        assert_eq!(
            cfg.page_prev_keys,
            vec!["-".to_string(), "[".to_string(), ",".to_string()]
        );
        assert_eq!(
            cfg.page_next_keys,
            vec!["=".to_string(), "]".to_string(), ".".to_string()]
        );
        let empty = r#"
[ui]
page_prev_keys = []
page_next_keys = []
"#;
        let cfg2 = CoreConfig::from_toml_str(empty).unwrap();
        assert!(cfg2.page_prev_keys.is_empty());
        assert!(cfg2.page_next_keys.is_empty());
    }

    #[test]
    fn test_from_toml_emoji_section() {
        let default = CoreConfig::default();
        assert_eq!(
            default.emoji_dict_path,
            "/usr/share/auritype/emoji/emoji.bin"
        );

        let cfg = CoreConfig::from_toml_str(
            r#"
[emoji]
path = "/tmp/auritype/emoji.bin"
"#,
        )
        .expect("emoji TOML should parse");
        assert_eq!(cfg.emoji_dict_path, "/tmp/auritype/emoji.bin");

        let empty = CoreConfig::from_toml_str("[emoji]\npath = \"\"\n").unwrap();
        assert_eq!(
            empty.emoji_dict_path, "/usr/share/auritype/emoji/emoji.bin",
            "empty path keeps CoreConfig default"
        );
    }

    #[test]
    fn test_from_toml_invalid() {
        // E2-C：非法 TOML / 校验失败 → Err
        assert!(CoreConfig::from_toml_str("not = [valid").is_err());
        // beam_width=0 触发校验失败
        let bad = r#"
[core]
beam_width = 0
"#;
        assert!(
            CoreConfig::from_toml_str(bad).is_err(),
            "beam_width=0 校验失败"
        );
    }

    #[test]
    fn test_from_toml_neural_section() {
        let toml_str = r#"
[neural]
mode = "opportunistic"
max_candidates = 12
max_latency_us = 4000
experimental_unfiltered = true
filter_margin = 1.0
fast_filter_model_path = "/tmp/4m.safetensors"
sync_slot0_experiment = true
fast_filter_margin = 0.8
fast_filter_budget_us = 20000
fast_filter_stable_margin = 0.4
fast_filter_stable_first_char_margin = 0.4
fast_filter_stable_cross_margin = 0.4
fast_filter_stable_prefix_margin = 0.5
fast_filter_row_margin = 0.5
fast_filter_local_margin = 1.0
fast_filter_model_sha256 = "0a7e467770dd8a11656fa92135b7aac1417cc585bb7e1d02d81a84fe03c60718"
channel_cost_path = "models/channel-cost-v1.txt"
[core]
true_alternative_score = true
"#;
        let cfg = CoreConfig::from_toml_str(toml_str).unwrap();
        assert_eq!(cfg.neural_rerank.mode, NeuralMode::Opportunistic);
        assert_eq!(cfg.neural_rerank.max_candidates, 12);
        assert_eq!(cfg.neural_rerank.max_latency_us, 4000);
        assert_eq!(cfg.neural_rerank.apply_mode, RefinementMode::RefinementOnly);
        assert!(cfg.neural_experimental_unfiltered);
        assert_eq!(cfg.neural_filter_margin, 1.0);
        assert_eq!(
            cfg.fast_filter_model_path.as_deref(),
            Some("/tmp/4m.safetensors")
        );
        assert!(cfg.fast_filter_sync_slot0_experiment);
        assert_eq!(cfg.fast_filter_margin, 0.8);
        assert_eq!(cfg.fast_filter_budget_us, 20_000);
        assert_eq!(cfg.fast_filter_stable_margin, 0.4);
        assert_eq!(cfg.fast_filter_stable_first_char_margin, 0.4);
        assert_eq!(cfg.fast_filter_stable_cross_margin, 0.4);
        assert_eq!(cfg.fast_filter_stable_prefix_margin, 0.5);
        assert_eq!(cfg.fast_filter_row_margin, 0.5);
        assert_eq!(cfg.fast_filter_local_margin, 1.0);
        assert_eq!(
            cfg.fast_filter_model_sha256.as_deref(),
            Some("0a7e467770dd8a11656fa92135b7aac1417cc585bb7e1d02d81a84fe03c60718")
        );
        assert_eq!(cfg.channel_cost_path, "models/channel-cost-v1.txt");
        assert!(cfg.true_alternative_score);
    }

    #[test]
    fn test_from_toml_fallback_section() {
        // E3-C：fallback 段 → prefer_local / local_model_path / 电量阈值；缺省保默认
        let toml_str = r#"
[fallback]
prefer_local = true
local_model_kind = "auri-rerank-4m"
local_model_path = "/usr/share/auritype/models/auri-rerank-4m.safetensors"
battery_threshold = 0.25
"#;
        let cfg = CoreConfig::from_toml_str(toml_str).unwrap();
        assert!(cfg.fallback.prefer_local, "prefer_local=true 生效");
        assert_eq!(
            cfg.fallback.local_model_path.as_deref(),
            Some("/usr/share/auritype/models/auri-rerank-4m.safetensors")
        );
        assert_eq!(
            cfg.fallback.local_model_kind,
            NeuralModelKind::AuriRerank4M
        );
        assert_eq!(cfg.fallback.battery_threshold, 0.25);
        assert_eq!(cfg.fallback.local_timeout_ms, 200, "缺省字段保默认 200ms");
        // 空路径 → 保默认 None；未知 kind → 保默认 4M。
        let empty = r#"
[fallback]
local_model_path = ""
local_model_kind = "not-a-model"
"#;
        let cfg2 = CoreConfig::from_toml_str(empty).unwrap();
        assert_eq!(cfg2.fallback.local_model_path, None, "空路径不覆盖");
        assert_eq!(
            cfg2.fallback.local_model_kind,
            NeuralModelKind::AuriRerank4M,
            "未知 kind 不覆盖默认"
        );
        assert!(!cfg2.fallback.prefer_local, "缺省 prefer_local=false");
    }

    #[test]
    fn test_from_toml_continuation_section() {
        let toml_str = r#"
[continuation]
enabled = true
idle_trigger_ms = 450
min_ghost_confidence = 0.75
context_window_chars = 120
anonymize_context = false
stream = false
"#;
        let cfg = CoreConfig::from_toml_str(toml_str).unwrap();
        assert!(cfg.continuation.enabled);
        assert_eq!(cfg.continuation.idle_trigger_ms, 450);
        assert!((cfg.continuation.min_ghost_confidence - 0.75).abs() < f32::EPSILON);
        assert_eq!(cfg.continuation.context_window_chars, 120);
        assert!(!cfg.continuation.anonymize_context);
        assert!(!cfg.continuation.stream);
    }

    #[test]
    fn test_from_toml_llm_retry_rate_limit() {
        // E5-A：llm 段重试/限流/熔断字段；缺省保 LlmConfig 默认
        let toml_str = r#"
[llm]
enabled = true
max_retries = 3
retry_base_backoff_ms = 500
retry_max_backoff_ms = 4000
rate_limit_rps = 2.5
circuit_open_after = 7
"#;
        let cfg = CoreConfig::from_toml_str(toml_str).unwrap();
        assert_eq!(cfg.llm.max_retries, 3);
        assert_eq!(cfg.llm.retry_base_backoff_ms, 500);
        assert_eq!(cfg.llm.retry_max_backoff_ms, 4000);
        assert_eq!(cfg.llm.rate_limit_rps, Some(2.5));
        assert_eq!(cfg.llm.circuit_open_after, 7);
        // 缺省保默认
        let partial = r#"
[llm]
enabled = true
"#;
        let cfg2 = CoreConfig::from_toml_str(partial).unwrap();
        assert_eq!(cfg2.llm.max_retries, 2, "缺省 max_retries=2");
        assert_eq!(cfg2.llm.retry_base_backoff_ms, 250);
        assert_eq!(cfg2.llm.retry_max_backoff_ms, 2000);
        assert_eq!(cfg2.llm.rate_limit_rps, None, "缺省不限流");
        assert_eq!(cfg2.llm.circuit_open_after, 5);
    }

    #[test]
    fn unknown_pinyin_scheme_falls_back_to_full() {
        let cfg = CoreConfig::from_toml_str("[pinyin]\nscheme = 9\n").unwrap();
        assert_eq!(cfg.input_scheme, InputScheme::FullPinyin);
    }


    #[test]
    fn wubi_section_parses_variant_and_switches() {
        let cfg = CoreConfig::from_toml_str(
            "[wubi]\nvariant = 98\nauto_commit_unique = false\n             top_commit_on_overflow = false\nselect_keys_enabled = false\nz_behavior = \"wildcard\"\n",
        )
        .unwrap();
        assert_eq!(cfg.wubi.variant, TableId::Wubi98);
        assert!(!cfg.wubi.auto_commit_unique);
        assert!(!cfg.wubi.top_commit_on_overflow);
        assert!(!cfg.wubi.select_keys_enabled);
        assert_eq!(cfg.wubi.z_behavior, ZBehavior::Wildcard);

        let partial = CoreConfig::from_toml_str("[wubi]\nvariant = 86\n").unwrap();
        assert_eq!(partial.wubi.variant, TableId::Wubi86);
        assert!(partial.wubi.auto_commit_unique);
        assert_eq!(partial.wubi.z_behavior, ZBehavior::Commercial);

        let unknown = CoreConfig::from_toml_str("[wubi]\nvariant = 99\n").unwrap();
        assert_eq!(unknown.wubi.variant, TableId::Wubi86, "unknown keeps base");
    }

    #[test]
    fn test_from_toml_page_size_and_pinyin() {
        let toml_str = r#"
[ui]
page_size = 5

[pinyin]
scheme = 1
fuzzy_enabled = false
fuzzy_pairs = ["zh-z", "n-l"]
correction_enabled = true
"#;
        let cfg = CoreConfig::from_toml_str(toml_str).unwrap();
        assert_eq!(cfg.page_size, 5);
        assert_eq!(cfg.input_scheme, InputScheme::Shuangpin);
        assert!(!cfg.fuzzy_enabled);
        assert_eq!(cfg.fuzzy_pairs, vec!["zh-z".to_string(), "n-l".to_string()]);
        assert!(cfg.correction_enabled);

        let english = CoreConfig::from_toml_str("[ui]\ninit_chinese = false\n").unwrap();
        assert!(!english.init_chinese);

        let defaults = CoreConfig::from_toml_str("").unwrap();
        assert_eq!(defaults.page_size, DEFAULT_PAGE_SIZE);
        assert!(defaults.init_chinese);
        assert_eq!(defaults.input_scheme, InputScheme::FullPinyin);
        assert_eq!(defaults.shuangpin_scheme, ShuangpinScheme::Mspy);
        assert!(defaults.fuzzy_enabled);
        assert_eq!(defaults.hotkey_punct_width, "shift+space");
        assert_eq!(defaults.hotkey_output_script, "ctrl+shift+f");

        let rebound = CoreConfig::from_toml_str(
            "[hotkeys]\npunct_width = \"ctrl+comma\"\noutput_script = \"ctrl+shift+j\"\n",
        )
        .unwrap();
        assert_eq!(rebound.hotkey_punct_width, "ctrl+comma");
        assert_eq!(rebound.hotkey_output_script, "ctrl+shift+j");

        let xiaohe =
            CoreConfig::from_toml_str("[pinyin]\nscheme = 1\nshuangpin_scheme = 5\n").unwrap();
        assert_eq!(xiaohe.input_scheme, InputScheme::Shuangpin);
        assert_eq!(xiaohe.shuangpin_scheme, ShuangpinScheme::Xiaohe);

        let raw = CoreConfig::from_toml_str("[pinyin]\nscheme = 1\nshow_raw = true\n").unwrap();
        assert!(raw.shuangpin_show_raw);
        assert!(!CoreConfig::from_toml_str("").unwrap().shuangpin_show_raw);

        // 非法遗留值被忽略并钳为 5，配置仍可加载。
        let legacy = r#"
[ui]
page_size = 0
"#;
        assert_eq!(
            CoreConfig::from_toml_str(legacy).unwrap().page_size,
            DEFAULT_PAGE_SIZE
        );
    }
}
