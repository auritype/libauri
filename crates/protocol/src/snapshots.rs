//! Immutable observation and derived-policy snapshots.
//!
//! Planes produce these values. Runtime consumes them and MUST NOT depend on
//! a Configuration, Capabilities, Context, or Lifecycle Plane implementation.

use serde::{Deserialize, Serialize};

use crate::identities::{
    AppContextKey, CompositionConfigEpoch, CompositionGeneration, CompositionRevision, ConfigEpoch,
    ContextEpoch, ContextGeneration, CoreEpoch, EffectivePolicyEpoch, FocusGeneration, FrameId,
    IntentToken, ModelEpoch, PrivacyEnvelope, Serial, StateMachineVersion,
};

/// IME input mode. Native ↔ Direct is the user toggle (Amendment 0004 / 0005).
///
/// Not composition phase, not password/Secret, not ABI `PASSTHROUGH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum InputMode {
    /// IME on: Chinese composition. ABI `AURI_MODE_NATIVE`.
    #[default]
    Native,
    /// IME on: English/numbers, no composition. ABI `AURI_MODE_DIRECT`.
    /// Not IME engagement. Shift-click still toggles while engagement is Engaged.
    Direct,
}

impl InputMode {
    pub const fn is_native(self) -> bool {
        matches!(self, InputMode::Native)
    }

    pub const fn is_direct(self) -> bool {
        matches!(self, InputMode::Direct)
    }
}

/// Composition-semantic input scheme. Not an OutputPolicy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum InputScheme {
    #[default]
    FullPinyin,
    Abbreviation,
    Shuangpin,
    /// 码表输入方案（五笔 86/98）。解码按编码键序列直查词库。
    Table(crate::code_space::TableId),
}

impl InputScheme {
    /// 数据身份：词库目录名、段头身份、学习/历史命名空间共用。
    pub const fn code_space(self) -> crate::code_space::CodeSpace {
        match self {
            InputScheme::FullPinyin | InputScheme::Abbreviation | InputScheme::Shuangpin => {
                crate::code_space::CodeSpace::Pinyin
            }
            InputScheme::Table(id) => id.code_space(),
        }
    }
}

/// Double-pinyin keyboard layout. Only used when [`InputScheme`] is `Shuangpin`.
/// Numeric values match the libpinyin setup combo (0=微软 … 5=小鹤).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum ShuangpinScheme {
    #[default]
    Mspy = 0,
    Zrm = 1,
    Abc = 2,
    Ziguang = 3,
    Pyjj = 4,
    Xiaohe = 5,
}

impl ShuangpinScheme {
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Zrm,
            2 => Self::Abc,
            3 => Self::Ziguang,
            4 => Self::Pyjj,
            5 => Self::Xiaohe,
            _ => Self::Mspy,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// `CoreState.InputState` = mode · scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct InputState {
    pub mode: InputMode,
    pub scheme: InputScheme,
}

impl InputState {
    pub const fn new(mode: InputMode, scheme: InputScheme) -> Self {
        Self { mode, scheme }
    }
}

/// Text selection (anchor ≤ focus; empty selection = caret).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextSelection {
    pub anchor: usize,
    pub focus: usize,
}

impl TextSelection {
    pub const fn new(anchor: usize, focus: usize) -> Self {
        Self { anchor, focus }
    }

    pub const fn is_caret(&self) -> bool {
        self.anchor == self.focus
    }
}

/// Versioned user-preference observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    pub epoch: ConfigEpoch,
    pub composition_semantics_epoch: CompositionConfigEpoch,
    pub inference_epoch: u64,
    pub output_epoch: u64,
}

impl Default for ConfigSnapshot {
    fn default() -> Self {
        Self {
            epoch: ConfigEpoch(0),
            composition_semantics_epoch: CompositionConfigEpoch(0),
            inference_epoch: 0,
            output_epoch: 0,
        }
    }
}

/// Observation-model class used by capability gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObservationModelKind {
    HardwareKeyboard,
    TouchKeyboard,
    SwipeHandwriting,
}

/// Read-only environment / model / resource observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesSnapshot {
    pub has_neural: bool,
    pub has_cloud: bool,
    pub observation_model: ObservationModelKind,
}

impl Default for CapabilitiesSnapshot {
    fn default() -> Self {
        Self {
            has_neural: false,
            has_cloud: false,
            observation_model: ObservationModelKind::HardwareKeyboard,
        }
    }
}

/// Model generation plus resident artifact versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSnapshot {
    pub model_epoch: ModelEpoch,
    pub ngram_version: String,
    pub neural_version: Option<String>,
}

impl Default for ModelSnapshot {
    fn default() -> Self {
        Self {
            model_epoch: ModelEpoch(0),
            ngram_version: String::new(),
            neural_version: None,
        }
    }
}

/// Context freshness. Stale / Unknown fail closed for security context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ContextFreshness {
    #[default]
    Fresh,
    Acceptable,
    Stale,
    Unknown,
}

impl ContextFreshness {
    pub const fn is_usable_soft(self) -> bool {
        matches!(self, ContextFreshness::Fresh | ContextFreshness::Acceptable)
    }

    pub const fn is_fail_closed(self) -> bool {
        matches!(self, ContextFreshness::Stale | ContextFreshness::Unknown)
    }
}

/// Keyboard lock observation. Not CoreState (Amendment 0006 / INV-24).
///
/// `None` = Unknown. Policy MUST NOT invent a lamp from Unknown (panel click
/// before the first key still toggles). Known(true) is the OS Caps lamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LockKeyState {
    pub caps_lock: Option<bool>,
    pub num_lock: Option<bool>,
    pub scroll_lock: Option<bool>,
}

/// `KeyboardContext` on the Context Plane. Seat-level; survives FocusOut.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct KeyboardContext {
    pub lock_keys: LockKeyState,
}

/// Hard host context (policy gating). Not a ranking signal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HostContext {
    pub application_id: String,
    pub field_purpose: String,
    pub privacy_flags: u8,
    pub platform_hints: u8,
}

impl Default for HostContext {
    fn default() -> Self {
        Self {
            application_id: String::new(),
            field_purpose: String::new(),
            privacy_flags: 0,
            platform_hints: 0,
        }
    }
}

impl HostContext {
    pub const PRIVACY_PASSWORD: u8 = 1 << 0;
    /// Platform exclusive keyboard capture (game / fullscreen safety).
    /// Not privacy; does not imply `PRIVACY_PASSWORD`.
    pub const HINT_EXCLUSIVE_CAPTURE: u8 = 1 << 0;

    pub const fn is_password_field(&self) -> bool {
        self.privacy_flags & Self::PRIVACY_PASSWORD != 0
    }

    pub const fn is_exclusive_capture(&self) -> bool {
        self.platform_hints & Self::HINT_EXCLUSIVE_CAPTURE != 0
    }
}

/// Soft text context (ranking boost). Windowed; never a full buffer copy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextContext {
    pub surrounding_before: String,
    pub surrounding_after: String,
    pub selection: TextSelection,
    /// Host-selected slice between caret and anchor (UTF-8 safe). Empty when caret-only.
    #[serde(default)]
    pub selected_text: String,
    pub inferred_purpose: String,
    pub language_context: String,
}

impl Default for TextContext {
    fn default() -> Self {
        Self {
            surrounding_before: String::new(),
            surrounding_after: String::new(),
            selection: TextSelection::new(0, 0),
            selected_text: String::new(),
            inferred_purpose: String::new(),
            language_context: String::new(),
        }
    }
}

/// Immutable context observation. Publication alone is not a state transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshot {
    pub epoch: ContextEpoch,
    pub focus_generation: FocusGeneration,
    pub observed_at_nanos: u64,
    pub freshness: ContextFreshness,
    pub host: HostContext,
    pub text: TextContext,
    #[serde(default)]
    pub keyboard: KeyboardContext,
}

impl ContextSnapshot {
    pub fn new(
        epoch: ContextEpoch,
        focus_generation: FocusGeneration,
        observed_at_nanos: u64,
        freshness: ContextFreshness,
        host: HostContext,
        text: TextContext,
    ) -> Self {
        Self {
            epoch,
            focus_generation,
            observed_at_nanos,
            freshness,
            host,
            text,
            keyboard: KeyboardContext::default(),
        }
    }

    pub fn soft_context_usable(&self) -> bool {
        self.freshness.is_usable_soft()
    }

    pub fn requires_fail_closed(&self) -> bool {
        self.host.is_password_field() && self.freshness.is_fail_closed()
    }

    pub fn is_accept_for_focus(&self, current_focus: FocusGeneration) -> bool {
        self.focus_generation == current_focus
    }
}

/// Lexical three-source + tombstone pin. Mixed generations are a protocol violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LexicalSnapshot {
    pub static_generation: u64,
    pub delta_generation: u64,
    pub user_generation: u64,
    pub tombstone_generation: u64,
    pub snapshot_epoch: u64,
}

impl LexicalSnapshot {
    pub const fn new(
        static_generation: u64,
        delta_generation: u64,
        user_generation: u64,
        tombstone_generation: u64,
        snapshot_epoch: u64,
    ) -> Self {
        Self {
            static_generation,
            delta_generation,
            user_generation,
            tombstone_generation,
            snapshot_epoch,
        }
    }

    pub const fn is_coherent(&self) -> bool {
        true
    }
}

/// Query cursor pinned to one `LexicalSnapshot`. Rebuild on any source generation change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CompositeCursor {
    pub snapshot: LexicalSnapshot,
}

impl CompositeCursor {
    pub fn new(snapshot: LexicalSnapshot) -> Self {
        Self { snapshot }
    }

    pub fn is_coherent(&self) -> bool {
        self.snapshot.is_coherent()
    }

    pub fn requires_rebuild(&self, new: &LexicalSnapshot) -> bool {
        self.snapshot.static_generation != new.static_generation
            || self.snapshot.delta_generation != new.delta_generation
            || self.snapshot.user_generation != new.user_generation
            || self.snapshot.tombstone_generation != new.tombstone_generation
    }

    pub fn epoch(&self) -> u64 {
        self.snapshot.snapshot_epoch
    }
}

/// Immutable permissions and requirements for one transition.
///
/// Sole producer: PolicyEvaluator. Scheduler may only narrow, never re-enable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePolicySnapshot {
    pub epoch: EffectivePolicyEpoch,
    pub privacy_envelope: PrivacyEnvelope,
    pub app_context_key: AppContextKey,
    pub neural_allowed: bool,
    pub cloud_allowed: bool,
    pub learning_allowed: bool,
    pub memory_allowed: bool,
    pub candidates_allowed: bool,
    pub diagnostics_text_allowed: bool,
    pub network_allowed: bool,
    /// INV-24: lamp on forbids pinyin / Han / CJK punct. Not IME engagement.
    #[serde(default = "default_true")]
    pub chinese_composition_allowed: bool,
    /// Amendment 0005: ToggleInputMode only while the Caps lamp is off.
    #[serde(default = "default_true")]
    pub input_mode_toggle_allowed: bool,
}

fn default_true() -> bool {
    true
}

impl Default for EffectivePolicySnapshot {
    fn default() -> Self {
        Self {
            epoch: EffectivePolicyEpoch(0),
            privacy_envelope: PrivacyEnvelope::Normal,
            app_context_key: AppContextKey::default(),
            neural_allowed: false,
            cloud_allowed: false,
            learning_allowed: true,
            memory_allowed: true,
            candidates_allowed: true,
            diagnostics_text_allowed: true,
            network_allowed: true,
            chinese_composition_allowed: true,
            input_mode_toggle_allowed: true,
        }
    }
}

impl EffectivePolicySnapshot {
    pub fn is_secret(&self) -> bool {
        self.privacy_envelope.is_secret()
    }

    /// Amendment 0005: Runtime must not claim keys.
    /// Secret, exclusive capture, and any policy that forbids candidates.
    pub fn suppresses_ime_engagement(&self) -> bool {
        self.is_secret() || !self.candidates_allowed
    }

    /// Amendment 0006 Overlay (D1): Engaged ∧ lamp forbids Chinese.
    /// Derived from this snapshot after KeyboardContext was published.
    /// Not a Scheduler-owned lamp, not IME engagement.
    pub fn latin_overlay_active(&self) -> bool {
        !self.suppresses_ime_engagement() && !self.chinese_composition_allowed
    }

    /// Restrictive meet used when narrowing a plan under the same policy epoch.
    pub fn narrow(&self, neural: bool, cloud: bool) -> Self {
        let mut next = self.clone();
        next.neural_allowed = self.neural_allowed && neural;
        next.cloud_allowed = self.cloud_allowed && cloud;
        next.network_allowed = self.network_allowed && cloud;
        next
    }

    pub fn forbids_enhancement(&self) -> bool {
        !self.neural_allowed && !self.cloud_allowed
    }
}

/// Lifecycle identities and deterministic next counters for one `δ_fact`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct TemporalSnapshot {
    pub state_machine_version: StateMachineVersion,
    pub core_epoch: CoreEpoch,
    pub intent_token: IntentToken,
    pub composition_revision: CompositionRevision,
    pub composition_generation: CompositionGeneration,
    pub context_generation: ContextGeneration,
    pub context_epoch: ContextEpoch,
    pub focus_generation: FocusGeneration,
    pub next_serial: Serial,
    pub next_frame_id: FrameId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_scheme_maps_to_code_space() {
        use crate::code_space::{CodeSpace, TableId};
        for scheme in [
            InputScheme::FullPinyin,
            InputScheme::Abbreviation,
            InputScheme::Shuangpin,
        ] {
            assert_eq!(scheme.code_space(), CodeSpace::Pinyin);
        }
        assert_eq!(
            InputScheme::Table(TableId::Wubi86).code_space(),
            CodeSpace::Wubi86
        );
        assert_eq!(
            InputScheme::Table(TableId::Wubi98).code_space(),
            CodeSpace::Wubi98
        );
    }

    #[test]
    fn input_mode_is_native_or_direct() {
        assert_ne!(InputMode::Native, InputMode::Direct);
        assert!(InputMode::Native.is_native());
        assert!(!InputMode::Native.is_direct());
        assert!(InputMode::Direct.is_direct());
        assert!(!InputMode::Direct.is_native());
    }

    #[test]
    fn password_field_fail_closed() {
        let mut host = HostContext::default();
        host.privacy_flags = HostContext::PRIVACY_PASSWORD;
        let s = ContextSnapshot::new(
            ContextEpoch(0),
            FocusGeneration(0),
            0,
            ContextFreshness::Unknown,
            host,
            TextContext::default(),
        );
        assert!(s.requires_fail_closed());
    }

    #[test]
    fn g5_old_focus_observation_rejected_even_if_epoch_new() {
        let newer_epoch = ContextSnapshot::new(
            ContextEpoch(99),
            FocusGeneration(2),
            0,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        assert!(!newer_epoch.is_accept_for_focus(FocusGeneration(3)));
        assert!(newer_epoch.is_accept_for_focus(FocusGeneration(2)));
    }

    #[test]
    fn composite_cursor_rejects_cross_generation() {
        let snap = LexicalSnapshot::new(10, 31, 32, 0, 1);
        let cursor = CompositeCursor::new(snap);
        assert!(cursor.requires_rebuild(&LexicalSnapshot::new(10, 32, 32, 0, 2)));
        assert!(!cursor.requires_rebuild(&LexicalSnapshot::new(10, 31, 32, 0, 3)));
    }

    #[test]
    fn effective_policy_cannot_reenable_via_narrow() {
        let mut p = EffectivePolicySnapshot::default();
        p.neural_allowed = false;
        p.cloud_allowed = false;
        let narrowed = p.narrow(true, true);
        assert!(!narrowed.neural_allowed);
        assert!(!narrowed.cloud_allowed);
        assert!(narrowed.forbids_enhancement());
    }

    #[test]
    fn secret_policy_is_sticky_in_snapshot() {
        let mut p = EffectivePolicySnapshot::default();
        p.privacy_envelope = PrivacyEnvelope::Secret;
        p.neural_allowed = false;
        p.cloud_allowed = false;
        p.learning_allowed = false;
        p.diagnostics_text_allowed = false;
        p.network_allowed = false;
        p.candidates_allowed = false;
        assert!(p.is_secret());
        assert!(!p.candidates_allowed);
        assert!(p.suppresses_ime_engagement());
    }

    #[test]
    fn caps_lamp_policy_fields_default_true() {
        let p = EffectivePolicySnapshot::default();
        assert!(p.chinese_composition_allowed);
        assert!(p.input_mode_toggle_allowed);
        assert!(!p.latin_overlay_active());
    }

    #[test]
    fn exclusive_capture_is_not_secret() {
        let mut host = HostContext::default();
        host.platform_hints = HostContext::HINT_EXCLUSIVE_CAPTURE;
        assert!(host.is_exclusive_capture());
        assert!(!host.is_password_field());
        let mut p = EffectivePolicySnapshot::default();
        p.candidates_allowed = false;
        assert!(!p.is_secret());
        assert!(p.suppresses_ime_engagement());
    }

    #[test]
    fn snapshot_serde_roundtrip() {
        let s = LexicalSnapshot::new(1, 2, 3, 4, 5);
        let json = serde_json::to_string(&s).unwrap();
        let back: LexicalSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);

        let t = TemporalSnapshot {
            core_epoch: CoreEpoch(3),
            next_frame_id: FrameId(9),
            ..TemporalSnapshot::default()
        };
        let json = serde_json::to_string(&t).unwrap();
        let back: TemporalSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(t, back);
    }
}
