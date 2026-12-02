//! Neural policy values and the provider inversion contract.
//!
//! Policy fields are consumed by `CoreConfig` and `InferencePlan`.
//! `InferencePlan` itself stays in kernel. `NeuralReranker` lives here so
//! `neural` implements the contract without depending on `ranking`.

use serde::{Deserialize, Serialize};

use crate::{CandidateHandle, EmbeddingKey, ModelEpoch};

/// 神经重排模式（§6.3，第九论：不再是裸 Option<ModelRef>）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NeuralMode {
    Disabled,
    Opportunistic,
}

/// 端侧神经模型种类（配置显式声明，禁止按文件名/体积猜）。
///
/// - `AuriRerank4M`：`auri-neural-rerank` 字符级上下文交叉编码器（拼音/五笔共用；
///   **本地唯一生产模型**，用于同步滤波），需要 `context + candidate` 与逐候选
///   事实（见 [`NeuralCandidateFacts`]）。
///
/// 旧 `tiny-rerank-v1` 与 25M / on-device 异步本地精排已废弃；异步仅云端插件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum NeuralModelKind {
    /// Auri 小神经网络精排 4M（`auri-rerank-4m.safetensors`）。
    #[default]
    AuriRerank4M,
}

impl NeuralModelKind {
    /// 配置/日志用的稳定短名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuriRerank4M => "auri-rerank-4m",
        }
    }

    /// 解析配置字符串；未知值返回 `None`，由调用方保留旧值。
    ///
    /// Legacy `pinyin-ime-reranker-*` aliases still parse so older overlays keep
    /// working after the shared rename. `tiny-rerank-v1` / `auri-rerank-25m` 等
    /// 已移除，返回 `None`。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auri-rerank-4m" | "pinyin-ime-reranker-4m" | "4m" | "sentence-model" => {
                Some(Self::AuriRerank4M)
            }
            _ => None,
        }
    }
}

/// CJK 扩展 B 及以上（非 BMP 统一表意文字）。
///
/// 4M 的 8k 字表基本不覆盖这些码位；把它们放进神经候选池只会得到 `<unk>`
/// 噪声。基础候选仍保留，只从**神经池/投机准入**中过滤。
pub fn is_rare_ideograph(c: char) -> bool {
    matches!(c as u32, 0x20000..=0x3FFFF)
}

/// 逐候选的 4M 重排事实（只有引擎知道，不能从文本推导）。
///
/// 与 `auri_neural_rerank::CandidateFacts` 一一对应；放在协议层是为了让
/// Scheduler → AiRequest → Worker 不依赖具体模型 crate。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NeuralCandidateFacts {
    /// 这条候选是否答满当前键入串（而非前缀/预测补全）。
    pub answers_key: bool,
    /// 是否可信的词典整键命中；为真时 4M 必须让位给引擎顺序。
    pub trusted_dictionary_hit: bool,
}

/// 精排应用模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefinementMode {
    /// 仅重排（不替换 Slot 0；Slot 0 解锁走 G7/G9）
    RefinementOnly,
}

/// NeuralPolicy（§6.3）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeuralPolicy {
    pub mode: NeuralMode,
    /// 默认 16
    pub max_candidates: u32,
    /// 默认 5000µs——超时 = 失去本次 refinement 价值，非性能保证
    pub max_latency_us: u32,
    pub apply_mode: RefinementMode,
}

impl Default for NeuralPolicy {
    fn default() -> Self {
        Self {
            mode: NeuralMode::Disabled,
            max_candidates: 16,
            max_latency_us: 5000,
            apply_mode: RefinementMode::RefinementOnly,
        }
    }
}

/// NeuralTokenContract（§8，IG-08）—— EmbeddingKey 协议声明
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeuralTokenContract {
    pub supports_lexical_id: bool,
    pub supports_surface_hash: bool,
    pub supports_token_sequence_hash: bool,
    pub model_epoch_sensitive: bool,
    pub max_subword: u8,
    pub max_bytes: u8,
    pub cheap_lookup_only_lexical: bool,
}

impl NeuralTokenContract {
    pub fn default_contract() -> Self {
        Self {
            supports_lexical_id: true,
            supports_surface_hash: true,
            supports_token_sequence_hash: true,
            model_epoch_sensitive: true,
            max_subword: 4,
            max_bytes: 14,
            cheap_lookup_only_lexical: true,
        }
    }

    pub fn pool_bounds_ok(&self) -> bool {
        self.max_subword <= 4 && self.max_bytes <= 14
    }

    pub fn declares_any(&self) -> bool {
        self.supports_lexical_id || self.supports_surface_hash || self.supports_token_sequence_hash
    }
}

/// Neural Performance Profile（§3 N5）—— device × model × backend 周期实测
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeuralPerformanceProfile {
    pub device: String,
    pub model: String,
    pub backend: String,
    pub p50_us: u32,
    pub p95_us: u32,
    pub p99_us: u32,
    pub measured_at: u64,
}

impl NeuralPerformanceProfile {
    pub fn within_budget(&self, max_latency_us: u32) -> bool {
        self.p95_us <= max_latency_us
    }
}

/// 神经重排输入候选（排名视图；纯值，无 foundation 依赖）
#[derive(Debug, Clone, PartialEq)]
pub struct RerankCandidate {
    pub handle: CandidateHandle,
    pub text: String,
    pub score: f32,
}

/// Neural Provider 边界契约（IG-03）：Opportunistic Speculative Rerank（N1/N2）
///
/// L2 → P 的依赖倒置边界：`ranking` 消费本 trait，`neural` 实现它。
/// ranking 不直接接触 ONNX / Candle / tokio。
///
/// - N1：Neural = Opportunistic Speculative Rerank——不拥有首屏承诺，禁 Critical Path 硬依赖；
/// - N2：`policy.max_latency_us` = 超时失去 refinement 价值；`apply_mode = RefinementOnly`
///   （只重排，不写 StableSlot / 状态）；
/// - N6：结果须经 ResultStamp + revision + deadline 准入（由调度侧施加）。
pub trait NeuralReranker {
    /// 对候选池做神经重排（RefinementOnly；返回重排后的前 K）。
    ///
    /// `query` 是当前组合，供查询编码器使用。`Disabled` 必须原样返回，不打分。
    /// 请求代次与模型代次不一致时返回空：这次精化失效，不把旧向量写进增强帧。
    fn rerank(
        &self,
        query: &str,
        candidates: &[RerankCandidate],
        policy: &NeuralPolicy,
        epoch: ModelEpoch,
    ) -> Vec<RerankCandidate>;

    /// 神经打分（经 EmbeddingKey 协议，E1/E3；不支持态 → None）
    fn score(&self, key: &EmbeddingKey) -> Option<f32>;

    /// 声明的 NeuralTokenContract（E3：新打分器必须声明其 EmbeddingKey 协议）
    fn token_contract(&self) -> &NeuralTokenContract;

    /// 性能画像（N5：device×model×backend 周期实测，非静态表）
    fn performance_profile(&self) -> &NeuralPerformanceProfile;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neural_policy_defaults_match_section_6_3() {
        let n = NeuralPolicy::default();
        assert_eq!(n.mode, NeuralMode::Disabled);
        assert_eq!(n.max_candidates, 16);
        assert_eq!(n.max_latency_us, 5000);
        assert_eq!(n.apply_mode, RefinementMode::RefinementOnly);
    }

    #[test]
    fn model_kind_parses_all_shipped_assets() {
        assert_eq!(
            NeuralModelKind::parse("tiny-rerank-v1"),
            None,
            "tiny-rerank-v1 removed"
        );
        assert_eq!(
            NeuralModelKind::parse("auri-rerank-4m"),
            Some(NeuralModelKind::AuriRerank4M)
        );
        assert_eq!(
            NeuralModelKind::parse("auri-rerank-25m"),
            None,
            "25M removed; async is cloud-only"
        );
        assert_eq!(
            NeuralModelKind::parse("pinyin-ime-reranker-4m"),
            Some(NeuralModelKind::AuriRerank4M),
            "legacy overlay alias"
        );
        assert_eq!(NeuralModelKind::parse("unknown"), None);
        assert_eq!(NeuralModelKind::AuriRerank4M.as_str(), "auri-rerank-4m");
        assert_eq!(NeuralModelKind::default(), NeuralModelKind::AuriRerank4M);
    }

    #[test]
    fn rerank_candidate_is_plain_value() {
        let c = RerankCandidate {
            handle: CandidateHandle::LexicalId(1),
            text: "上海".into(),
            score: 0.5,
        };
        assert_eq!(c.handle, CandidateHandle::LexicalId(1));
        assert_eq!(c.text, "上海");
    }
}
