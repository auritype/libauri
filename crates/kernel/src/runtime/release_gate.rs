//! P5-C release-gate report: invariant counters + privacy/license checks.
//!
//! This is a pure report builder. It does not enable/disable anything; callers
//! feed live counters and the effective config snapshot.

use crate::protocol::config::CoreConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReleaseGateCounters {
    pub anchor_mutation_violation_count: u64,
    pub display_anchor_identity_mismatch: u64,
    pub async_sync_frame_mutation: u64,
    pub stale_suggestion_applied: u64,
    pub action_target_mismatch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseGateFailure {
    AnchorMutation,
    DisplayAnchorMismatch,
    AsyncSyncMutation,
    StaleSuggestion,
    ActionTargetMismatch,
    PrivacyCloudLeak,
    MissingModelLicense,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseGateReport {
    pub passed: bool,
    pub counters: ReleaseGateCounters,
    pub failures: Vec<ReleaseGateFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseGatePolicy {
    pub cloud_enabled: bool,
    pub privacy_allow_cloud: bool,
    pub privacy_mode: bool,
    pub local_model_configured: bool,
    pub model_license_ok: bool,
}

impl ReleaseGatePolicy {
    pub fn from_config(config: &CoreConfig, model_license_ok: bool) -> Self {
        Self {
            cloud_enabled: config.llm.enabled,
            privacy_allow_cloud: config.privacy.allow_cloud,
            privacy_mode: config.privacy.allow_local && !config.privacy.allow_cloud,
            local_model_configured: config
                .fast_filter_model_path
                .as_deref()
                .is_some_and(|path| !path.is_empty())
                || config
                    .fallback
                    .local_model_path
                    .as_deref()
                    .is_some_and(|path| !path.is_empty()),
            model_license_ok,
        }
    }
}

pub fn evaluate(counters: ReleaseGateCounters, policy: ReleaseGatePolicy) -> ReleaseGateReport {
    let mut failures = Vec::new();
    if counters.anchor_mutation_violation_count != 0 {
        failures.push(ReleaseGateFailure::AnchorMutation);
    }
    if counters.display_anchor_identity_mismatch != 0 {
        failures.push(ReleaseGateFailure::DisplayAnchorMismatch);
    }
    if counters.async_sync_frame_mutation != 0 {
        failures.push(ReleaseGateFailure::AsyncSyncMutation);
    }
    if counters.stale_suggestion_applied != 0 {
        failures.push(ReleaseGateFailure::StaleSuggestion);
    }
    if counters.action_target_mismatch != 0 {
        failures.push(ReleaseGateFailure::ActionTargetMismatch);
    }
    if policy.cloud_enabled && (!policy.privacy_allow_cloud || policy.privacy_mode) {
        failures.push(ReleaseGateFailure::PrivacyCloudLeak);
    }
    if policy.local_model_configured && !policy.model_license_ok {
        failures.push(ReleaseGateFailure::MissingModelLicense);
    }
    ReleaseGateReport {
        passed: failures.is_empty(),
        counters,
        failures,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean_policy() -> ReleaseGatePolicy {
        ReleaseGatePolicy {
            cloud_enabled: false,
            privacy_allow_cloud: false,
            privacy_mode: true,
            local_model_configured: false,
            model_license_ok: false,
        }
    }

    #[test]
    fn clean_counters_and_local_only_pass() {
        let report = evaluate(ReleaseGateCounters::default(), clean_policy());
        assert!(report.passed, "{report:?}");
        assert!(report.failures.is_empty());
    }

    #[test]
    fn invariant_counters_fail_the_gate() {
        let counters = ReleaseGateCounters {
            anchor_mutation_violation_count: 1,
            display_anchor_identity_mismatch: 1,
            async_sync_frame_mutation: 1,
            stale_suggestion_applied: 1,
            action_target_mismatch: 1,
        };
        let report = evaluate(counters, clean_policy());
        assert!(!report.passed);
        assert_eq!(report.failures.len(), 5);
    }

    #[test]
    fn privacy_and_license_are_hard_gates() {
        let policy = ReleaseGatePolicy {
            cloud_enabled: true,
            privacy_allow_cloud: false,
            privacy_mode: true,
            local_model_configured: true,
            model_license_ok: false,
        };
        let report = evaluate(ReleaseGateCounters::default(), policy);
        assert!(!report.passed);
        assert!(report
            .failures
            .contains(&ReleaseGateFailure::PrivacyCloudLeak));
        assert!(report
            .failures
            .contains(&ReleaseGateFailure::MissingModelLicense));
    }
}
