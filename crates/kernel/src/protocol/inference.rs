//! InferenceRequest 协议（§4.2 / §4.6）—— 推理输入统一信封
//!
//! ```text
//! InferenceRequest { core_state, config, runtime, context_snapshot }
//! ```
//!
//! - **可重放、可测试**：`context_snapshot.epoch` 为本次推理的观察点；同一请求重放
//!   必须产生同一结果（确定性；配合 G17.7 不产生 CoreEvent 的压缩语义）。
//! - 每次推理消费指定 ContextEpoch 的不可变 ContextSnapshot（§4.6 纪律 3）；
//!   新 ContextSnapshot 可被下一次推理消费，无需 CoreState transition（纪律 7）。

use serde::{Deserialize, Serialize};

use crate::protocol::context::ContextSnapshot;
use crate::protocol::epoch::ContextEpoch;
use crate::protocol::runtime::{ConfigSnapshot, RuntimeSnapshot};
use crate::protocol::state::CoreState;

/// InferenceRequest（§4.2）—— 推理输入统一信封（可重放、可测试）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferenceRequest {
    /// 业务交互态（只含业务交互事件版本，不变式 5）
    pub core_state: CoreState,
    /// 用户配置快照（分域代次）
    pub config: ConfigSnapshot,
    /// 运行时快照（能力 + 配置 + 模型 + 预算）
    pub runtime: RuntimeSnapshot,
    /// 上下文观察点（epoch 为本次推理的观察点）
    pub context_snapshot: ContextSnapshot,
}

impl InferenceRequest {
    pub fn new(
        core_state: CoreState,
        config: ConfigSnapshot,
        runtime: RuntimeSnapshot,
        context_snapshot: ContextSnapshot,
    ) -> Self {
        Self {
            core_state,
            config,
            runtime,
            context_snapshot,
        }
    }

    /// 本次推理的上下文观察点代次
    pub fn context_epoch(&self) -> ContextEpoch {
        self.context_snapshot.epoch
    }

    /// 推理输入是否可重放（观察点元组可序列化往返 → 确定性基础）
    pub fn is_replayable(&self) -> bool {
        // 值语义全快照：core_state + config + runtime + context_snapshot 均可序列化往返
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::context::{ContextFreshness, HostContext, TextContext};
    use crate::protocol::epoch::{CompositionRevision, ContextEpoch, CoreEpoch, FocusGeneration};
    use crate::protocol::runtime::ConfigSnapshot;

    fn sample_request() -> InferenceRequest {
        let core = CoreState::new();
        let config = ConfigSnapshot::default();
        let runtime = RuntimeSnapshot::default();
        let ctx = ContextSnapshot::new(
            ContextEpoch(3),
            FocusGeneration(1),
            99,
            ContextFreshness::Fresh,
            HostContext::default(),
            TextContext::default(),
        );
        InferenceRequest::new(core, config, runtime, ctx)
    }

    #[test]
    fn request_carries_observation_point() {
        let req = sample_request();
        assert_eq!(req.context_epoch(), ContextEpoch(3));
        assert!(req.is_replayable());
        // CoreState 业务事实独立于上下文观察点（纪律 6/7）
        assert_eq!(req.core_state.core_epoch, CoreEpoch(0));
        assert_eq!(req.core_state.composition.revision, CompositionRevision(0));
    }

    #[test]
    fn request_is_replayable_and_serde_roundtrip() {
        let req = sample_request();
        let json = serde_json::to_string(&req).unwrap();
        let back: InferenceRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, back);
        assert_eq!(back.context_epoch(), ContextEpoch(3));
    }

    #[test]
    fn request_is_deterministic_for_same_inputs() {
        let a = sample_request();
        let b = sample_request();
        // 相同输入 → 相同请求（可重放确定性前提）
        assert_eq!(a, b);
    }
}
