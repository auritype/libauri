//! Memory Layer 协议（§6.4，P2）—— MemoryEntry / MemorySource / effective_score / Speculative Evidence
//!
//! **2026-11-01 归档注记**：`auri-memory` 与 `MemoryService` 已删除；本模块只保留纯值类型
//! （配置/历史兼容）。运行时不再产生 Memory 写入、存储或淘汰。
//!
//! - **定位**：Memory ≠ Cache（§6.4）——Memory 是自适应评分模型（Session/Short-Term/UserPreference），
//!   User Lexicon 是持久学习史（Lexical Substrate）；Memory 模块只负责自适应评分视图，不持有持久事实。
//! - **证据分级（第五论拆分 + 第三轮证据链）**：`ExplicitUserSelection > LocalFrequency > SessionContext`
//!   （Observed Memory 内部）；`CloudSuggestion` **不在** `MemoryEntry.source` 中——降级为
//!   `SpeculativeEvidence`（intent-scoped / TTL / 低权重，仅弱上下文），只有用户真实选择/提交后才
//!   promotion 进 Observed Memory（L2 准入，§6.5）。
//! - **淘汰依据 = `effective_score`，不是裸 LRU**（§6.4）：LRU 与分数是两个正交维度，LRU 仅作辅助。
//!   冻结公式：
//!   ```text
//!   effective_score = base_weight + short_term_boost + session_boost + recency_boost
//!   ```
//! - **有界**：Memory Index 内存索引 ≤ 2000 条（§6.4「内存 ~2000」/ 第十八论 N4「≤2000 条」），
//!   预算触顶由运行时淘汰（P2 工程），本模块只提供预算契约。
//! - **N4 Dense Vector（第十八论 N4，E3-A 协议类型）**：32–64 维 INT8 低秩语义记忆纯值类型
//!   （`DenseVector` / `DenseVectorEntry` / `cosine_i8`）——**仅 Memory Score 平滑增量，非候选来源**
//!   （§6.4/N4 铁律）；Deferred 构建与运行时淘汰由 E3-E 运行时执行；证据链不变（CloudSuggestion
//!   仍走 `SpeculativeEvidence`，不写 Dense Memory）。
//!
//! 设计约束：全部为**纯值类型**（无 IO / 无异步 / 无锁 / 无全局状态），protocol-preserving——
//! 本模块只把 §6.4 已冻结设计落成类型 + 单测，**不改变任何既有行为**；若后续要修改淘汰算法 /
//! 证据分级权重 / 记分公式（行为语义变更），必须先走 RFC Amendment，不得直接改本模块语义。
//!
//! `MemoryService` 已随 `auri-memory` 删除；本模块仅保留纯值类型。

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::IntentToken;

/// 记忆证据来源（Observed Memory 内部证据分级；§6.4）
///
/// - `CloudSuggestion` 已移出本枚举——降级为 [`SpeculativeEvidence`]（不写 `MemoryEntry.source`），
///   否则「Cloud AI 猜错一次」会污染用户行为模型。
/// - 证据分级：`ExplicitUserSelection > LocalFrequency > SessionContext`（可信度依次递减）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MemorySource {
    /// 用户显式选择 / 显式提交（§6.5 L2 唯一可写来源；置信度 1.0）
    ExplicitUserSelection,
    /// 本地高频观察（用户本地使用统计）
    LocalFrequency,
    /// 本会话语境推断（SessionContext）
    SessionContext,
}

impl MemorySource {
    /// 证据可信度等级（§6.4 分级：ExplicitUserSelection > LocalFrequency > SessionContext）。
    /// 用于证据分级裁决（同词多来源时取最高可信来源）。
    pub fn trust_level(&self) -> u8 {
        match self {
            MemorySource::ExplicitUserSelection => 3,
            MemorySource::LocalFrequency => 2,
            MemorySource::SessionContext => 1,
        }
    }

    /// 本来源是否严格更可信于 `other`（`trust_level` 严格大于）。
    pub fn dominates(&self, other: &MemorySource) -> bool {
        self.trust_level() > other.trust_level()
    }
}

/// 记忆条目（§6.4 `MemoryEntry`，纯值类型）
///
/// - `word_id`：词素 ID（与 `CandidateHandle` 的 LexicalId/EphemeralId 符号空间对齐，非裸字符串）。
/// - `score`：长期基准分（`effective_score` 的 `base_weight` 来源）。
/// - `last_seen`：最近观察时刻（**单调时钟 ms**；禁止墙钟回跳语义，调用方负责时钟域）。
/// - `source`：Observed-only 证据来源；`confidence` ∈ [0,1]（用户显式选择 1.0 vs 云端建议 0.62 上界）。
/// - 淘汰依据 = `effective_score`（非裸 LRU）；`frequency` / `last_seen` 仅作辅助维度。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub word_id: u32,
    /// 长期基准分（base_weight 来源）
    pub score: f32,
    pub frequency: u32,
    /// 最近观察时刻（单调时钟 ms）
    pub last_seen: u64,
    pub context_signature: u64,
    /// Observed-only 证据来源（CloudSuggestion 不写本字段）
    pub source: MemorySource,
    /// 证据置信度 ∈ [0,1]
    pub confidence: f32,
    pub observed_count: u32,
}

impl MemoryEntry {
    /// 构造（`confidence` 钳制到 [0,1]；`score` 按调用方语义可为任意有符号 f32）
    pub fn new(
        word_id: u32,
        score: f32,
        frequency: u32,
        last_seen: u64,
        context_signature: u64,
        source: MemorySource,
        confidence: f32,
        observed_count: u32,
    ) -> Self {
        Self {
            word_id,
            score,
            frequency,
            last_seen,
            context_signature,
            source,
            confidence: confidence.clamp(0.0, 1.0),
            observed_count,
        }
    }

    /// 以本条目为基（`base_weight = self.score`）叠加运行时 boost，构成 `effective_score`（§6.4 冻结公式）。
    ///
    /// - `short_term_boost` / `session_boost` / `recency_boost` 由**运行时**（P2 工程）计算——
    ///   本模块只提供冻结公式的纯聚合，不承载行为语义。
    pub fn effective_score_with(
        &self,
        short_term_boost: f32,
        session_boost: f32,
        recency_boost: f32,
    ) -> EffectiveScore {
        EffectiveScore::new(self.score, short_term_boost, session_boost, recency_boost)
    }
}

/// `effective_score` 分解（§6.4 冻结公式；淘汰依据，非裸 LRU）
///
/// ```text
/// total() = base_weight + short_term_boost + session_boost + recency_boost
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EffectiveScore {
    pub base_weight: f32,
    /// 近期高频 boost
    pub short_term_boost: f32,
    /// 本会话语境 boost
    pub session_boost: f32,
    /// 时间衰减 boost（`recency`，随 `last_seen` 衰减）
    pub recency_boost: f32,
}

impl EffectiveScore {
    pub const fn new(
        base_weight: f32,
        short_term_boost: f32,
        session_boost: f32,
        recency_boost: f32,
    ) -> Self {
        Self {
            base_weight,
            short_term_boost,
            session_boost,
            recency_boost,
        }
    }

    /// 冻结公式总和（§6.4）
    pub fn total(&self) -> f32 {
        self.base_weight + self.short_term_boost + self.session_boost + self.recency_boost
    }

    /// 总和下界钳制到 ≥ 0（淘汰排序安全：负分不参与正向竞争）
    pub fn nonneg_total(&self) -> f32 {
        self.total().max(0.0)
    }
}

/// Speculative Evidence（第五论拆分；`CloudSuggestion` 降级形态，§6.4/§6.5）
///
/// - 模型推断产生的弱上下文：intent-scoped（绑定 `IntentToken`）+ TTL + 低权重，**仅弱上下文**，
///   不修改 `CompositionState`（L1 准入，§6.5）。
/// - 只有用户真实选择/提交（`ExplicitUserSelection / ExplicitCommit`，L2 准入）后才 promotion 进
///   Observed Memory（写 `MemoryEntry.source = ExplicitUserSelection`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeculativeEvidence {
    pub word_id: u32,
    /// 所属输入意图（`None` = 无意图约束 / 已撤销）
    pub intent_token: Option<IntentToken>,
    /// 产生时刻（单调时钟 ms）
    pub created_ms: u64,
    /// 存活窗口（ms）；到期即弃（`is_expired`）
    pub ttl_ms: u64,
    /// 置信度 ∈ [0,1]
    pub confidence: f32,
}

impl SpeculativeEvidence {
    pub fn new(
        word_id: u32,
        intent_token: Option<IntentToken>,
        created_ms: u64,
        ttl_ms: u64,
        confidence: f32,
    ) -> Self {
        Self {
            word_id,
            intent_token,
            created_ms,
            ttl_ms,
            confidence: confidence.clamp(0.0, 1.0),
        }
    }

    /// TTL 到期判定（单调时钟语义；`now_ms` 回跳按饱和安全处理，不误判为过期）
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.created_ms) >= self.ttl_ms
    }
}

/// 记忆索引预算（§6.4「内存 ~2000」/ 第十八论 N4「≤2000 条，~128KB 级有界」）
///
/// 预算触顶时的淘汰（effective_score）由**运行时**（P2 工程）执行——本类型只提供有界契约，
/// 不承载淘汰行为语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryIndexBudget {
    /// 内存索引条目上限（默认 2000）
    pub max_entries: u32,
}

impl Default for MemoryIndexBudget {
    fn default() -> Self {
        Self { max_entries: 2000 }
    }
}

impl MemoryIndexBudget {
    pub const fn new(max_entries: u32) -> Self {
        Self { max_entries }
    }

    /// 是否已触顶（超过预算即需运行时淘汰）
    pub fn over_budget(&self, entries: u32) -> bool {
        entries > self.max_entries
    }
}

// ── N4 Dense Vector Memory（第十八论 N4，E3-A：协议纯值类型）──────────────────────────────

/// N4 密集向量维度下界（32 维 INT8，§6.4 / 第十八论 N4）
pub const DENSE_VECTOR_DIM_MIN: u8 = 32;
/// N4 密集向量维度上界（64 维 INT8）
pub const DENSE_VECTOR_DIM_MAX: u8 = 64;
/// 内联容量（`SmallVec<[i8;64]>`：`dim ≤ 64` 恒内联零堆分配，§4.3-13 Hot Path Allocation）
pub const DENSE_VECTOR_INLINE_CAP: usize = 64;
/// N4 有界契约：密集向量记忆条目上限（§6.4「≤2000 条 / ~128KB 级」）
pub const DENSE_MEMORY_BUDGET: usize = 2000;

/// N4 密集向量（32–64 维 INT8 低秩语义表示，第十八论 N4）
///
/// - **仅 Memory Score 平滑增量，非候选来源**（§6.4/N4 铁律）——本类型不携带任何候选
///   物化/排序语义，消费方只许拿余弦相似度做 boost。
/// - **Deferred 构建**：由 Observed Memory（L2 观察）后台闲时编码；本类型是纯值，无 IO。
/// - **证据链不变**：向量只从 Observed Memory（`ExplicitUserSelection` / `LocalFrequency`）
///   构建；`CloudSuggestion` 仍走 `SpeculativeEvidence`，不入 Dense Memory。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DenseVector {
    /// 维度（32–64；构造期校验，构造成功后恒有效）
    dim: u8,
    /// INT8 分量（`SmallVec<[i8;64]>`：≤64 维恒内联，零堆分配）
    data: SmallVec<[i8; 64]>,
}

impl DenseVector {
    /// 构造（`dim` ∈ [32,64] 且 `data.len() == dim`；否则 None）
    pub fn new(dim: u8, data: &[i8]) -> Option<Self> {
        if dim < DENSE_VECTOR_DIM_MIN || dim > DENSE_VECTOR_DIM_MAX || data.len() != dim as usize {
            return None;
        }
        let mut v = SmallVec::<[i8; 64]>::new();
        v.extend_from_slice(data);
        Some(Self { dim, data: v })
    }

    /// 从分量切片构造（dim = 切片长度；长度须 ∈ [32,64]）
    pub fn from_slice(data: &[i8]) -> Option<Self> {
        if data.len() < DENSE_VECTOR_DIM_MIN as usize || data.len() > DENSE_VECTOR_DIM_MAX as usize
        {
            return None;
        }
        let mut v = SmallVec::<[i8; 64]>::new();
        v.extend_from_slice(data);
        Some(Self {
            dim: data.len() as u8,
            data: v,
        })
    }

    /// 维度
    pub fn dim(&self) -> u8 {
        self.dim
    }

    /// INT8 分量
    pub fn data(&self) -> &[i8] {
        &self.data
    }

    /// 零向量判定（平方模为 0 → 余弦相似度无定义）
    pub fn is_zero(&self) -> bool {
        self.data.iter().all(|&x| x == 0)
    }

    /// 与 `other` 的 INT8 余弦相似度（等维；零向量 / 维度不匹配 → None）
    ///
    /// 数值纪律（G11.3 同源）：i8×i8 → **i64 宽位累加**（64 × 127² = 1,032,256 ≪ i64），
    /// 不经过 i8/i16 中间截断；SIMD 加速为运行时优化（E3-E），语义不变。
    pub fn cosine(&self, other: &DenseVector) -> Option<f32> {
        if self.dim != other.dim || self.is_zero() || other.is_zero() {
            return None;
        }
        cosine_i8(&self.data, &other.data)
    }
}

/// i8 分量余弦相似度（纯函数；i64 宽位累加，G11.3 同源纪律）
///
/// - 等长前提由调用方保证（本函数按公共前段长度计算，防越界）；
/// - 任一向量平方模为 0 → None（相似度无定义）。
pub fn cosine_i8(a: &[i8], b: &[i8]) -> Option<f32> {
    let n = a.len().min(b.len());
    if n == 0 {
        return None;
    }
    let mut dot: i64 = 0;
    let mut na: i64 = 0;
    let mut nb: i64 = 0;
    for i in 0..n {
        let x = a[i] as i64;
        let y = b[i] as i64;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0 || nb == 0 {
        return None;
    }
    Some(dot as f32 / ((na as f64).sqrt() * (nb as f64).sqrt()) as f32)
}

/// N4 密集向量记忆条目（Deferred 构建；纯值类型）
///
/// - `source`：仅 `ExplicitUserSelection` / `LocalFrequency`（Observed Memory 证据链不变）；
/// - `observed_ms`：向量构建时刻（单调时钟 ms，Deferred 构建语义）；
/// - 淘汰依据与 Memory Index 一致 = `effective_score`（非裸 LRU），运行时执行。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DenseVectorEntry {
    pub word_id: u32,
    pub vector: DenseVector,
    /// 构建时刻（单调时钟 ms）
    pub observed_ms: u64,
    /// Observed-only 证据来源（CloudSuggestion 不写本字段）
    pub source: MemorySource,
    /// 证据置信度 ∈ [0,1]
    pub confidence: f32,
}

impl DenseVectorEntry {
    pub fn new(
        word_id: u32,
        vector: DenseVector,
        observed_ms: u64,
        source: MemorySource,
        confidence: f32,
    ) -> Self {
        Self {
            word_id,
            vector,
            observed_ms,
            source,
            confidence: confidence.clamp(0.0, 1.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(source: MemorySource) -> MemoryEntry {
        MemoryEntry::new(42, 100.0, 5, 1_000, 0xDEAD, source, 1.0, 3)
    }

    #[test]
    fn memory_source_trust_hierarchy() {
        // §6.4 证据分级：ExplicitUserSelection > LocalFrequency > SessionContext
        let explicit = MemorySource::ExplicitUserSelection;
        let local = MemorySource::LocalFrequency;
        let session = MemorySource::SessionContext;
        assert!(explicit.dominates(&local));
        assert!(explicit.dominates(&session));
        assert!(local.dominates(&session));
        assert!(!local.dominates(&explicit));
        assert!(!session.dominates(&local));
        assert!(!explicit.dominates(&explicit), "同级不支配");
        assert_eq!(explicit.trust_level(), 3);
        assert_eq!(local.trust_level(), 2);
        assert_eq!(session.trust_level(), 1);
    }

    #[test]
    fn memory_entry_effective_score_uses_score_as_base() {
        let e = mk_entry(MemorySource::ExplicitUserSelection);
        let es = e.effective_score_with(10.0, 20.0, 5.0);
        assert_eq!(es.base_weight, 100.0, "base_weight = self.score");
        assert_eq!(es.total(), 135.0, "冻结公式：100 + 10 + 20 + 5");
        assert_eq!(es.nonneg_total(), 135.0);
    }

    #[test]
    fn effective_score_matches_frozen_formula() {
        let es = EffectiveScore::new(0.0, 0.0, 0.0, 0.0);
        assert_eq!(es.total(), 0.0);
        let es = EffectiveScore::new(1.0, 2.0, 3.0, 4.0);
        assert_eq!(es.total(), 10.0);
        // 非负钳制：负总分 → 0（淘汰排序安全）
        let es = EffectiveScore::new(-5.0, 1.0, 1.0, 1.0);
        assert_eq!(es.total(), -2.0);
        assert_eq!(es.nonneg_total(), 0.0);
    }

    #[test]
    fn memory_entry_confidence_clamped_and_serde_roundtrip() {
        let e = MemoryEntry::new(7, 50.0, 1, 500, 0, MemorySource::LocalFrequency, 1.7, 2);
        assert_eq!(e.confidence, 1.0, "confidence 钳制上界 [0,1]");
        let e2 = MemoryEntry::new(7, 50.0, 1, 500, 0, MemorySource::LocalFrequency, -0.5, 2);
        assert_eq!(e2.confidence, 0.0, "confidence 钳制下界 [0,1]");

        let json = serde_json::to_string(&e).unwrap();
        let back: MemoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e, "MemoryEntry serde roundtrip 全等");
    }

    #[test]
    fn speculative_evidence_ttl_expiry() {
        let ev = SpeculativeEvidence::new(9, Some(IntentToken(3)), 100, 50, 0.62);
        assert!(!ev.is_expired(149), "created 100 + ttl 50 = 150 未到期");
        assert!(ev.is_expired(150), "TTL 到期即弃");
        assert!(ev.is_expired(10_000), "远期必过期");
        // 时钟回跳（now < created）：saturating_sub → 0 < ttl → 不误判过期
        assert!(!ev.is_expired(50), "回跳不误判");
        assert_eq!(ev.confidence, 0.62, "置信度按原值保留（≤1）");
        // serde roundtrip
        let json = serde_json::to_string(&ev).unwrap();
        let back: SpeculativeEvidence = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn memory_index_budget_bounded() {
        let b = MemoryIndexBudget::default();
        assert_eq!(b.max_entries, 2000, "§6.4/N4 默认内存索引上限 2000");
        assert!(!b.over_budget(2000));
        assert!(b.over_budget(2001));
        let tight = MemoryIndexBudget::new(100);
        assert!(tight.over_budget(101));
        assert!(!tight.over_budget(100));
    }

    // ── N4 Dense Vector（E3-A 协议纯值类型）──

    fn dense(dim: u8, vals: &[i8]) -> DenseVector {
        DenseVector::new(dim, vals).unwrap()
    }

    #[test]
    fn dense_vector_dim_bounds_enforced() {
        let ok32 = DenseVector::from_slice(&[1i8; 32]);
        assert!(ok32.is_some() && ok32.as_ref().unwrap().dim() == 32);
        let ok64 = DenseVector::from_slice(&[1i8; 64]);
        assert!(ok64.is_some() && ok64.as_ref().unwrap().dim() == 64);
        assert!(
            DenseVector::from_slice(&[1i8; 31]).is_none(),
            "31 维 < 下界拒绝"
        );
        assert!(
            DenseVector::from_slice(&[1i8; 65]).is_none(),
            "65 维 > 上界拒绝"
        );
        assert!(
            DenseVector::new(32, &[1i8; 33]).is_none(),
            "长度 ≠ dim 拒绝"
        );
        assert!(DenseVector::new(33, &[1i8; 32]).is_none());
    }

    #[test]
    fn dense_cosine_geometry() {
        let a = dense(32, &[2i8; 32]);
        assert!((a.cosine(&a).unwrap() - 1.0).abs() < 1e-6, "同向量余弦 = 1");
        // 正交 → 0
        let mut e1 = vec![0i8; 32];
        e1[0] = 3;
        let mut e2 = vec![0i8; 32];
        e2[1] = 4;
        let o1 = DenseVector::from_slice(&e1).unwrap();
        let o2 = DenseVector::from_slice(&e2).unwrap();
        assert!(o1.cosine(&o2).unwrap().abs() < 1e-6, "正交 → 0");
        // 反向 → -1
        let mut pos = vec![0i8; 32];
        pos[0] = 5;
        let mut neg = vec![0i8; 32];
        neg[0] = -5;
        let dp = DenseVector::from_slice(&pos).unwrap();
        let dn = DenseVector::from_slice(&neg).unwrap();
        assert!((dn.cosine(&dp).unwrap() + 1.0).abs() < 1e-6, "反向 → -1");
        // 零向量 → None
        let zero = DenseVector::from_slice(&[0i8; 32]).unwrap();
        assert!(zero.cosine(&dp).is_none(), "零向量无定义");
        assert!(dp.cosine(&zero).is_none());
        // 维度不匹配 → None
        let d64 = dense(64, &[1i8; 64]);
        assert!(d64.cosine(&dp).is_none(), "等维才可比");
        assert!(dp.cosine(&d64).is_none());
    }

    #[test]
    fn dense_cosine_uses_wide_accumulation() {
        // i64 宽位累加：满饱和 INT8 向量不溢出/不截断（G11.3 同源纪律）
        let a = DenseVector::from_slice(&[127i8; 64]).unwrap();
        let b = DenseVector::from_slice(&[127i8; 64]).unwrap();
        assert!((a.cosine(&b).unwrap() - 1.0).abs() < 1e-6);
        // 混合符号（半向量 -128）仍得有限合理值
        let mut half = vec![127i8; 64];
        for x in half.iter_mut().take(32) {
            *x = -128;
        }
        let c = DenseVector::from_slice(&half).unwrap();
        let sim = a.cosine(&c).unwrap();
        assert!(sim < 1.0 && sim > -1.0, "混合符号余弦 ∈ (-1,1)：{sim}");
    }

    #[test]
    fn dense_vector_serde_roundtrip() {
        let v = dense(40, &vec![7i8; 40]);
        let json = serde_json::to_string(&v).unwrap();
        let back: DenseVector = serde_json::from_str(&json).unwrap();
        assert_eq!(back, v, "DenseVector serde roundtrip 全等");
    }

    #[test]
    fn dense_vector_entry_clamped_and_contract() {
        let v = dense(32, &[3i8; 32]);
        let e = DenseVectorEntry::new(
            11,
            v.clone(),
            9_000,
            MemorySource::ExplicitUserSelection,
            1.7,
        );
        assert_eq!(e.confidence, 1.0, "confidence 钳制 [0,1]");
        assert_eq!(e.source, MemorySource::ExplicitUserSelection);
        assert_eq!(e.observed_ms, 9_000);
        assert_eq!(e.vector, v);
        assert_eq!(DENSE_MEMORY_BUDGET, 2000, "N4 ≤2000 条有界契约");
        assert_eq!(DENSE_VECTOR_INLINE_CAP, 64);
        assert_eq!(DENSE_VECTOR_DIM_MIN, 32);
        assert_eq!(DENSE_VECTOR_DIM_MAX, 64);
    }
}
