//! 统一异步执行与准入契约（P1-2 架构收敛）
//!
//! 统一生命周期模型：
//!
//! ```text
//!        Runtime / Session Actor
//!                  │
//!                  ▼
//!             AsyncIntent (意图捕获，含 IntentToken、LifecycleFence、ResultStamp、取消与超时)
//!                  │
//!                  ▼
//!           Async Executor (AI Worker / Cloud / Generative)
//!                  │
//!                  ▼
//!            AsyncResult (统一结果载体)
//!                  │
//!                  ▼
//!           AdmissionPolicy (统一准入策略：栅栏、依赖掩码、超时、取消与策略判定)
//!                  │
//!           ┌──────┴──────┐
//!           │             │
//!         Accept        Reject (附带严格丢弃原因)
//!           │             │
//!           ▼             ▼
//!       Projection     Discard (绝对不污染已变化的 CoreState 或 StableSlot)
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::foundation::candidate::CandidateProvenance;
use crate::protocol::epoch::IntentToken;
use crate::protocol::fence::LifecycleFence;
use crate::protocol::runtime::EffectivePolicySnapshot;
use crate::protocol::stamp::{ApplicabilitySnapshot, ResultStamp};
use crate::state::CompositionState;

/// 异步任务功能大类
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AsyncCategory {
    /// 端侧神经重排
    NeuralRerank,
    /// 云端语句推荐（整句 TOP-1；ADR-0019）
    CloudSentence,
    /// 生成式候选合成
    Generative,
    /// 续写预测通道
    Continuation,
    /// 推测性多 Token
    Speculative,
}

/// 统一异步执行意图（AsyncIntent）
///
/// 约束（P1-2）：
/// - 由 Session Actor 在事务完成后的统一观察点捕获；
/// - 统一捆绑：请求标识、意图代次令牌、六元生命周期栅栏、依赖维度戳、协同取消标记与超时预算。
#[derive(Clone)]
pub struct AsyncIntent {
    /// 意图代次令牌（输入意图连续性事实源）
    pub intent_token: IntentToken,
    /// 请求唯一序号
    pub request_id: u64,
    /// 捕获时的六元生命周期栅栏
    pub fence: LifecycleFence,
    /// 异步结果准入戳（依赖掩码 + 上下文/候选/焦点代次）
    pub stamp: ResultStamp,
    /// 协同取消标志（在途按键/焦点切换置位早退）
    pub cancel_flag: Arc<AtomicBool>,
    /// 超时截止时刻（单调时钟 ms；0 = 无超时）
    pub deadline_ms: u64,
    /// 异步功能大类
    pub category: AsyncCategory,
}

impl AsyncIntent {
    pub fn new(
        intent_token: IntentToken,
        request_id: u64,
        fence: LifecycleFence,
        stamp: ResultStamp,
        cancel_flag: Arc<AtomicBool>,
        deadline_ms: u64,
        category: AsyncCategory,
    ) -> Self {
        Self {
            intent_token,
            request_id,
            fence,
            stamp,
            cancel_flag,
            deadline_ms,
            category,
        }
    }

    /// 检查任务是否已被协同取消
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Relaxed)
    }

    /// 检查任务是否已超时
    pub fn is_timed_out(&self, now_ms: u64) -> bool {
        self.deadline_ms > 0 && now_ms > self.deadline_ms
    }
}

/// 异步任务执行结果负载
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AsyncPayload<T> {
    /// 计算完成，携带有效数据
    Ready(T),
    /// 正常完成但结果为空
    Empty,
    /// 执行过程中检测到协同取消早退
    Cancelled,
    /// 执行超时
    TimedOut,
    /// 执行中发生异常
    Failed(String),
}

impl<T> AsyncPayload<T> {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }
}

/// 统一异步结果载体（AsyncResult）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AsyncResult<T> {
    /// 关联的意图令牌
    pub intent_token: IntentToken,
    /// 关联的请求序号
    pub request_id: u64,
    /// 携带的准入戳
    pub stamp: ResultStamp,
    /// 候选 Provenance
    pub provenance: CandidateProvenance,
    /// 异步耗时（ms）
    pub duration_ms: u64,
    /// 结果负载
    pub payload: AsyncPayload<T>,
}

impl<T> AsyncResult<T> {
    pub fn ready(
        intent_token: IntentToken,
        request_id: u64,
        stamp: ResultStamp,
        provenance: CandidateProvenance,
        duration_ms: u64,
        data: T,
    ) -> Self {
        Self {
            intent_token,
            request_id,
            stamp,
            provenance,
            duration_ms,
            payload: AsyncPayload::Ready(data),
        }
    }

    pub fn cancelled(intent_token: IntentToken, request_id: u64, stamp: ResultStamp) -> Self {
        Self {
            intent_token,
            request_id,
            stamp,
            provenance: CandidateProvenance::Lexical,
            duration_ms: 0,
            payload: AsyncPayload::Cancelled,
        }
    }

    pub fn timed_out(intent_token: IntentToken, request_id: u64, stamp: ResultStamp) -> Self {
        Self {
            intent_token,
            request_id,
            stamp,
            provenance: CandidateProvenance::Lexical,
            duration_ms: 0,
            payload: AsyncPayload::TimedOut,
        }
    }
}

/// 准入拒绝原因（严格诊断，杜绝隐蔽 stale-result）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionRejectionReason {
    /// 协同取消已置位
    Cancelled,
    /// 超时过期
    TimedOut,
    /// 意图令牌过期（用户已开启新意图）
    StaleIntent,
    /// 生命周期栅栏或依赖维度不匹配（输入被编辑、Focus 转移等）
    FenceMismatch,
    /// 策略抑制（密码框、Secret 环境、全屏排他模式等）
    PolicySuppressed,
    /// 结果为空或执行失败
    EmptyOrFailed,
}

/// 准入裁决结果
#[derive(Debug, Clone, PartialEq)]
pub enum AdmissionDecision<T> {
    /// 准入通过，可安全投影
    Accept(T),
    /// 准入拒绝，附带严格原因
    Reject(AdmissionRejectionReason),
}

impl<T> AdmissionDecision<T> {
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Accept(_))
    }

    pub fn unwrap_or_discard(self) -> Option<T> {
        match self {
            Self::Accept(val) => Some(val),
            Self::Reject(_) => None,
        }
    }
}

/// 统一生命周期准入裁决器（AdmissionPolicy）
pub struct AdmissionPolicy;

impl AdmissionPolicy {
    /// 统一校验异步结果是否允许准入并落地到当前状态。
    ///
    /// 铁律（P1-2）：
    /// 1. 绝不修改 Composition Fact、StableSlot、CommitAnchor 或原始按键处置；
    /// 2. 意图令牌必须与当前会话活跃意图完全匹配；
    /// 3. 必须通过 ResultStamp::can_apply 依赖维度校验；
    /// 4. 必须通过当前策略抑制检查（密码框、Secret、排他模式）。
    pub fn evaluate<T>(
        result: &AsyncResult<T>,
        applicability: &ApplicabilitySnapshot,
        current_state: &CompositionState,
        policy: &EffectivePolicySnapshot,
        reconciliation_barrier: bool,
    ) -> AdmissionDecision<T>
    where
        T: Clone,
    {
        // 1. 策略与系统门禁
        if reconciliation_barrier
            || current_state.password_mode
            || policy.suppresses_ime_engagement()
            || !policy.chinese_composition_allowed
        {
            return AdmissionDecision::Reject(AdmissionRejectionReason::PolicySuppressed);
        }

        // 2. 负载有效性检查
        let data = match &result.payload {
            AsyncPayload::Ready(d) => d,
            AsyncPayload::Empty => {
                return AdmissionDecision::Reject(AdmissionRejectionReason::EmptyOrFailed);
            }
            AsyncPayload::Cancelled => {
                return AdmissionDecision::Reject(AdmissionRejectionReason::Cancelled);
            }
            AsyncPayload::TimedOut => {
                return AdmissionDecision::Reject(AdmissionRejectionReason::TimedOut);
            }
            AsyncPayload::Failed(_) => {
                return AdmissionDecision::Reject(AdmissionRejectionReason::EmptyOrFailed);
            }
        };

        // 3. 意图令牌检查（IntentToken 一致性）
        if result.intent_token != applicability.intent {
            return AdmissionDecision::Reject(AdmissionRejectionReason::StaleIntent);
        }

        // 4. 依赖掩码与生命周期栅栏检查（ResultStamp::can_apply）
        if !result.stamp.can_apply(applicability) {
            return AdmissionDecision::Reject(AdmissionRejectionReason::FenceMismatch);
        }

        // 5. 严格组合修订检查（CompositionRevision 必须等于当前活跃状态）
        if result.stamp.captured_fence.composition_revision.as_u64() != current_state.revision {
            return AdmissionDecision::Reject(AdmissionRejectionReason::FenceMismatch);
        }

        AdmissionDecision::Accept(data.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::epoch::{
        CompositionConfigEpoch, CompositionRevision, ContextEpoch, CoreEpoch, FocusGeneration,
        ModelEpoch,
    };
    use crate::protocol::fence::LifecycleFence;
    use crate::protocol::stamp::DependencyMask;

    fn mock_applicability(intent_val: u64, rev_val: u64, focus_val: u64) -> ApplicabilitySnapshot {
        ApplicabilitySnapshot {
            core_epoch: CoreEpoch(10),
            intent: IntentToken(intent_val),
            revision: CompositionRevision(rev_val),
            composition_config_epoch: 0,
            config_epoch: 0,
            model_epoch: ModelEpoch(0),
            context_epoch: ContextEpoch(1),
            candidate_set_revision: 1,
            output_config_epoch: 0,
            focus_generation: FocusGeneration(focus_val),
        }
    }

    fn mock_result<T>(
        intent_val: u64,
        rev_val: u64,
        focus_val: u64,
        mask: DependencyMask,
        data: T,
    ) -> AsyncResult<T> {
        let fence = LifecycleFence::capture(
            CoreEpoch(10),
            IntentToken(intent_val),
            CompositionRevision(rev_val),
            CompositionConfigEpoch(0),
            crate::protocol::epoch::ConfigEpoch(0),
            ModelEpoch(0),
        );
        let stamp = ResultStamp {
            captured_fence: fence,
            dependency_mask: mask,
            context_epoch: Some(ContextEpoch(1)),
            candidate_set_revision: Some(1),
            output_config_epoch: Some(0),
            focus_generation: Some(FocusGeneration(focus_val)),
        };
        AsyncResult::ready(
            IntentToken(intent_val),
            1,
            stamp,
            CandidateProvenance::NeuralLocal,
            25,
            data,
        )
    }

    #[test]
    fn test_admission_policy_accepts_matching_result() {
        let app = mock_applicability(1, 2, 3);
        let mut state = CompositionState::new();
        state.epoch = 10;
        state.revision = 2;
        let policy = EffectivePolicySnapshot::default();

        let res = mock_result(
            1,
            2,
            3,
            DependencyMask::local_candidate_rerank(),
            vec![("你好".to_string(), 0.95)],
        );

        let decision = AdmissionPolicy::evaluate(&res, &app, &state, &policy, false);
        assert!(decision.is_accepted());
        assert_eq!(
            decision.unwrap_or_discard(),
            Some(vec![("你好".to_string(), 0.95)])
        );
    }

    #[test]
    fn test_admission_policy_rejects_stale_intent() {
        let app = mock_applicability(2, 2, 3); // 当前意图已推进为 2
        let mut state = CompositionState::new();
        state.revision = 2;
        let policy = EffectivePolicySnapshot::default();

        // 异步结果携带旧意图 1
        let res = mock_result(
            1,
            2,
            3,
            DependencyMask::local_candidate_rerank(),
            vec![("迟到".to_string(), 0.9)],
        );

        let decision = AdmissionPolicy::evaluate(&res, &app, &state, &policy, false);
        assert_eq!(
            decision,
            AdmissionDecision::Reject(AdmissionRejectionReason::StaleIntent)
        );
    }

    #[test]
    fn test_admission_policy_rejects_revision_mismatch() {
        let app = mock_applicability(1, 3, 3); // 当前修订已推进为 3 (如用户退格或续打)
        let mut state = CompositionState::new();
        state.revision = 3;
        let policy = EffectivePolicySnapshot::default();

        // 异步结果来自旧修订 2
        let res = mock_result(
            1,
            2,
            3,
            DependencyMask::local_candidate_rerank(),
            vec![("旧结果".to_string(), 0.9)],
        );

        let decision = AdmissionPolicy::evaluate(&res, &app, &state, &policy, false);
        assert_eq!(
            decision,
            AdmissionDecision::Reject(AdmissionRejectionReason::FenceMismatch)
        );
    }

    #[test]
    fn test_admission_policy_rejects_focus_switch() {
        let app = mock_applicability(1, 2, 4); // Focus 发生转移 (FocusGeneration 3 -> 4)
        let mut state = CompositionState::new();
        state.revision = 2;
        let policy = EffectivePolicySnapshot::default();

        // 异步结果来自旧 Focus 3
        let res = mock_result(
            1,
            2,
            3,
            DependencyMask::local_candidate_rerank(),
            vec![("旧焦点".to_string(), 0.9)],
        );

        let decision = AdmissionPolicy::evaluate(&res, &app, &state, &policy, false);
        assert_eq!(
            decision,
            AdmissionDecision::Reject(AdmissionRejectionReason::FenceMismatch)
        );
    }

    #[test]
    fn test_admission_policy_rejects_password_suppression() {
        let app = mock_applicability(1, 2, 3);
        let mut state = CompositionState::new();
        state.revision = 2;
        state.password_mode = true; // 密码框抑制
        let policy = EffectivePolicySnapshot::default();

        let res = mock_result(
            1,
            2,
            3,
            DependencyMask::local_candidate_rerank(),
            vec![("密码候选".to_string(), 0.9)],
        );

        let decision = AdmissionPolicy::evaluate(&res, &app, &state, &policy, false);
        assert_eq!(
            decision,
            AdmissionDecision::Reject(AdmissionRejectionReason::PolicySuppressed)
        );
    }

    #[test]
    fn test_admission_policy_rejects_cancelled_and_timed_out() {
        let app = mock_applicability(1, 2, 3);
        let mut state = CompositionState::new();
        state.revision = 2;
        let policy = EffectivePolicySnapshot::default();

        let stamp = ResultStamp {
            captured_fence: LifecycleFence::default(),
            dependency_mask: DependencyMask::local_candidate_rerank(),
            context_epoch: None,
            candidate_set_revision: None,
            output_config_epoch: None,
            focus_generation: None,
        };

        let res_cancelled: AsyncResult<Vec<(String, f32)>> =
            AsyncResult::cancelled(IntentToken(1), 1, stamp.clone());
        assert_eq!(
            AdmissionPolicy::evaluate(&res_cancelled, &app, &state, &policy, false),
            AdmissionDecision::Reject(AdmissionRejectionReason::Cancelled)
        );

        let res_timeout: AsyncResult<Vec<(String, f32)>> =
            AsyncResult::timed_out(IntentToken(1), 1, stamp);
        assert_eq!(
            AdmissionPolicy::evaluate(&res_timeout, &app, &state, &policy, false),
            AdmissionDecision::Reject(AdmissionRejectionReason::TimedOut)
        );
    }
}
