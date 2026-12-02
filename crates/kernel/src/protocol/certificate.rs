//! Beam Frontier Stability Certificate 协议（G18，§4.5）：三态证书 + 实测门 + 轻量检查
//!
//! - **G18.1 三态**：`Valid / Invalid / Unknown`——Unknown = 「无法证明 Tier 2 安全」，
//!   Invalid = 「已证伪 Tier 2 安全」；确定性系统必须区分两者（Unknown ≠ Invalid，处理同为
//!   升级 Tier 3，但 Unknown 不得被当作「通过」，也不得与 Invalid 混称）。
//! - **证书判定**：
//!   ```text
//!   FrontierSet = RetainedFrontier ∪ PrunedFrontier
//!   ∀ s ∈ FrontierSet：NewBest(s) ≤ CertifiedUpperBound(s) ⇒ Valid
//!       CertifiedUpperBound(s) = ForwardNew(s) + BackwardMaxRemaining(s)（admissible）
//!   ∃ s：NewBest(s) > CertifiedUpperBound(s) ⇒ Invalid
//!   PrunedFrontier 无法枚举 / admissible 无法证明 ⇒ Unknown
//!   ```
//! - **G18.2 实测门（先测后改）**：五元 `certificate_compute / tier2_redecode / tier1_full /
//!   pruned_frontier_enum_cost / unknown_rate + false_valid_rate`；倒挂 → 收敛双级。
//! - **G18.3 轻量边界检查（heuristic 显式标注，非正确性证明）**：边界 N-gram 状态等价 +
//!   局部得分增量收敛（Δ < θ_stitch）+ 剪枝风险阈值。

use serde::{Deserialize, Serialize};

/// 证书三态（G18.1）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CertificateStatus {
    /// 已证明 Tier 2 缝合安全
    Valid,
    /// 已证伪 Tier 2 安全
    Invalid,
    /// 无法证明（PrunedFrontier 无法枚举 / admissible 无法证明）——不得当作「通过」
    Unknown,
}

/// 边界状态（FrontierSet = Retained ∪ Pruned）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrontierKind {
    /// 旧 Beam 保留的边界解码状态
    Retained,
    /// 旧 Beam 剪掉、但局部重解码后可能复活的状态（必须枚举覆盖）
    Pruned,
}

/// 边界状态 s 的前向/后向上界（CertifiedUpperBound(s) = ForwardNew + BackwardMaxRemaining）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CertifiedUpperBound {
    /// 局部重解码后的边界前向分
    pub forward_new: f32,
    /// 旧 Lattice 后段剩余上界（必须 admissible：≥ 任意 continuation 的真实最优分）
    pub backward_max_remaining: f32,
}

impl CertifiedUpperBound {
    pub const fn new(forward_new: f32, backward_max_remaining: f32) -> Self {
        Self {
            forward_new,
            backward_max_remaining,
        }
    }

    pub const fn value(&self) -> f32 {
        self.forward_new + self.backward_max_remaining
    }
}

/// 单边界状态的检查输入
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FrontierCheck {
    pub kind: FrontierKind,
    /// 局部重解码后的新最优分
    pub new_best: f32,
    pub upper_bound: CertifiedUpperBound,
}

/// BeamFrontierCertificate（G18.1）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BeamFrontierCertificate {
    pub status: CertificateStatus,
    /// RetainedFrontier 计数
    pub retained_count: u32,
    /// PrunedFrontier 计数
    pub pruned_count: u32,
    /// max over s of (NewBest(s) − CertifiedUpperBound(s))（> 0 ⇒ Invalid）
    pub max_violation: f32,
}

impl BeamFrontierCertificate {
    /// 机械判定（G18.1）：
    /// - PrunedFrontier 无法枚举 / admissible 无法证明 → Unknown
    /// - 任一 s：NewBest > CertifiedUpperBound → Invalid
    /// - 全部 ≤ → Valid
    pub fn verify(
        checks: &[FrontierCheck],
        pruned_frontier_enumerable: bool,
        admissible_proven: bool,
    ) -> Self {
        if !pruned_frontier_enumerable || !admissible_proven {
            let (retained, pruned) = Self::counts(checks);
            return Self {
                status: CertificateStatus::Unknown,
                retained_count: retained,
                pruned_count: pruned,
                max_violation: f32::NAN,
            };
        }
        let mut max_violation = f32::NEG_INFINITY;
        for c in checks {
            let v = c.new_best - c.upper_bound.value();
            if v > max_violation {
                max_violation = v;
            }
        }
        let (retained, pruned) = Self::counts(checks);
        Self {
            status: if max_violation > 0.0 {
                CertificateStatus::Invalid
            } else {
                CertificateStatus::Valid
            },
            retained_count: retained,
            pruned_count: pruned,
            max_violation: if max_violation.is_finite() {
                max_violation
            } else {
                0.0
            },
        }
    }

    fn counts(checks: &[FrontierCheck]) -> (u32, u32) {
        let mut r = 0u32;
        let mut p = 0u32;
        for c in checks {
            match c.kind {
                FrontierKind::Retained => r += 1,
                FrontierKind::Pruned => p += 1,
            }
        }
        (r, p)
    }

    /// Tier 2 缝合是否获准（仅 Valid）
    pub fn permits_stitch(&self) -> bool {
        self.status == CertificateStatus::Valid
    }
}

/// G18.2 五元实测指标
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct G182Metrics {
    /// 证书计算代价（µs）
    pub certificate_compute_us: f64,
    /// Tier 2 局部重解码代价（µs）
    pub tier2_redecode_us: f64,
    /// Tier 1 全量重解码代价（µs）
    pub tier1_full_us: f64,
    /// PrunedFrontier 枚举代价（µs）
    pub pruned_frontier_enum_us: f64,
    /// Unknown 率（P50）
    pub unknown_rate: f64,
    /// 假 Valid 率（P50）
    pub false_valid_rate: f64,
}

impl G182Metrics {
    /// Tier 2 是否优于全量（证书 + 缝合 < 全量；否则收敛双级：Tier 1 + Tier 3）
    pub fn tier2_wins(&self) -> bool {
        self.certificate_compute_us + self.tier2_redecode_us < self.tier1_full_us
    }
}

/// G18.2 实测门阈值（先测后改；θ 为编译期/配置常量，随校准资产版本化）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct G182Thresholds {
    /// 最小样本数（不足 → `KeepObserving`，默认走 Tier 1）
    pub min_samples: usize,
    /// Unknown 率上界（P50）
    pub theta_unknown: f64,
    /// 假 Valid 率上界（P50）
    pub theta_false_valid: f64,
    /// PrunedFrontier 枚举代价上界（µs，P95）
    pub theta_enum_us: f64,
    /// Tier 2 需在 P95 胜出 Tier 1 的裕量（µs）——防振荡（临界倒挂不反复横跳）
    pub p95_headroom_us: f64,
    /// 双级收敛的 Tier 1 最大音节数（N5：≤15）
    pub tier1_max_syllables: u8,
}

impl Default for G182Thresholds {
    fn default() -> Self {
        Self {
            min_samples: 30,
            theta_unknown: 0.10,
            theta_false_valid: 0.01,
            theta_enum_us: 500.0,
            p95_headroom_us: 20.0,
            tier1_max_syllables: 15,
        }
    }
}

/// G18.2 实测门决策
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum G182Decision {
    /// 五元全部达标（时序 P95 胜出 + 率超阈未触发 + 枚举代价有界）→ Tier 2 获准（仍须持证）
    EnableTier2,
    /// 倒挂（时序不占优 / 任一率超阈 / 枚举代价超界）→ 收敛双级：Tier 1 ≤15 音节 + Tier 3；
    /// Tier 2 降为可选优化，仍须持证（G18.1）
    ConvergeDualTier,
    /// 样本不足 → 继续观测（默认走 Tier 1）
    KeepObserving,
}

/// G18.2 实测门（N5：先测后改）—— 累积五元样本 → P50/P95 判定
///
/// - 时序：P95(certificate_compute + tier2_redecode) + headroom < P50(tier1_full) 才允许
///   Tier 2；否则倒挂收敛双级（Tier1 ≤15 音节 + Tier3，Tier2 降可选仍须持证）。
/// - 率：P50(unknown_rate) ≤ θ_unknown ∧ P50(false_valid_rate) ≤ θ_false_valid；
///   P95(pruned_frontier_enum_us) ≤ θ_enum_us。
/// - 样本不足 → KeepObserving（Tier 1 兜底，不臆断）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct G182MeasurementGate {
    pub samples: Vec<G182Metrics>,
    pub thresholds: G182Thresholds,
}

impl G182MeasurementGate {
    pub fn new(thresholds: G182Thresholds) -> Self {
        Self {
            samples: Vec::new(),
            thresholds,
        }
    }

    /// 记录一次实测样本（窗口语义由调用方裁剪；本类型不自动老化）
    pub fn record(&mut self, sample: G182Metrics) {
        self.samples.push(sample);
    }

    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// 五元 P50/P95 判定（确定性：样本按指标排序取分位，CI 可复现）
    pub fn evaluate(&self) -> G182Decision {
        if self.samples.len() < self.thresholds.min_samples {
            return G182Decision::KeepObserving;
        }
        let t = &self.thresholds;
        let cert_p95 = metric_percentile(&self.samples, |m| m.certificate_compute_us, 0.95);
        let tier2_p95 = metric_percentile(&self.samples, |m| m.tier2_redecode_us, 0.95);
        let tier1_p50 = metric_percentile(&self.samples, |m| m.tier1_full_us, 0.50);
        let enum_p95 = metric_percentile(&self.samples, |m| m.pruned_frontier_enum_us, 0.95);
        let unknown_p50 = metric_percentile(&self.samples, |m| m.unknown_rate, 0.50);
        let fv_p50 = metric_percentile(&self.samples, |m| m.false_valid_rate, 0.50);

        let tier2_total_p95 = cert_p95 + tier2_p95;
        let timing_ok = tier2_total_p95 + t.p95_headroom_us < tier1_p50;
        let rates_ok = unknown_p50 <= t.theta_unknown && fv_p50 <= t.theta_false_valid;
        let enum_ok = enum_p95 <= t.theta_enum_us;
        if timing_ok && rates_ok && enum_ok {
            G182Decision::EnableTier2
        } else {
            G182Decision::ConvergeDualTier
        }
    }
}

/// 分位辅助：样本按 `extract` 指标排序取 p 分位（确定性；空集 → 0.0）
fn metric_percentile<F: Fn(&G182Metrics) -> f64>(
    samples: &[G182Metrics],
    extract: F,
    p: f64,
) -> f64 {
    let mut vals: Vec<f64> = samples.iter().map(&extract).collect();
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if vals.is_empty() {
        return 0.0;
    }
    let idx = ((vals.len() - 1) as f64 * p).round() as usize;
    vals[idx.min(vals.len() - 1)]
}

/// G18.3 轻量边界检查（默认前置；heuristic 显式标注，非正确性证明）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LightweightStitchCheck {
    /// 边界 N-gram 状态等价（固定阶）
    pub ngram_boundary_equiv: bool,
    /// 局部得分增量收敛量 Δ
    pub delta: f32,
    /// 收敛阈值 θ_stitch
    pub theta_stitch: f32,
    /// 剪枝风险阈值（未触及 PrunedFrontier 高危区）
    pub pruned_risk_ok: bool,
    /// heuristic 显式标注：允许缝合是工程优化路径，不是正确性证明
    pub is_heuristic: bool,
}

impl LightweightStitchCheck {
    pub fn passes(&self) -> bool {
        self.ngram_boundary_equiv && self.delta < self.theta_stitch && self.pruned_risk_ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(kind: FrontierKind, new_best: f32, upper: f32) -> FrontierCheck {
        FrontierCheck {
            kind,
            new_best,
            upper_bound: CertifiedUpperBound::new(upper, 0.0),
        }
    }

    #[test]
    fn certificate_three_state_matrix() {
        // Valid：全部 NewBest ≤ CertifiedUpperBound
        let checks = vec![
            check(FrontierKind::Retained, 1.0, 2.0),
            check(FrontierKind::Pruned, 0.5, 1.5),
        ];
        let c = BeamFrontierCertificate::verify(&checks, true, true);
        assert_eq!(c.status, CertificateStatus::Valid);
        assert!(c.permits_stitch());
        assert_eq!(c.retained_count, 1);
        assert_eq!(c.pruned_count, 1);

        // Invalid：∃ s：NewBest > CertifiedUpperBound
        let checks = vec![
            check(FrontierKind::Retained, 1.0, 2.0),
            check(FrontierKind::Pruned, 3.0, 1.5),
        ];
        let c = BeamFrontierCertificate::verify(&checks, true, true);
        assert_eq!(c.status, CertificateStatus::Invalid);
        assert!(!c.permits_stitch());
        assert_eq!(c.max_violation, 1.5);

        // Unknown：PrunedFrontier 无法枚举 / admissible 无法证明
        let checks = vec![check(FrontierKind::Pruned, 3.0, 1.5)];
        let c = BeamFrontierCertificate::verify(&checks, false, true);
        assert_eq!(c.status, CertificateStatus::Unknown);
        assert!(!c.permits_stitch()); // Unknown 不得被当作「通过」
    }

    #[test]
    fn unknown_is_not_invalid() {
        // G18.1：确定性系统必须区分两者（处理同为升级 Tier 3）
        let unknown =
            BeamFrontierCertificate::verify(&[check(FrontierKind::Pruned, 1.0, 2.0)], false, true);
        let invalid =
            BeamFrontierCertificate::verify(&[check(FrontierKind::Pruned, 3.0, 1.5)], true, true);
        assert_eq!(unknown.status, CertificateStatus::Unknown);
        assert_eq!(invalid.status, CertificateStatus::Invalid);
        assert_ne!(unknown.status, invalid.status);
    }

    #[test]
    fn upper_bound_is_forward_plus_backward() {
        let ub = CertifiedUpperBound::new(1.5, 2.5);
        assert_eq!(ub.value(), 4.0);
    }

    #[test]
    fn g182_five_metrics_drive_tier_decision() {
        // Tier 2 优于全量 → 保留三级路径
        let wins = G182Metrics {
            certificate_compute_us: 5.0,
            tier2_redecode_us: 20.0,
            tier1_full_us: 100.0,
            pruned_frontier_enum_us: 30.0,
            unknown_rate: 0.05,
            false_valid_rate: 0.0,
        };
        assert!(wins.tier2_wins());

        // 倒挂 → 收敛双级（Tier 1 + Tier 3；证书降为可选优化）
        let loses = G182Metrics {
            certificate_compute_us: 80.0,
            tier2_redecode_us: 60.0,
            tier1_full_us: 100.0,
            pruned_frontier_enum_us: 200.0,
            unknown_rate: 0.4,
            false_valid_rate: 0.01,
        };
        assert!(!loses.tier2_wins());
    }

    #[test]
    fn lightweight_check_is_explicitly_heuristic() {
        // G18.3：允许缝合是工程优化路径，不是正确性证明
        let pass = LightweightStitchCheck {
            ngram_boundary_equiv: true,
            delta: 0.3,
            theta_stitch: 0.5,
            pruned_risk_ok: true,
            is_heuristic: true,
        };
        assert!(pass.passes());
        assert!(pass.is_heuristic);

        let fail = LightweightStitchCheck { delta: 0.8, ..pass };
        assert!(!fail.passes()); // Δ ≥ θ_stitch → 不允许缝合
    }

    fn sample(
        cert: f64,
        tier2: f64,
        tier1: f64,
        enum_us: f64,
        unknown: f64,
        fv: f64,
    ) -> G182Metrics {
        G182Metrics {
            certificate_compute_us: cert,
            tier2_redecode_us: tier2,
            tier1_full_us: tier1,
            pruned_frontier_enum_us: enum_us,
            unknown_rate: unknown,
            false_valid_rate: fv,
        }
    }

    #[test]
    fn g182_gate_keep_observing_until_min_samples() {
        let mut gate = G182MeasurementGate::new(G182Thresholds::default());
        assert_eq!(gate.evaluate(), G182Decision::KeepObserving);
        for _ in 0..G182Thresholds::default().min_samples - 1 {
            gate.record(sample(5.0, 20.0, 100.0, 30.0, 0.05, 0.0));
        }
        assert_eq!(
            gate.evaluate(),
            G182Decision::KeepObserving,
            "样本不足不臆断"
        );
        gate.record(sample(5.0, 20.0, 100.0, 30.0, 0.05, 0.0));
        assert_eq!(gate.evaluate(), G182Decision::EnableTier2);
    }

    #[test]
    fn g182_gate_enable_tier2_when_five_tuple_passes() {
        // 五元达标：时序 P95 胜出 + 率低 + 枚举有界 → EnableTier2
        let mut gate = G182MeasurementGate::new(G182Thresholds::default());
        // 注入时序波动（P95 由波动样本决定）
        for i in 0..40 {
            let jitter = (i % 3) as f64 * 2.0;
            gate.record(sample(5.0 + jitter, 20.0 + jitter, 100.0, 30.0, 0.04, 0.0));
        }
        assert_eq!(gate.evaluate(), G182Decision::EnableTier2);
    }

    #[test]
    fn g182_gate_converge_on_timing_breakdown() {
        // 倒挂：Tier 2 不占优 → ConvergeDualTier（Tier1 ≤15 + Tier3；Tier2 降可选）
        let mut gate = G182MeasurementGate::new(G182Thresholds::default());
        for _ in 0..40 {
            gate.record(sample(80.0, 60.0, 100.0, 30.0, 0.05, 0.0)); // cert+tier2 = 140 > 100
        }
        assert_eq!(gate.evaluate(), G182Decision::ConvergeDualTier);
    }

    #[test]
    fn g182_gate_converge_on_unknown_rate_exceed() {
        let mut gate = G182MeasurementGate::new(G182Thresholds::default());
        for _ in 0..40 {
            gate.record(sample(5.0, 20.0, 100.0, 30.0, 0.5, 0.0)); // unknown 0.5 > θ 0.10
        }
        assert_eq!(
            gate.evaluate(),
            G182Decision::ConvergeDualTier,
            "Unknown 率高 → 收敛"
        );
    }

    #[test]
    fn g182_gate_converge_on_false_valid_exceed() {
        let mut gate = G182MeasurementGate::new(G182Thresholds::default());
        for _ in 0..40 {
            gate.record(sample(5.0, 20.0, 100.0, 30.0, 0.05, 0.05)); // 假 Valid 5% > θ 1%
        }
        assert_eq!(
            gate.evaluate(),
            G182Decision::ConvergeDualTier,
            "假 Valid 率高 → 收敛"
        );
    }

    #[test]
    fn g182_gate_converge_on_enum_cost_exceed() {
        let mut gate = G182MeasurementGate::new(G182Thresholds::default());
        for _ in 0..40 {
            gate.record(sample(5.0, 20.0, 100.0, 2000.0, 0.05, 0.0)); // 枚举 2000µs > θ 500µs
        }
        assert_eq!(
            gate.evaluate(),
            G182Decision::ConvergeDualTier,
            "枚举代价超界 → 收敛"
        );
    }

    #[test]
    fn g182_gate_p50_p95_percentile_semantics() {
        // 分位确定性：P95 应落在高值、P50 落在中位
        let s = vec![
            sample(10.0, 10.0, 10.0, 10.0, 0.0, 0.0),
            sample(20.0, 20.0, 20.0, 20.0, 0.0, 0.0),
            sample(30.0, 30.0, 30.0, 30.0, 0.0, 0.0),
            sample(40.0, 40.0, 40.0, 40.0, 0.0, 0.0),
            sample(50.0, 50.0, 50.0, 50.0, 0.0, 0.0),
        ];
        assert_eq!(
            metric_percentile(&s, |m| m.certificate_compute_us, 0.50),
            30.0
        );
        assert_eq!(
            metric_percentile(&s, |m| m.certificate_compute_us, 0.95),
            50.0
        );
        assert_eq!(
            metric_percentile(&[], |m| m.certificate_compute_us, 0.5),
            0.0,
            "空集 → 0"
        );
    }

    #[test]
    fn g182_converged_dual_tier_tier1_max_syllables_15() {
        // N5 收敛双级：Tier 1 最大音节数 ≤ 15（Tier2 降可选仍须持证）
        let t = G182Thresholds::default();
        assert_eq!(t.tier1_max_syllables, 15);
        // tier1_max_syllables 暴露给收敛路径（双级：Tier1 ≤15 音节 + Tier3）
        let gate = G182MeasurementGate::new(G182Thresholds {
            tier1_max_syllables: 12,
            ..t
        });
        assert_eq!(gate.thresholds.tier1_max_syllables, 12);
    }
}
