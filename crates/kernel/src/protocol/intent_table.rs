//! Intent Transition Table（G6，第十三轮冻结）—— 事件对三时间轴的机械化变更表
//!
//! 异步任务生命周期据此可**机械验证**（§4.3 冻结表）。九个事件类别 ×
//! { IntentToken, CompositionRevision, CoreEpoch } 三个时间轴的转移全部收敛于
//! 本模块的常量表；任何一处实现偏离均可在单测矩阵中捕获。

use serde::{Deserialize, Serialize};

use crate::protocol::epoch::{CompositionRevision, CoreEpoch, IntentToken};

/// 事件类别（对三时间轴影响不同的事件类别）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventClass {
    /// Insert / Delete（含 Backspace）
    InsertOrDelete,
    /// MoveCaret / SelectRange
    MoveCaretOrSelect,
    /// CommitClause（部分提交）
    CommitClause,
    /// Commit（全量提交）
    Commit,
    /// Clear
    Clear,
    /// FocusChange
    FocusChange,
    /// ModeSwitch
    ModeSwitch,
    /// PurposeChange / ContextChange
    PurposeOrContextChange,
    /// ConfigReload（CompositionSemantic 时经迁移裁决；否则 same）
    ConfigReload,
}

/// IntentToken 效应
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntentEffect {
    /// 保持不变
    Same,
    /// 撤销（下一键新 Intent；Commit 为 terminal 归零）
    Revoke,
    /// 撤销并立即创建新 Intent（Clear 仍在 Composition 时）
    RevokeThenNew,
}

/// CompositionRevision 效应
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RevisionEffect {
    Same,
    Increment,
    /// terminal（归零）/ reset
    Reset,
}

/// CoreEpoch 效应
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EpochEffect {
    Same,
    Increment,
}

/// 单事件的三时间轴转移结果
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Transition {
    pub intent: IntentEffect,
    pub revision: RevisionEffect,
    pub core_epoch: EpochEffect,
    /// ConfigReload：冻结表第三列 `+1（ConfigEpoch 侧）` —— +1 落在 ConfigEpoch
    /// 而非 CoreEpoch（CompositionSemantic 时还需迁移裁决，见 §4.4）
    pub config_epoch_side: bool,
}

/// 机械转移表（§4.3 冻结表，9 行）
pub const TRANSITION_TABLE: [(EventClass, Transition); 9] = [
    (
        EventClass::InsertOrDelete,
        Transition {
            intent: IntentEffect::Same,
            revision: RevisionEffect::Increment,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::MoveCaretOrSelect,
        Transition {
            intent: IntentEffect::Same,
            revision: RevisionEffect::Same,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::CommitClause,
        Transition {
            intent: IntentEffect::Same,
            revision: RevisionEffect::Increment,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::Commit,
        Transition {
            intent: IntentEffect::Revoke,
            revision: RevisionEffect::Reset,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::Clear,
        Transition {
            intent: IntentEffect::RevokeThenNew,
            revision: RevisionEffect::Reset,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::FocusChange,
        Transition {
            intent: IntentEffect::Revoke,
            revision: RevisionEffect::Reset,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::ModeSwitch,
        Transition {
            intent: IntentEffect::Revoke,
            revision: RevisionEffect::Reset,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::PurposeOrContextChange,
        Transition {
            intent: IntentEffect::Revoke,
            revision: RevisionEffect::Reset,
            core_epoch: EpochEffect::Increment,
            config_epoch_side: false,
        },
    ),
    (
        EventClass::ConfigReload,
        Transition {
            intent: IntentEffect::Same,
            revision: RevisionEffect::Same,
            core_epoch: EpochEffect::Same,
            config_epoch_side: true,
        },
    ),
];

/// 查询转移表（机械验证入口）
pub fn transition_for(class: EventClass) -> Transition {
    TRANSITION_TABLE
        .iter()
        .find(|(c, _)| *c == class)
        .map(|(_, t)| *t)
        .expect("Intent Transition Table must be complete: 9 event classes")
}

/// G15.4：内容变更事件集合（Insert / Delete（含 Backspace）/ ModeSwitch / CommitClause）
/// 用于时序推定破窗掩码等需要「仅内容事件」的判定。
pub fn is_content_affecting(class: EventClass) -> bool {
    matches!(
        class,
        EventClass::InsertOrDelete | EventClass::CommitClause | EventClass::ModeSwitch
    )
}

/// 便捷辅助：对当前三元组应用一次转移，返回新三元组（供状态机实现/测试复用）。
pub fn apply(
    class: EventClass,
    intent: IntentToken,
    revision: CompositionRevision,
    core_epoch: CoreEpoch,
) -> (IntentToken, CompositionRevision, CoreEpoch) {
    let t = transition_for(class);
    let new_intent = match t.intent {
        IntentEffect::Same => intent,
        IntentEffect::Revoke => IntentToken(intent.as_u64()), // 撤销（下一键新 Intent）
        IntentEffect::RevokeThenNew => IntentToken(intent.as_u64().wrapping_add(1)),
    };
    let new_revision = match t.revision {
        RevisionEffect::Same => revision,
        RevisionEffect::Increment => revision.next(),
        RevisionEffect::Reset => CompositionRevision(0),
    };
    let new_core = match t.core_epoch {
        EpochEffect::Same => core_epoch,
        EpochEffect::Increment => core_epoch.next(),
    };
    (new_intent, new_revision, new_core)
}

/// IntentStateMachine（G6）—— 冻结转移表的状态化驱动
///
/// 持有 `{intent, revision, core_epoch}` 三元组，`on_event` 机械推进（§4.3 冻结表）；
/// 供 Reducer / ModeController / 异步生命周期机械验证使用——任何实现偏离冻结表
/// 均可在矩阵单测中捕获。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct IntentStateMachine {
    pub intent: IntentToken,
    pub revision: CompositionRevision,
    pub core_epoch: CoreEpoch,
}

impl IntentStateMachine {
    pub const fn new(
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
    ) -> Self {
        Self {
            intent,
            revision,
            core_epoch,
        }
    }

    /// 机械推进（事件 → 冻结表转移）
    pub fn on_event(&mut self, class: EventClass) {
        let (i, r, c) = apply(class, self.intent, self.revision, self.core_epoch);
        self.intent = i;
        self.revision = r;
        self.core_epoch = c;
    }

    pub fn intent(&self) -> IntentToken {
        self.intent
    }

    pub fn revision(&self) -> CompositionRevision {
        self.revision
    }

    pub fn core_epoch(&self) -> CoreEpoch {
        self.core_epoch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 冻结表 §4.3 的完整矩阵单测
    #[test]
    fn transition_table_matches_frozen_semantics() {
        // Insert / Delete（含 Backspace）: same | +1 | +1
        let t = transition_for(EventClass::InsertOrDelete);
        assert_eq!(t.intent, IntentEffect::Same);
        assert_eq!(t.revision, RevisionEffect::Increment);
        assert_eq!(t.core_epoch, EpochEffect::Increment);

        // MoveCaret / SelectRange: same | same | +1
        let t = transition_for(EventClass::MoveCaretOrSelect);
        assert_eq!(t.intent, IntentEffect::Same);
        assert_eq!(t.revision, RevisionEffect::Same);
        assert_eq!(t.core_epoch, EpochEffect::Increment);

        // CommitClause（部分提交）: same | +1 | +1
        let t = transition_for(EventClass::CommitClause);
        assert_eq!(t.intent, IntentEffect::Same);
        assert_eq!(t.revision, RevisionEffect::Increment);
        assert_eq!(t.core_epoch, EpochEffect::Increment);

        // Commit（全量）: revoke（下一键新 Intent）| terminal（归零）| +1
        let t = transition_for(EventClass::Commit);
        assert_eq!(t.intent, IntentEffect::Revoke);
        assert_eq!(t.revision, RevisionEffect::Reset);
        assert_eq!(t.core_epoch, EpochEffect::Increment);

        // Clear: revoke → 新 Intent | reset | +1
        let t = transition_for(EventClass::Clear);
        assert_eq!(t.intent, IntentEffect::RevokeThenNew);
        assert_eq!(t.revision, RevisionEffect::Reset);
        assert_eq!(t.core_epoch, EpochEffect::Increment);

        // FocusChange / ModeSwitch / PurposeChange: revoke | reset | +1
        for c in [
            EventClass::FocusChange,
            EventClass::ModeSwitch,
            EventClass::PurposeOrContextChange,
        ] {
            let t = transition_for(c);
            assert_eq!(t.intent, IntentEffect::Revoke);
            assert_eq!(t.revision, RevisionEffect::Reset);
            assert_eq!(t.core_epoch, EpochEffect::Increment);
        }

        // ConfigReload: same | same（CompositionSemantic 迁移裁决）| +1（ConfigEpoch 侧）
        let t = transition_for(EventClass::ConfigReload);
        assert_eq!(t.intent, IntentEffect::Same);
        assert_eq!(t.revision, RevisionEffect::Same);
        assert_eq!(t.core_epoch, EpochEffect::Same);
        assert!(t.config_epoch_side);
    }

    #[test]
    fn table_is_complete_for_all_nine_classes() {
        let mut seen = 0;
        for class in [
            EventClass::InsertOrDelete,
            EventClass::MoveCaretOrSelect,
            EventClass::CommitClause,
            EventClass::Commit,
            EventClass::Clear,
            EventClass::FocusChange,
            EventClass::ModeSwitch,
            EventClass::PurposeOrContextChange,
            EventClass::ConfigReload,
        ] {
            transition_for(class);
            seen += 1;
        }
        assert_eq!(seen, 9);
    }

    #[test]
    fn apply_walks_state_machine() {
        let intent = IntentToken(1);
        let rev = CompositionRevision(3);
        let core = CoreEpoch(10);

        // Insert → revision+1, core+1, intent same
        let (i, r, c) = apply(EventClass::InsertOrDelete, intent, rev, core);
        assert_eq!(i, intent);
        assert_eq!(r, CompositionRevision(4));
        assert_eq!(c, CoreEpoch(11));

        // MoveCaret → core+1 only
        let (i, r, c) = apply(EventClass::MoveCaretOrSelect, intent, rev, core);
        assert_eq!(i, intent);
        assert_eq!(r, rev);
        assert_eq!(c, CoreEpoch(11));

        // Commit → revoke intent (terminal), revision reset
        let (i, r, _c) = apply(EventClass::Commit, intent, rev, core);
        assert_eq!(i, intent); // revoke：当前 token 保持，下一键新 Intent
        assert_eq!(r, CompositionRevision(0));

        // Clear → 立即新 Intent
        let (i, r, _c) = apply(EventClass::Clear, intent, rev, core);
        assert_eq!(i, IntentToken(2));
        assert_eq!(r, CompositionRevision(0));

        // ConfigReload → core same（ConfigEpoch 侧 +1 由配置系统处理）
        let (_i, _r, c) = apply(EventClass::ConfigReload, intent, rev, core);
        assert_eq!(c, core);
    }

    #[test]
    fn content_affecting_set_is_exact() {
        assert!(is_content_affecting(EventClass::InsertOrDelete));
        assert!(is_content_affecting(EventClass::CommitClause));
        assert!(is_content_affecting(EventClass::ModeSwitch));
        assert!(!is_content_affecting(EventClass::MoveCaretOrSelect));
        assert!(!is_content_affecting(EventClass::Commit));
        assert!(!is_content_affecting(EventClass::Clear));
        assert!(!is_content_affecting(EventClass::FocusChange));
        assert!(!is_content_affecting(EventClass::PurposeOrContextChange));
        assert!(!is_content_affecting(EventClass::ConfigReload));
    }

    #[test]
    fn g6_state_machine_drives_frozen_table() {
        let mut sm = IntentStateMachine::new(IntentToken(1), CompositionRevision(3), CoreEpoch(10));

        // 打字流：Insert → Insert → CommitClause → Commit
        sm.on_event(EventClass::InsertOrDelete);
        sm.on_event(EventClass::InsertOrDelete);
        sm.on_event(EventClass::CommitClause);
        assert_eq!(sm.intent(), IntentToken(1)); // 意图不变
        assert_eq!(sm.revision(), CompositionRevision(6)); // 3 + 3 次 +1
        assert_eq!(sm.core_epoch(), CoreEpoch(13)); // 10 + 3 次 +1

        // Commit（全量）：revoke（下一键新 Intent）+ revision 归零 + core+1
        sm.on_event(EventClass::Commit);
        assert_eq!(sm.revision(), CompositionRevision(0));
        assert_eq!(sm.core_epoch(), CoreEpoch(14));

        // Clear：立即新 Intent
        sm.on_event(EventClass::Clear);
        assert_eq!(sm.intent(), IntentToken(2));
        assert_eq!(sm.revision(), CompositionRevision(0));
        assert_eq!(sm.core_epoch(), CoreEpoch(15));

        // MoveCaret：仅 core+1（状态变更非推理变更）
        let epoch_before = sm.core_epoch();
        sm.on_event(EventClass::MoveCaretOrSelect);
        assert_eq!(sm.core_epoch(), epoch_before.next());
        assert_eq!(sm.revision(), CompositionRevision(0)); // revision 不变
    }
}
