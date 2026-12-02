//! FactTransition — first synchronous phase of one Session Actor transaction.
//!
//! This slice wraps the existing reducer. `reduce` / `reduce_semantic` remain
//! the FactTransition implementation; they are no longer the hot-path identity.
//!
//! INV-03: `PassedThrough` is a strict CoreState no-op (`next_state == current_state`).
//! ForwardKey is an Effect, not proof that epoch advanced.

use crate::foundation::decode_policy::CompositionEditingCaps;
use crate::protocol::epoch::{FrameId, IntentToken, Serial};
use crate::protocol::event::{
    ConsumedReason, ContextEvent, CoreEvent, InputDisposition, InputEvent as SemanticInputEvent,
    InternalEventOutcome,
};
use crate::protocol::runtime::{EffectivePolicySnapshot, TemporalSnapshot};
use crate::protocol::table::CompositionRules;
use crate::runtime::ingress::{determine_handled_key, insert_text_for_key};
use crate::runtime::reducer::{
    reduce_focus_out, reduce_key_with_rules, reduce_semantic_with_editing_caps_and_rules,
};
use crate::state::{Command, CompositionState, ReduceOutput};

/// Deterministic `{ disposition, fact_state, effects }` for one transition.
///
/// `internal` is set for context/observation events. Those MUST NOT invent
/// platform `PassedThrough` (Amendment 0001). `disposition` remains filled for
/// ABI frame compatibility only.
#[derive(Debug, Clone)]
pub struct FactTransitionResult {
    pub disposition: InputDisposition,
    pub internal: Option<InternalEventOutcome>,
    pub state: CompositionState,
    pub effects: Vec<Command>,
    /// Assigned from `TemporalSnapshot` only for H host-mutation Effects.
    /// Frame-contained Commit does not consume Serial.
    pub serial: Option<Serial>,
    pub host_serial_count: u32,
    pub frame_id: Option<FrameId>,
    pub intent_token: IntentToken,
}

impl FactTransitionResult {
    fn from_reduce(disposition: InputDisposition, output: ReduceOutput) -> Self {
        Self {
            disposition,
            internal: None,
            state: output.state,
            effects: strip_unsupported_host_mutations(strip_fake_reconversion(output.commands)),
            serial: None,
            host_serial_count: 0,
            frame_id: None,
            intent_token: IntentToken(0),
        }
    }

    /// INV-03: PassedThrough must not write CoreState. Effects (ForwardKey) stay.
    fn passthrough_noop(mut self, prior: &CompositionState) -> Self {
        if matches!(self.disposition, InputDisposition::PassedThrough) {
            self.state = prior.clone();
        }
        self
    }

    fn context(
        reason: ConsumedReason,
        outcome: InternalEventOutcome,
        output: ReduceOutput,
    ) -> Self {
        Self {
            disposition: InputDisposition::Consumed(reason),
            internal: Some(outcome),
            state: output.state,
            effects: strip_unsupported_host_mutations(strip_fake_reconversion(output.commands)),
            serial: None,
            host_serial_count: 0,
            frame_id: None,
            intent_token: IntentToken(0),
        }
    }

    fn uses_identities(&self) -> bool {
        if matches!(self.disposition, InputDisposition::PassedThrough) {
            return false;
        }
        !matches!(self.internal, Some(InternalEventOutcome::Ignored))
    }

    fn assign_identities(
        mut self,
        prior: &CompositionState,
        temporal: &TemporalSnapshot,
        event: &CoreEvent,
    ) -> Self {
        let used = if matches!(self.internal, Some(InternalEventOutcome::Applied)) {
            self.state.epoch != prior.epoch
                || !self.effects.is_empty()
                || self.state.preedit != prior.preedit
                || self.state.password_mode != prior.password_mode
                || self.state.revision != prior.revision
        } else {
            self.uses_identities()
        };
        self.intent_token = if used {
            match crate::protocol::event::intent_class(event) {
                Some(class) => {
                    crate::protocol::intent_table::apply(
                        class,
                        temporal.intent_token,
                        temporal.composition_revision,
                        temporal.core_epoch,
                    )
                    .0
                }
                None => temporal.intent_token,
            }
        } else {
            temporal.intent_token
        };
        if used {
            self.frame_id = Some(temporal.next_frame_id);
        } else {
            self.frame_id = None;
        }
        let mut next = temporal.next_serial;
        let mut first = None;
        let mut count = 0u32;
        for cmd in &self.effects {
            if cmd.is_host_mutation() {
                if first.is_none() {
                    first = Some(next);
                }
                next = next.next();
                count += 1;
            }
        }
        self.serial = first;
        self.host_serial_count = count;
        self
    }
}

/// Key / Input / Focus Context FactTransition.
///
/// `policy` is the immutable EffectivePolicySnapshot for this event.
/// `temporal` supplies session-local next Serial / FrameId / IntentToken.
/// INV-03 PassedThrough and ignored internals do not consume those identities.
///
/// Uses [`CompositionEditingCaps::supported`] for CursorMove. Prefer
/// [`fact_transition_with_editing`] when a platform CapabilitySnapshot is bound.
pub fn fact_transition(
    state: &CompositionState,
    event: &CoreEvent,
    policy: &EffectivePolicySnapshot,
    temporal: &TemporalSnapshot,
) -> FactTransitionResult {
    fact_transition_with_editing(
        state,
        event,
        policy,
        temporal,
        CompositionEditingCaps::supported(),
    )
}

/// FactTransition with composition rules and default editing caps.
pub fn fact_transition_with_rules(
    state: &CompositionState,
    event: &CoreEvent,
    policy: &EffectivePolicySnapshot,
    temporal: &TemporalSnapshot,
    rules: CompositionRules,
) -> FactTransitionResult {
    fact_transition_with_editing_and_rules(
        state,
        event,
        policy,
        temporal,
        CompositionEditingCaps::supported(),
        rules,
    )
}

/// FactTransition with explicit §31B CompositionEditingCaps (CursorMove gate).
pub fn fact_transition_with_editing(
    state: &CompositionState,
    event: &CoreEvent,
    policy: &EffectivePolicySnapshot,
    temporal: &TemporalSnapshot,
    editing_caps: CompositionEditingCaps,
) -> FactTransitionResult {
    fact_transition_with_editing_and_rules(
        state,
        event,
        policy,
        temporal,
        editing_caps,
        CompositionRules::Phonetic,
    )
}

/// FactTransition with composition rules (pinyin or table).
pub fn fact_transition_with_editing_and_rules(
    state: &CompositionState,
    event: &CoreEvent,
    policy: &EffectivePolicySnapshot,
    temporal: &TemporalSnapshot,
    editing_caps: CompositionEditingCaps,
    rules: CompositionRules,
) -> FactTransitionResult {
    let result = if input_blocked_by_policy(policy, event) {
        FactTransitionResult {
            disposition: InputDisposition::PassedThrough,
            internal: None,
            state: state.clone(),
            effects: Vec::new(),
            serial: None,
            host_serial_count: 0,
            frame_id: None,
            intent_token: temporal.intent_token,
        }
    } else {
        match event {
            CoreEvent::Key(k) => {
                let handled = determine_handled_key(state, k, policy, rules);
                let output = if let Some(text) = insert_text_for_key(state, k, policy, rules) {
                    reduce_semantic_with_editing_caps_and_rules(
                        state,
                        SemanticInputEvent::InsertText { text },
                        editing_caps,
                        crate::foundation::decode_policy::CursorMoveConfig::ConsumeNoOp,
                        rules,
                    )
                } else {
                    reduce_key_with_rules(state, *k, rules)
                };
                let disposition = key_disposition(handled, &output.commands);
                FactTransitionResult::from_reduce(disposition, output).passthrough_noop(state)
            }
            CoreEvent::Input(e) => {
                let output = reduce_semantic_with_editing_caps_and_rules(
                    state,
                    e.clone(),
                    editing_caps,
                    crate::foundation::decode_policy::CursorMoveConfig::ConsumeNoOp,
                    rules,
                );
                let consumed = output.state.epoch != state.epoch
                    || output.state.preedit != state.preedit
                    || output.state.caret != state.caret
                    || !output.commands.is_empty();
                let disposition = if !consumed {
                    InputDisposition::PassedThrough
                } else if output
                    .commands
                    .iter()
                    .any(|c| matches!(c, Command::Commit(_)))
                {
                    InputDisposition::Consumed(ConsumedReason::Commit)
                } else {
                    InputDisposition::Consumed(ConsumedReason::Transform)
                };
                FactTransitionResult::from_reduce(disposition, output).passthrough_noop(state)
            }
            CoreEvent::Context(ContextEvent::FocusOut) => context_revoke(reduce_focus_out(state)),
            CoreEvent::Context(ContextEvent::FocusIn { .. }) => FactTransitionResult::context(
                ConsumedReason::Ignore,
                InternalEventOutcome::Applied,
                ReduceOutput::state_only(state.clone()),
            ),
            CoreEvent::Context(ContextEvent::SecurityContextChanged { envelope }) => {
                if envelope.is_secret() {
                    if state.password_mode {
                        FactTransitionResult::context(
                            ConsumedReason::Ignore,
                            InternalEventOutcome::Ignored,
                            ReduceOutput::state_only(state.clone()),
                        )
                    } else {
                        FactTransitionResult::context(
                            ConsumedReason::Cancel,
                            InternalEventOutcome::Applied,
                            ReduceOutput::with_command(
                                state.with_password_mode(true),
                                Command::ClearUI,
                            ),
                        )
                    }
                } else if state.password_mode {
                    FactTransitionResult::context(
                        ConsumedReason::Ignore,
                        InternalEventOutcome::Ignored,
                        ReduceOutput::state_only(state.clone()),
                    )
                } else {
                    context_revoke(reduce_focus_out(state))
                }
            }
            CoreEvent::Context(ContextEvent::PurposeChanged { .. }) => {
                if state.password_mode {
                    FactTransitionResult::context(
                        ConsumedReason::Ignore,
                        InternalEventOutcome::Ignored,
                        ReduceOutput::state_only(state.clone()),
                    )
                } else {
                    context_revoke(reduce_focus_out(state))
                }
            }
            CoreEvent::Context(ContextEvent::PlatformSafetyChanged { exclusive_capture }) => {
                if *exclusive_capture && !state.password_mode {
                    context_revoke(reduce_focus_out(state))
                } else {
                    FactTransitionResult::context(
                        ConsumedReason::Ignore,
                        InternalEventOutcome::Ignored,
                        ReduceOutput::state_only(state.clone()),
                    )
                }
            }
            CoreEvent::Context(_) => FactTransitionResult::context(
                ConsumedReason::Ignore,
                InternalEventOutcome::Ignored,
                ReduceOutput::state_only(state.clone()),
            ),
            CoreEvent::Outcome(_)
            | CoreEvent::Compensation(_)
            | CoreEvent::Reconciliation(_)
            | CoreEvent::AsyncResult(_) => FactTransitionResult::context(
                ConsumedReason::Ignore,
                InternalEventOutcome::Ignored,
                ReduceOutput::state_only(state.clone()),
            ),
            _ => FactTransitionResult {
                disposition: InputDisposition::PassedThrough,
                internal: None,
                state: state.clone(),
                effects: Vec::new(),
                serial: None,
                host_serial_count: 0,
                frame_id: None,
                intent_token: temporal.intent_token,
            },
        }
    };
    result.assign_identities(state, temporal, event)
}

fn context_revoke(output: ReduceOutput) -> FactTransitionResult {
    let reason = if output
        .commands
        .iter()
        .any(|c| matches!(c, Command::ClearUI))
    {
        ConsumedReason::Cancel
    } else {
        ConsumedReason::Ignore
    };
    FactTransitionResult::context(reason, InternalEventOutcome::Applied, output)
}

/// Secret / exclusive-capture / no-candidates Effective Policy fail-closes composing input.
/// Overlay Keys (INV-24) are a data-plane no-op: Chinese FactTransition is forbidden.
/// Context events still run so they can establish `password_mode` or platform safety.
fn input_blocked_by_policy(policy: &EffectivePolicySnapshot, event: &CoreEvent) -> bool {
    let input_bearing = matches!(event, CoreEvent::Key(_) | CoreEvent::Input(_));
    if !input_bearing {
        return false;
    }
    if policy.suppresses_ime_engagement() {
        return true;
    }
    // Lamp overlay: Key must not compose. Input (process_text) may still
    // IME-Commit Overlay Native; Scheduler routes that before FactTransition.
    matches!(event, CoreEvent::Key(_)) && !policy.chinese_composition_allowed
}

fn key_disposition(handled: bool, commands: &[Command]) -> InputDisposition {
    // Commit 优先于 ForwardKey。隐式提交若两者并存，按透传处理会触发
    // INV-03 回滚，预编辑（nihao）清不掉，下一键变成 nihaoa。
    if commands.iter().any(|c| matches!(c, Command::Commit(_))) {
        return InputDisposition::Consumed(ConsumedReason::Commit);
    }
    let handled = if commands.iter().any(|c| matches!(c, Command::ForwardKey(_))) {
        false
    } else {
        handled
    };
    if !handled {
        return InputDisposition::PassedThrough;
    }
    if commands.iter().any(|c| matches!(c, Command::ClearUI)) {
        return InputDisposition::Consumed(ConsumedReason::Cancel);
    }
    InputDisposition::Consumed(ConsumedReason::Transform)
}

/// CONV-05: Frame Commit must not share an event with `DeleteSurrounding`.
/// That pairing is the Delete+Insert fake-reconversion pattern.
fn strip_fake_reconversion(mut commands: Vec<Command>) -> Vec<Command> {
    let has_commit = commands.iter().any(|c| matches!(c, Command::Commit(_)));
    if has_commit {
        commands.retain(|c| !matches!(c, Command::DeleteSurrounding { .. }));
    }
    commands
}

/// SEM-SEL-01 / SEM-CAP-01: do not issue H the platform cannot express.
/// SetSelection needs mutable selection; composing-region has no ABI domain.
fn strip_unsupported_host_mutations(mut commands: Vec<Command>) -> Vec<Command> {
    commands.retain(|c| {
        !matches!(
            c,
            Command::SetSelection { .. } | Command::SetComposingRegion { .. }
        )
    });
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::PrivacyEnvelope;
    use crate::protocol::event::{KeyEvent, KeyModifiers};

    fn open_ft(state: &CompositionState, event: &CoreEvent) -> FactTransitionResult {
        fact_transition(
            state,
            event,
            &EffectivePolicySnapshot::default(),
            &TemporalSnapshot::default(),
        )
    }

    fn secret_policy() -> EffectivePolicySnapshot {
        let mut p = EffectivePolicySnapshot::default();
        p.privacy_envelope = PrivacyEnvelope::Secret;
        p.neural_allowed = false;
        p.cloud_allowed = false;
        p.learning_allowed = false;
        p.memory_allowed = false;
        p.candidates_allowed = false;
        p.diagnostics_text_allowed = false;
        p.network_allowed = false;
        p
    }

    fn key(c: char) -> CoreEvent {
        CoreEvent::Key(KeyEvent {
            key_char: c,
            keyval: c as u32,
            key_code: 0,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        })
    }

    #[test]
    fn idle_letter_is_consumed_transform() {
        let out = open_ft(&CompositionState::new(), &key('a'));
        assert_eq!(
            out.disposition,
            InputDisposition::Consumed(ConsumedReason::Transform)
        );
        assert_eq!(out.state.preedit_str(), "a");
        assert!(out.effects.is_empty());
        assert_eq!(out.state.epoch, 1);
    }

    #[test]
    fn idle_punctuation_is_passthrough_noop() {
        let out = open_ft(&CompositionState::new(), &key(','));
        assert_eq!(out.disposition, InputDisposition::PassedThrough);
        assert_eq!(out.state.epoch, 0);
        assert!(out.state.preedit.is_empty());
        assert!(out.effects.is_empty());
    }

    fn key_shift(c: char) -> CoreEvent {
        CoreEvent::Key(KeyEvent {
            key_char: c,
            keyval: c as u32,
            key_code: 0,
            modifiers: KeyModifiers {
                shift: true,
                ..KeyModifiers::none()
            },
            is_key_release: false,
        })
    }

    #[test]
    fn composing_comma_is_consumed_commit_and_clears_preedit() {
        let mut state = CompositionState::new();
        state.preedit = "nihao".chars().collect();
        state.mode = crate::state::InputMode::Native;
        state.epoch = 5;
        let out = open_ft(&state, &key(','));
        assert_eq!(
            out.disposition,
            InputDisposition::Consumed(ConsumedReason::Commit)
        );
        assert!(out.state.preedit.is_empty(), "逗号提交后必须清空预编辑");
        assert_eq!(out.state.mode, crate::state::InputMode::Native);
        let commits: Vec<&str> = out
            .effects
            .iter()
            .filter_map(|c| match c {
                Command::Commit(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            commits,
            vec!["nihao", ","],
            "逗号提交：Host 有序输出 raw 再 punct（§31A）"
        );
        let next = open_ft(&out.state, &key('a'));
        assert_eq!(next.state.preedit_str(), "a", "不得把 nihao 拼成 nihaoa");
    }

    #[test]
    fn shift_digit_is_consumed_commit_at() {
        let out = open_ft(&CompositionState::new(), &key_shift('2'));
        assert_eq!(
            out.disposition,
            InputDisposition::Consumed(ConsumedReason::Commit)
        );
        assert!(out
            .effects
            .iter()
            .any(|c| matches!(c, Command::Commit(t) if t == "@")));
    }

    #[test]
    fn empty_backspace_is_passed_through() {
        let out = open_ft(&CompositionState::new(), &key('\u{0008}'));
        assert_eq!(out.disposition, InputDisposition::PassedThrough);
        assert!(out.state.preedit.is_empty());
        assert_eq!(out.state.epoch, 0, "INV-03: PassedThrough is a state no-op");
        assert!(out
            .effects
            .iter()
            .any(|c| matches!(c, Command::ForwardKey(_))));
        assert!(
            !out.effects
                .iter()
                .any(|c| matches!(c, Command::DeleteSurrounding { .. })),
            "empty preedit Backspace is ForwardKey, not H (CONV-05 / wrapper semantics)"
        );
    }

    #[test]
    fn insert_text_is_consumed_transform() {
        let out = open_ft(
            &CompositionState::new(),
            &CoreEvent::Input(SemanticInputEvent::InsertText { text: "ni".into() }),
        );
        assert_eq!(
            out.disposition,
            InputDisposition::Consumed(ConsumedReason::Transform)
        );
        assert_eq!(out.state.preedit_str(), "ni");
    }

    #[test]
    fn focus_out_revokes_and_does_not_invent_passthrough() {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.mode = crate::state::InputMode::Native;
        state.epoch = 4;
        let out = open_ft(&state, &CoreEvent::Context(ContextEvent::FocusOut));
        assert_ne!(out.disposition, InputDisposition::PassedThrough);
        assert_eq!(out.internal, Some(InternalEventOutcome::Applied));
        assert_eq!(out.state.mode, crate::state::InputMode::Native);
        assert!(out.state.preedit.is_empty());
        assert!(out.effects.iter().any(|c| matches!(c, Command::ClearUI)));
        assert!(
            !out.effects.iter().any(|c| matches!(c, Command::Commit(_))),
            "FocusOut must not commit"
        );
    }

    #[test]
    fn focus_in_does_not_rewrite_composition() {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.mode = crate::state::InputMode::Native;
        let out = open_ft(
            &state,
            &CoreEvent::Context(ContextEvent::FocusIn {
                focus_generation: crate::protocol::epoch::FocusGeneration(3),
            }),
        );
        assert_ne!(out.disposition, InputDisposition::PassedThrough);
        assert_eq!(out.internal, Some(InternalEventOutcome::Applied));
        assert_eq!(out.state.preedit_str(), "ni");
        assert!(out.effects.is_empty());
    }

    fn composing_ni() -> CompositionState {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.mode = crate::state::InputMode::Native;
        state.epoch = 2;
        state
    }

    #[test]
    fn secret_security_forces_password_and_does_not_commit() {
        let out = open_ft(
            &composing_ni(),
            &CoreEvent::Context(ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret,
            }),
        );
        assert_ne!(out.disposition, InputDisposition::PassedThrough);
        assert_eq!(out.internal, Some(InternalEventOutcome::Applied));
        assert!(out.state.password_mode);
        assert!(out.state.preedit.is_empty());
        assert!(out.effects.iter().any(|c| matches!(c, Command::ClearUI)));
        assert!(!out.effects.iter().any(|c| matches!(c, Command::Commit(_))));
    }

    #[test]
    fn secret_is_sticky_against_normal_envelope() {
        let secret = open_ft(
            &composing_ni(),
            &CoreEvent::Context(ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret,
            }),
        );
        let out = open_ft(
            &secret.state,
            &CoreEvent::Context(ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Normal,
            }),
        );
        assert_eq!(out.internal, Some(InternalEventOutcome::Ignored));
        assert!(out.state.password_mode);
    }

    #[test]
    fn purpose_change_revokes_composition() {
        let out = open_ft(
            &composing_ni(),
            &CoreEvent::Context(ContextEvent::PurposeChanged {
                purpose: "search".into(),
            }),
        );
        assert_eq!(out.internal, Some(InternalEventOutcome::Applied));
        assert!(out.state.preedit.is_empty());
        assert!(!out.state.password_mode);
        assert!(!out.effects.iter().any(|c| matches!(c, Command::Commit(_))));
    }

    #[test]
    fn outcome_must_not_invent_passthrough_or_rewrite_composition() {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.epoch = 4;
        let out = open_ft(
            &state,
            &CoreEvent::Outcome(crate::protocol::event::OutcomeEvent::HostOperationOutcome {
                serial: crate::protocol::epoch::Serial(1),
                success: true,
            }),
        );
        assert_ne!(out.disposition, InputDisposition::PassedThrough);
        assert_eq!(out.internal, Some(InternalEventOutcome::Ignored));
        assert_eq!(out.state.preedit, state.preedit);
        assert_eq!(out.state.epoch, state.epoch);
        assert!(out.effects.is_empty());
    }

    #[test]
    fn async_result_must_not_invent_passthrough() {
        let mut state = CompositionState::new();
        state.preedit = "ni".chars().collect();
        state.epoch = 4;
        let out = open_ft(
            &state,
            &CoreEvent::AsyncResult(crate::protocol::event::AsyncResultEvent::NeuralResult {
                intent: crate::protocol::epoch::IntentToken(0),
                revision: crate::protocol::epoch::CompositionRevision(0),
                core_epoch: crate::protocol::epoch::CoreEpoch(4),
                candidates: vec![("你".into(), 1.0)],
            }),
        );
        assert_ne!(out.disposition, InputDisposition::PassedThrough);
        assert_eq!(out.internal, Some(InternalEventOutcome::Ignored));
        assert_eq!(out.state.preedit, state.preedit);
        assert_eq!(out.state.epoch, state.epoch);
    }

    #[test]
    fn secret_policy_fail_closes_keys_without_composing() {
        let out = fact_transition(
            &CompositionState::new(),
            &key('a'),
            &secret_policy(),
            &TemporalSnapshot::default(),
        );
        assert_eq!(out.disposition, InputDisposition::PassedThrough);
        assert!(out.state.preedit.is_empty());
        assert!(out.effects.is_empty());
        assert!(!out.state.password_mode);
    }

    #[test]
    fn secret_policy_does_not_block_security_context_event() {
        let out = fact_transition(
            &composing_ni(),
            &CoreEvent::Context(ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret,
            }),
            &secret_policy(),
            &TemporalSnapshot::default(),
        );
        assert_ne!(out.disposition, InputDisposition::PassedThrough);
        assert!(out.state.password_mode);
        assert!(out.state.preedit.is_empty());
    }

    fn exclusive_policy() -> EffectivePolicySnapshot {
        let mut p = EffectivePolicySnapshot::default();
        p.candidates_allowed = false;
        p
    }

    #[test]
    fn exclusive_policy_fail_closes_keys_without_writing_mode_or_password() {
        let mut state = CompositionState::new();
        state.mode = crate::state::InputMode::Native;
        let out = fact_transition(
            &state,
            &key('a'),
            &exclusive_policy(),
            &TemporalSnapshot::default(),
        );
        assert_eq!(out.disposition, InputDisposition::PassedThrough);
        assert!(out.state.preedit.is_empty());
        assert!(!out.state.password_mode);
        assert_eq!(out.state.mode, crate::state::InputMode::Native);
        assert!(!exclusive_policy().is_secret());
        assert!(exclusive_policy().suppresses_ime_engagement());
    }

    #[test]
    fn exclusive_capture_revokes_composition_without_writing_mode() {
        let out = open_ft(
            &composing_ni(),
            &CoreEvent::Context(ContextEvent::PlatformSafetyChanged {
                exclusive_capture: true,
            }),
        );
        assert!(out.state.preedit.is_empty());
        assert!(!out.state.password_mode);
        assert_eq!(out.state.mode, crate::state::InputMode::Native);
    }

    #[test]
    fn exclusive_capture_false_does_not_revoke() {
        let out = open_ft(
            &composing_ni(),
            &CoreEvent::Context(ContextEvent::PlatformSafetyChanged {
                exclusive_capture: false,
            }),
        );
        assert_eq!(out.state.preedit_str(), "ni");
        assert_eq!(out.state.mode, crate::state::InputMode::Native);
    }

    fn stamped() -> TemporalSnapshot {
        TemporalSnapshot {
            intent_token: crate::protocol::epoch::IntentToken(4),
            next_serial: crate::protocol::epoch::Serial(11),
            next_frame_id: crate::protocol::epoch::FrameId(8),
            ..TemporalSnapshot::default()
        }
    }

    #[test]
    fn consumed_key_takes_temporal_identities() {
        let out = fact_transition(
            &CompositionState::new(),
            &key('a'),
            &EffectivePolicySnapshot::default(),
            &stamped(),
        );
        assert_eq!(
            out.disposition,
            InputDisposition::Consumed(ConsumedReason::Transform)
        );
        assert!(out.serial.is_none(), "letter keys are not H mutations");
        assert_eq!(out.host_serial_count, 0);
        assert_eq!(out.frame_id, Some(crate::protocol::epoch::FrameId(8)));
        assert_eq!(out.intent_token, crate::protocol::epoch::IntentToken(4));
    }

    #[test]
    fn host_mutation_effect_takes_serial() {
        let mut out = fact_transition(
            &CompositionState::new(),
            &key('a'),
            &EffectivePolicySnapshot::default(),
            &stamped(),
        );
        out.effects.push(Command::DeleteSurrounding {
            before: 2,
            after: 0,
        });
        out = out.assign_identities(&CompositionState::new(), &stamped(), &key('a'));
        assert_eq!(out.serial, Some(crate::protocol::epoch::Serial(11)));
        assert_eq!(out.host_serial_count, 1);
        assert_eq!(out.frame_id, Some(crate::protocol::epoch::FrameId(8)));
    }

    #[test]
    fn consecutive_host_mutations_take_consecutive_serials() {
        let mut out = fact_transition(
            &CompositionState::new(),
            &key('a'),
            &EffectivePolicySnapshot::default(),
            &stamped(),
        );
        out.effects.push(Command::DeleteSurrounding {
            before: 1,
            after: 0,
        });
        out.effects.push(Command::DeleteSurrounding {
            before: 0,
            after: 1,
        });
        out = out.assign_identities(&CompositionState::new(), &stamped(), &key('a'));
        assert_eq!(out.serial, Some(crate::protocol::epoch::Serial(11)));
        assert_eq!(out.host_serial_count, 2);
    }

    #[test]
    fn passthrough_does_not_consume_identities() {
        let out = fact_transition(
            &CompositionState::new(),
            &key(','),
            &EffectivePolicySnapshot::default(),
            &stamped(),
        );
        assert_eq!(out.disposition, InputDisposition::PassedThrough);
        assert!(out.serial.is_none());
        assert!(out.frame_id.is_none());
        assert_eq!(out.intent_token, crate::protocol::epoch::IntentToken(4));
    }

    #[test]
    fn ignored_outcome_does_not_consume_identities() {
        let out = fact_transition(
            &CompositionState::new(),
            &CoreEvent::Outcome(crate::protocol::event::OutcomeEvent::HostOperationOutcome {
                serial: crate::protocol::epoch::Serial(1),
                success: true,
            }),
            &EffectivePolicySnapshot::default(),
            &stamped(),
        );
        assert_eq!(out.internal, Some(InternalEventOutcome::Ignored));
        assert!(out.serial.is_none());
        assert!(out.frame_id.is_none());
        assert_eq!(out.intent_token, crate::protocol::epoch::IntentToken(4));
    }

    #[test]
    fn conv05_strips_delete_surrounding_when_commit_present() {
        let kept = strip_fake_reconversion(vec![
            Command::Commit("你".into()),
            Command::DeleteSurrounding {
                before: 2,
                after: 0,
            },
            Command::ClearUI,
        ]);
        assert_eq!(kept, vec![Command::Commit("你".into()), Command::ClearUI]);
    }

    #[test]
    fn conv05_keeps_delete_surrounding_without_commit() {
        let kept = strip_fake_reconversion(vec![Command::DeleteSurrounding {
            before: 1,
            after: 0,
        }]);
        assert_eq!(
            kept,
            vec![Command::DeleteSurrounding {
                before: 1,
                after: 0
            }]
        );
    }

    #[test]
    fn set_selection_and_composing_region_are_not_issued() {
        let kept = strip_unsupported_host_mutations(vec![
            Command::DeleteSurrounding {
                before: 1,
                after: 0,
            },
            Command::SetSelection { start: 0, end: 2 },
            Command::SetComposingRegion { start: 0, end: 2 },
        ]);
        assert_eq!(
            kept,
            vec![Command::DeleteSurrounding {
                before: 1,
                after: 0
            }]
        );
    }
}
