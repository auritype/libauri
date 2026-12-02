//! 准入/提交戳协议（G10 / G15 / L3 / L4，§4.3-6 / §4.3-14 / §6.7 / §6.9）：
//! InputObservation · ObservedSymbol · DependencyMask · ApplicabilitySnapshot ·
//! ResultStamp · CommitAnchor · PredictionResult
//!
//! 关键语义：
//! - **Dependency-Scoped Applicability（G10）**：六元全等不是每种异步结果的必要条件；
//!   `ResultStamp { captured_fence, dependency_mask }`，`can_apply` 只校验 mask 标出的维度；
//!   六元严格全等保留为默认最严格安全模式（Slot 0 / L1 / L2 仍走 StrictFence）。
//! - **CommitAnchor（G15）**：Commit 事件原子捕获 `{ candidate_generation,
//!   composition_revision, selected_candidate, input_event_seq }`，此后到达的任何 AI 结果
//!   不得影响本次提交裁决——提交正确性只绑定 anchor，不依赖 UI 时序巧合。
//! - **PredictionResult（L4）**：`acceptance_mode = Phrase | Suffix` 决定 Tab / → 接受粒度；
//!   Ghost Text 是 Render-only 派生视图（不进 CoreState）。

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::protocol::candidate::{CandidateHandle, GeneratingPath};
use crate::protocol::epoch::{
    CompositionRevision, ContextEpoch, CoreEpoch, FocusGeneration, IntentToken, ModelEpoch,
};
use crate::protocol::fence::LifecycleFence;
use crate::protocol::pipeline::Lattice;
use crate::protocol::traversal::Q1616;

/// ObservedSymbol（§6.7 L3）—— 加权替代符号
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ObservedSymbol {
    pub symbol: char,
    pub confidence: f32,
}

impl ObservedSymbol {
    pub const fn new(symbol: char, confidence: f32) -> Self {
        Self { symbol, confidence }
    }
}

/// InputObservation（§6.7 L3）—— 加权符号观察（平台无关）
///
/// 例：按在 G 偏右 2mm → `{ g:0.72, h:0.18, f:0.07, t:0.03 }`（Top-B 仅 4 个替代）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputObservation {
    pub symbol: char,
    pub confidence: f32,
    /// Top-B 替代（≤4；连续概率折叠为边权，不放大自动机状态）
    pub alternatives: SmallVec<[ObservedSymbol; 4]>,
}

impl InputObservation {
    pub fn new(symbol: char, confidence: f32) -> Self {
        Self {
            symbol,
            confidence,
            alternatives: SmallVec::new(),
        }
    }

    /// 替代是否在预算内（Top-B = 4）
    pub fn alternatives_within_budget(&self) -> bool {
        self.alternatives.len() <= 4
    }
}

/// 依赖维度（G10 can_apply 只校验 mask 标出的维度）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dimension {
    CoreEpoch,
    IntentToken,
    CompositionRevision,
    CompositionConfigEpoch,
    ConfigEpoch,
    ModelEpoch,
    ContextEpoch,
    CandidateSetRevision,
    OutputConfigEpoch,
    /// ★ Amendment 002（2026-08-19，FocusGeneration 入掩码）：Focus 代次（G5）——
    ///   跨 Focus 的旧观察即使其余维度全等也必须拒绝（结果侧焦点栅栏）
    FocusGeneration,
}

/// DependencyMask（G10）—— 位掩码
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct DependencyMask(pub u16);

impl DependencyMask {
    pub const CORE_EPOCH: u16 = 1 << 0;
    pub const INTENT_TOKEN: u16 = 1 << 1;
    pub const COMPOSITION_REVISION: u16 = 1 << 2;
    pub const COMPOSITION_CONFIG_EPOCH: u16 = 1 << 3;
    pub const CONFIG_EPOCH: u16 = 1 << 4;
    pub const MODEL_EPOCH: u16 = 1 << 5;
    pub const CONTEXT_EPOCH: u16 = 1 << 6;
    pub const CANDIDATE_SET_REVISION: u16 = 1 << 7;
    pub const OUTPUT_CONFIG_EPOCH: u16 = 1 << 8;
    /// ★ Amendment 002：Focus 代次（G5；结果侧焦点栅栏）
    pub const FOCUS_GENERATION: u16 = 1 << 9;

    /// Local candidate rerank（G10）：{intent, revision, cc_epoch, model, candidate_set, focus}
    pub const fn local_candidate_rerank() -> Self {
        Self(
            Self::INTENT_TOKEN
                | Self::COMPOSITION_REVISION
                | Self::COMPOSITION_CONFIG_EPOCH
                | Self::MODEL_EPOCH
                | Self::CANDIDATE_SET_REVISION
                | Self::FOCUS_GENERATION,
        )
    }

    /// Context rerank（G10）：{intent, context_epoch, model, focus}
    pub const fn context_rerank() -> Self {
        Self(Self::INTENT_TOKEN | Self::CONTEXT_EPOCH | Self::MODEL_EPOCH | Self::FOCUS_GENERATION)
    }

    /// Ghost prediction（G10）：{intent, revision, context_epoch, model, focus}
    pub const fn ghost_prediction() -> Self {
        Self(
            Self::INTENT_TOKEN
                | Self::COMPOSITION_REVISION
                | Self::CONTEXT_EPOCH
                | Self::MODEL_EPOCH
                | Self::FOCUS_GENERATION,
        )
    }

    /// ROW3 pinyin-prefix completion side-car: {intent, revision, focus}.
    /// Omits candidate_set_revision so page/neural reorders do not discard results.
    pub const fn prefix_completion() -> Self {
        Self(Self::INTENT_TOKEN | Self::COMPOSITION_REVISION | Self::FOCUS_GENERATION)
    }

    /// UI-only output conversion（G10）：{output_config_epoch}
    pub const fn ui_output_conversion() -> Self {
        Self(Self::OUTPUT_CONFIG_EPOCH)
    }

    /// Synthetic 注入掩码（G10.1）：{intent, model, cc_epoch, focus} + 前缀一致性
    pub const fn synthetic_injection() -> Self {
        Self(
            Self::INTENT_TOKEN
                | Self::MODEL_EPOCH
                | Self::COMPOSITION_CONFIG_EPOCH
                | Self::FOCUS_GENERATION,
        )
    }

    /// 六元严格全等 + FocusGeneration（默认最严格安全模式：Slot 0 / L1 / L2 与一切状态变更）
    pub const fn strict_all() -> Self {
        Self(
            Self::CORE_EPOCH
                | Self::INTENT_TOKEN
                | Self::COMPOSITION_REVISION
                | Self::COMPOSITION_CONFIG_EPOCH
                | Self::CONFIG_EPOCH
                | Self::MODEL_EPOCH
                | Self::FOCUS_GENERATION,
        )
    }

    pub const fn contains(&self, dim: Dimension) -> bool {
        let bit = match dim {
            Dimension::CoreEpoch => Self::CORE_EPOCH,
            Dimension::IntentToken => Self::INTENT_TOKEN,
            Dimension::CompositionRevision => Self::COMPOSITION_REVISION,
            Dimension::CompositionConfigEpoch => Self::COMPOSITION_CONFIG_EPOCH,
            Dimension::ConfigEpoch => Self::CONFIG_EPOCH,
            Dimension::ModelEpoch => Self::MODEL_EPOCH,
            Dimension::ContextEpoch => Self::CONTEXT_EPOCH,
            Dimension::CandidateSetRevision => Self::CANDIDATE_SET_REVISION,
            Dimension::OutputConfigEpoch => Self::OUTPUT_CONFIG_EPOCH,
            Dimension::FocusGeneration => Self::FOCUS_GENERATION,
        };
        self.0 & bit != 0
    }
}

/// ApplicabilitySnapshot —— 当前状态的全部依赖维度（can_apply 的输入）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicabilitySnapshot {
    pub core_epoch: CoreEpoch,
    pub intent: IntentToken,
    pub revision: CompositionRevision,
    pub composition_config_epoch: u64,
    pub config_epoch: u64,
    pub model_epoch: ModelEpoch,
    pub context_epoch: ContextEpoch,
    pub candidate_set_revision: u64,
    pub output_config_epoch: u64,
    /// ★ Amendment 002：Focus 代次（G5；mask 含 FOCUS_GENERATION 时校验）
    #[serde(default)]
    pub focus_generation: FocusGeneration,
}

/// ResultStamp（G10）—— 异步结果准入戳
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultStamp {
    /// 捕获时的六元生命周期栅栏（Scheduler 统一观察点）
    pub captured_fence: LifecycleFence,
    /// 依赖掩码（can_apply 只校验 mask 标出的维度）
    pub dependency_mask: DependencyMask,
    /// 捕获时的上下文代次（mask 含 CONTEXT_EPOCH 时必填）
    pub context_epoch: Option<ContextEpoch>,
    /// 捕获时的候选集代次（mask 含 CANDIDATE_SET_REVISION 时必填）
    pub candidate_set_revision: Option<u64>,
    /// 捕获时的输出配置代次（mask 含 OUTPUT_CONFIG_EPOCH 时必填）
    pub output_config_epoch: Option<u64>,
    /// ★ Amendment 002：捕获时的 Focus 代次（mask 含 FOCUS_GENERATION 时必填）
    #[serde(default)]
    pub focus_generation: Option<FocusGeneration>,
}

impl ResultStamp {
    /// G10 can_apply：只校验 dependency_mask 标出的维度（六元全等不再是唯一判定）
    pub fn can_apply(&self, current: &ApplicabilitySnapshot) -> bool {
        let f = &self.captured_fence;
        if self.dependency_mask.contains(Dimension::CoreEpoch) && f.core_epoch != current.core_epoch
        {
            return false;
        }
        if self.dependency_mask.contains(Dimension::IntentToken) && f.intent_token != current.intent
        {
            return false;
        }
        if self
            .dependency_mask
            .contains(Dimension::CompositionRevision)
            && f.composition_revision != current.revision
        {
            return false;
        }
        if self
            .dependency_mask
            .contains(Dimension::CompositionConfigEpoch)
            && f.composition_config_epoch.0 != current.composition_config_epoch
        {
            return false;
        }
        if self.dependency_mask.contains(Dimension::ConfigEpoch)
            && f.config_epoch.0 != current.config_epoch
        {
            return false;
        }
        if self.dependency_mask.contains(Dimension::ModelEpoch)
            && f.model_epoch != current.model_epoch
        {
            return false;
        }
        if self.dependency_mask.contains(Dimension::ContextEpoch)
            && self.context_epoch != Some(current.context_epoch)
        {
            return false;
        }
        if self
            .dependency_mask
            .contains(Dimension::CandidateSetRevision)
            && self.candidate_set_revision != Some(current.candidate_set_revision)
        {
            return false;
        }
        if self.dependency_mask.contains(Dimension::OutputConfigEpoch)
            && self.output_config_epoch != Some(current.output_config_epoch)
        {
            return false;
        }
        // ★ Amendment 002：FocusGeneration（G5）——跨 Focus 旧观察即使其余维度全等也拒绝
        if self.dependency_mask.contains(Dimension::FocusGeneration)
            && self.focus_generation != Some(current.focus_generation)
        {
            return false;
        }
        true
    }
}

/// SyntheticAdmission（G10 集成：G10.1 前缀延伸 + G10.3 生成路径跨度 + G10.4 重锚代价绑定）
///
/// 组合准入：(1) 掩码校验（synthetic_injection = {intent, model, cc_epoch}）
///          (2) 前缀一致：root_input_sequence ⊆ 当前 raw_input（纯追加，G10.1）
///          (3) generating_path 在当前 Lattice 中仍为合法边路径（G10.3 span 对齐）
/// 代价绑定（G10.4）：候选不携带物理边权——注入路径代价严格绑定当前 Lattice 中与
/// generating_path 匹配的最低 Cost 有效路径的前向累积分。
pub struct SyntheticAdmission<'a> {
    /// synthetic_injection 掩码戳
    pub stamp: &'a ResultStamp,
    /// 生成时的 root input sequence（纯追加前缀）
    pub root_input: &'a [u8],
    /// 当前 raw input
    pub current_raw: &'a [u8],
    /// 生成路径（G10.3：音节序列 + span 边界）
    pub generating_path: &'a GeneratingPath,
}

impl<'a> SyntheticAdmission<'a> {
    pub fn new(
        stamp: &'a ResultStamp,
        root_input: &'a [u8],
        current_raw: &'a [u8],
        generating_path: &'a GeneratingPath,
    ) -> Self {
        Self {
            stamp,
            root_input,
            current_raw,
            generating_path,
        }
    }

    /// G10.1：root_input_sequence ⊆ 当前 raw_input（纯追加；Backspace/中间插入 → 仍按
    /// revision 失效丢弃）
    pub fn prefix_preserved(&self) -> bool {
        self.current_raw.starts_with(self.root_input)
    }

    /// 组合准入（掩码 + 前缀 + span 存在）
    pub fn passes(&self, current: &ApplicabilitySnapshot, lattice: &Lattice) -> bool {
        self.stamp.can_apply(current)
            && self.prefix_preserved()
            && lattice.edge_at_span(self.generating_path.span).is_some()
    }

    /// G10.4：绑定当前 Lattice 匹配 generating_path 的最低 Cost 有效路径前向分
    /// （多路径并存恒取 min-cost——edge_at_span 已由 Lattice::add_edge 代价合并保证）
    pub fn bound_path_cost(&self, lattice: &Lattice) -> Option<Q1616> {
        lattice
            .edge_at_span(self.generating_path.span)
            .map(|e| e.cost)
    }
}

/// CommitAnchor（G15）—— Commit 事件原子捕获
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitAnchor {
    /// 候选代次（捕获时刻）
    pub candidate_generation: u64,
    /// 组合语义编辑代次（捕获时刻）
    pub composition_revision: CompositionRevision,
    /// 被选中候选（语义身份）
    pub selected_candidate: CandidateHandle,
    /// 输入事件序号（捕获时刻）
    pub input_event_seq: u64,
}

impl CommitAnchor {
    pub const fn new(
        candidate_generation: u64,
        composition_revision: CompositionRevision,
        selected_candidate: CandidateHandle,
        input_event_seq: u64,
    ) -> Self {
        Self {
            candidate_generation,
            composition_revision,
            selected_candidate,
            input_event_seq,
        }
    }
}

/// 预测来源（§6.9）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PredictionSource {
    LocalModel,
    CloudModel,
}

/// 接受模式（§6.9）—— 决定 Tab / → 的接受粒度
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AcceptanceMode {
    /// Tab：接受整短语
    Phrase,
    /// →：接受后缀
    Suffix,
}

/// PredictionResult（§6.9 L4，Prediction Channel 一等公民）—— Ghost Text 输出
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictionResult {
    pub intent_token: IntentToken,
    pub source: PredictionSource,
    pub context_epoch: ContextEpoch,
    pub composition_revision: CompositionRevision,
    pub surface_text: String,
    pub confidence: f32,
    pub acceptance_mode: AcceptanceMode,
    /// 有效期（ns；过期即不再呈现）
    pub expiry_nanos: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::{CompositionConfigEpoch, ConfigEpoch, FocusGeneration};
    use crate::protocol::fence::LifecycleFence;

    fn fence() -> LifecycleFence {
        LifecycleFence::capture(
            CoreEpoch(10),
            IntentToken(3),
            CompositionRevision(2),
            CompositionConfigEpoch(1),
            ConfigEpoch(7),
            ModelEpoch(5),
        )
    }

    fn snapshot() -> ApplicabilitySnapshot {
        ApplicabilitySnapshot {
            core_epoch: CoreEpoch(10),
            intent: IntentToken(3),
            revision: CompositionRevision(2),
            composition_config_epoch: 1,
            config_epoch: 7,
            model_epoch: ModelEpoch(5),
            context_epoch: ContextEpoch(0),
            candidate_set_revision: 0,
            output_config_epoch: 0,
            focus_generation: FocusGeneration(0),
        }
    }

    #[test]
    fn local_rerank_ignores_core_epoch_change() {
        // 非内容事件（MoveCaret 等）仅 core_epoch++：local rerank 掩码不含 core_epoch →
        // 有效结果不被系统性误杀
        let stamp = ResultStamp {
            captured_fence: fence(),
            dependency_mask: DependencyMask::local_candidate_rerank(),
            context_epoch: None,
            candidate_set_revision: Some(0),
            output_config_epoch: None,
            focus_generation: Some(FocusGeneration(0)),
        };
        let mut cur = snapshot();
        cur.core_epoch = CoreEpoch(11); // MoveCaret 只递增 core_epoch
        assert!(stamp.can_apply(&cur)); // 掩码不含 core_epoch → 通过

        // 但 revision 变化（Insert/Delete）→ 掩码含 revision → 拒绝
        let mut cur2 = snapshot();
        cur2.revision = CompositionRevision(3);
        assert!(!stamp.can_apply(&cur2));
    }

    #[test]
    fn strict_all_requires_full_six_tuple_equality() {
        // ★ Amendment 002：strict_all 扩展 FocusGeneration（六元栅栏 + 焦点栅栏）
        let stamp = ResultStamp {
            captured_fence: fence(),
            dependency_mask: DependencyMask::strict_all(),
            context_epoch: None,
            candidate_set_revision: None,
            output_config_epoch: None,
            focus_generation: Some(FocusGeneration(0)),
        };
        assert!(stamp.can_apply(&snapshot()));
        let mut cur = snapshot();
        cur.core_epoch = CoreEpoch(11);
        assert!(!stamp.can_apply(&cur)); // 六元全等默认最严格
    }

    /// ★ Amendment 002：FocusGeneration 维度栅栏（G5 结果侧）——
    /// 跨 Focus 旧观察即使其余维度全等也必须拒绝。
    #[test]
    fn focus_generation_dimension_gate() {
        let stamp = ResultStamp {
            captured_fence: fence(),
            dependency_mask: DependencyMask::local_candidate_rerank(),
            context_epoch: None,
            candidate_set_revision: Some(0),
            output_config_epoch: None,
            focus_generation: Some(FocusGeneration(1)),
        };
        let mut cur = snapshot();
        cur.focus_generation = FocusGeneration(1);
        assert!(stamp.can_apply(&cur), "同代次通过");
        cur.focus_generation = FocusGeneration(2); // 跨 Focus（同 epoch/revision）
        assert!(
            !stamp.can_apply(&cur),
            "跨 Focus 旧观察拒绝（结果侧焦点栅栏）"
        );
    }

    #[test]
    fn ui_output_conversion_only_checks_output_config() {
        let stamp = ResultStamp {
            captured_fence: fence(),
            dependency_mask: DependencyMask::ui_output_conversion(),
            context_epoch: None,
            candidate_set_revision: None,
            output_config_epoch: Some(0),
            focus_generation: None, // ui_output_conversion 不含焦点维度（全局渲染策略）
        };
        // 状态全变也通过（仅 output_config_epoch 在掩码内）
        let mut cur = snapshot();
        cur.revision = CompositionRevision(99);
        cur.core_epoch = CoreEpoch(99);
        assert!(stamp.can_apply(&cur));
        cur.output_config_epoch = 1;
        assert!(!stamp.can_apply(&cur));
    }

    #[test]
    fn input_observation_top_b_budget() {
        let mut obs = InputObservation::new('g', 0.72);
        obs.alternatives.push(ObservedSymbol::new('h', 0.18));
        obs.alternatives.push(ObservedSymbol::new('f', 0.07));
        obs.alternatives.push(ObservedSymbol::new('t', 0.03));
        assert!(obs.alternatives_within_budget());
        assert_eq!(obs.alternatives.len(), 3);
    }

    #[test]
    fn commit_anchor_is_atomic_capture() {
        let anchor = CommitAnchor::new(
            3,
            CompositionRevision(2),
            CandidateHandle::LexicalId(42),
            17,
        );
        assert_eq!(anchor.candidate_generation, 3);
        assert_eq!(anchor.composition_revision, CompositionRevision(2));
        assert_eq!(anchor.selected_candidate, CandidateHandle::LexicalId(42));
        assert_eq!(anchor.input_event_seq, 17);
    }

    #[test]
    fn prediction_result_carries_acceptance_mode() {
        let p = PredictionResult {
            intent_token: IntentToken(3),
            source: PredictionSource::LocalModel,
            context_epoch: ContextEpoch(2),
            composition_revision: CompositionRevision(1),
            surface_text: "的".into(),
            confidence: 0.9,
            acceptance_mode: AcceptanceMode::Suffix,
            expiry_nanos: 1_000_000,
        };
        assert_eq!(p.acceptance_mode, AcceptanceMode::Suffix);
        assert_eq!(p.surface_text, "的");

        let json = serde_json::to_string(&p).unwrap();
        let back: PredictionResult = serde_json::from_str(&json).unwrap();
        assert_eq!(p, back);
    }

    #[test]
    fn g10_synthetic_admission_prefix_span_and_cost_binding() {
        use crate::protocol::pipeline::{CandidateRef, Lattice};
        use crate::protocol::query::SyllableAtom;
        use crate::protocol::segment::Span;

        // 合成戳：synthetic_injection 掩码（intent/model/cc_epoch + focus，Amendment 002）
        let stamp = ResultStamp {
            captured_fence: fence(),
            dependency_mask: DependencyMask::synthetic_injection(),
            context_epoch: None,
            candidate_set_revision: None,
            output_config_epoch: None,
            focus_generation: Some(FocusGeneration(0)),
        };

        // 生成路径：span [0,2)，root = "xi"
        let mut path = GeneratingPath {
            syllable_sequence: SmallVec::from_slice(&[SyllableAtom::SyllableId(1)]),
            span: Span::new(0, 2),
        };
        path.syllable_sequence = SmallVec::from_slice(&[SyllableAtom::SyllableId(1)]);

        let mut lattice = Lattice::new();
        lattice.add_edge(
            Span::new(0, 2),
            7,
            CandidateRef {
                arena_idx: 0,
                lexical_key: 1,
                handle: CandidateHandle::LexicalId(1),
            },
            Q1616(3),
        );

        // 纯追加 + 路径存在 → 准入通过
        let adm = SyntheticAdmission::new(&stamp, b"xi", b"xiang", &path);
        assert!(adm.prefix_preserved());
        assert!(adm.passes(&snapshot(), &lattice));
        // G10.4：不携带物理边权，绑定当前 Lattice min-cost 路径
        assert_eq!(adm.bound_path_cost(&lattice), Some(Q1616(3)));

        // 中间插入 / Backspace（非纯追加）→ 前缀失效 → 丢弃
        let adm2 = SyntheticAdmission::new(&stamp, b"xi", b"xnia", &path);
        assert!(!adm2.prefix_preserved());
        assert!(!adm2.passes(&snapshot(), &lattice));

        // 路径已被剪除 → 安全降级丢弃
        let path_gone = GeneratingPath {
            syllable_sequence: SmallVec::from_slice(&[SyllableAtom::SyllableId(2)]),
            span: Span::new(0, 3),
        };
        let adm3 = SyntheticAdmission::new(&stamp, b"xi", b"xiang", &path_gone);
        assert!(!adm3.passes(&snapshot(), &lattice));
    }
}
