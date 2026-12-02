//! Continuation "pending composition" hold (RFC R1).
//!
//! `Idle -> Requesting -> Ready` is Runtime-owned, Session-Actor serial state.
//! It is deliberately **not** `CompositionState.preedit`: pinyin, space action,
//! candidates and per-char selection keep their existing meaning.
//!
//! This module is pure: classification, validation and transition planning.
//! Scheduler owns the actor-side mutation, presentation and cancellation.

use crate::protocol::epoch::{
    ContextEpoch, ContextGeneration, ContinuationRequestId, CoreEpoch, FocusGeneration, IntentToken,
};
use crate::protocol::event::KeyEvent;
use crate::protocol::mode::InputMode;

/// Maximum scalar values accepted for one continuation delta.
pub const MAX_HOLD_SCALARS: usize = 128;

/// Host facts required before a request may start or install.
/// Both are supplied by the C-ABI Session (callbacks + capability levels), never guessed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContinuationHostProfile {
    pub visible_preedit: bool,
    pub has_frame_ready: bool,
}

impl ContinuationHostProfile {
    pub fn is_ready(&self) -> bool {
        self.visible_preedit && self.has_frame_ready
    }
}

/// Identity of one continuation request. No `base_commit_seq` exists today;
/// `request_id + core_epoch` already distinguishes A/B inside one Session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContinuationTicket {
    pub request_id: ContinuationRequestId,
    pub core_epoch: CoreEpoch,
    pub intent: IntentToken,
    pub context_generation: ContextGeneration,
    pub context_epoch: ContextEpoch,
    pub focus_generation: FocusGeneration,
    pub input_mode: InputMode,
}

impl ContinuationTicket {
    /// 转换为统一的 AsyncIntent（P1-2 生命周期与准入模型对齐）
    pub fn to_async_intent(
        &self,
        fence: crate::protocol::fence::LifecycleFence,
        stamp: crate::protocol::stamp::ResultStamp,
        cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
        deadline_ms: u64,
    ) -> crate::protocol::async_contract::AsyncIntent {
        crate::protocol::async_contract::AsyncIntent::new(
            self.intent,
            self.request_id.0,
            fence,
            stamp,
            cancel_flag,
            deadline_ms,
            crate::protocol::async_contract::AsyncCategory::Continuation,
        )
    }
}

/// Canonical continuation hold state. Actor-owned; never stored in ABI CoreState.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContinuationHold {
    /// No request and no confirmable text.
    Idle,
    /// Request in flight; no text may be confirmed.
    Requesting {
        ticket: ContinuationTicket,
        deadline_ms: u64,
    },
    /// Request terminated with a complete delta; text is confirmable.
    Ready {
        ticket: ContinuationTicket,
        text: String,
    },
}

impl ContinuationHold {
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub fn is_requesting(&self) -> bool {
        matches!(self, Self::Requesting { .. })
    }

    pub fn request_id(&self) -> Option<ContinuationRequestId> {
        match self {
            Self::Idle => None,
            Self::Requesting { ticket, .. } | Self::Ready { ticket, .. } => Some(ticket.request_id),
        }
    }

    pub fn ready_text(&self) -> Option<&str> {
        match self {
            Self::Ready { text, .. } => Some(text.as_str()),
            _ => None,
        }
    }

    pub fn ready(&self) -> Option<(&ContinuationTicket, &str)> {
        match self {
            Self::Ready { ticket, text } => Some((ticket, text.as_str())),
            _ => None,
        }
    }

    pub fn requesting(&self) -> Option<(&ContinuationTicket, u64)> {
        match self {
            Self::Requesting {
                ticket,
                deadline_ms,
            } => Some((ticket, *deadline_ms)),
            _ => None,
        }
    }

    /// Only a live `Requesting` with the same id may terminate into `Ready`.
    pub fn accepts_terminal(&self, request_id: ContinuationRequestId, now_ms: u64) -> bool {
        match self {
            Self::Requesting {
                ticket,
                deadline_ms,
            } => ticket.request_id == request_id && now_ms <= *deadline_ms,
            _ => false,
        }
    }
}

/// Why a provider delta may not be installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationReject {
    Empty,
    TooLong,
    InvalidScalar,
    ControlCharacter,
}

/// 0.6 text contract: pure incremental delta, 1..=128 scalars, no controls.
/// Leading/trailing whitespace is trimmed by callers before install; this
/// validator operates on the already-normalized fragment.
pub fn validate_delta(delta: &str) -> Result<(), ContinuationReject> {
    let delta = delta.trim();
    if delta.is_empty() {
        return Err(ContinuationReject::Empty);
    }
    let scalars = delta.chars().count();
    if scalars == 0 {
        return Err(ContinuationReject::Empty);
    }
    if scalars > MAX_HOLD_SCALARS {
        return Err(ContinuationReject::TooLong);
    }
    if delta.chars().any(|c| c.is_control()) {
        return Err(ContinuationReject::ControlCharacter);
    }
    if delta.chars().any(|c| c == '\u{2028}' || c == '\u{2029}') {
        return Err(ContinuationReject::ControlCharacter);
    }
    Ok(())
}

/// Protocol-level key class for the 0.5 contract. Press events only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldKeyClass {
    Release,
    ModifierOnly,
    Space,
    Enter,
    Letter,
    ImplicitPunctuation,
    Backspace,
    Delete,
    Escape,
    CtrlC,
    Tab,
    Chord,
    Other,
}

fn is_modifier_key(keyval: u32) -> bool {
    matches!(
        keyval,
        0xFFE1 // Shift_L
            | 0xFFE2 // Shift_R
            | 0xFFE3 // Control_L
            | 0xFFE4 // Control_R
            | 0xFFE5 // Caps_Lock
            | 0xFFE7 // Meta_L
            | 0xFFE8 // Meta_R
            | 0xFFE9 // Alt_L
            | 0xFFEA // Alt_R
            | 0xFFEB // Super_L
            | 0xFFEC // Super_R
            | 0xFF7F // Num_Lock
    )
}

pub fn classify_key(k: &KeyEvent) -> HoldKeyClass {
    if k.is_key_release {
        return HoldKeyClass::Release;
    }
    if is_modifier_key(k.keyval) {
        return HoldKeyClass::ModifierOnly;
    }
    let chord = k.modifiers.ctrl || k.modifiers.alt || k.modifiers.super_key;
    if k.modifiers.ctrl && k.key_char.eq_ignore_ascii_case(&'c') {
        return HoldKeyClass::CtrlC;
    }
    if chord {
        return HoldKeyClass::Chord;
    }
    match k.key_char {
        ' ' => HoldKeyClass::Space,
        '\n' | '\r' => HoldKeyClass::Enter,
        '\u{0008}' => HoldKeyClass::Backspace,
        '\u{007f}' => HoldKeyClass::Delete,
        '\u{001b}' => HoldKeyClass::Escape,
        '\t' => HoldKeyClass::Tab,
        ch if crate::runtime::reducer::is_implicit_commit_symbol(ch) => {
            HoldKeyClass::ImplicitPunctuation
        }
        ch if crate::runtime::reducer::is_composition_boundary_symbol(ch) => {
            HoldKeyClass::ImplicitPunctuation
        }
        ch if ch.is_ascii_alphabetic() => HoldKeyClass::Letter,
        _ => match k.keyval {
            0xFF0D => HoldKeyClass::Enter,
            0xFF08 => HoldKeyClass::Backspace,
            0xFFFF | 0xFF9F => HoldKeyClass::Delete,
            0xFF1B => HoldKeyClass::Escape,
            0xFF09 => HoldKeyClass::Tab,
            _ => HoldKeyClass::Other,
        },
    }
}

/// Actor-visible action for one press. `Ignore` leaves the event untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldDirective {
    /// Not a hold key (release / lone modifier / idle hold).
    Ignore,
    /// Invalidate the ticket, then run the normal reducer for this event.
    InvalidateThenContinue,
    /// Invalidate the ticket and pass the key to the host exactly once.
    InvalidateThenPass,
    /// Clear Ready, then run the normal reducer for this event.
    ClearThenContinue,
    /// Clear Ready and pass the key to the host exactly once.
    ClearThenPass,
    /// Clear Ready and consume the key.
    ClearThenConsume,
    /// Keep the live request; consume the physical key (no confirm, no cancel).
    KeepAndConsume,
    /// Commit Ready first, then run the normal reducer for this event.
    CommitThenContinue,
    /// Commit Ready and consume the physical key.
    CommitThenConsume,
    /// Delete the last scalar of Ready (consume); empty text becomes Idle.
    DeleteLastScalar,
}

/// 0.5 key contract. Release and lone modifiers never confirm or cancel.
pub fn key_directive(hold: &ContinuationHold, class: HoldKeyClass) -> HoldDirective {
    use HoldDirective::*;
    match hold {
        ContinuationHold::Idle => Ignore,
        ContinuationHold::Requesting { .. } => match class {
            HoldKeyClass::Release | HoldKeyClass::ModifierOnly => Ignore,
            // 空格/回车：用户已经在打字了，票据失效但物理键必须交给宿主一次（其余落为
            // 正文/换行），否则等待窗口内 1~3s 的按键会被静默吞掉（本契约见
            // docs/specs/plans/ai-continuation-hold.md §0.5「使票据失效；向宿主透传一次」）。
            HoldKeyClass::Space | HoldKeyClass::Enter => InvalidateThenPass,
            // Tab 例外：武装键就是 Tab，吞键既避开按住时的自动重复（否则第二击立刻
            // Invalidate，「续写中…」一闪而过），也避免把真实 Tab 打进宿主文档。
            HoldKeyClass::Tab => KeepAndConsume,
            HoldKeyClass::Backspace
            | HoldKeyClass::Delete
            | HoldKeyClass::Escape
            | HoldKeyClass::CtrlC => InvalidateThenPass,
            HoldKeyClass::Letter
            | HoldKeyClass::ImplicitPunctuation
            | HoldKeyClass::Chord
            | HoldKeyClass::Other => InvalidateThenContinue,
        },
        ContinuationHold::Ready { .. } => match class {
            HoldKeyClass::Release | HoldKeyClass::ModifierOnly => Ignore,
            HoldKeyClass::Space | HoldKeyClass::Enter | HoldKeyClass::Tab => CommitThenConsume,
            HoldKeyClass::ImplicitPunctuation => CommitThenContinue,
            HoldKeyClass::Letter | HoldKeyClass::Chord | HoldKeyClass::Other => ClearThenContinue,
            HoldKeyClass::Backspace => DeleteLastScalar,
            HoldKeyClass::Delete => ClearThenPass,
            HoldKeyClass::Escape | HoldKeyClass::CtrlC => ClearThenConsume,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::event::KeyModifiers;

    fn ticket() -> ContinuationTicket {
        ContinuationTicket {
            request_id: ContinuationRequestId(7),
            core_epoch: CoreEpoch(11),
            intent: IntentToken(3),
            context_generation: ContextGeneration(2),
            context_epoch: ContextEpoch(4),
            focus_generation: FocusGeneration(1),
            input_mode: InputMode::Native,
        }
    }

    fn key(ch: char, keyval: u32) -> KeyEvent {
        KeyEvent {
            key_char: ch,
            keyval,
            key_code: 0,
            modifiers: KeyModifiers::none(),
            is_key_release: false,
        }
    }

    fn hold(kind: &str) -> ContinuationHold {
        match kind {
            "idle" => ContinuationHold::Idle,
            "requesting" => ContinuationHold::Requesting {
                ticket: ticket(),
                deadline_ms: 100,
            },
            "ready" => ContinuationHold::Ready {
                ticket: ticket(),
                text: "杭州".into(),
            },
            _ => unreachable!(),
        }
    }

    #[test]
    fn delta_contract_rejects_whole_invalid_output() {
        assert!(validate_delta("杭州").is_ok());
        assert!(
            validate_delta(" 杭州").is_ok(),
            "callers trim; leading space ok"
        );
        assert!(
            validate_delta("杭州 ").is_ok(),
            "callers trim; trailing space ok"
        );
        assert_eq!(validate_delta(""), Err(ContinuationReject::Empty));
        assert_eq!(validate_delta("   "), Err(ContinuationReject::Empty));
        // Newline-only padding trims away; embedded controls still reject.
        assert!(validate_delta("杭州\n").is_ok());
        assert_eq!(
            validate_delta("杭\u{0007}州"),
            Err(ContinuationReject::ControlCharacter)
        );
        assert_eq!(
            validate_delta(&"杭".repeat(MAX_HOLD_SCALARS + 1)),
            Err(ContinuationReject::TooLong)
        );
        assert!(validate_delta(&"杭".repeat(MAX_HOLD_SCALARS)).is_ok());
    }

    #[test]
    fn release_and_lone_modifiers_never_confirm_or_cancel() {
        let mut release = key(' ', 0x0020);
        release.is_key_release = true;
        assert_eq!(classify_key(&release), HoldKeyClass::Release);
        assert_eq!(classify_key(&key('\0', 0xFFE1)), HoldKeyClass::ModifierOnly);
        for state in ["requesting", "ready"] {
            assert_eq!(
                key_directive(&hold(state), HoldKeyClass::Release),
                HoldDirective::Ignore
            );
            assert_eq!(
                key_directive(&hold(state), HoldKeyClass::ModifierOnly),
                HoldDirective::Ignore
            );
        }
    }

    #[test]
    fn requesting_never_confirms_and_letters_fall_through_once() {
        let requesting = hold("requesting");
        assert_eq!(
            key_directive(&requesting, HoldKeyClass::Space),
            HoldDirective::InvalidateThenPass
        );
        assert_eq!(
            key_directive(&requesting, HoldKeyClass::Enter),
            HoldDirective::InvalidateThenPass
        );
        assert_eq!(
            key_directive(&requesting, HoldKeyClass::Tab),
            HoldDirective::KeepAndConsume
        );
        assert_eq!(
            key_directive(&requesting, HoldKeyClass::Backspace),
            HoldDirective::InvalidateThenPass
        );
        assert_eq!(
            key_directive(&requesting, HoldKeyClass::Escape),
            HoldDirective::InvalidateThenPass
        );
        assert_eq!(
            key_directive(&requesting, HoldKeyClass::Letter),
            HoldDirective::InvalidateThenContinue
        );
        assert_eq!(
            key_directive(&requesting, HoldKeyClass::ImplicitPunctuation),
            HoldDirective::InvalidateThenContinue
        );
    }

    #[test]
    fn ready_confirms_space_enter_and_tab() {
        let ready = hold("ready");
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Space),
            HoldDirective::CommitThenConsume
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Enter),
            HoldDirective::CommitThenConsume
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::ImplicitPunctuation),
            HoldDirective::CommitThenContinue
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Letter),
            HoldDirective::ClearThenContinue
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Backspace),
            HoldDirective::DeleteLastScalar
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Escape),
            HoldDirective::ClearThenConsume
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::CtrlC),
            HoldDirective::ClearThenConsume
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Tab),
            HoldDirective::CommitThenConsume
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Delete),
            HoldDirective::ClearThenPass
        );
        assert_eq!(
            key_directive(&ready, HoldKeyClass::Other),
            HoldDirective::ClearThenContinue
        );
    }

    #[test]
    fn terminal_requires_same_request_and_live_deadline() {
        let requesting = hold("requesting");
        assert!(requesting.accepts_terminal(ContinuationRequestId(7), 100));
        assert!(!requesting.accepts_terminal(ContinuationRequestId(8), 50));
        assert!(!requesting.accepts_terminal(ContinuationRequestId(7), 101));
        assert!(!hold("ready").accepts_terminal(ContinuationRequestId(7), 50));
        assert!(!hold("idle").accepts_terminal(ContinuationRequestId(7), 50));
    }

    #[test]
    fn key_classes_cover_0_5_rows() {
        assert_eq!(classify_key(&key(' ', 0x20)), HoldKeyClass::Space);
        assert_eq!(classify_key(&key('\n', 0xFF0D)), HoldKeyClass::Enter);
        assert_eq!(classify_key(&key('a', 0x61)), HoldKeyClass::Letter);
        assert_eq!(
            classify_key(&key(',', 0x2C)),
            HoldKeyClass::ImplicitPunctuation
        );
        assert_eq!(classify_key(&key('\u{8}', 0xFF08)), HoldKeyClass::Backspace);
        assert_eq!(classify_key(&key('\0', 0xFFFF)), HoldKeyClass::Delete);
        assert_eq!(classify_key(&key('\0', 0xFF1B)), HoldKeyClass::Escape);
        assert_eq!(classify_key(&key('\t', 0xFF09)), HoldKeyClass::Tab);
        assert_eq!(classify_key(&key('1', 0x31)), HoldKeyClass::Other);

        let mut ctrl_c = key('c', 0x63);
        ctrl_c.modifiers.ctrl = true;
        assert_eq!(classify_key(&ctrl_c), HoldKeyClass::CtrlC);
        let mut ctrl_left = key('\0', 0xFF51);
        ctrl_left.modifiers.ctrl = true;
        assert_eq!(classify_key(&ctrl_left), HoldKeyClass::Chord);

        let mut shift_c = key('C', 0x43);
        shift_c.modifiers.shift = true;
        assert_eq!(classify_key(&shift_c), HoldKeyClass::Letter);
    }
}
