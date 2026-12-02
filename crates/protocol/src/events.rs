//! CoreEvent sum type (Amendment 0001 / input-decode-lexical).
//!
//! ```text
//! CoreEvent
//! ├── InputEvent       InsertText · DeleteBackward · DeleteForward · MoveCaret
//! │                    SelectRange · CommitClause(range)
//! ├── KeyEvent         normalized physical-key carrier
//! ├── CommandEvent     ToggleInputMode · SetInputMode · ToggleFuzzy
//! │                    TogglePunctWidth · ToggleOutputScript · ReloadConfig · AcceptSuggestion · Clear
//! │                    SelectCandidate · FlipCandidatePage · DeleteCandidate
//! ├── ContextEvent     FocusIn · FocusOut · SurroundingTextChanged
//! │                    PurposeChanged · SecurityContextChanged
//! │                    PlatformSafetyChanged · ContextObserved
//! ├── RuntimeEvent     ModelReady · CapabilityChanged · CloudResult
//! ├── AsyncResultEvent NeuralResult · GenerativeResult · PredictionResult
//! │                    CloudResult
//! ├── OutcomeEvent     HostOperationOutcome · PresentedFrameObservation
//! │                    FocusObservation
//! ├── CompensationEvent ReplayRequested · DirectInsertRequested · DropDiagnosed
//! └── ReconciliationEvent HostReobserveRequested · SplitBrainDetected · Resynchronized
//! ```
//!
//! Assembled inside Runtime after sparse ABI ingress. Not a C-ABI export.
//! `FocusIn` / `FocusOut` are the FocusChanged family. Ordinary `ContextObserved`
//! does not revoke Intent. `RuntimeEvent::CloudResult` is the legacy enhancement
//! carrier; Session Actor lifts L0 onto `AsyncResultEvent` → AdmissionApply.

use serde::{Deserialize, Serialize};

use crate::identities::{
    CompositionRevision, ContextGeneration, CoreEpoch, FocusGeneration, FrameId, IntentToken,
    ModelEpoch, PrivacyEnvelope, Serial,
};
use crate::snapshots::{ContextFreshness, InputMode};

/// Normalized physical-key carrier after L0 keymap translation (`auri_process_key`).
/// Runtime, not the Wrapper, may rewrite this into `InputEvent` / `CommandEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyEvent {
    pub key_char: char,
    pub keyval: u32,
    pub key_code: u32,
    pub modifiers: KeyModifiers,
    pub is_key_release: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    /// OS Caps Lock lamp on this `process_key` event (`AURI_MOD_CAPS_LOCK`).
    /// Observation, not a chord. Not included in [`Self::has_any`].
    #[serde(default)]
    pub caps_lock: bool,
}

impl KeyModifiers {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn has_any(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.super_key
    }
}

/// Clause-commit half-open range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommitRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaretCoordinateSpace {
    RawKey,
    PinyinSyllable,
    Rendered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CaretPosition {
    pub coordinate_space: CaretCoordinateSpace,
    pub offset: usize,
}

impl CaretPosition {
    pub const fn new(coordinate_space: CaretCoordinateSpace, offset: usize) -> Self {
        Self {
            coordinate_space,
            offset,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MoveDirection {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MoveGranularity {
    Character,
    Word,
    Line,
    Page,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    InsertText {
        text: String,
    },
    DeleteBackward {
        count: usize,
    },
    DeleteForward {
        count: usize,
    },
    MoveCaret {
        direction: MoveDirection,
        granularity: MoveGranularity,
    },
    SelectRange {
        start: usize,
        end: usize,
    },
    CommitClause {
        range: CommitRange,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandEvent {
    ToggleInputMode,
    SetInputMode {
        mode: InputMode,
    },
    ToggleFuzzy,
    /// Flip `OutputConfig.punct_width` (Direct ASCII width). Native ignores the flag.
    TogglePunctWidth,
    /// Flip `OutputConfig.output_script` (简/繁). OutputOnly re-render.
    ToggleOutputScript,
    ReloadConfig,
    AcceptSuggestion {
        text: String,
    },
    /// ROW3 建议槽点选（0..4 → 键 6/7/8/9/0）；空槽 Consume+No-op。
    SelectSuggestion {
        index: usize,
    },
    Clear,
    SelectCandidate {
        index: usize,
    },
    FlipCandidatePage {
        delta: i32,
    },
    DeleteCandidate {
        index: usize,
    },
    /// Explicit alternate syllable split under caret (`piao` → `pi'ao`).
    /// Composition rewrite only — not a new InputMode / phase.
    SplitSyllable,
}

/// Context events. Mirror publication alone is observational; these events drive transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextEvent {
    FocusIn {
        focus_generation: FocusGeneration,
    },
    FocusOut,
    SurroundingTextChanged {
        text: String,
        /// UTF-8 byte offset of the caret inside `text`.
        caret: usize,
        /// UTF-8 byte offset of the selection anchor inside `text`.
        /// Equal to `caret` when there is no host selection (caret-only).
        anchor: usize,
    },
    PurposeChanged {
        purpose: String,
    },
    SecurityContextChanged {
        envelope: PrivacyEnvelope,
    },
    /// Platform safety restriction (Amendment 0005). Game/fullscreen exclusive
    /// capture suppresses IME engagement. Not Secret, not InputMode.
    PlatformSafetyChanged {
        exclusive_capture: bool,
    },
    ContextObserved {
        freshness: ContextFreshness,
        context_generation: ContextGeneration,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EffectLevel {
    L0CurrentUi,
    L0DependencyScoped,
    L1SpeculativeContext,
    L2ObservedMemory,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RuntimeEvent {
    ModelReady {
        model_epoch: ModelEpoch,
    },
    CapabilityChanged,
    CloudResult {
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
        #[serde(default)]
        effect_level: Option<EffectLevel>,
        #[serde(default)]
        candidates: Vec<(String, f32)>,
        #[serde(default)]
        ttl_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AsyncResultEvent {
    NeuralResult {
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
        #[serde(default)]
        candidates: Vec<(String, f32)>,
    },
    GenerativeResult {
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
        #[serde(default)]
        text: String,
        /// 生成路径上的音节。空路径不能注入。
        #[serde(default)]
        path_syllables: Vec<String>,
    },
    PredictionResult {
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
        #[serde(default)]
        text: String,
    },
    CloudResult {
        intent: IntentToken,
        revision: CompositionRevision,
        core_epoch: CoreEpoch,
        #[serde(default)]
        effect_level: Option<EffectLevel>,
        #[serde(default)]
        candidates: Vec<(String, f32)>,
        #[serde(default)]
        ttl_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutcomeEvent {
    HostOperationOutcome {
        serial: Serial,
        success: bool,
    },
    /// P4-C2b: host acknowledgement for one CommitIntent (not an H serial).
    CommitIntentOutcome {
        commit_id: u64,
        success: bool,
    },
    PresentedFrameObservation {
        frame_id: FrameId,
        event_seq: u64,
    },
    FocusObservation {
        focus_generation: FocusGeneration,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompensationEvent {
    ReplayRequested,
    DirectInsertRequested { text: String },
    DropDiagnosed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReconciliationEvent {
    HostReobserveRequested,
    SplitBrainDetected,
    Resynchronized,
}

/// Transient disposition for input-bearing events. Not State, Context, Policy, or Effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InputDisposition {
    Consumed(ConsumedReason),
    PassedThrough,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConsumedReason {
    Transform,
    Commit,
    Cancel,
    Ignore,
}

/// Typed processing outcome for async / timer / observation / host-outcome events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InternalEventOutcome {
    Applied,
    Rejected,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CoreEvent {
    Input(InputEvent),
    Key(KeyEvent),
    Command(CommandEvent),
    Context(ContextEvent),
    Runtime(RuntimeEvent),
    AsyncResult(AsyncResultEvent),
    Outcome(OutcomeEvent),
    Compensation(CompensationEvent),
    Reconciliation(ReconciliationEvent),
}

impl CoreEvent {
    /// G15.4: only Insert / Delete / CommitClause / ModeSwitch break the temporal window.
    pub fn is_content_affecting(&self) -> bool {
        match self {
            CoreEvent::Input(e) => matches!(
                e,
                InputEvent::InsertText { .. }
                    | InputEvent::DeleteBackward { .. }
                    | InputEvent::DeleteForward { .. }
                    | InputEvent::CommitClause { .. }
            ),
            CoreEvent::Command(e) => matches!(
                e,
                CommandEvent::ToggleInputMode
                    | CommandEvent::SetInputMode { .. }
                    | CommandEvent::SplitSyllable
            ),
            CoreEvent::Key(_)
            | CoreEvent::Context(_)
            | CoreEvent::Runtime(_)
            | CoreEvent::AsyncResult(_)
            | CoreEvent::Outcome(_)
            | CoreEvent::Compensation(_)
            | CoreEvent::Reconciliation(_) => false,
        }
    }

    /// Candidate-navigating commands (G15.5). Distinct from content-affecting.
    pub fn is_candidate_navigating(&self) -> bool {
        matches!(
            self,
            CoreEvent::Command(
                CommandEvent::SelectCandidate { .. }
                    | CommandEvent::FlipCandidatePage { .. }
                    | CommandEvent::DeleteCandidate { .. }
            )
        )
    }

    pub fn is_input_bearing(&self) -> bool {
        matches!(
            self,
            CoreEvent::Input(_) | CoreEvent::Key(_) | CoreEvent::Command(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshots::TextSelection;

    fn insert() -> CoreEvent {
        CoreEvent::Input(InputEvent::InsertText {
            text: "a".to_string(),
        })
    }

    #[test]
    fn content_affecting_set_is_exact_g15_4() {
        assert!(insert().is_content_affecting());
        assert!(CoreEvent::Command(CommandEvent::ToggleInputMode).is_content_affecting());
        assert!(!CoreEvent::Input(InputEvent::MoveCaret {
            direction: MoveDirection::Left,
            granularity: MoveGranularity::Character,
        })
        .is_content_affecting());
        assert!(!CoreEvent::Context(ContextEvent::SecurityContextChanged {
            envelope: PrivacyEnvelope::Secret,
        })
        .is_content_affecting());
        assert!(!CoreEvent::AsyncResult(AsyncResultEvent::NeuralResult {
            intent: IntentToken(0),
            revision: CompositionRevision(0),
            core_epoch: CoreEpoch(0),
            candidates: Vec::new(),
        })
        .is_content_affecting());
        assert!(
            CoreEvent::Command(CommandEvent::SelectCandidate { index: 0 })
                .is_candidate_navigating()
        );
        assert!(
            !CoreEvent::Command(CommandEvent::SelectCandidate { index: 0 }).is_content_affecting()
        );
    }

    #[test]
    fn amendment_0001_sum_type_is_closed() {
        let events = [
            insert(),
            CoreEvent::Command(CommandEvent::SelectCandidate { index: 1 }),
            CoreEvent::Command(CommandEvent::FlipCandidatePage { delta: 1 }),
            CoreEvent::Command(CommandEvent::DeleteCandidate { index: 0 }),
            CoreEvent::Context(ContextEvent::PurposeChanged {
                purpose: "search".into(),
            }),
            CoreEvent::Context(ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret,
            }),
            CoreEvent::Context(ContextEvent::PlatformSafetyChanged {
                exclusive_capture: true,
            }),
            CoreEvent::Context(ContextEvent::ContextObserved {
                freshness: ContextFreshness::Fresh,
                context_generation: ContextGeneration(2),
            }),
            CoreEvent::AsyncResult(AsyncResultEvent::PredictionResult {
                intent: IntentToken(1),
                revision: CompositionRevision(1),
                core_epoch: CoreEpoch(1),
                text: "hello".into(),
            }),
            CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome {
                serial: Serial(3),
                success: true,
            }),
            CoreEvent::Compensation(CompensationEvent::ReplayRequested),
            CoreEvent::Reconciliation(ReconciliationEvent::Resynchronized),
        ];
        for e in events {
            let json = serde_json::to_string(&e).unwrap();
            let back: CoreEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(e, back);
        }
    }

    #[test]
    fn cloud_result_payload_defaults_backward_compatible() {
        let json = r#"{"Runtime":{"CloudResult":{"intent":1,"revision":2,"core_epoch":3}}}"#;
        let back: CoreEvent = serde_json::from_str(json).unwrap();
        match back {
            CoreEvent::Runtime(RuntimeEvent::CloudResult {
                effect_level,
                candidates,
                ttl_ms,
                ..
            }) => {
                assert_eq!(effect_level, None);
                assert!(candidates.is_empty());
                assert_eq!(ttl_ms, None);
            }
            other => panic!("expected CloudResult, got {:?}", other),
        }
    }

    #[test]
    fn caret_and_selection_value_semantics() {
        let c = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 3);
        assert_eq!(c.offset, 3);
        let sel = TextSelection::new(2, 2);
        assert!(sel.is_caret());
    }

    #[test]
    fn secret_security_event_carries_envelope() {
        let e = ContextEvent::SecurityContextChanged {
            envelope: PrivacyEnvelope::Secret,
        };
        assert!(matches!(
            e,
            ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret
            }
        ));
    }
}
