//! PolicyEvaluator — sole producer of `EffectivePolicySnapshot`.
//!
//! Amendment 0001: PolicyEvaluator resolves permissions; it does not emit
//! `InferencePlan` and does not write `CoreState`. `Constraints` remains a
//! derived projection for `CapabilityService::filter` (GPU / latency).

use crate::protocol::capability::Constraints;
use crate::protocol::context::ContextSnapshot;
use crate::protocol::epoch::{AppContextKey, EffectivePolicyEpoch, PrivacyEnvelope};
use crate::protocol::hardware::{HardwareGateSnapshot, ThermalState};
use crate::protocol::runtime::{EffectivePolicySnapshot, RuntimeSnapshot};

/// Policy engine — fuses capability × config × context × hardware.
pub struct PolicyEngine {
    max_latency_ms: u16,
    allow_network: bool,
    allow_gpu: bool,
    privacy_mode: bool,
}

impl PolicyEngine {
    pub fn new() -> Self {
        Self {
            max_latency_ms: 50,
            allow_network: true,
            allow_gpu: true,
            privacy_mode: false,
        }
    }

    pub fn max_latency_ms(&self) -> u16 {
        self.max_latency_ms
    }

    /// Resolve immutable Effective Policy for one transition.
    ///
    /// Extra hardware / battery / allow_cloud inputs remain until those facts
    /// live on the three protocol snapshots. They do not make PolicyEvaluator
    /// a plan builder.
    pub fn evaluate(
        &self,
        hardware: &HardwareGateSnapshot,
        runtime: &RuntimeSnapshot,
        context: Option<&ContextSnapshot>,
        battery_threshold: f32,
        allow_cloud: bool,
    ) -> EffectivePolicySnapshot {
        let hard_ok = hardware.hard_gate_ok(battery_threshold);
        let password = context.map(|c| c.host.is_password_field()).unwrap_or(false);
        let exclusive = context
            .map(|c| c.host.is_exclusive_capture())
            .unwrap_or(false);
        let context_fail_closed = context.map(|c| c.requires_fail_closed()).unwrap_or(false);
        let envelope = if password {
            PrivacyEnvelope::Secret
        } else if self.privacy_mode {
            PrivacyEnvelope::Restricted
        } else {
            PrivacyEnvelope::Normal
        };
        let secret = envelope.is_secret();
        let caps_on = context
            .and_then(|c| c.keyboard.lock_keys.caps_lock)
            .unwrap_or(false);
        let enhancement_closed = secret || context_fail_closed || envelope.forbids_network();
        let cloud = self.allow_network
            && allow_cloud
            && !envelope.forbids_network()
            && hard_ok
            && runtime.capabilities.has_cloud
            && !context_fail_closed
            && !secret;

        EffectivePolicySnapshot {
            epoch: EffectivePolicyEpoch(0),
            privacy_envelope: envelope,
            app_context_key: AppContextKey::default(),
            neural_allowed: runtime.capabilities.has_neural && !enhancement_closed,
            cloud_allowed: cloud,
            learning_allowed: !envelope.forbids_learning() && !context_fail_closed,
            memory_allowed: !secret && !context_fail_closed,
            candidates_allowed: !secret && !exclusive,
            diagnostics_text_allowed: !secret,
            network_allowed: cloud,
            // Caps is KeyboardContext, not Secret. Engagement stays; Chinese
            // and ToggleInputMode are forbidden while the lamp is Known(true).
            chinese_composition_allowed: !secret && !exclusive && !caps_on,
            input_mode_toggle_allowed: !secret && !exclusive && !caps_on,
        }
    }

    /// Legacy projection for CapabilityService.filter. Not the PolicyEvaluator identity.
    pub fn project_constraints(
        &self,
        policy: &EffectivePolicySnapshot,
        hardware: &HardwareGateSnapshot,
        runtime: &RuntimeSnapshot,
    ) -> Constraints {
        let thermal_critical = matches!(hardware.thermal, Some(ThermalState::Critical));
        Constraints {
            max_latency_ms: self.max_latency_ms,
            allow_network: policy.network_allowed,
            allow_gpu: self.allow_gpu && runtime.resource_budget.allow_gpu && !thermal_critical,
            privacy_mode: policy.privacy_envelope != PrivacyEnvelope::Normal,
        }
    }

    pub fn set_max_latency(&mut self, ms: u16) {
        self.max_latency_ms = ms;
    }

    pub fn set_privacy_mode(&mut self, enabled: bool) {
        self.privacy_mode = enabled;
    }

    pub fn set_allow_network(&mut self, enabled: bool) {
        self.allow_network = enabled;
    }
}

impl Default for PolicyEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::context::{ContextFreshness, HostContext, TextContext};
    use crate::protocol::epoch::{ContextEpoch, FocusGeneration};

    fn rt_cloud() -> RuntimeSnapshot {
        let mut rt = RuntimeSnapshot::default();
        rt.capabilities.has_cloud = true;
        rt.capabilities.has_neural = true;
        rt.resource_budget.allow_gpu = true;
        rt
    }

    fn eval(
        p: &PolicyEngine,
        hw: &HardwareGateSnapshot,
        rt: &RuntimeSnapshot,
        ctx: Option<&ContextSnapshot>,
        allow_cloud: bool,
    ) -> (EffectivePolicySnapshot, Constraints) {
        let policy = p.evaluate(hw, rt, ctx, 0.15, allow_cloud);
        let constraints = p.project_constraints(&policy, hw, rt);
        (policy, constraints)
    }

    fn password_unknown() -> ContextSnapshot {
        let mut host = HostContext::default();
        host.privacy_flags = HostContext::PRIVACY_PASSWORD;
        ContextSnapshot::new(
            ContextEpoch(0),
            FocusGeneration(0),
            0,
            ContextFreshness::Unknown,
            host,
            TextContext::default(),
        )
    }

    fn password_fresh() -> ContextSnapshot {
        let mut host = HostContext::default();
        host.privacy_flags = HostContext::PRIVACY_PASSWORD;
        ContextSnapshot::new(
            ContextEpoch(0),
            FocusGeneration(0),
            0,
            ContextFreshness::Fresh,
            host,
            TextContext::default(),
        )
    }

    #[test]
    fn default_policy_is_open_effective_policy() {
        let p = PolicyEngine::new();
        let (snap, c) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            None,
            true,
        );
        assert!(!snap.is_secret());
        assert!(snap.cloud_allowed);
        assert!(snap.neural_allowed);
        assert!(snap.candidates_allowed);
        assert_eq!(c.max_latency_ms, 50);
        assert!(c.allow_network);
        assert!(c.allow_gpu);
        assert!(!c.privacy_mode);
    }

    #[test]
    fn low_battery_disables_network_not_candidates() {
        let p = PolicyEngine::new();
        let hw = HardwareGateSnapshot {
            battery_level: Some(0.05),
            thermal: None,
        };
        let (snap, _) = eval(&p, &hw, &rt_cloud(), None, true);
        assert!(
            !snap.cloud_allowed,
            "A14：电量 < 阈值 → 禁云端（Hard Gate）"
        );
        assert!(snap.candidates_allowed);
        let c = p.project_constraints(&snap, &hw, &rt_cloud());
        assert!(c.allow_gpu, "非临界热不涉 GPU");
    }

    #[test]
    fn thermal_critical_disables_gpu_and_network() {
        let p = PolicyEngine::new();
        let hw = HardwareGateSnapshot {
            battery_level: Some(0.9),
            thermal: Some(ThermalState::Critical),
        };
        let (snap, c) = eval(&p, &hw, &rt_cloud(), None, true);
        assert!(!c.allow_gpu, "A14：临界热 → 禁 GPU");
        assert!(!snap.cloud_allowed, "A14：临界热 → 禁云端");
        assert!(snap.candidates_allowed);
    }

    #[test]
    fn privacy_mode_is_restricted_not_secret() {
        let mut p = PolicyEngine::new();
        p.set_privacy_mode(true);
        let (snap, _) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            None,
            true,
        );
        assert_eq!(snap.privacy_envelope, PrivacyEnvelope::Restricted);
        assert!(!snap.cloud_allowed, "A14：隐私模式 → 禁云端");
        assert!(snap.candidates_allowed, "Restricted still allows composing");
        assert!(!snap.is_secret());
    }

    #[test]
    fn cloud_permission_false_disables_network() {
        let p = PolicyEngine::new();
        let (snap, _) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            None,
            false,
        );
        assert!(
            !snap.cloud_allowed,
            "A14：privacy.allow_cloud=false → 禁云端"
        );
    }

    #[test]
    fn policy_mutations_take_effect() {
        let mut p = PolicyEngine::new();
        p.set_max_latency(20);
        p.set_privacy_mode(true);
        p.set_allow_network(false);
        let (snap, c) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            None,
            true,
        );
        assert_eq!(c.max_latency_ms, 20);
        assert!(c.privacy_mode);
        assert!(!snap.network_allowed);
    }

    #[test]
    fn password_unknown_is_secret_fail_closed() {
        let p = PolicyEngine::new();
        let ctx = password_unknown();
        let (snap, _) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            Some(&ctx),
            true,
        );
        assert!(snap.is_secret());
        assert!(!snap.cloud_allowed);
        assert!(!snap.neural_allowed);
        assert!(!snap.candidates_allowed);
        assert!(!snap.diagnostics_text_allowed);
    }

    #[test]
    fn password_fresh_is_still_secret() {
        let p = PolicyEngine::new();
        let ctx = password_fresh();
        assert!(
            !ctx.requires_fail_closed(),
            "Fresh password is Secret even when freshness is not fail-closed"
        );
        let (snap, _) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            Some(&ctx),
            true,
        );
        assert!(snap.is_secret());
        assert!(!snap.candidates_allowed);
        assert!(!snap.cloud_allowed);
        assert!(!snap.diagnostics_text_allowed);
    }

    #[test]
    fn capabilities_without_cloud_disable_network() {
        let p = PolicyEngine::new();
        let rt = RuntimeSnapshot::default();
        let (snap, _) = eval(&p, &HardwareGateSnapshot::unknown(), &rt, None, true);
        assert!(!snap.cloud_allowed, "D4：能力快照 has_cloud=false → 禁云端");
    }

    fn exclusive_fresh() -> ContextSnapshot {
        let mut host = HostContext::default();
        host.platform_hints = HostContext::HINT_EXCLUSIVE_CAPTURE;
        ContextSnapshot::new(
            ContextEpoch(0),
            FocusGeneration(0),
            0,
            ContextFreshness::Fresh,
            host,
            TextContext::default(),
        )
    }

    #[test]
    fn exclusive_capture_suppresses_engagement_not_secret() {
        let p = PolicyEngine::new();
        let ctx = exclusive_fresh();
        let (snap, _) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            Some(&ctx),
            true,
        );
        assert!(!snap.is_secret());
        assert!(snap.suppresses_ime_engagement());
        assert!(!snap.candidates_allowed);
        assert!(snap.neural_allowed, "exclusive is safety, not Secret");
        assert!(snap.cloud_allowed);
    }

    fn caps_lamp_on() -> ContextSnapshot {
        let mut snap = ContextSnapshot::new(
            ContextEpoch(0),
            FocusGeneration(0),
            0,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        snap.keyboard.lock_keys.caps_lock = Some(true);
        snap
    }

    #[test]
    fn caps_lamp_forbids_chinese_and_mode_toggle_not_engagement() {
        let p = PolicyEngine::new();
        let ctx = caps_lamp_on();
        let (snap, _) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            Some(&ctx),
            true,
        );
        assert!(!snap.is_secret());
        assert!(!snap.suppresses_ime_engagement());
        assert!(snap.candidates_allowed);
        assert!(!snap.chinese_composition_allowed);
        assert!(!snap.input_mode_toggle_allowed);
        assert!(snap.latin_overlay_active());
    }

    #[test]
    fn caps_lamp_unknown_does_not_invent_overlay() {
        let p = PolicyEngine::new();
        let ctx = ContextSnapshot::new(
            ContextEpoch(0),
            FocusGeneration(0),
            0,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        assert!(ctx.keyboard.lock_keys.caps_lock.is_none());
        let (snap, _) = eval(
            &p,
            &HardwareGateSnapshot::unknown(),
            &rt_cloud(),
            Some(&ctx),
            true,
        );
        assert!(snap.chinese_composition_allowed);
        assert!(snap.input_mode_toggle_allowed);
        assert!(!snap.latin_overlay_active());
    }
}
