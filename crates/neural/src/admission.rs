//! Neural Admission（inference-protocol §3，IG-03）—— N3 AIUtility + N4 Admission Gate
//!
//! - **N3**：派发前估 `AIUtility = uncertainty × expected_score_gain × candidate_oov_probability
//!   × context_gain × user_preference × resource_availability`；`AIUtility > threshold` 才启动
//!   （本地高确定输入直接不启动）；
//! - **N4**：`Neural MAY run only when` Capability + Configuration + Context Policy + Hardware
//!   Tier + Expected Cost + Candidate Count 全部满足，否则 `skip`（**不是 run and hope**）。

use auri_protocol::{NeuralMode, NeuralPerformanceProfile, NeuralPolicy};

/// N3 AIUtility 因子（六项乘积）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AIUtility {
    /// 输入不确定性（越高越值得神经精化）
    pub uncertainty: f32,
    /// 期望分数增益
    pub expected_score_gain: f32,
    /// 候选 OOV 概率
    pub candidate_oov_probability: f32,
    /// 上下文增益
    pub context_gain: f32,
    /// 用户偏好
    pub user_preference: f32,
    /// 资源可用性（[0,1]）
    pub resource_availability: f32,
}

impl AIUtility {
    /// N3：六因子乘积
    pub fn estimate(&self) -> f32 {
        self.uncertainty
            * self.expected_score_gain
            * self.candidate_oov_probability
            * self.context_gain
            * self.user_preference
            * self.resource_availability
    }

    /// 是否超过启动阈值
    pub fn should_run(&self, threshold: f32) -> bool {
        self.estimate() > threshold
    }
}

/// N4 Admission Gate 判定：Capability + Config + Context + Hardware + Cost + Candidate Count
///
/// - `gate_permits`：NeuralDispatchGate 三级判定结果（Hard × Control × Utility；
///   `may_dispatch()` / `with_control_state(...)`）；false → skip（不是 run and hope）；
/// - `profile`：硬件性能画像（N5，P95 预算内才派发）；
/// - `policy`：NeuralPolicy（Disabled → skip；RefinementOnly）；
/// - `candidate_count`：候选池规模（过小无 refinement 价值）。
#[allow(clippy::too_many_arguments)]
pub fn should_dispatch(
    policy: &NeuralPolicy,
    gate_permits: bool,
    utility: f32,
    candidate_count: usize,
    profile: &NeuralPerformanceProfile,
    min_candidates: usize,
    threshold: f32,
) -> bool {
    // Configuration（N4）：Disabled → skip
    if !matches!(policy.mode, NeuralMode::Opportunistic) {
        return false;
    }
    // Context Policy / Control（N4）：gate 禁派发（Hard × Control × Utility）→ skip
    if !gate_permits {
        return false;
    }
    // Expected Cost（N4/N5）：P95 超预算 → skip（超时失去 refinement 价值，N2）
    if !profile.within_budget(policy.max_latency_us) {
        return false;
    }
    // AIUtility（N3）：未达阈值 → skip
    if utility <= threshold {
        return false;
    }
    // Candidate Count（N4）：过小无 refinement 价值
    if candidate_count < min_candidates {
        return false;
    }
    true
}
