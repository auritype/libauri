//! CoreEvent — canonical definitions live in `auri-protocol`.
//!
//! This module re-exports the Amendment 0001 sum type and maps events onto
//! the kernel Intent Transition Table (`EventClass`).

pub use auri_protocol::events::{
    AsyncResultEvent, CaretCoordinateSpace, CaretPosition, CommandEvent, CommitRange,
    CompensationEvent, ConsumedReason, ContextEvent, CoreEvent, EffectLevel, InputDisposition,
    InputEvent, InternalEventOutcome, KeyEvent, KeyModifiers, MoveDirection, MoveGranularity,
    OutcomeEvent, ReconciliationEvent, RuntimeEvent,
};
pub use auri_protocol::snapshots::TextSelection;

use crate::protocol::intent_table::EventClass;

/// Map a protocol event onto the frozen Intent Transition Table (G6).
///
/// Events that do not drive the nine-row table return `None`
/// (ToggleFuzzy, ordinary ContextObserved, CloudResult, async/outcome families).
pub fn intent_class(event: &CoreEvent) -> Option<EventClass> {
    match event {
        CoreEvent::Input(e) => match e {
            InputEvent::InsertText { .. }
            | InputEvent::DeleteBackward { .. }
            | InputEvent::DeleteForward { .. } => Some(EventClass::InsertOrDelete),
            InputEvent::MoveCaret { .. } | InputEvent::SelectRange { .. } => {
                Some(EventClass::MoveCaretOrSelect)
            }
            InputEvent::CommitClause { .. } => Some(EventClass::CommitClause),
        },
        CoreEvent::Command(e) => match e {
            CommandEvent::ToggleInputMode | CommandEvent::SetInputMode { .. } => {
                Some(EventClass::ModeSwitch)
            }
            CommandEvent::ReloadConfig => Some(EventClass::ConfigReload),
            CommandEvent::ToggleFuzzy
            | CommandEvent::TogglePunctWidth
            | CommandEvent::ToggleOutputScript => None,
            CommandEvent::AcceptSuggestion { .. } | CommandEvent::SelectSuggestion { .. } => {
                Some(EventClass::CommitClause)
            }
            CommandEvent::Clear => Some(EventClass::Clear),
            CommandEvent::SelectCandidate { .. } | CommandEvent::FlipCandidatePage { .. } => {
                Some(EventClass::MoveCaretOrSelect)
            }
            CommandEvent::DeleteCandidate { .. } => None,
            CommandEvent::SplitSyllable => Some(EventClass::InsertOrDelete),
        },
        CoreEvent::Context(e) => match e {
            ContextEvent::FocusIn { .. } | ContextEvent::FocusOut => Some(EventClass::FocusChange),
            ContextEvent::SurroundingTextChanged { .. } | ContextEvent::ContextObserved { .. } => {
                None
            }
            ContextEvent::PurposeChanged { .. }
            | ContextEvent::SecurityContextChanged { .. }
            | ContextEvent::PlatformSafetyChanged { .. } => {
                Some(EventClass::PurposeOrContextChange)
            }
        },
        CoreEvent::Key(_)
        | CoreEvent::Runtime(_)
        | CoreEvent::AsyncResult(_)
        | CoreEvent::Outcome(_)
        | CoreEvent::Compensation(_)
        | CoreEvent::Reconciliation(_) => None,
    }
}

/// Extension so kernel code can keep `event.intent_class()` after the type moved.
pub trait CoreEventExt {
    fn intent_class(&self) -> Option<EventClass>;
}

impl CoreEventExt for CoreEvent {
    fn intent_class(&self) -> Option<EventClass> {
        intent_class(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::{CompositionRevision, CoreEpoch, FocusGeneration, IntentToken};
    use crate::protocol::intent_table::{apply, EpochEffect, IntentEffect, RevisionEffect};
    use crate::protocol::mode::InputMode;

    fn insert() -> CoreEvent {
        CoreEvent::Input(InputEvent::InsertText {
            text: "a".to_string(),
        })
    }

    fn move_caret() -> CoreEvent {
        CoreEvent::Input(InputEvent::MoveCaret {
            direction: MoveDirection::Left,
            granularity: MoveGranularity::Character,
        })
    }

    fn mode_switch() -> CoreEvent {
        CoreEvent::Command(CommandEvent::ToggleInputMode)
    }

    #[test]
    fn content_affecting_set_is_exact_g15_4() {
        assert!(insert().is_content_affecting());
        assert!(CoreEvent::Input(InputEvent::DeleteBackward { count: 1 }).is_content_affecting());
        assert!(CoreEvent::Input(InputEvent::DeleteForward { count: 1 }).is_content_affecting());
        assert!(CoreEvent::Input(InputEvent::CommitClause {
            range: CommitRange { start: 0, end: 2 },
        })
        .is_content_affecting());
        assert!(mode_switch().is_content_affecting());
        assert!(CoreEvent::Command(CommandEvent::SetInputMode {
            mode: InputMode::Direct,
        })
        .is_content_affecting());

        assert!(!move_caret().is_content_affecting());
        assert!(
            !CoreEvent::Input(InputEvent::SelectRange { start: 0, end: 3 }).is_content_affecting()
        );
        assert!(!CoreEvent::Context(ContextEvent::FocusIn {
            focus_generation: FocusGeneration(1),
        })
        .is_content_affecting());
        assert!(!CoreEvent::Context(ContextEvent::SurroundingTextChanged {
            text: "x".into(),
            caret: 1,
            anchor: 1,
        })
        .is_content_affecting());
        assert!(!CoreEvent::Runtime(RuntimeEvent::CapabilityChanged).is_content_affecting());
    }

    #[test]
    fn intent_class_maps_to_frozen_table() {
        use crate::protocol::intent_table::EventClass::*;

        assert_eq!(insert().intent_class(), Some(InsertOrDelete));
        assert_eq!(move_caret().intent_class(), Some(MoveCaretOrSelect));
        assert_eq!(
            CoreEvent::Input(InputEvent::CommitClause {
                range: CommitRange { start: 0, end: 1 },
            })
            .intent_class(),
            Some(CommitClause)
        );
        assert_eq!(mode_switch().intent_class(), Some(ModeSwitch));
        assert_eq!(
            CoreEvent::Command(CommandEvent::ReloadConfig).intent_class(),
            Some(ConfigReload)
        );
        assert_eq!(
            CoreEvent::Command(CommandEvent::Clear).intent_class(),
            Some(Clear),
            "A10：CommandEvent::Clear 应可达冻结表 Clear 行"
        );
        assert_eq!(
            CoreEvent::Context(ContextEvent::FocusIn {
                focus_generation: FocusGeneration(0),
            })
            .intent_class(),
            Some(FocusChange)
        );
        assert_eq!(
            CoreEvent::Context(ContextEvent::FocusOut).intent_class(),
            Some(FocusChange)
        );
        assert_eq!(
            CoreEvent::Context(ContextEvent::PurposeChanged {
                purpose: "url".into(),
            })
            .intent_class(),
            Some(PurposeOrContextChange)
        );
        assert_eq!(
            CoreEvent::Context(ContextEvent::SecurityContextChanged {
                envelope: auri_protocol::PrivacyEnvelope::Secret,
            })
            .intent_class(),
            Some(PurposeOrContextChange)
        );
        assert_eq!(
            CoreEvent::Context(ContextEvent::PlatformSafetyChanged {
                exclusive_capture: true,
            })
            .intent_class(),
            Some(PurposeOrContextChange)
        );

        assert_eq!(
            CoreEvent::Command(CommandEvent::ToggleFuzzy).intent_class(),
            None
        );
        assert_eq!(
            CoreEvent::Runtime(RuntimeEvent::CloudResult {
                intent: IntentToken(0),
                revision: CompositionRevision(0),
                core_epoch: CoreEpoch(0),
                effect_level: None,
                candidates: Vec::new(),
                ttl_ms: None,
            })
            .intent_class(),
            None
        );
    }

    #[test]
    fn insert_via_intent_class_advances_revision_and_epoch() {
        let class = insert().intent_class().unwrap();
        let (i, r, c) = apply(class, IntentToken(1), CompositionRevision(2), CoreEpoch(5));
        assert_eq!(i, IntentToken(1));
        assert_eq!(r, CompositionRevision(3));
        assert_eq!(c, CoreEpoch(6));
        let t = crate::protocol::intent_table::transition_for(class);
        assert_eq!(t.intent, IntentEffect::Same);
        assert_eq!(t.revision, RevisionEffect::Increment);
        assert_eq!(t.core_epoch, EpochEffect::Increment);
    }

    #[test]
    fn caret_and_selection_value_semantics() {
        let c = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 3);
        assert_eq!(c.offset, 3);
        assert_eq!(c.coordinate_space, CaretCoordinateSpace::PinyinSyllable);

        let sel = TextSelection::new(2, 2);
        assert!(sel.is_caret());
        assert!(!TextSelection::new(1, 4).is_caret());
    }

    #[test]
    fn core_event_serde_roundtrip() {
        let events = vec![
            insert(),
            move_caret(),
            mode_switch(),
            CoreEvent::Command(CommandEvent::Clear),
            CoreEvent::Context(ContextEvent::FocusOut),
            CoreEvent::Runtime(RuntimeEvent::CapabilityChanged),
            CoreEvent::Runtime(RuntimeEvent::CloudResult {
                intent: IntentToken(3),
                revision: CompositionRevision(2),
                core_epoch: CoreEpoch(7),
                effect_level: Some(EffectLevel::L1SpeculativeContext),
                candidates: vec![("你好".to_string(), 0.9)],
                ttl_ms: Some(15_000),
            }),
        ];
        for e in events {
            let json = serde_json::to_string(&e).unwrap();
            let back: CoreEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(e, back);
        }
    }

    #[test]
    fn cloud_result_payload_defaults_backward_compatible() {
        let legacy = r#"{"Input":"x"}"#;
        let _ = legacy;
        let json = r#"{"Runtime":{"CloudResult":{"intent":1,"revision":2,"core_epoch":3}}}"#;
        let back: CoreEvent = serde_json::from_str(json).unwrap();
        match back {
            CoreEvent::Runtime(RuntimeEvent::CloudResult {
                effect_level,
                candidates,
                ttl_ms,
                ..
            }) => {
                assert_eq!(
                    effect_level, None,
                    "旧 JSON 无载荷 → effect_level 默认 None"
                );
                assert!(candidates.is_empty(), "旧 JSON 无载荷 → candidates 默认空");
                assert_eq!(ttl_ms, None, "旧 JSON 无载荷 → ttl 默认 None");
            }
            other => panic!("解析应为 CloudResult，实际 {:?}", other),
        }
    }
}
