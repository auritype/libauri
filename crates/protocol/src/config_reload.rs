//! Config hot-reload decision values — three domains × migration verdict.
//!
//! Pure decision logic (no IO / no engine). Given `ConfigImpact` and whether
//! a composition is active, produce [`ConfigReloadDecision`]. Re-decode
//! execution stays in Scheduler.

use serde::{Deserialize, Serialize};

use crate::config_binding::{CompositionMigrationResult, ConfigImpact};

/// 配置应用时机（§4.4 决策输出）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApplyTiming {
    /// 立即生效（NonSemantic / 无活跃组合的 CompositionSemantic 空态迁移）
    Immediate,
    /// 下一推理边界生效（InferenceOnly；CompositionState 不变）
    NextInference,
    /// 等 Commit / Clear 后切换（活跃组合中的 CompositionSemantic）
    Deferred,
}

/// Config 热更新决策（§4.4）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigReloadDecision {
    pub impact: ConfigImpact,
    pub timing: ApplyTiming,
    /// CompositionSemantic 的迁移裁决；其余影响域为 None
    pub migration: Option<CompositionMigrationResult>,
}

impl ConfigReloadDecision {
    /// §4.4 决策流（纯逻辑）
    ///
    /// - `NonSemantic` → 立即生效，无迁移；
    /// - `InferenceOnly` → 下一推理边界生效，CompositionState 不变，无迁移；
    /// - `CompositionSemantic`：
    ///   - 活跃组合 → Deferred，等 Commit / Clear；
    ///   - 无活跃组合 → Immediate + Migrated。
    pub fn decide(impact: ConfigImpact, has_active_composition: bool) -> Self {
        match impact {
            ConfigImpact::NonSemantic => Self {
                impact,
                timing: ApplyTiming::Immediate,
                migration: None,
            },
            ConfigImpact::InferenceOnly => Self {
                impact,
                timing: ApplyTiming::NextInference,
                migration: None,
            },
            ConfigImpact::OutputOnly => Self {
                impact,
                timing: ApplyTiming::Immediate,
                migration: None,
            },
            ConfigImpact::CompositionSemantic => {
                if has_active_composition {
                    Self {
                        impact,
                        timing: ApplyTiming::Deferred,
                        migration: Some(CompositionMigrationResult::Deferred),
                    }
                } else {
                    Self {
                        impact,
                        timing: ApplyTiming::Immediate,
                        migration: Some(CompositionMigrationResult::Migrated),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonsemantic_always_immediate() {
        for active in [false, true] {
            let d = ConfigReloadDecision::decide(ConfigImpact::NonSemantic, active);
            assert_eq!(d.timing, ApplyTiming::Immediate, "NonSemantic 立即生效");
            assert_eq!(d.migration, None, "NonSemantic 无迁移裁决");
        }
    }

    #[test]
    fn output_only_immediate_rerender() {
        for active in [false, true] {
            let d = ConfigReloadDecision::decide(ConfigImpact::OutputOnly, active);
            assert_eq!(
                d.timing,
                ApplyTiming::Immediate,
                "OutputOnly 立即 re-render"
            );
            assert_eq!(
                d.migration, None,
                "OutputOnly 无迁移裁决（CompositionState 不变）"
            );
        }
    }

    #[test]
    fn inference_only_next_inference() {
        for active in [false, true] {
            let d = ConfigReloadDecision::decide(ConfigImpact::InferenceOnly, active);
            assert_eq!(
                d.timing,
                ApplyTiming::NextInference,
                "InferenceOnly 下一推理边界"
            );
            assert_eq!(d.migration, None, "InferenceOnly CompositionState 不变");
        }
    }

    #[test]
    fn composition_semantic_active_defers() {
        let d = ConfigReloadDecision::decide(ConfigImpact::CompositionSemantic, true);
        assert_eq!(
            d.timing,
            ApplyTiming::Deferred,
            "活跃组合 → 等 Commit/Clear 后切换"
        );
        assert_eq!(d.migration, Some(CompositionMigrationResult::Deferred));
    }

    #[test]
    fn composition_semantic_idle_migrates_immediately() {
        let d = ConfigReloadDecision::decide(ConfigImpact::CompositionSemantic, false);
        assert_eq!(d.timing, ApplyTiming::Immediate, "无活跃组合 → 空态迁移");
        assert_eq!(d.migration, Some(CompositionMigrationResult::Migrated));
    }

    #[test]
    fn decision_serde_roundtrip() {
        let cases = [
            ConfigReloadDecision::decide(ConfigImpact::CompositionSemantic, true),
            ConfigReloadDecision::decide(ConfigImpact::InferenceOnly, false),
            ConfigReloadDecision::decide(ConfigImpact::NonSemantic, true),
        ];
        for d in cases {
            let json = serde_json::to_string(&d).unwrap();
            let back: ConfigReloadDecision = serde_json::from_str(&json).unwrap();
            assert_eq!(back, d);
        }
    }
}
