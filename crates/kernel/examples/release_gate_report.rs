//! P5-C release-gate report entry point.
//!
//! Environment:
//!   AURI_GATE_CONFIG              config overlay (default: config/config.toml)
//!   AURI_GATE_MODEL_LICENSE_OK    0|1 (default 0)
//!   AURI_GATE_ANCHOR_MUTATION
//!   AURI_GATE_DISPLAY_ANCHOR_MISMATCH
//!   AURI_GATE_ASYNC_SYNC_MUTATION
//!   AURI_GATE_STALE_SUGGESTION
//!   AURI_GATE_ACTION_TARGET_MISMATCH

use std::env;
use std::fs;

use auri_config::{CoreConfig, CoreConfigParse};
use kernel::release_gate::{evaluate, ReleaseGateCounters, ReleaseGateFailure, ReleaseGatePolicy};

fn value(name: &str) -> u64 {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn main() {
    let config_path =
        env::var("AURI_GATE_CONFIG").unwrap_or_else(|_| "config/config.toml".to_string());
    let config = fs::read_to_string(&config_path)
        .ok()
        .and_then(|text| CoreConfig::from_toml_str(&text).ok())
        .unwrap_or_default();
    let license_ok = env::var("AURI_GATE_MODEL_LICENSE_OK")
        .ok()
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes"));
    let counters = ReleaseGateCounters {
        anchor_mutation_violation_count: value("AURI_GATE_ANCHOR_MUTATION"),
        display_anchor_identity_mismatch: value("AURI_GATE_DISPLAY_ANCHOR_MISMATCH"),
        async_sync_frame_mutation: value("AURI_GATE_ASYNC_SYNC_MUTATION"),
        stale_suggestion_applied: value("AURI_GATE_STALE_SUGGESTION"),
        action_target_mismatch: value("AURI_GATE_ACTION_TARGET_MISMATCH"),
    };
    let report = evaluate(
        counters,
        ReleaseGatePolicy::from_config(&config, license_ok),
    );
    println!("release_gate_config={config_path}");
    println!("release_gate_license_ok={license_ok}");
    println!("release_gate_passed={}", report.passed);
    println!("release_gate_counters={:?}", report.counters);
    if report.failures.is_empty() {
        println!("release_gate_failures=[]");
    } else {
        let names: Vec<&str> = report
            .failures
            .iter()
            .map(|failure| match failure {
                ReleaseGateFailure::AnchorMutation => "anchor_mutation",
                ReleaseGateFailure::DisplayAnchorMismatch => "display_anchor_identity_mismatch",
                ReleaseGateFailure::AsyncSyncMutation => "async_sync_frame_mutation",
                ReleaseGateFailure::StaleSuggestion => "stale_suggestion_applied",
                ReleaseGateFailure::ActionTargetMismatch => "action_target_mismatch",
                ReleaseGateFailure::PrivacyCloudLeak => "privacy_cloud_leak",
                ReleaseGateFailure::MissingModelLicense => "missing_model_license",
            })
            .collect();
        println!("release_gate_failures={names:?}");
    }
    if !report.passed {
        std::process::exit(1);
    }
}
