//! 能力约束投影（CapabilityService::filter 输入）
//!
//! `Constraints` is a derived view of Effective Policy plus GPU/latency.
//! PolicyEvaluator's identity output is `EffectivePolicySnapshot`.

/// Policy 引擎输出的约束条件
#[derive(Debug, Clone)]
pub struct Constraints {
    /// 最大允许延迟（ms）
    pub max_latency_ms: u16,
    /// 是否允许网络
    pub allow_network: bool,
    /// 是否允许 GPU
    pub allow_gpu: bool,
    /// 是否隐私模式
    pub privacy_mode: bool,
}

impl Default for Constraints {
    fn default() -> Self {
        Self {
            max_latency_ms: 50, // 默认硬编码 50ms
            allow_network: true,
            allow_gpu: true,
            privacy_mode: false,
        }
    }
}
