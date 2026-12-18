//! Sparse ABI → `CoreEvent` assembly (Runtime, not Wrapper).
//!
//! Key/Input carriers are composed here. Wrapper semantic-state count stays 0.

use crate::protocol::epoch::{FrameId, PrivacyEnvelope, Serial};
use crate::protocol::event::{
    ContextEvent, CoreEvent, KeyEvent, KeyModifiers, OutcomeEvent, ReconciliationEvent,
};
use crate::protocol::runtime::EffectivePolicySnapshot;
use crate::protocol::table::CompositionRules;
use crate::runtime::keyval;
use crate::runtime::reducer::{
    is_composition_boundary_symbol, is_implicit_commit_symbol, is_typed_symbol,
    keyval_to_candidate_index, keyval_to_suggestion_index, us_qwerty_shift_char,
};
use crate::state::CompositionState;

/// Assemble a normalized physical-key carrier after L0 keymap translation.
///
/// Shift 单击切模式会吞噬 Shift 按下，宿主收不到修饰键。数字行上档
/// （Shift+2 → `@`）必须在此译成符号，由 Runtime 提交，不能再透传给应用。
pub fn assemble_key(
    key_char: char,
    keyval: u32,
    key_code: u32,
    modifiers: KeyModifiers,
    is_key_release: bool,
) -> KeyEvent {
    let key_char = if modifiers.shift && !is_key_release {
        us_qwerty_shift_char(key_char).unwrap_or(key_char)
    } else {
        key_char
    };
    KeyEvent {
        key_char,
        keyval,
        key_code,
        modifiers,
        is_key_release,
    }
}

/// Printable-letter → `InsertText` (K6). Same guards as the composition insert path.
/// Overlay / I24 is PolicyEvaluator (`chinese_composition_allowed`), not the
/// event LOCK bit (that bit is KeyboardContext observation).
pub(crate) fn insert_text_for_key(
    state: &CompositionState,
    k: &KeyEvent,
    policy: &EffectivePolicySnapshot,
    rules: CompositionRules,
) -> Option<String> {
    if k.is_key_release || k.modifiers.ctrl || k.modifiers.alt || k.modifiers.super_key {
        return None;
    }
    if !policy.chinese_composition_allowed {
        return None;
    }
    if state.password_mode || state.shift_pressed_alone {
        return None;
    }
    if !state.is_native() || state.is_per_char_selecting() {
        return None;
    }
    if rules.is_table()
        && (k.key_char.is_ascii_alphabetic() || (k.key_char == '\'' && !state.preedit.is_empty()))
    {
        // Table rules live in reduce_key so max-length/overflow/selection
        // cannot be bypassed by the pinyin InsertText shortcut.
        return None;
    }
    if k.key_char.is_ascii_alphabetic() {
        Some(
            crate::runtime::reducer::latin_composition_char(state, k.key_char, k.modifiers.shift)
                .to_string(),
        )
    } else if k.key_char == '\'' && !state.preedit.is_empty() {
        // Syllable separator while composing (`pi'ao`). Idle apostrophe is not composition.
        Some("'".to_string())
    } else {
        None
    }
}

/// Binary intercept decision for protocol `KeyEvent` (FactTransition Key path).
///
/// Split into small, individually testable predicates per the optimization proposal:
/// `can_consume_confirm`, `is_digit_selection_key`, and `is_page_navigation_key`
/// each handle exactly one `match` branch.
pub(crate) fn determine_handled_key(
    state: &CompositionState,
    key_event: &KeyEvent,
    policy: &EffectivePolicySnapshot,
    rules: CompositionRules,
) -> bool {
    // ── Early-out gates ────────────────────────────────────────
    if is_passthrough_key(key_event, state, policy) {
        return false;
    }

    // ── Cancel shortcut (Ctrl+C when composing) ─────────────────
    if is_cancel_shortcut(key_event, state) {
        return true;
    }

    // ── Normalised key_char (Shift up-shift applied) ────────────
    let key_char = normalized_key_char(key_event);

    // Table Z policy (P10): passthrough preserves the old idle behavior;
    // repeat/commercial/wildcard are consumed by the table pipeline.
    if rules.is_table() && key_char.eq_ignore_ascii_case(&'z') {
        let CompositionRules::Table(profile) = rules else {
            return !state.preedit.is_empty();
        };
        if !state.is_native() {
            return false;
        }
        return !matches!(
            profile.z_behavior,
            crate::protocol::config::ZBehavior::Passthrough
        ) || !state.preedit.is_empty();
    }

    // ── Character-key branches (inline predicates for clarity) ──
    handle_character_key(state, key_event, key_char)
}

// ────────────────────────────────────────────────────────────────
// determine_handled_key sub-predicates
// ────────────────────────────────────────────────────────────────

/// KeyRelease, password mode, policy prohibition, and modifier keys
/// (Caps Lock / Shift / Ctrl / Alt / Super without composable Ctrl+C)
/// are always passthrough.
fn is_passthrough_key(
    key_event: &KeyEvent,
    state: &CompositionState,
    policy: &EffectivePolicySnapshot,
) -> bool {
    if key_event.is_key_release {
        return true;
    }
    if state.password_mode {
        return true;
    }
    if !policy.chinese_composition_allowed {
        return true;
    }
    if key_event.keyval == keyval::XK_CAPS_LOCK {
        return true;
    }
    if key_event.keyval == keyval::XK_SHIFT_L || key_event.keyval == keyval::XK_SHIFT_R {
        return true;
    }
    // Ctrl / Alt / Super (non-cancel) → passthrough.
    // The cancel path is handled by `is_cancel_shortcut` before
    // `handle_character_key`; this gate here means "any modifier
    // besides bare Ctrl+C cancel is NOT a composition key".
    key_event.modifiers.ctrl || key_event.modifiers.alt || key_event.modifiers.super_key
}

/// Ctrl+C when the preedit is non-empty (composing cancel shortcut).
fn is_cancel_shortcut(key_event: &KeyEvent, state: &CompositionState) -> bool {
    key_event.modifiers.ctrl
        && key_event.key_char.eq_ignore_ascii_case(&'c')
        && !state.preedit.is_empty()
}

/// Apply US-QWERTY Shift up-shift; guards `is_key_release` so the
/// normalised char is only computed for key-press branches.
/// 小键盘运算符在 key_char 未译出时按 keyval 补齐（与 reducer 同幅）。
fn normalized_key_char(key_event: &KeyEvent) -> char {
    let base = if key_event.modifiers.shift {
        us_qwerty_shift_char(key_event.key_char).unwrap_or(key_event.key_char)
    } else {
        key_event.key_char
    };
    if base != '\0' {
        return base;
    }
    keyval::keypad_symbol_char(key_event.keyval).unwrap_or('\0')
}

/// Character-key dispatch: backspace, escape, space/enter, apostrophe,
/// letter, digit, typed symbol, implicit-commit symbol, or page nav.
fn handle_character_key(state: &CompositionState, key_event: &KeyEvent, key_char: char) -> bool {
    // Delete / KP_Delete：即使 key_char 未译出，也按 keyval 在组合中消费。
    if matches!(key_event.keyval, 0xFFFF | 0xFF9F) {
        return !state.preedit.is_empty();
    }
    match key_char {
        '\u{0008}' | '\u{007f}' => !state.preedit.is_empty(),
        '\u{001b}' => state.has_composition_content(),
        ' ' | '\n' | '\r' => can_consume_confirm(state),
        '\'' => !state.preedit.is_empty() && state.is_native(),
        ch if ch.is_ascii_lowercase() => state.is_native(),
        ch if ch.is_ascii_uppercase() => state.is_native(),
        ch if ch.is_ascii_digit() => {
            // 与 reduce_key 一致：拉丁词只有原文时，数字续写该词，必须消费。
            if state.is_latin_word() && state.candidates().len() <= 1 {
                true
            } else {
                // Composition Key Ownership：组合中数字选词键归 IME，
                // 未命中也 Consume（见 `is_digit_selection_key`），不得透传宿主。
                is_digit_selection_key(state, key_event.keyval)
            }
        }
        ch if is_typed_symbol(ch) => true,
        ch if is_implicit_commit_symbol(ch) => !state.preedit.is_empty(),
        ch if is_composition_boundary_symbol(ch) => !state.preedit.is_empty(),
        _ => is_page_navigation_key(state, key_event.keyval),
    }
}

/// Space / Enter / Return: Composition Key Ownership —— 组合期间（含逐字相位、
/// 已冻结前缀、或候选为空的降级态），空格与回车一律由 IME 消费，绝不透传给宿主。
fn can_consume_confirm(state: &CompositionState) -> bool {
    state.is_native()
        && !state.is_ime_suppressed()
        && (state.has_composition_content() || state.is_per_char_selecting())
}

/// Composition Key Ownership：组合期间，数字选词/建议键（`0`–`9` 及小键盘）
/// 一律由 IME 消费——**不要求**当前页存在对应候选或建议槽有内容。
///
/// ROW2 `1`–`5` 命中 → 选词；ROW3 `6`/`7`/`8`/`9`/`0` 命中 → 采纳建议；
/// 未命中 → Consume + No-op（保持组合）。禁止因候选/建议不足而
/// `PassedThrough` 给宿主（否则会出现「6高兴的」这类宿主数字泄漏）。
fn is_digit_selection_key(state: &CompositionState, keyval: u32) -> bool {
    if state.preedit.is_empty() {
        return false;
    }
    keyval_to_candidate_index(keyval).is_some() || keyval_to_suggestion_index(keyval).is_some()
}

/// Builtin PageUp / PageDown keysym match — consumed when candidates exist.
fn is_page_navigation_key(state: &CompositionState, keyval: u32) -> bool {
    (keyval == keyval::XK_PRIOR
        || keyval == keyval::XK_KP_PRIOR
        || keyval == keyval::XK_NEXT
        || keyval == keyval::XK_KP_NEXT)
        && !state.active_candidates().is_empty()
}

// Re-export keyval constants for backward-compat with existing callers.
pub use crate::runtime::keyval::{XK_F, XK_F_UPPER, XK_PERIOD, XK_SPACE};
pub use crate::runtime::keyval::{XK_KP_NEXT, XK_KP_PRIOR, XK_NEXT, XK_PRIOR};

/// Hardcoded defaults; rebound via `[hotkeys]` overlay.
pub const DEFAULT_HOTKEY_PUNCT_WIDTH: &str = "shift+space";
pub const DEFAULT_HOTKEY_OUTPUT_SCRIPT: &str = "ctrl+shift+f";

/// Command shortcuts consumed by Runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandHotkey {
    /// 全/半角标点
    TogglePunctWidth,
    /// 简/繁
    ToggleOutputScript,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key_char: char,
    pub keyval: u32,
}

/// Parse `shift+space` / `ctrl+shift+f`. Empty = disabled.
///
/// Requires Ctrl, Alt, or Super so a bare letter cannot steal pinyin keys.
/// Exception: `shift+space`（全/半角）——Shift 单独足够，且空格不是拼音键。
pub fn parse_hotkey(raw: &str) -> Option<ParsedHotkey> {
    let lowered = raw.trim().to_ascii_lowercase();
    if lowered.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = lowered
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let key = parts.pop()?;
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut super_key = false;
    for part in parts {
        match part {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "super" | "meta" | "win" => super_key = true,
            _ => return None,
        }
    }
    let (key_char, keyval) = parse_hotkey_key(key)?;
    let shift_space_ok = shift && !ctrl && !alt && !super_key && keyval == keyval::XK_SPACE;
    if !ctrl && !alt && !super_key && !shift_space_ok {
        return None;
    }
    Some(ParsedHotkey {
        ctrl,
        alt,
        shift,
        super_key,
        key_char,
        keyval,
    })
}

fn parse_hotkey_key(key: &str) -> Option<(char, u32)> {
    match key {
        " " | "space" => Some((' ', keyval::XK_SPACE)),
        "." | "period" => Some(('.', keyval::XK_PERIOD)),
        "," | "comma" => Some((',', keyval::XK_COMMA)),
        ";" | "semicolon" => Some((';', keyval::XK_SEMICOLON)),
        "-" | "minus" | "hyphen" => Some(('-', keyval::XK_MINUS)),
        "=" | "equal" | "equals" => Some(('=', keyval::XK_EQUAL)),
        "/" | "slash" => Some(('/', keyval::XK_SLASH)),
        "f" => Some(('f', keyval::XK_F)),
        other if other.chars().count() == 1 => {
            let ch = other.chars().next()?;
            if ch.is_ascii_alphanumeric() {
                Some((ch, u32::from(ch)))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn hotkey_matches(
    spec: &str,
    key_char: char,
    keyval: u32,
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
) -> bool {
    let Some(parsed) = parse_hotkey(spec) else {
        return false;
    };
    if parsed.ctrl != ctrl
        || parsed.alt != alt
        || parsed.shift != shift
        || parsed.super_key != super_key
    {
        return false;
    }
    keyval == parsed.keyval || key_char.eq_ignore_ascii_case(&parsed.key_char)
}

/// Match the configured punct-width / output-script bindings.
pub fn command_hotkey(
    key_char: char,
    keyval: u32,
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
    punct_spec: &str,
    script_spec: &str,
) -> Option<CommandHotkey> {
    if hotkey_matches(punct_spec, key_char, keyval, ctrl, alt, shift, super_key) {
        return Some(CommandHotkey::TogglePunctWidth);
    }
    if hotkey_matches(script_spec, key_char, keyval, ctrl, alt, shift, super_key) {
        return Some(CommandHotkey::ToggleOutputScript);
    }
    None
}

/// Builtin PageUp / PageDown plus user-configured extra keys
/// (commonly `-`/`=`, optionally `,`/`.` and `[`/`]`).
///
/// Returns `-1` = previous page, `+1` = next page. Runtime (not Wrapper) rewrites
/// these physical keys into `CommandEvent::FlipCandidatePage`.
pub fn page_turn_delta(
    key_char: char,
    keyval: u32,
    prev_keys: &[String],
    next_keys: &[String],
) -> Option<i32> {
    if is_builtin_page_prev(keyval) || matches_page_hotkey(key_char, keyval, prev_keys) {
        return Some(-1);
    }
    if is_builtin_page_next(keyval) || matches_page_hotkey(key_char, keyval, next_keys) {
        return Some(1);
    }
    None
}

fn is_builtin_page_prev(k: u32) -> bool {
    // Up 也翻上一页（与 GNOME/IBus 候选面板的「▲」按钮同义）。
    k == keyval::XK_PRIOR || k == keyval::XK_KP_PRIOR || k == keyval::XK_UP
}

fn is_builtin_page_next(k: u32) -> bool {
    // Down 也翻下一页（与候选面板的「▼」按钮同义）。
    k == keyval::XK_NEXT || k == keyval::XK_KP_NEXT || k == keyval::XK_DOWN
}

fn matches_page_hotkey(key_char: char, keyval: u32, keys: &[String]) -> bool {
    // 小键盘运算符（KP_Subtract 等）与主键盘 `-`/`=` 是不同物理键：
    // 翻页配置只认主键盘；小键盘走「先提交组合再输出符号」。
    if keyval::keypad_symbol_char(keyval).is_some() {
        return false;
    }
    keys.iter().any(|raw| {
        let key = raw.trim();
        if key.is_empty() {
            return false;
        }
        if key.chars().count() == 1 {
            let ch = key.chars().next().unwrap();
            return key_char == ch || (ch.is_ascii() && keyval == u32::from(ch));
        }
        match key.to_ascii_lowercase().as_str() {
            "page_up" | "pageup" | "prior" => is_builtin_page_prev(keyval),
            "page_down" | "pagedown" | "next" => is_builtin_page_next(keyval),
            "minus" | "hyphen" => key_char == '-' || keyval == keyval::XK_MINUS,
            "equal" | "equals" => key_char == '=' || keyval == keyval::XK_EQUAL,
            "comma" => key_char == ',' || keyval == keyval::XK_COMMA,
            "period" => key_char == '.' || keyval == keyval::XK_PERIOD,
            "bracketleft" | "bracket_left" => key_char == '[' || keyval == 0x005B,
            "bracketright" | "bracket_right" => key_char == ']' || keyval == 0x005D,
            _ => false,
        }
    })
}

/// Sparse ABI `hint` bit matching `AURI_HINT_PASSWORD`.
pub const ABI_HINT_PASSWORD: u32 = 1 << 0;
/// Sparse ABI `hint` bit matching `AURI_HINT_EMAIL`.
pub const ABI_HINT_EMAIL: u32 = 1 << 1;
/// Sparse ABI `hint` bit matching `AURI_HINT_URL`.
pub const ABI_HINT_URL: u32 = 1 << 3;
/// Sparse ABI `hint` bit matching `AURI_HINT_EXCLUSIVE` (platform safety).
pub const ABI_HINT_EXCLUSIVE: u32 = 1 << 6;

/// Host purposes that request temporary Direct (URL / Email fields).
pub fn is_host_direct_purpose(purpose: &str) -> bool {
    purpose == "email" || purpose == "url"
}

/// Sparse content-type carrier → ContextEvent (Runtime, not Wrapper).
/// Password hint is SecurityContextChanged(Secret); EMAIL/URL map to purpose
/// strings for temporary Direct overlay; otherwise PurposeChanged.
pub fn assemble_content_type(hint: u32, purpose: i32) -> ContextEvent {
    if hint & ABI_HINT_PASSWORD != 0 {
        ContextEvent::SecurityContextChanged {
            envelope: PrivacyEnvelope::Secret,
        }
    } else if hint & ABI_HINT_EMAIL != 0 {
        ContextEvent::PurposeChanged {
            purpose: "email".into(),
        }
    } else if hint & ABI_HINT_URL != 0 {
        ContextEvent::PurposeChanged {
            purpose: "url".into(),
        }
    } else {
        ContextEvent::PurposeChanged {
            purpose: match purpose {
                1 => "search".into(),
                2 => "terminal".into(),
                _ => "normal".into(),
            },
        }
    }
}

/// Exclusive-capture bit → platform safety event. Independent of Secret/Purpose.
pub fn assemble_platform_safety(hint: u32) -> ContextEvent {
    ContextEvent::PlatformSafetyChanged {
        exclusive_capture: hint & ABI_HINT_EXCLUSIVE != 0,
    }
}

/// Sparse ABI host-op states matching `AURI_HOST_OP_*`.
pub const ABI_HOST_OP_SUBMITTED: i32 = 0;
pub const ABI_HOST_OP_OBSERVED: i32 = 1;
pub const ABI_HOST_OP_REJECTED: i32 = 2;
pub const ABI_HOST_OP_UNKNOWN: i32 = 3;

/// Sparse ABI status matching `AURI_SUCCESS` / timeout / unavailable.
pub const ABI_STATUS_SUCCESS: i32 = 0;
pub const ABI_ERR_TIMEOUT: i32 = -5;
pub const ABI_ERR_UNAVAILABLE: i32 = -6;

/// Sparse host-outcome / presented-frame carrier → CoreEvent (Runtime, not Wrapper).
/// `Silent` is serial-table-only (Submitted) or a rejected present that must not ack.
#[derive(Debug, Clone, PartialEq)]
pub enum AssembledOutcome {
    Silent,
    Event(CoreEvent),
}

impl AssembledOutcome {
    pub fn into_event(self) -> Option<CoreEvent> {
        match self {
            AssembledOutcome::Silent => None,
            AssembledOutcome::Event(e) => Some(e),
        }
    }
}

/// INV-21: Observed → success; Rejected → failure; Unknown → Reconciliation;
/// Submitted stays in-flight and does not produce a CoreEvent.
pub fn assemble_host_outcome(serial: u64, state: i32) -> AssembledOutcome {
    match state {
        ABI_HOST_OP_OBSERVED => {
            AssembledOutcome::Event(CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome {
                serial: Serial(serial),
                success: true,
            }))
        }
        ABI_HOST_OP_REJECTED => {
            AssembledOutcome::Event(CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome {
                serial: Serial(serial),
                success: false,
            }))
        }
        ABI_HOST_OP_UNKNOWN => AssembledOutcome::Event(CoreEvent::Reconciliation(
            ReconciliationEvent::HostReobserveRequested,
        )),
        _ => AssembledOutcome::Silent,
    }
}

/// Presented-frame evidence: SUCCESS → observation (ack); TIMEOUT/UNAVAILABLE →
/// Unknown/Reconciliation (no ack); other errors → Silent (Rejected, no ack).
pub fn assemble_presented_frame(frame_id: u64, event_seq: u64, evidence: i32) -> AssembledOutcome {
    match evidence {
        ABI_STATUS_SUCCESS => AssembledOutcome::Event(CoreEvent::Outcome(
            OutcomeEvent::PresentedFrameObservation {
                frame_id: FrameId(frame_id),
                event_seq,
            },
        )),
        ABI_ERR_TIMEOUT | ABI_ERR_UNAVAILABLE => AssembledOutcome::Event(
            CoreEvent::Reconciliation(ReconciliationEvent::HostReobserveRequested),
        ),
        _ => AssembledOutcome::Silent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::CandidateEntry;

    #[test]
    fn composing_digit_miss_is_still_consumed() {
        // Composition Key Ownership：5 个候选时按 6/0 仍须 handled=true。
        let mut st = CompositionState::new();
        st.preedit = "gaoxing".chars().collect();
        let st = st.with_candidates(
            (0..5)
                .map(|i| CandidateEntry::new(format!("候{i}"), 1, i))
                .collect(),
        );
        let policy = EffectivePolicySnapshot::default();
        for (ch, kv) in [('6', 0x0036u32), ('0', 0x0030u32)] {
            let key = assemble_key(ch, kv, kv, Default::default(), false);
            assert!(
                determine_handled_key(&st, &key, &policy, CompositionRules::Phonetic),
                "组合中未命中数字 '{ch}' 必须由 IME 消费"
            );
        }
        let hit = assemble_key('1', 0x0031, 0x0031, Default::default(), false);
        assert!(determine_handled_key(
            &st,
            &hit,
            &policy,
            CompositionRules::Phonetic
        ));
    }

    #[test]
    fn table_idle_z_passes_through_and_composing_z_is_consumed() {
        let mut profile = crate::protocol::TableProfile::default();
        profile.z_behavior = crate::protocol::config::ZBehavior::Passthrough;
        let rules = CompositionRules::Table(profile);
        let policy = EffectivePolicySnapshot::default();
        let z = assemble_key('z', 0x007a, 0x007a, Default::default(), false);
        assert!(!determine_handled_key(
            &CompositionState::new(),
            &z,
            &policy,
            rules
        ));
        let mut composing = CompositionState::new();
        composing.preedit = "a".chars().collect();
        assert!(determine_handled_key(&composing, &z, &policy, rules));
    }

    #[test]
    fn idle_digit_is_not_consumed() {
        let st = CompositionState::new();
        let policy = EffectivePolicySnapshot::default();
        let key = assemble_key('1', 0x0031, 0x0031, Default::default(), false);
        assert!(!determine_handled_key(
            &st,
            &key,
            &policy,
            CompositionRules::Phonetic
        ));
    }

    #[test]
    fn composing_space_is_always_consumed_even_with_empty_per_char_candidates() {
        use crate::protocol::event::InputDisposition;
        use crate::protocol::runtime::TemporalSnapshot;
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        use crate::runtime::transaction::fact_transition;
        use crate::state::Command;

        let mut st = CompositionState::new();
        st.preedit = "shng".chars().collect();
        st.accumulated_chars = vec!["上".into()];
        st.remaining_syllables = vec!["hng".into()];
        st.segment_model = SegmentModel::new().freeze(Span::new(0, 1), SpanSource::UserSelection);
        assert!(st.is_per_char_selecting());
        assert!(!st.has_active_candidates());

        let policy = EffectivePolicySnapshot::default();
        let space = assemble_key(' ', XK_SPACE, XK_SPACE, Default::default(), false);
        assert!(
            determine_handled_key(&st, &space, &policy, CompositionRules::Phonetic),
            "组合期间即使候选为空，空格也必须由 IME 消费，不得透传给宿主"
        );
        let ft = fact_transition(
            &st,
            &CoreEvent::Key(space),
            &policy,
            &TemporalSnapshot::default(),
        );
        assert_ne!(
            ft.disposition,
            InputDisposition::PassedThrough,
            "组合期间空格不得判为 PassedThrough"
        );
        assert!(ft.effects.contains(&Command::Commit("上hng".into())));
        assert!(!ft
            .effects
            .iter()
            .any(|c| matches!(c, Command::ForwardKey(_))));
        assert!(ft.state.preedit.is_empty());
    }

    #[test]
    fn composing_keypad_operator_is_consumed() {
        use crate::runtime::keyval::XK_KP_ADD;
        let mut st = CompositionState::new();
        st.preedit = "ni".chars().collect();
        let st = st.with_candidates(vec![CandidateEntry::new("你", 1, 0).with_consumed_end(2)]);
        let policy = EffectivePolicySnapshot::default();
        // key_char 未译出时仍须认领，避免透传把 '+' 插到组合文字前。
        let key = assemble_key('\0', XK_KP_ADD, XK_KP_ADD, Default::default(), false);
        assert!(
            determine_handled_key(&st, &key, &policy, CompositionRules::Phonetic),
            "组合中 KP_Add 必须由 IME 消费"
        );
    }

    #[test]
    fn password_hint_is_secret_security_event() {
        let e = assemble_content_type(ABI_HINT_PASSWORD, 0);
        assert!(matches!(
            e,
            ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret
            }
        ));
    }

    #[test]
    fn email_hint_is_purpose_email() {
        let e = assemble_content_type(ABI_HINT_EMAIL, 0);
        assert_eq!(
            e,
            ContextEvent::PurposeChanged {
                purpose: "email".into()
            }
        );
        assert!(is_host_direct_purpose("email"));
    }

    #[test]
    fn url_hint_is_purpose_url() {
        let e = assemble_content_type(ABI_HINT_URL, 0);
        assert_eq!(
            e,
            ContextEvent::PurposeChanged {
                purpose: "url".into()
            }
        );
        assert!(is_host_direct_purpose("url"));
    }

    #[test]
    fn password_hint_outranks_email_url() {
        let e = assemble_content_type(ABI_HINT_PASSWORD | ABI_HINT_EMAIL | ABI_HINT_URL, 0);
        assert!(matches!(
            e,
            ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret
            }
        ));
    }

    #[test]
    fn search_purpose_is_purpose_changed() {
        let e = assemble_content_type(0, 1);
        assert_eq!(
            e,
            ContextEvent::PurposeChanged {
                purpose: "search".into()
            }
        );
        assert!(!is_host_direct_purpose("search"));
        assert!(!is_host_direct_purpose("normal"));
    }

    #[test]
    fn exclusive_hint_is_platform_safety_not_secret() {
        let e = assemble_platform_safety(ABI_HINT_EXCLUSIVE);
        assert_eq!(
            e,
            ContextEvent::PlatformSafetyChanged {
                exclusive_capture: true
            }
        );
        let primary = assemble_content_type(ABI_HINT_EXCLUSIVE, 0);
        assert_eq!(
            primary,
            ContextEvent::PurposeChanged {
                purpose: "normal".into()
            }
        );
        let both = assemble_content_type(ABI_HINT_PASSWORD | ABI_HINT_EXCLUSIVE, 0);
        assert!(matches!(
            both,
            ContextEvent::SecurityContextChanged {
                envelope: PrivacyEnvelope::Secret
            }
        ));
        assert_eq!(
            assemble_platform_safety(0),
            ContextEvent::PlatformSafetyChanged {
                exclusive_capture: false
            }
        );
    }

    #[test]
    fn observed_is_success_outcome_not_unknown() {
        let e = assemble_host_outcome(9, ABI_HOST_OP_OBSERVED)
            .into_event()
            .unwrap();
        assert!(matches!(
            e,
            CoreEvent::Outcome(OutcomeEvent::HostOperationOutcome {
                serial: Serial(9),
                success: true
            })
        ));
    }

    #[test]
    fn unknown_is_reconciliation_not_flattened_reject() {
        let e = assemble_host_outcome(9, ABI_HOST_OP_UNKNOWN)
            .into_event()
            .unwrap();
        assert!(matches!(
            e,
            CoreEvent::Reconciliation(ReconciliationEvent::HostReobserveRequested)
        ));
        assert!(!matches!(
            assemble_host_outcome(9, ABI_HOST_OP_REJECTED).into_event(),
            Some(CoreEvent::Reconciliation(_))
        ));
    }

    #[test]
    fn submitted_is_silent() {
        assert!(assemble_host_outcome(1, ABI_HOST_OP_SUBMITTED)
            .into_event()
            .is_none());
    }

    #[test]
    fn assemble_key_maps_shift_digit_to_at() {
        let k = assemble_key(
            '2',
            0x32,
            0x32,
            KeyModifiers {
                shift: true,
                ..KeyModifiers::none()
            },
            false,
        );
        assert_eq!(k.key_char, '@');
        let letter = assemble_key(
            'a',
            0x61,
            0x61,
            KeyModifiers {
                shift: true,
                ..KeyModifiers::none()
            },
            false,
        );
        assert_eq!(
            letter.key_char, 'a',
            "字母不上档；大小写由 Overlay xor(L,S) 决定"
        );
    }

    #[test]
    fn presented_timeout_is_reobserve_not_ack() {
        let e = assemble_presented_frame(4, 1, ABI_ERR_TIMEOUT)
            .into_event()
            .unwrap();
        assert!(matches!(
            e,
            CoreEvent::Reconciliation(ReconciliationEvent::HostReobserveRequested)
        ));
        assert!(matches!(
            assemble_presented_frame(4, 1, ABI_STATUS_SUCCESS).into_event(),
            Some(CoreEvent::Outcome(
                OutcomeEvent::PresentedFrameObservation { .. }
            ))
        ));
    }

    #[test]
    fn command_hotkey_shift_space_toggles_punct_width() {
        assert_eq!(
            command_hotkey(
                ' ',
                XK_SPACE,
                false,
                false,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            Some(CommandHotkey::TogglePunctWidth)
        );
        assert_eq!(
            command_hotkey(
                '\0',
                XK_SPACE,
                false,
                false,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            Some(CommandHotkey::TogglePunctWidth)
        );
        assert_eq!(
            command_hotkey(
                ' ',
                XK_SPACE,
                true,
                false,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None,
            "Ctrl+Shift+Space is not default punct-width"
        );
        assert_eq!(
            command_hotkey(
                ' ',
                XK_SPACE,
                false,
                false,
                false,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None,
            "bare Space is commit, not punct-width"
        );
        assert_eq!(
            command_hotkey(
                ' ',
                XK_SPACE,
                false,
                true,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None,
            "Alt+Shift+Space is not default punct-width"
        );
        assert_eq!(
            command_hotkey(
                '.',
                XK_PERIOD,
                true,
                false,
                false,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None,
            "old Ctrl+. is not the default after Shift+Space"
        );
    }

    #[test]
    fn command_hotkey_ctrl_shift_f_toggles_output_script() {
        assert_eq!(
            command_hotkey(
                'f',
                XK_F,
                true,
                false,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            Some(CommandHotkey::ToggleOutputScript)
        );
        assert_eq!(
            command_hotkey(
                'F',
                XK_F_UPPER,
                true,
                false,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            Some(CommandHotkey::ToggleOutputScript)
        );
        assert_eq!(
            command_hotkey(
                'f',
                XK_F,
                true,
                false,
                false,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None,
            "Ctrl+F without Shift is not 简/繁"
        );
        assert_eq!(
            command_hotkey(
                'f',
                XK_F,
                false,
                false,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None
        );
    }

    #[test]
    fn parse_hotkey_requires_non_shift_modifier_except_shift_space() {
        assert!(parse_hotkey("shift+space").is_some());
        assert!(parse_hotkey("ctrl+period").is_some());
        assert!(parse_hotkey("ctrl+shift+f").is_some());
        assert!(parse_hotkey("shift+f").is_none());
        assert!(parse_hotkey("space").is_none());
        assert!(parse_hotkey("f").is_none());
        assert!(parse_hotkey("").is_none());
        assert!(parse_hotkey("ctrl+unknownkey").is_none());
    }

    #[test]
    fn command_hotkey_respects_rebound_spec() {
        assert_eq!(
            command_hotkey(
                ',',
                0x002C,
                true,
                false,
                false,
                false,
                "ctrl+comma",
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            Some(CommandHotkey::TogglePunctWidth)
        );
        assert_eq!(
            command_hotkey(
                '.',
                XK_PERIOD,
                true,
                false,
                false,
                false,
                "ctrl+comma",
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None,
            "old Ctrl+. must not fire after rebind"
        );
        assert_eq!(
            command_hotkey(
                'j',
                0x6A,
                true,
                false,
                true,
                false,
                DEFAULT_HOTKEY_PUNCT_WIDTH,
                "ctrl+shift+j",
            ),
            Some(CommandHotkey::ToggleOutputScript)
        );
        assert_eq!(
            command_hotkey(
                ' ',
                XK_SPACE,
                false,
                false,
                true,
                false,
                "",
                DEFAULT_HOTKEY_OUTPUT_SCRIPT,
            ),
            None,
            "empty punct binding disables Shift+Space"
        );
        assert_eq!(
            command_hotkey(
                ' ',
                XK_SPACE,
                false,
                false,
                true,
                false,
                "shift+space",
                "shift+space",
            ),
            Some(CommandHotkey::TogglePunctWidth),
            "duplicate specs: punct-width wins"
        );
    }

    #[test]
    fn page_turn_delta_builtin_page_keys() {
        assert_eq!(page_turn_delta('\0', XK_PRIOR, &[], &[]), Some(-1));
        assert_eq!(page_turn_delta('\0', XK_NEXT, &[], &[]), Some(1));
        assert_eq!(page_turn_delta('\0', XK_KP_PRIOR, &[], &[]), Some(-1));
        assert_eq!(page_turn_delta('\0', XK_KP_NEXT, &[], &[]), Some(1));
        assert_eq!(page_turn_delta('a', 0x61, &[], &[]), None);
    }

    #[test]
    fn page_turn_delta_configurable_minus_equal() {
        let prev = vec!["-".into()];
        let next = vec!["=".into()];
        assert_eq!(page_turn_delta('-', 0x2d, &prev, &next), Some(-1));
        assert_eq!(page_turn_delta('=', 0x3d, &prev, &next), Some(1));
        assert_eq!(page_turn_delta('-', 0x2d, &[], &[]), None);
        assert_eq!(
            page_turn_delta('\0', XK_PRIOR, &["Page_Up".into()], &[]),
            Some(-1)
        );
        // 小键盘 − / = 不得被主键盘翻页配置吞掉（即便 key_char 已译成 '-'/'='）。
        assert_eq!(
            page_turn_delta('-', keyval::XK_KP_SUBTRACT, &prev, &next),
            None
        );
        assert_eq!(
            page_turn_delta('=', keyval::XK_KP_EQUAL, &prev, &next),
            None
        );
        assert_eq!(
            page_turn_delta('-', keyval::XK_KP_SUBTRACT, &["minus".into()], &[]),
            None
        );
    }

    #[test]
    fn page_turn_delta_configurable_square_brackets() {
        let prev = vec!["[".into()];
        let next = vec!["]".into()];
        assert_eq!(page_turn_delta('[', 0x5b, &prev, &next), Some(-1));
        assert_eq!(page_turn_delta(']', 0x5d, &prev, &next), Some(1));
        assert_eq!(page_turn_delta('[', 0x5b, &[], &[]), None);
        assert_eq!(page_turn_delta('\0', 0x5b, &prev, &next), Some(-1));
        assert_eq!(
            page_turn_delta('\0', 0x5b, &["bracketleft".into()], &[]),
            Some(-1)
        );
        assert_eq!(
            page_turn_delta('\0', 0x5d, &[], &["bracketright".into()]),
            Some(1)
        );
    }
}
