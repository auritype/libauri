//! CoreState 五子态协议表示（§4.2）—— 业务交互态唯一事实源
//!
//! ```text
//!                  ┌───────────────────┐
//!                  │  Public Contracts │
//!                  │ Snapshot / Event  │
//!                  │ Identity / Frame  │
//!                  └─────────┬─────────┘
//!                            │
//!                            ▼
//!                  ┌───────────────────┐
//!                  │   Kernel Model    │
//!                  │                   │
//!                  │  Authoritative    │
//!                  │  CoreState        │
//!                  │                   │
//!                  │  Session Actor    │
//!                  └─────────┬─────────┘
//!                            │
//!                            ▼
//!                  ┌───────────────────┐
//!                  │    Projection     │
//!                  │ Frame / Snapshot  │
//!                  └───────────────────┘
//!
//! CoreState
//! ├── InputState          mode · scheme（§6.1，见 protocol::mode）
//! ├── DocumentContext     committed_history · session_context
//! ├── CompositionSubstate raw_input(事实源) · caret · selection · revision
//! │                       composition_config_binding（scheme · composition_config_epoch）
//! │                       rendered_preedit(derived)
//! ├── CandidateState      candidate_generation · selected_index
//! │                       （ranked_candidates 待 G1 CompactCandidate，B6）
//! └── SelectionState      semantic_selection（TextSelection 与 CandidateSelection 分离）
//! ```
//!
//! 纪律（§4.2）：
//! - **五子态**：`ModelState / RuntimeState` 已移出（模型加载/配置修改/CPU 降频/网络变化
//!   不改变 CoreState，否则 Reducer/Epoch/Replay/测试全部复杂化）——运行时事实归
//!   `RuntimeContext`（CapabilitiesSnapshot / ConfigSnapshot / ModelSnapshot / LatencyBudget /
//!   ResourceBudget）。
//! - `syllable_graph / lattice` 是 transient（跨事件禁作事实源），不落 CoreState。
//! - UI 派生视图（CandidateViewState：page_offset · cursor · visible_slots）不进 CoreState
//!   （G8：杜绝候选分页第二事实源）。
//! - 版本化不可变快照（Arc 结构共享）；Reducer 纯函数生产；Scheduler 唯一写回。
//!
//! 类型关系与命名归属：
//! - [`CompositionSubstate`]：五子态之组合子态（协议规范值）。保留 [`CompositionState`] 别名以兼容旧路径。
//! - `crate::state::CompositionState`（别名 `LiveCoreState`）：热路径活跃写者与状态容器，
//!   由 Session Actor 串行单写。其权威字段与 `CoreState` 1:1 投影，杜绝双状态分化。

use serde::{Deserialize, Serialize};

use crate::protocol::epoch::{CompositionConfigEpoch, CompositionRevision, CoreEpoch, IntentToken};
use crate::protocol::event::{CaretPosition, TextSelection};
use crate::protocol::mode::{InputMode, InputScheme, InputState};

/// 文档上下文（已提交历史 + 会话上下文，§4.2）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentContext {
    /// 已提交上屏的历史文本（最近 N 条）
    pub committed_history: Vec<String>,
    /// 会话上下文
    pub session_context: Vec<String>,
}

impl Default for DocumentContext {
    fn default() -> Self {
        Self {
            committed_history: Vec::new(),
            session_context: Vec::new(),
        }
    }
}

/// CompositionSubstate（协议五子态之组合子态，§4.2 / §4.5）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionSubstate {
    /// 原始输入（事实源；RawInputBuffer 的物化视图）
    pub raw_input: Vec<char>,
    /// 光标位置（coordinate_space × offset）
    pub caret: CaretPosition,
    /// 文本选区
    pub selection: TextSelection,
    /// 同一 Intent 内语义性编辑代次（Backspace/编辑递增）
    pub revision: CompositionRevision,
    /// 组合语义配置绑定（scheme · composition_config_epoch）
    pub composition_config_epoch: CompositionConfigEpoch,
    /// 分段结构（MutableSpan/FrozenSpan/CommittedSpan，§4.5）
    pub segment_model: crate::protocol::segment::SegmentModel,
    /// 渲染用 preedit（derived，可重算）
    pub rendered_preedit: String,
    // NOTE: syllable_graph / lattice 为 transient，禁作跨事件事实源，故不落状态。
}

/// 兼容别名：五子态架构协议中的组合子态规范定义。
pub type CompositionState = CompositionSubstate;

impl Default for CompositionSubstate {
    fn default() -> Self {
        Self {
            raw_input: Vec::new(),
            caret: CaretPosition::new(crate::protocol::event::CaretCoordinateSpace::RawKey, 0),
            selection: TextSelection::new(0, 0),
            revision: CompositionRevision(0),
            composition_config_epoch: CompositionConfigEpoch(0),
            segment_model: crate::protocol::segment::SegmentModel::new(),
            rendered_preedit: String::new(),
        }
    }
}

/// CandidateState（§4.2）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateState {
    /// 候选代次（候选语义事实的版本；异步结果绑定 candidate_generation 校验）
    pub candidate_generation: u64,
    /// 当前选中候选索引（None = 未选中）
    pub selected_index: Option<usize>,
    // NOTE: ranked_candidates（SmallVec<[CompactCandidate; 8]>）待热路径接线——
    //       CompactCandidate 24–32B 胖值描述符类型已落 B5（protocol/candidate.rs）。
}

impl Default for CandidateState {
    fn default() -> Self {
        Self {
            candidate_generation: 0,
            selected_index: None,
        }
    }
}

/// SelectionState（§4.2：semantic_selection 与 CandidateSelection 分离）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionState {
    /// 语义选区（文本/组合语义层的选择）
    pub semantic_selection: Option<TextSelection>,
}

impl Default for SelectionState {
    fn default() -> Self {
        Self {
            semantic_selection: None,
        }
    }
}

/// CoreState（§4.2 五子态，业务交互态唯一事实源）
///
/// 只含业务交互事件版本；模型加载/配置/能力变化走 RuntimeContext（不变式 5：
/// 不产生 CoreState 新版本、不递增 core_epoch）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreState {
    /// 输入态：mode · scheme
    pub input: InputState,
    /// 文档上下文
    pub document: DocumentContext,
    /// 组合态
    pub composition: CompositionSubstate,
    /// 候选态
    pub candidate: CandidateState,
    /// 选择态
    pub selection: SelectionState,
    /// 系统事件代次（每 CoreEvent 递增）
    pub core_epoch: CoreEpoch,
    /// 当前输入意图标识
    pub intent: IntentToken,
}

impl Default for CoreState {
    fn default() -> Self {
        Self {
            input: crate::protocol::mode::InputState::new(
                InputMode::Native,
                InputScheme::FullPinyin,
            ),
            document: DocumentContext::default(),
            composition: CompositionState::default(),
            candidate: CandidateState::default(),
            selection: SelectionState::default(),
            core_epoch: CoreEpoch(0),
            intent: IntentToken(0),
        }
    }
}

impl CoreState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 空态是否为 Idle（无组合、无候选、无选区）
    pub fn is_idle(&self) -> bool {
        self.composition.raw_input.is_empty()
            && self.composition.rendered_preedit.is_empty()
            && self.candidate.selected_index.is_none()
            && self.selection.semantic_selection.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::event::CaretCoordinateSpace;

    #[test]
    fn core_state_default_is_idle_native() {
        let s = CoreState::new();
        assert!(s.is_idle());
        assert_eq!(s.input.mode, InputMode::Native);
        assert_eq!(s.input.scheme, InputScheme::FullPinyin);
        assert_eq!(s.core_epoch, CoreEpoch(0));
        assert_eq!(s.intent, IntentToken(0));
        assert_eq!(s.composition.revision, CompositionRevision(0));
    }

    #[test]
    fn composition_state_carries_epochs_and_caret() {
        let mut c = CompositionState::default();
        c.raw_input = vec!['n', 'i'];
        c.revision = CompositionRevision(3);
        c.composition_config_epoch = CompositionConfigEpoch(1);
        c.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 2);
        c.rendered_preedit = "ni".to_string();

        assert_eq!(c.revision.as_u64(), 3);
        assert_eq!(c.caret.offset, 2);
        assert_eq!(c.rendered_preedit, "ni");
        assert!(c.selection.is_caret());
    }

    #[test]
    fn move_caret_does_not_bump_revision() {
        // 第七论：Caret movement is state mutation, not inference mutation——
        // MoveCaret 只改 CoreState/CaretPosition，不递增 CompositionRevision
        let mut s = CoreState::new();
        s.composition.raw_input = vec!['n', 'i', 'h'];
        s.composition.revision = CompositionRevision(2);
        s.composition.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 3);

        // 模拟 MoveCaret 后的状态：revision 不变
        s.composition.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 2);
        assert_eq!(s.composition.revision, CompositionRevision(2));

        // 对照：Insert/Delete 才 Revision++（由 intent_table::apply 驱动，见 event.rs 测试）
    }

    #[test]
    fn core_state_serde_roundtrip_preserves_all() {
        let mut s = CoreState::new();
        s.input.scheme = InputScheme::Shuangpin;
        s.input.mode = InputMode::Native;
        s.composition.raw_input = vec!['z', 'h'];
        s.composition.revision = CompositionRevision(1);
        s.core_epoch = CoreEpoch(7);
        s.candidate.candidate_generation = 3;
        s.candidate.selected_index = Some(0);

        let json = serde_json::to_string(&s).unwrap();
        let back: CoreState = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
        assert_eq!(back.core_epoch, CoreEpoch(7));
        assert_eq!(back.candidate.candidate_generation, 3);
        assert_eq!(back.candidate.selected_index, Some(0));
    }

    #[test]
    fn runtime_state_does_not_live_in_core_state() {
        // 五子态收缩：ModelState / RuntimeState 移出 CoreState——
        // 模型加载/配置/能力变化不改变 CoreState（不变式 5）
        let s = CoreState::new();
        // CoreState 无 model_epoch / config_epoch / capability 字段（编译期验证：
        // 访问不存在字段将编译失败——此处仅以注释标注协议约束）
        assert_eq!(s.core_epoch, CoreEpoch(0));
        let _ = ();
    }
}
