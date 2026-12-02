//! Scheduler —— 核心编排器（G0-Rev1 §4.7 依赖倒置；2026-08-18 自 crates/scheduler 迁入）
//!
//! 编排**只依赖** `crate::protocol::stage` 的 traits 与值类型 + 本协议内部类型；
//! 具体服务（解码 / 呈现 / 记忆 / 输入 / 能力）由 `platform/abi`（C-ABI Provider，L0）
//! 组装注入——runtime 不再具体依赖 input / decoder / ranking / memory / capabilities。
//!
//! # 职责
//! 1. 状态变更: Event → Reducer → StateStore (Epoch++, 纯Arc覆盖)
//! 2. 能力过滤: 经 `CapabilityService::filter` 取动态阶段序
//! 3. 流水线组装: 按阶段序执行 decode / search_emoji（Sync Fast Path）
//! 4. 执行: Sync阶段立即填充冻结槽位；Async阶段通过 mpsc 通道投递至后台线程
//! 5. 增强池: 进程级云端 dispatcher（c-abi `shim::ondevice_worker` → `cloud_mux`，
//!    无 tokio / 无出网栈，ADR-0019）；本地 4M 仅同步路径，绝不进异步池

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use smallvec::SmallVec;
use tracing::{debug, info};

use crate::foundation::candidate::{Candidate, CandidateProvenance, CandidateSource, UpdateFlag};
use crate::foundation::decode_policy::{self, SpaceAction};
use crate::foundation::privacy::{
    anonymize_context, continuation_left_window, rerank_left_window, rerank_right_window,
};
use crate::foundation::token::OpaqueToken;
use crate::foundation::trace::TraceId;
use auri_protocol::identity::{CandidateIdentity, InputKey};

use crate::runtime::consumed_key_lifecycle::{ConsumedKeyLifecycle, XK_C, XK_ESCAPE};

use crate::foundation::decode_policy::CompositionEditingCaps;
use crate::protocol::candidate::{
    hash_surface, CandidateEquivalenceKey, CandidateHandle, CandidatePayload, CompactCandidate,
    MergeDecision,
};
use crate::protocol::composition_edit::topology_dispatch;
use crate::protocol::config::{
    convert_punct_width, punct_full_width, CoreConfig, LlmConfig, PunctWidth, ZBehavior,
};
use crate::protocol::config_binding::{classify_engine_config_delta, ConfigImpact};
use crate::protocol::config_reload::{ApplyTiming, ConfigReloadDecision};
use crate::protocol::context::{
    ContextFreshness, ContextMirror, ContextSnapshot, HostContext, KeyboardContext, TextContext,
};
use crate::protocol::dispatch::CriticalPathFlag;
use crate::protocol::editing::EditPathTier;
use crate::protocol::epoch::{
    CompositionConfigEpoch, CompositionGeneration, CompositionRevision, ConfigEpoch, ContextEpoch,
    ContextGeneration, ContinuationRequestId, CoreEpoch, FocusGeneration, IntentToken, ModelEpoch,
    PrivacyEnvelope, Serial,
};
use crate::protocol::event::{
    AsyncResultEvent, CommandEvent, CompensationEvent, ContextEvent, CoreEvent, EffectLevel,
    InputDisposition, InputEvent as SemanticInputEvent, KeyEvent as ProtocolKey, MoveDirection,
    OutcomeEvent, ReconciliationEvent, RuntimeEvent,
};
use crate::protocol::fence::LifecycleFence;
use crate::protocol::generative::{
    prepare_local_draft, synthetic_score, LocalDraftFate, MultiProvenanceResolver,
    GENERATIVITY_PENALTY_DEFAULT,
};
use crate::protocol::hardware::{HardwareGateSnapshot, HardwareSensor};
use crate::protocol::mode::{InputScheme, InputState};
use crate::protocol::pipeline::{InferenceResult, RankedCandidate};
use crate::protocol::plan::{
    CloudSentence, DecoderKind, InferencePlan, LexicalSource, NeuralMode, NeuralPolicy, QueryPlan,
};
use crate::protocol::query::{CorrectionPolicy, PinyinQuery};
use crate::protocol::refinement_cache::{CachedRefinement, RefinementCache, RefinementKey};
use crate::protocol::runtime::{
    CapabilitiesSnapshot, ConfigSnapshot, EffectivePolicySnapshot, LatencyBudget, ModelSnapshot,
    ObservationModelKind, ResourceBudget, RuntimeSnapshot, TemporalSnapshot,
};
use crate::protocol::score_fusion::fuse_enhancement_tail;
use crate::protocol::segment::SegmentModel;
use crate::protocol::slab::{SessionCandidateSlab, SlabBounds, SlabRef};
use crate::protocol::speculative::{verify_draft, DraftVerification};
use crate::protocol::speculative_kv::{prefix_hash, SpeculativeKV};
use crate::protocol::stage::{
    CapabilityService, CapabilityStage, CloudJob, CloudPayload, ContinuationPost, ContinuationTerminal,
    DecodeRequest, DecodeService, EnhancementJob, InputService, MergerConfig,
    PhoneticOps, PresentSink, FROZEN_SLOT_COUNT, NEURAL_POOL_TOP_N,
};
use crate::protocol::stamp::{
    AcceptanceMode, ApplicabilitySnapshot, CommitAnchor, DependencyMask, PredictionResult,
    ResultStamp,
};
use crate::protocol::stash::PushOutcome;
use crate::protocol::table::{CompositionRules, TableProfile};
#[cfg(test)]
use crate::runtime::candidate_rank::place_at_front;
use crate::runtime::candidate_rank::{CandidateRankRequest, CandidateRanker};
use crate::runtime::caps_overlay;
use crate::runtime::continuation::{
    classify_key, key_directive, validate_delta, ContinuationHold, ContinuationHostProfile,
    ContinuationTicket, HoldDirective,
};
use crate::runtime::dispatch_runtime::DispatchController;
use crate::runtime::ingress::{command_hotkey, page_turn_delta, CommandHotkey};
use crate::runtime::learning::{
    LearningAction, LearningDispatcher, LearningEvent, LearningTargets,
};
use crate::runtime::policy::PolicyEngine;
use crate::runtime::projection::{base_projection_apply, should_run_base_pipeline, BaseProjection};
use crate::runtime::reducer::{
    current_remaining_span, reduce_cancel, reduce_caps_flush, reduce_focus_out, reduce_key_with_rules,
    reduce_select, reduce_split_syllable, reduce_toggle_mode, us_qwerty_shift_char,
};
use crate::runtime::transaction::{
    fact_transition, fact_transition_with_editing_and_rules, fact_transition_with_rules,
};
use crate::state::{
    CandidateEntry, Command, CompositionState, InputMode, ReduceOutput, StateStore,
};

/// P5 §6.9：Ghost Text 活跃状态（呈现给用户的建议；ROW3 数字键按槽采纳）
#[derive(Debug, Clone, PartialEq)]
pub struct GhostSuggestion {
    /// 当前呈现的建议文本（用户所见）
    pub text: String,
    /// 置信度 0.0-1.0
    pub confidence: f32,
    /// 是否仍在流式加载
    pub streaming: bool,
    /// 所在 epoch
    pub epoch: u64,
    /// ADR-0004：这条 Ghost 属于精排、生成、续写、前缀补全、段习惯还是 Emoji。
    pub channel: crate::runtime::admission::SuggestionChannel,
}

/// ADR-0019 §5：ROW3 变更后数字键仍绑定更新前快照的保护窗口。
pub(super) const ROW3_DIGIT_PROTECT_MS: u64 = 150;

/// Digit-key binding snapshot while the live bank may already have moved.
#[derive(Debug, Clone)]
pub(super) struct Row3DigitLock {
    pub texts: [Option<String>; 5],
    pub until_ms: u64,
}

/// Arrival-ordered ROW3 suggestion bank (max 5). Keys 6/7/8/9/0 → slots 0–4.
#[derive(Debug, Clone, Default)]
pub struct SuggestionBank {
    slots: [Option<GhostSuggestion>; 5],
}

impl SuggestionBank {
    pub fn new() -> Self {
        Self {
            slots: [None, None, None, None, None],
        }
    }

    pub fn clear(&mut self) {
        self.slots = [None, None, None, None, None];
    }

    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(|s| s.is_none())
    }

    pub fn get(&self, idx: usize) -> Option<&GhostSuggestion> {
        self.slots.get(idx).and_then(|s| s.as_ref())
    }

    /// Insert into first free slot; `None` if bank is full (drop).
    pub fn insert_arrival(&mut self, g: GhostSuggestion) -> Option<usize> {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(g);
                return Some(i);
            }
        }
        None
    }

    pub fn take(&mut self, idx: usize) -> Option<GhostSuggestion> {
        self.slots.get_mut(idx).and_then(|s| s.take())
    }

    pub fn iter_filled(&self) -> impl Iterator<Item = (usize, &GhostSuggestion)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|g| (i, g)))
    }

    pub fn snapshot_texts(&self) -> [Option<String>; 5] {
        [
            self.slots[0].as_ref().map(|g| g.text.clone()),
            self.slots[1].as_ref().map(|g| g.text.clone()),
            self.slots[2].as_ref().map(|g| g.text.clone()),
            self.slots[3].as_ref().map(|g| g.text.clone()),
            self.slots[4].as_ref().map(|g| g.text.clone()),
        ]
    }

    /// Any slot carries this channel (ADR-0004 priority checks).
    pub fn has_channel(&self, channel: crate::runtime::admission::SuggestionChannel) -> bool {
        self.slots
            .iter()
            .any(|s| s.as_ref().is_some_and(|g| g.channel == channel))
    }

    /// Replace existing slots of `channel` in-place (ascending index); extras
    /// use [`Self::insert_arrival`]. Empty `texts` clears that channel only.
    pub fn replace_channel_inplace(
        &mut self,
        channel: crate::runtime::admission::SuggestionChannel,
        texts: &[String],
        epoch: u64,
    ) -> bool {
        let mut changed = false;
        let mut owned: Vec<(usize, GhostSuggestion)> = self
            .slots
            .iter_mut()
            .enumerate()
            .filter_map(|(i, slot)| {
                let same = slot.as_ref().is_some_and(|g| g.channel == channel);
                if same {
                    Some((i, slot.take().unwrap()))
                } else {
                    None
                }
            })
            .collect();
        owned.sort_by_key(|(i, _)| *i);
        let mut text_iter = texts.iter();
        for (idx, mut old) in owned {
            if let Some(text) = text_iter.next() {
                if old.text != *text {
                    changed = true;
                }
                old.text = text.clone();
                old.epoch = epoch;
                old.streaming = false;
                old.channel = channel;
                self.slots[idx] = Some(old);
            } else {
                changed = true;
                // slot already taken → leave empty (key positions do not shift)
            }
        }
        for text in text_iter {
            if text.is_empty() {
                continue;
            }
            if self
                .insert_arrival(GhostSuggestion {
                    text: text.clone(),
                    confidence: 0.0,
                    streaming: false,
                    epoch,
                    channel,
                })
                .is_some()
            {
                changed = true;
            }
        }
        changed
    }
}

/// P5 §6.9：Ghost 接受键（→=续写后缀；Tab 键盘采纳已废除，枚举保留供语义事件）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhostAcceptKey {
    Tab,
    ArrowRight,
}

/// Bounded Base Pipeline result before Session Actor publication.
struct BasePipelineOutput {
    state: CompositionState,
    freeze_candidates: Vec<Candidate>,
    preedit: String,
    local_pool: Vec<(String, f32)>,
    plan: InferencePlan,
}

/// INV-10: pending FrameReady per Session. Extra publications merge to the
/// latest applicable Projection. Must not grow without bound.
pub const PENDING_FRAME_READY_LIMIT: usize = 2;

/// Shift 双击/连击消歧窗口（ms）：窗口内第二个 Shift DOWN → 突发（透传宿主）；
/// 超时 → 单击确认（toggle）。
const DOUBLE_TAP_WINDOW_MS: u64 = 250;

/// 调度器 —— 核心编排器（依赖注入）
///
/// 具体服务经构造器注入（`Arc<dyn Trait>`）；`platform/abi` 负责组装：
/// - `decode`    → `auri_decoder::DecodeEngine`（L2+L3 解码管线）
/// - `present`   → `auri_ranking::Merger`（PresentationEvent 发布）
/// - `input`     → `auri_input::InputServiceAdapter`
/// - `capability`→ `auri_capabilities::CapabilityServiceAdapter`
/// P4-B2 per-role suggestion storage. The state still carries only the
/// arbitrated overlay; lower-role results are retained here so a later
/// invalidation can fall back without relying on completion order.
#[derive(Clone)]
pub(super) struct RoleResult {
    pub overlay: crate::runtime::admission::RefinementOverlay,
    pub stored_at_ms: u64,
    pub ttl_ms: Option<u64>,
}

impl RoleResult {
    fn expired(&self, now_ms: u64) -> bool {
        self.ttl_ms
            .is_some_and(|ttl| now_ms >= self.stored_at_ms.saturating_add(ttl))
    }
}

#[derive(Default)]
pub(super) struct SuggestionRoleStore {
    generation: u64,
    roles: [Option<RoleResult>; 2],
}

impl SuggestionRoleStore {
    fn slot(role: crate::runtime::frame_shadow::SuggestionModelRole) -> Option<usize> {
        match role {
            crate::runtime::frame_shadow::SuggestionModelRole::CloudSentence => Some(0),
            crate::runtime::frame_shadow::SuggestionModelRole::SyncNoise => None,
        }
    }

    pub(super) fn sync_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.roles = [None, None];
        }
    }

    pub(super) fn put(
        &mut self,
        role: crate::runtime::frame_shadow::SuggestionModelRole,
        overlay: crate::runtime::admission::RefinementOverlay,
        now_ms: u64,
    ) {
        if let Some(slot) = Self::slot(role) {
            let ttl_ms = overlay.ttl_ms;
            self.roles[slot] = Some(RoleResult {
                overlay,
                stored_at_ms: now_ms,
                ttl_ms,
            });
        }
    }

    pub(super) fn best(&self) -> Option<&RoleResult> {
        self.roles[0].as_ref()
    }

    pub(super) fn contains(&self, role: crate::runtime::frame_shadow::SuggestionModelRole) -> bool {
        Self::slot(role)
            .and_then(|slot| self.roles[slot].as_ref())
            .is_some()
    }

    /// Drop role results when cloud-sentence is disabled.
    pub(super) fn retain_enabled(&mut self, cloud_sentence: bool) -> bool {
        if !cloud_sentence && self.roles[0].take().is_some() {
            true
        } else {
            false
        }
    }

    pub(super) fn expire(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        for role in &mut self.roles {
            if role.as_ref().is_some_and(|entry| entry.expired(now_ms)) {
                *role = None;
                changed = true;
            }
        }
        changed
    }
}

/// Input-family pipeline selected at session assembly.
///
/// `Phonetic` owns the pinyin-only ops; `Table` owns a table profile and does not
/// expose [`PhoneticOps`] to the scheduler.
pub enum CompositionPipeline {
    Phonetic(Arc<dyn PhoneticOps>),
    Table(crate::protocol::TableProfile),
}

impl CompositionPipeline {
    pub fn is_table(&self) -> bool {
        matches!(self, Self::Table(_))
    }
}

pub struct Scheduler {
    /// 状态存储
    pub(super) store: Arc<StateStore>,
    /// 策略引擎
    pub(super) policy: PolicyEngine,
    /// 引擎配置（CoreConfig —— 剪枝/归一化参数内部固化）
    pub(super) config: RwLock<CoreConfig>,
    /// ★ P2 Config 热更新：CompositionSemantic 变更在活跃组合期间的挂起配置（Deferred 收尾）
    pub(super) pending_config: RwLock<Option<CoreConfig>>,
    /// User-dictionary root (`[userdict].path`). Partitions live underneath.
    pub(super) userdict_root: RwLock<Option<String>>,
    /// Code space currently bound for that root.
    pub(super) userdict_space: RwLock<Option<crate::protocol::mode::CodeSpace>>,
    /// ★ A1 §4.4：用户配置代次（ConfigEpoch 侧计数；每次配置应用递增）
    pub(super) config_epoch: AtomicU64,
    /// Composition-semantic domain epoch (`ConfigSnapshot.composition_semantics_epoch`).
    pub(super) composition_semantics_epoch: AtomicU64,
    /// Inference-domain epoch (`ConfigSnapshot.inference_epoch`).
    pub(super) inference_epoch: AtomicU64,
    /// ★ A1 §4.4：Output 域代次（OutputOnly 变更递增；ConfigSnapshot.output_epoch 的写入方）
    pub(super) output_epoch: AtomicU64,
    /// ★ A4 G5：当前 Focus 代次（FocusIn 时递增；跨 Focus 旧 context 观察据此拒绝）
    pub(super) current_focus: AtomicU64,
    /// ABI-visible composition semantic generation. Never `state.epoch` / CoreEpoch.
    pub(super) composition_generation: AtomicU64,
    /// Last accepted Wrapper-issued ContextGeneration. Never FocusGeneration.
    pub(super) accepted_context_generation: AtomicU64,
    /// Session-local IntentToken for TemporalSnapshot / LifecycleFence.
    pub(super) intent_token: AtomicU64,
    /// Sole Host Operation Serial allocator (`TemporalSnapshot.next_serial`).
    /// Incremented only for H Effects. C-ABI HostCommand must not mint another.
    pub(super) next_serial: AtomicU64,
    /// Sole FrameId allocator for this Session Actor (ABI paint + FrameReady).
    pub(super) frame_ids: crate::runtime::generation::FrameIdClock,
    /// 实验：按键同步候选过滤（4M fast filter；由装配层注入）。
    pub(super) sync_filter: Option<Arc<dyn crate::protocol::stage::SyncCandidateFilter>>,
    /// Config signature of the injected sync filter (path + margins + budget).
    /// Unrelated config reloads must not reset the filter/warm-up state.
    pub(super) sync_filter_signature: Option<u64>,
    /// Table exact multi-char surface scorer (4M; assembly-injected). Own
    /// Reranker / EWMA; shares SentenceModel weights with the sync filter.
    pub(super) table_surface_scorer: Option<Arc<dyn crate::protocol::stage::TableSurfaceScorer>>,
    /// 最近一次同步过滤的整次结果（Applied / Skipped + 原因；可观察/测试）。
    pub(super) last_sync_filter_outcome: RwLock<Option<crate::protocol::stage::SyncFilterOutcome>>,
    /// C1：最近一次 4M 重排 shadow；只观察，不改变展示顺序。
    pub(super) last_sync_rerank_plan: RwLock<Option<crate::protocol::stage::SyncRerankPlan>>,
    /// C2 canary counters for default display rerank.
    pub(super) sync_rerank_canary: Mutex<crate::protocol::stage::SyncRerankCanaryStats>,
    /// ★ A13 §6.3：最近一次控制面产出的 InferencePlan（可观察/测试）
    pub(super) last_plan: RwLock<Option<InferencePlan>>,
    /// ★ D5 §4.2：最近一次 Stage C 产出 InferenceResult（可观察/测试）
    pub(super) last_inference: RwLock<Option<InferenceResult>>,
    /// P5：最近一次 CandidateRanker trace（可观察/测试；不默认写日志）。
    pub(super) last_rank_trace: RwLock<Option<crate::runtime::candidate_rank::RankTrace>>,
    /// P2 校准：opt-in replay 采集（AURITYPE_REPLAY_CORPUS）；默认关闭。
    pub(super) replay: crate::runtime::calibration::ReplayCapture,
    /// ★ A12：最近一次编辑路径分派 Tier（0=Tier1 1=Tier2 2=Tier3；u8::MAX=未分派）
    pub(super) last_edit_tier: AtomicU8,
    /// ★ P2 §4.6：OS/Host 上下文异步同步镜像（ContextMirror；Critical Path 只读 last_known，禁同步获取）
    pub(super) context_mirror: Mutex<ContextMirror>,
    /// REQ-4 中/英记忆。不进 CoreConfig，不写盘。缺省共享，与今天的全局一份相同。
    /// IBus 每次换窗口会新建引擎；生产路径把同一份 Arc 绑到本进程的每个 Scheduler。
    pub(super) mode_memory: Arc<Mutex<crate::runtime::mode_memory::ModeMemory>>,
    pub(super) app_identity: RwLock<auri_protocol::AppIdentitySnapshot>,
    pub(super) raw_app_identity: Mutex<auri_protocol::RawAppIdentity>,
    pub(super) mode_context_id: Mutex<Option<String>>,
    /// 有焦点时策略切换才取样当前身份。失焦后改用最近一次业务应用。
    pub(super) mode_focus_held: AtomicBool,
    /// ★ P2 G4/G12：语义事件非阻塞暂存（无锁 SPSC 环形，容量 32；Platform 挂起派发期间缓冲）
    pub(super) event_stash: crate::runtime::event_stash::LockFreeStash,
    /// ★ Phase 1（Wrapper State Authority）：Focus Stash 窗口状态（FocusOut 置位 /
    ///   FocusIn-Drain 清位；决定按键处置 STASH/PASS_THROUGH）。Core 唯一权威，
    ///   替代原 Python `_stashing`。
    pub(super) stashing: AtomicBool,
    /// Shift-click arm (not CoreState). Press arms; other keys disarm;
    /// lone release arms `pending_tap_deadline` (deferred ToggleInputMode).
    /// Scoped to `FocusGeneration`.
    pub(super) shift_click_armed: AtomicBool,
    /// `FocusGeneration` stored when the Shift arm was set. 0 = idle.
    pub(super) shift_armed_generation: AtomicU64,
    /// Gesture disambiguation deadline (ms since epoch). 0 = no pending tap.
    /// A lone Shift UP sets this; resolution is Single Tap (`ToggleInputMode`)
    /// on either (a) a disambiguating event — second Shift DOWN within the
    /// window → Double Tap (cancel, both Shifts forwarded to host), any other
    /// key → resolve now — or (b) the scheduler deadline via `advance(now)`.
    pub(super) pending_tap_deadline: AtomicU64,
    /// True while consuming the second stroke of a Double-Tap (Shift DOWN
    /// already consumed; Shift UP will be consumed and the flag cleared).
    pub(super) consuming_double_tap: AtomicBool,
    /// Shift Down (L or R) seen in this generation with no matching Up (repeat inference).
    pub(super) shift_down_held: AtomicBool,
    pub(super) shift_held_generation: AtomicU64,
    /// Caps Down seen in this generation with no matching Up (repeat inference).
    pub(super) caps_down_held: AtomicBool,
    pub(super) caps_held_generation: AtomicU64,
    /// 0 = none, 1 = on, 2 = off. Set when the Caps press flushes a confirmed
    /// prefix: that frame keeps the old lamp (the commit belongs to L=0), and
    /// the new lamp is published on Caps release. This avoids a frame that
    /// both paints the Caps badge and commits Chinese (INV-24).
    pub(super) caps_lamp_pending: AtomicU8,
    /// SEM-KEY-LIFECYCLE: suppress Press/Repeat of armed keysyms until Release/Focus/failsafe.
    pub(super) consumed_key_lifecycle: Mutex<ConsumedKeyLifecycle>,
    /// OutcomeTransition: Unknown host evidence entered Reconciliation (INV-21).
    pub(super) reconciliation: Mutex<crate::runtime::reconciliation::ReconciliationMachine>,
    /// Frozen Host Mutation record for bounded compensation (retry ≤ 1).
    pub(super) host_op_record: Mutex<Option<crate::runtime::compensation::HostOperationRecord>>,
    /// Post-return H ops, issued after Base Frame with kernel Serial.
    pub(super) pending_host_ops: Mutex<Vec<crate::runtime::compensation::PendingHostOp>>,
    /// Reconciliation asked for Q host queries after the Base Frame.
    pub(super) q_reobserve: AtomicBool,
    /// AdmissionApply wrote an overlay that still needs a FrameReady.
    pub(super) enhancement_pending: AtomicBool,
    /// Base Frame `execution_state` = Refining(mask) until post-frame issue.
    pub(super) refining_mask: AtomicU32,
    /// Enhancement jobs held until after Base Frame + H (cloud sentence / continuation).
    pub(super) pending_enhancement: Mutex<Option<PendingEnhancement>>,
    /// Runtime-issued session identity for process-wide workers (0 = unbound / tests).
    pub(super) session_id: AtomicU64,
    /// Monotonic per-session cloud ticket.
    pub(super) cloud_ticket: AtomicU64,
    /// Cancel flag of the last issued cloud job (sentence or continuation).
    pub(super) cloud_cancel: Mutex<Option<Arc<AtomicBool>>>,
    /// Worker → Session Actor neural mailbox (INV-08/09).
    pub(super) async_admissions: Arc<crate::runtime::admission::AsyncAdmissionMailbox>,
    /// Cloud mux → Session Actor cloud-sentence mailbox (ADR-0019; separate from neural).
    pub(super) cloud_sentences:
        Arc<crate::runtime::admission::AsyncMailbox<crate::runtime::admission::QueuedCloudSentence>>,
    /// Worker → Session Actor Ghost mailbox (Render-only, not CoreState).
    pub(super) ghost_mailbox:
        Arc<crate::runtime::admission::AsyncMailbox<crate::protocol::stage::GhostDelivery>>,
    /// RFC R1：Worker → Session Actor 续写终态 mailbox（一次请求一个终态）。
    pub(super) continuation_mailbox:
        Arc<crate::runtime::admission::AsyncMailbox<ContinuationTerminal>>,
    /// Last presented-frame id acked through OutcomeTransition (0 = none).
    pub(super) last_acked_frame_id: AtomicU64,
    /// ★ P3-D G15：最近一次 Commit 原子捕获（CommitAnchor；提交正确性绑定 anchor）
    pub(super) last_commit_anchor: Mutex<Option<CommitAnchor>>,
    /// Last candidate-backed table commit surface (P10 idle Z repeat).
    pub(super) last_committed_surface: Mutex<Option<String>>,
    /// ★ P3-D §6.5：精排结果缓存（有界 LRU）
    pub(super) refinement_cache: Mutex<RefinementCache>,
    /// P4-B：当前 suggestion overlay 的模型角色；只做角色仲裁，不按完成序覆盖。
    pub(super) refinement_role: Mutex<Option<crate::runtime::frame_shadow::SuggestionModelRole>>,
    /// P4-B2：按角色保存 4M/25M 结果；state 只放仲裁后的 overlay。
    pub(super) suggestion_roles: Mutex<SuggestionRoleStore>,
    /// P4-C：CommitIntent ledger（payload 由 target 派生，CommitId 只派发一次）。
    pub(super) commit_intents: Mutex<crate::runtime::commit_intent::CommitIntentMachine>,
    /// 最近一次已派发的 CommitIntent（诊断/测试）。
    pub(super) last_commit_intent: Mutex<Option<crate::runtime::commit_intent::CommitIntent>>,
    /// ★ P3-E G17.2：分代环形 Slab（会话级只读对象；Intent Ring + Persistent 双区）
    pub(super) candidate_slab: Mutex<SessionCandidateSlab>,
    /// ★ P4-E G16：同形异源合并器（MultiProvenanceResolver；异步注入路径构建索引）
    pub(super) multi_provenance: Mutex<MultiProvenanceResolver>,
    /// ★ P4-F N1：Speculative KV 缓存（有界 LRU；verify 后 KV 增量复用）
    pub(super) speculative_kv: Mutex<SpeculativeKV>,
    /// ★ P4-F §6.9：PredictionResult 消费（Prediction Channel 一等公民；最近预测结果）
    pub(super) last_prediction: Mutex<Option<PredictionResult>>,
    /// ★ P5 §6.9：ROW3 建议银行（到达序最多 5 槽；数字 6/7/8/9/0 采纳）
    pub(super) ghost_state: Mutex<SuggestionBank>,
    /// 最近一次已下发到 PresentSink 的 ROW3 文本（保护锁基准）。
    pub(super) last_published_suggestions: Mutex<[Option<String>; 5]>,
    /// ROW3 变更后 N ms 内，数字键绑定此快照（ADR-0019 §5）。
    pub(super) row3_digit_lock: Mutex<Option<Row3DigitLock>>,
    /// ROW3 拼音前缀补全：最近一次查库的前缀与结果（同前缀复用；清除时置空）。
    pub(super) last_issued_prefix: Mutex<Option<prefix_completion::IssuedPrefix>>,
    /// ★ P5/轮询联动：续写请求在途登记（epoch 标记；0=无在途）。
    ///   platform 物化 final GhostText / ClearGhost 时按 epoch 清除（旧任务迟到事件不误清）。
    pub(super) continuation_in_flight: AtomicU64,
    /// RFC R1：续写待确认组合的规范状态（Idle / Requesting / Ready）。
    ///   Actor 串行修改；不写入 `CompositionState.preedit`。
    pub(super) continuation_hold: Mutex<ContinuationHold>,
    /// 会话内单调续写票据号（0 = 尚未分配）。
    pub(super) next_continuation_request_id: AtomicU64,
    /// RFC R1 0.7：宿主可见 preedit + FrameReady 能力（由 C-ABI 发布，不可猜）。
    pub(super) continuation_host_profile: Mutex<ContinuationHostProfile>,
    /// ★ E4-D G20.4：Critical Path 广播标志（按键首指令周期 enter/收尾 exit；worker 让核观察）
    pub(super) critical_path: Arc<CriticalPathFlag>,
    /// ★ E4-D G20：滞回派发控制器（ControlStateMachine + Cadence Burst + Burst QoS）
    pub(super) dispatch: Mutex<DispatchController>,
    /// ★ E4-C N8：最近击键时刻（ms；Cadence Burst 停顿检测）
    pub(super) last_key_ms: Mutex<u64>,
    /// 本键相对上一键的间隙（ms；在覆盖 `last_key_ms` 前写入，供同键 arm/dispatch）。
    pub(super) inter_key_gap_ms: AtomicU64,
    /// Phase C：arm 时本地池 (top1−top2, top1_score)，供 G9 Speculative 强调。
    pub(super) last_local_margin: Mutex<(f32, f32)>,
    /// Tier1 精排空转观测（armed/cancelled/issued/ghost_accept）。
    pub(super) enhancement_telemetry: crate::runtime::diagnostics::EnhancementTelemetry,
    /// issue 后至结果落地/取消前为 true（供 cancelled 计数）。
    pub(super) enhancement_inflight: AtomicBool,
    /// 简拼 L1 已尝试过的 preedit（同串只拉一次，避免每翻页重扫）。
    pub(super) abbrev_l1_attempted: Mutex<String>,
    // ── 依赖注入的服务（G0-Rev1 §4.7）──
    /// 解码服务（L2+L3；platform/abi 注入 DecodeEngine）
    pub(super) decode: Arc<dyn DecodeService>,
    /// 装配期选定的输入法族管线（拼音/码表）。
    pub(super) pipeline: CompositionPipeline,
    /// Mutable table profile (P7 hot config); `pipeline` keeps only the family.
    pub(super) table_profile: RwLock<TableProfile>,
    /// 呈现服务（L2 ranking；platform/abi 注入 Merger）
    pub(super) present: Arc<dyn PresentSink>,
    /// 段习惯（跨会话同码重排；platform/abi 注入；默认 Noop）
    pub(super) segment_habit: Arc<dyn crate::protocol::stage::SegmentHabitService>,
    /// 输入历史（跨会话说法插队；platform/abi 注入；默认 Noop）
    pub(super) input_history: Arc<dyn crate::protocol::stage::InputHistoryService>,
    /// P2：统一 LearningEvent 分发（门禁 + 投影 + event_id 幂等）。
    pub(super) learning: LearningDispatcher,
    /// 输入/模式服务（L2 Stage A；platform/abi 注入 InputServiceAdapter）
    pub(super) input: Arc<dyn InputService>,
    /// 能力服务（P Capability Plane；platform/abi 注入 CapabilityServiceAdapter）
    pub(super) capability: Arc<dyn CapabilityService>,
    /// §31B CompositionEditingCaps from platform CapabilitySnapshot (no ABI dump).
    pub(super) composition_editing_caps: Mutex<CompositionEditingCaps>,
    /// CONTENT_TYPE Feature Supported/Partial → host URL/Email temporary Direct allowed.
    /// Unknown/Unsupported → false (never invent field types).
    pub(super) host_field_type_usable: AtomicBool,
    /// Host URL/Email temporary Direct overlay. `Some(stashed)` = override active;
    /// value is the user InputMode before host forced Direct. Not a third InputMode.
    /// Must not write ModeMemory / disk config.
    pub(super) host_direct_overlay: Mutex<Option<InputMode>>,
    /// ★ AI 任务投递通道（std::sync::mpsc，无需 tokio context）
    pub(super) ai_tx: Mutex<std::sync::mpsc::Sender<EnhancementJob>>,
    /// AI 结果完成回调（由 C-ABI 层注册，前端主动推送）
    pub(super) ai_callback: Mutex<Option<Arc<dyn Fn(Vec<(String, f32)>, u64) + Send + Sync>>>,
    /// AI 开始回调（异步精排启动时通知 UI）
    pub(super) ai_start_callback: Mutex<Option<Arc<dyn Fn(&str, u64) + Send + Sync>>>,
}

/// 当前时钟（ms）—— 运行时 wall-clock 毫秒（Session Memory 时间戳；非 Critical Path 精确时钟）
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 是否有活跃组合（§4.4 迁移裁决判定输入）
///
/// 非空 preedit、逐字选择事实、或已累计逐字字符视为活跃。
pub(super) fn has_active_composition(state: &CompositionState) -> bool {
    !state.preedit.is_empty()
        || !state.accumulated_chars.is_empty()
        || state.is_per_char_selecting()
}

/// 与 [`CadenceBreakWake::may_wake`] 对齐：键隙须 **大于** 250ms 才允许武装精排。
const ENHANCEMENT_CADENCE_GAP_MS: u64 = 250;

/// Tier1 云增强：仅键隙停顿 × 本地歧义才允许武装（防每键空转）。
pub(super) fn enhancement_cadence_permits(gap_ms: u64, has_ambiguity: bool) -> bool {
    gap_ms > ENHANCEMENT_CADENCE_GAP_MS && has_ambiguity
}

/// 事件处置结果（Wrapper State Authority，Phase 1，2026-08-20）
///
/// Core 对每个事件返回唯一处置，Wrapper 只按其渲染，不得自行推导——
/// `docs/protocol/wrapper-boundary-protocol.md` §4。
///
/// 枚举值对齐 frozen ABI（platform-semantic-abi.md §2）：
///   PASSED_THROUGH=0 CONSUMED=1 DEFERRED=2 STASHED=3
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventDisposition {
    /// 透传给宿主应用
    PassThrough = 0,
    /// Core 已消费（前端拦截）
    Consume = 1,
    /// 有界延迟（异步产出的中间态）
    Deferred = 2,
    /// Core 已入 Focus Stash（前端拦截；悬空期语义事件暂存）
    Stash = 3,
}

/// RFC R1：`execution_state` 的续写请求 pending 位（无输入副作用的 async pump 依据）。
pub const AURI_EXEC_CONTINUATION_REQUESTING: u32 = 1 << 15;

impl EventDisposition {
    /// C-ABI i32 表示（0=PASS_THROUGH 1=CONSUME 2=DEFERRED 3=STASH）
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// 首次学到一个用户词时写入的权重。
///
/// 取 50：低于常用词频（`他` 52508 一类），因此一次误选不会顶掉槽 0，只能在
/// 后续重复使用中按次累加（50/100/150…）变强。
const USER_WORD_LEARN_WEIGHT: u32 = 50;

mod admission;
mod commit;
mod config;
mod continuation;
mod habit_personalization;
mod inference;
mod learning;
mod prefix_completion;
mod presentation;
mod triage;

#[cfg(test)]
mod tests;

impl Scheduler {
    /// 构造（依赖注入）—— `platform/abi` 组装具体服务后调用
    pub fn new(
        store: Arc<StateStore>,
        decode: Arc<dyn DecodeService>,
        pipeline: CompositionPipeline,
        present: Arc<dyn PresentSink>,
        input: Arc<dyn InputService>,
        capability: Arc<dyn CapabilityService>,
        ai_tx: std::sync::mpsc::Sender<EnhancementJob>,
    ) -> Self {
        let table_profile = match &pipeline {
            CompositionPipeline::Table(profile) => *profile,
            CompositionPipeline::Phonetic(_) => TableProfile::default(),
        };
        Self {
            store,
            pipeline,
            table_profile: RwLock::new(table_profile),
            policy: PolicyEngine::new(),
            config: RwLock::new(CoreConfig::default()),
            pending_config: RwLock::new(None),
            userdict_root: RwLock::new(None),
            userdict_space: RwLock::new(None),
            config_epoch: AtomicU64::new(0),
            composition_semantics_epoch: AtomicU64::new(0),
            inference_epoch: AtomicU64::new(0),
            output_epoch: AtomicU64::new(0),
            current_focus: AtomicU64::new(0),
            composition_generation: AtomicU64::new(0),
            accepted_context_generation: AtomicU64::new(0),
            intent_token: AtomicU64::new(0),
            next_serial: AtomicU64::new(1),
            frame_ids: crate::runtime::generation::FrameIdClock::new(),
            sync_filter: None,
            sync_filter_signature: None,
            table_surface_scorer: None,
            last_sync_filter_outcome: RwLock::new(None),
            last_sync_rerank_plan: RwLock::new(None),
            sync_rerank_canary: Mutex::new(crate::protocol::stage::SyncRerankCanaryStats::default()),
            last_plan: RwLock::new(None),
            last_inference: RwLock::new(None),
            last_rank_trace: RwLock::new(None),
            replay: crate::runtime::calibration::ReplayCapture::from_env(),
            last_edit_tier: AtomicU8::new(u8::MAX),
            context_mirror: Mutex::new(ContextMirror::new()),
            mode_memory: Arc::new(Mutex::new(
                crate::runtime::mode_memory::ModeMemory::default(),
            )),
            app_identity: RwLock::new(auri_protocol::AppIdentitySnapshot::default()),
            raw_app_identity: Mutex::new(auri_protocol::RawAppIdentity::default()),
            mode_context_id: Mutex::new(None),
            mode_focus_held: AtomicBool::new(false),
            event_stash: crate::runtime::event_stash::LockFreeStash::new(),
            stashing: AtomicBool::new(false),
            shift_click_armed: AtomicBool::new(false),
            shift_armed_generation: AtomicU64::new(0),
            pending_tap_deadline: AtomicU64::new(0),
            consuming_double_tap: AtomicBool::new(false),
            shift_down_held: AtomicBool::new(false),
            shift_held_generation: AtomicU64::new(0),
            caps_down_held: AtomicBool::new(false),
            caps_held_generation: AtomicU64::new(0),
            caps_lamp_pending: AtomicU8::new(0),
            consumed_key_lifecycle: Mutex::new(ConsumedKeyLifecycle::new()),
            reconciliation: Mutex::new(crate::runtime::reconciliation::ReconciliationMachine::new()),
            host_op_record: Mutex::new(None),
            pending_host_ops: Mutex::new(Vec::new()),
            q_reobserve: AtomicBool::new(false),
            enhancement_pending: AtomicBool::new(false),
            refining_mask: AtomicU32::new(0),
            pending_enhancement: Mutex::new(None),
            session_id: AtomicU64::new(0),
            cloud_ticket: AtomicU64::new(0),
            cloud_cancel: Mutex::new(None),
            async_admissions: Arc::new(crate::runtime::admission::AsyncAdmissionMailbox::new(
                crate::runtime::admission::ASYNC_ADMISSION_BOUND,
            )),
            cloud_sentences: Arc::new(crate::runtime::admission::AsyncMailbox::new(
                crate::runtime::admission::ASYNC_ADMISSION_BOUND,
            )),
            ghost_mailbox: Arc::new(crate::runtime::admission::AsyncMailbox::new(
                crate::runtime::admission::ASYNC_ADMISSION_BOUND,
            )),
            continuation_mailbox: Arc::new(crate::runtime::admission::AsyncMailbox::new(8)),
            last_acked_frame_id: AtomicU64::new(0),
            last_commit_anchor: Mutex::new(None),
            last_committed_surface: Mutex::new(None),
            refinement_cache: Mutex::new(RefinementCache::new(32)),
            refinement_role: Mutex::new(None),
            suggestion_roles: Mutex::new(SuggestionRoleStore::default()),
            commit_intents: Mutex::new(crate::runtime::commit_intent::CommitIntentMachine::new()),
            last_commit_intent: Mutex::new(None),
            candidate_slab: Mutex::new(SessionCandidateSlab::new(SlabBounds::default())),
            multi_provenance: Mutex::new(MultiProvenanceResolver::new()),
            speculative_kv: Mutex::new(SpeculativeKV::new(64)),
            last_prediction: Mutex::new(None),
            ghost_state: Mutex::new(SuggestionBank::new()),
            last_published_suggestions: Mutex::new([None, None, None, None, None]),
            row3_digit_lock: Mutex::new(None),
            last_issued_prefix: Mutex::new(None),
            continuation_in_flight: AtomicU64::new(0),
            continuation_hold: Mutex::new(ContinuationHold::Idle),
            next_continuation_request_id: AtomicU64::new(0),
            continuation_host_profile: Mutex::new(ContinuationHostProfile::default()),
            critical_path: Arc::new(CriticalPathFlag::new()),
            dispatch: Mutex::new(DispatchController::new()),
            last_key_ms: Mutex::new(0),
            inter_key_gap_ms: AtomicU64::new(u64::MAX),
            last_local_margin: Mutex::new((0.0, 1.0)),
            enhancement_telemetry: crate::runtime::diagnostics::EnhancementTelemetry::default(),
            enhancement_inflight: AtomicBool::new(false),
            abbrev_l1_attempted: Mutex::new(String::new()),
            decode,
            present,
            segment_habit: Arc::new(crate::protocol::stage::NoopSegmentHabit),
            input_history: Arc::new(crate::protocol::stage::NoopInputHistory),
            learning: LearningDispatcher::new(),
            input,
            capability,
            // Desktop IME paths that emit MoveCaret behave as Supported until
            // platform publishes a CapabilitySnapshot via set_composition_editing_caps.
            composition_editing_caps: Mutex::new(CompositionEditingCaps::supported()),
            // CONTENT_TYPE defaults Unknown until platform publishes CapabilitySnapshot.
            host_field_type_usable: AtomicBool::new(false),
            host_direct_overlay: Mutex::new(None),
            ai_tx: Mutex::new(ai_tx),
            ai_callback: Mutex::new(None),
            ai_start_callback: Mutex::new(None),
        }
    }

    /// Bind the runtime-issued session identity (process-wide workers key on it).
    pub fn bind_session_id(&self, id: crate::protocol::epoch::SessionId) {
        self.session_id.store(id.as_u64(), Ordering::Relaxed);
    }

    pub fn session_id(&self) -> crate::protocol::epoch::SessionId {
        crate::protocol::epoch::SessionId(self.session_id.load(Ordering::Relaxed))
    }

    /// 装配层注入同步候选过滤器（实验 4M fast filter）。
    pub fn set_sync_filter(
        &mut self,
        filter: Arc<dyn crate::protocol::stage::SyncCandidateFilter>,
    ) {
        self.sync_filter = Some(filter);
        self.sync_filter_signature = None;
    }

    /// Inject the table exact-row surface scorer (assembly / tests).
    pub fn set_table_surface_scorer(
        &mut self,
        scorer: Arc<dyn crate::protocol::stage::TableSurfaceScorer>,
    ) {
        self.table_surface_scorer = Some(scorer);
    }

    /// Remove the table surface scorer (config reload / rollback).
    pub fn clear_table_surface_scorer(&mut self) {
        self.table_surface_scorer = None;
    }

    /// Install a filter together with the signature of the config that
    /// produced it.
    pub fn set_sync_filter_with_signature(
        &mut self,
        filter: Arc<dyn crate::protocol::stage::SyncCandidateFilter>,
        signature: u64,
    ) {
        self.sync_filter = Some(filter);
        self.sync_filter_signature = Some(signature);
    }

    /// `Some` only when the currently installed filter matches the config it
    /// was built from.
    pub fn sync_filter_signature(&self) -> Option<u64> {
        self.sync_filter_signature
    }

    /// Remove the injected filter. Configuration reload/rollback must call
    /// this before attempting a new injection; otherwise a disabled filter
    /// keeps running with stale model/margins.
    pub fn clear_sync_filter(&mut self) {
        self.sync_filter = None;
        self.sync_filter_signature = None;
    }

    /// 最近一次按键同步过滤的结果；未注入过滤器时为 `None`。
    pub fn last_sync_filter_outcome(&self) -> Option<crate::protocol::stage::SyncFilterOutcome> {
        *self.last_sync_filter_outcome.read().unwrap()
    }

    /// C1：最近一次 4M shadow 重排观察；不改顺序，仅用于评估。
    pub fn last_sync_rerank_plan(&self) -> Option<crate::protocol::stage::SyncRerankPlan> {
        self.last_sync_rerank_plan.read().unwrap().clone()
    }

    /// C2 canary counters: plan presence, would-change, applied.
    pub fn sync_rerank_canary_stats(&self) -> crate::protocol::stage::SyncRerankCanaryStats {
        *self.sync_rerank_canary.lock().unwrap()
    }

    /// 中英文切换（§6.1 / §4.3 G6）—— 写者 + ModeController 同步。
    pub fn toggle_input_mode(&self) -> InputMode {
        let _ = self.apply_toggle_input_mode();
        self.input.input_state().mode
    }

    /// 设置输入模式（ModeSwitch → 冻结表转移 + 写者对齐 + UI 指示）
    pub fn set_input_mode(&self, mode: InputMode) -> InputMode {
        if self.mode_switch_blocked() || !self.effective_policy().input_mode_toggle_allowed {
            return self.input.input_state().mode;
        }
        let old = self.store.get();
        let is_direct = old.is_direct();
        let want_direct = mode.is_direct();
        if is_direct != want_direct {
            self.publish_mode_switch(reduce_toggle_mode(&old));
        } else {
            let mode = self.input.set_mode(mode);
            self.present.send_input_mode(mode.is_direct(), old.epoch);
        }
        self.remember_displayed_mode();
        self.input.input_state().mode
    }

    /// 当前协议输入状态（mode · scheme；§4.2 CoreState.InputState）
    pub fn current_input_state(&self) -> InputState {
        self.input.input_state()
    }

    /// 设置输入方案（§4.5，P2）—— ModeController 单一事实源（Composition semantics，非 OutputPolicy）
    pub fn set_input_scheme(&self, scheme: InputScheme) -> InputScheme {
        self.input.set_scheme(scheme)
    }

    /// 当前输入方案（§4.5 单一事实源）
    pub fn current_input_scheme(&self) -> InputScheme {
        self.input.scheme()
    }

    /// 当前输入意图标识（单调推进，G6/G15）
    pub fn current_intent_token(&self) -> IntentToken {
        IntentToken(self.intent_token.load(Ordering::Relaxed))
    }

    /// 导出当前权威 CoreState 快照（五子态业务事实源）
    ///
    /// 统一状态模型：由 Session Actor 串行单写的活跃状态向规范五子态协议值投影。
    pub fn core_state(&self) -> crate::protocol::state::CoreState {
        self.store
            .core_state_with(self.current_input_scheme(), self.current_intent_token())
    }

    /// P0-A shadow projection. Diagnostic-only: never used by the production
    /// decision path and never mutates the live state.
    pub fn shadow_snapshot(&self) -> crate::runtime::frame_shadow::ShadowFrameSet {
        let state = self.store.get();
        let epoch = state.epoch.max(1);
        crate::runtime::frame_shadow::build_shadow(
            &state,
            crate::runtime::frame_shadow::FrameId::new(epoch),
            crate::runtime::frame_shadow::PresentationId::new(epoch),
            crate::runtime::frame_shadow::ShadowBuildOptions::default(),
        )
    }

    /// P0-A old-behavior replay against the current live CompositionState.
    /// Diagnostic-only; no state mutation.
    pub fn shadow_replay(&self) -> crate::runtime::frame_shadow::ReplayReport {
        let state = self.store.get();
        let epoch = state.epoch.max(1);
        crate::runtime::frame_shadow::replay_old_behavior(
            &state,
            crate::runtime::frame_shadow::FrameId::new(epoch),
            crate::runtime::frame_shadow::PresentationId::new(epoch),
        )
    }

    /// P4-D：Runtime 事件入口（模型就绪 / 能力变更 / 云端结果）
    ///
    /// CloudResult 按 EffectLevel 分派：
    /// - 云端关闭、密码框或对账屏障：任何档位都不写状态、不写记忆。
    /// - L0/L0′ → 事件上的 Intent、修订、代次必须仍是当前栅栏，否则丢掉；通过后与端侧同一分流。
    /// - L1 → 只在活跃 Intent 上写带 TTL 的弱上下文，不写 Observed Memory。缺 TTL 或 Intent 不符则丢掉。
    /// - L2 → 到达时不写记忆；P2 后 Memory 层已删除，云端结果不产生词汇写入。
    pub fn on_runtime_event(&self, event: RuntimeEvent) {
        match event {
            RuntimeEvent::ModelReady { .. } => {
                // ModelEpoch 生产由 Lifecycle 激活铺路（当前运行时代次恒 0）
            }
            RuntimeEvent::CapabilityChanged => {
                // Caps are applied via Session::publish_platform_caps →
                // set_composition_editing_caps (C-ABI capability_changed / activate).
            }
            RuntimeEvent::CloudResult { .. } => self.apply_runtime_cloud(event),
        }
    }

    /// 当前状态 Epoch
    pub fn epoch(&self) -> u64 {
        self.store.epoch()
    }

    /// 获取状态存储的只读引用（供 C-ABI 层读取/写入 CompositionState）
    pub fn store(&self) -> &Arc<StateStore> {
        &self.store
    }

    /// 获取呈现服务（供 C-ABI 层发送 Clear 事件等）
    pub fn present(&self) -> &Arc<dyn PresentSink> {
        &self.present
    }

    /// 重置当前组合上下文（焦点丢失 / 取消）
    ///
    /// 取消当前 preedit、清空候选、取消后台 AI 任务（`Command::Clear` 路径）。
    pub fn reset(&self) {
        let _ = self.on_core_event(CoreEvent::Command(CommandEvent::Clear));
    }

    /// ★ AURI_DEBUG per-key 节点耗时行（含 preedit 文本）。门控：
    /// `debug_timing_enabled`（AURI_DEBUG）× `text_diagnostics_allowed`
    /// （secret / 隐私 → 整行静默，无纯计时回退）。未走到的阶段传 None 省略。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_key_node_timing(
        &self,
        tag: &str,
        epoch: u64,
        preedit: &str,
        reduce_dur: std::time::Duration,
        pipeline_us: Option<u128>,
        cmds_us: Option<u128>,
        freeze_us: Option<u128>,
        arm_us: Option<u128>,
        t_total: &Instant,
    ) {
        if !crate::runtime::diagnostics::debug_timing_enabled() {
            return;
        }
        if !crate::runtime::diagnostics::text_diagnostics_allowed(&self.effective_policy()) {
            return;
        }
        crate::runtime::diagnostics::emit_timing(
            &crate::runtime::diagnostics::format_key_node_text_timing(
                tag,
                epoch,
                preedit,
                reduce_dur.as_micros(),
                pipeline_us,
                cmds_us,
                freeze_us,
                arm_us,
                t_total.elapsed().as_micros(),
            ),
        );
    }

    /// 协议 `KeyEvent` 主路径（拦截 → FactTransition → pipeline → present）。
    /// ABI / `on_core_event(Key)` 直接进入。
    pub fn process_protocol_key(&self, k: ProtocolKey) -> bool {
        let t_total = Instant::now();
        self.tick_reconciliation(now_ms());
        // 0.3：同一 Actor turn 先安装已到达的续写终态，再解释本 turn 的按键。
        self.drain_continuation_mailbox();

        // ★ E4-D G20.4：按键首指令周期广播 CriticalPathActive（worker 让核观察；RAII drop 复位）
        let _critical = self.critical_path.guard();
        // ★ E4-C N8：先捕获相对上一键间隙，再写时间戳（同键 arm/dispatch 依赖 gap）
        {
            let now = now_ms();
            let mut last = self.last_key_ms.lock().unwrap();
            let gap = if *last == 0 {
                u64::MAX
            } else {
                now.saturating_sub(*last)
            };
            self.inter_key_gap_ms.store(gap, Ordering::Relaxed);
            *last = now;
        }

        // ── 手势决议：必须在 observe_lamp_from_key 之前（用上一事件的 L 状态） ──
        self.resolve_pending_tap(&k);

        self.observe_lamp_from_key(&k);

        if let Some(consumed) = self.intercept_caps_key(&k) {
            return consumed;
        }
        if let Some(consumed) = self.intercept_consumed_key_lifecycle(&k) {
            return consumed;
        }
        if let Some(consumed) = self.intercept_latin_overlay(&k) {
            return consumed;
        }

        // RFC R1 0.5：待确认组合的按键裁决。字母/标点在清除 hold 后只 falling
        // through 一次；确认/透传由这里定终态，包装层不得重放原键。
        if let Some(consumed) = self.handle_continuation_hold_key(&k) {
            return consumed;
        }

        // ★ P5（§6.9）：→ 续写后缀采纳（Tab 键盘采纳已废除）——提前短路。
        if self.try_accept_ghost_key(&k) {
            return true;
        }

        // ROW3：数字 6/7/8/9/0 采纳建议槽（空槽 Consume+No-op）；须在清银行之前。
        if self.try_commit_suggestion_digit(&k) {
            return true;
        }

        // 空闲态按 Tab：取光标前最大可用文本武装 AI 续写；Ready 后再按 Tab 上屏。
        if self.try_tab_idle_continuation(&k) {
            return true;
        }

        // 小实验（默认关）：空闲编辑器内 Ctrl+Right → 选区文本优先，否则 surrounding 前文；
        // 武装续写并消费按键。开启：AURI_EXPERIMENT_CTRL_RIGHT_CONTINUATION=1。
        // ADR-0011 接受前勿作为默认产品行为。
        if self.try_experiment_ctrl_right_idle_continuation(&k) {
            return true;
        }

        if let Some(consumed) = self.intercept_mode_hotkeys(&k) {
            return consumed;
        }
        if let Some(consumed) = self.intercept_segment_chord(&k) {
            return consumed;
        }
        if let Some(consumed) = self.intercept_command_hotkeys(&k) {
            return consumed;
        }
        if let Some(consumed) = self.intercept_page_turn(&k) {
            return consumed;
        }
        // 无修饰 ←/→：候选焦点（有候选时）；Ghost→ 已在 try_accept_ghost_key 抢先。
        if let Some(consumed) = self.intercept_candidate_focus(&k) {
            return consumed;
        }
        // REQ-2：Home/End + Ctrl/Alt←/→ 组合内光标；裸 ←/→ 不再移动 caret。
        if let Some(consumed) = self.intercept_caret_navigation(&k) {
            return consumed;
        }

        // 继续打字 / Esc / 候选选择 / 提交才清除建议银行。
        // 字母抬起不是新输入：精排常在按下之后、抬起之前显示。抬起若清掉建议，
        // 面板仍留着底栏但银行已空。建议数字键已由 try_commit_suggestion_digit 处理；
        // Tab 不再采纳，也不得顺带清空银行（透传 no-op）。
        let is_tab = matches!((k.key_char, k.keyval), ('\t', _) | ('\0', 0xFF09));
        if !k.is_key_release && !is_tab && !self.ghost_state.lock().unwrap().is_empty() {
            let epoch = self.store.get().epoch;
            self.present.clear_ghost(epoch);
            self.present
                .send_suggestions([None, None, None, None, None], epoch);
            self.clear_ghost_state();
        }

        if let Some(consumed) = self.intercept_output_width(&k) {
            return consumed;
        }

        if self.is_table() {
            if let Some(consumed) = self.try_table_repeat_key(&k) {
                return consumed;
            }
            if let Some(consumed) = self.try_table_select_key(&k) {
                return consumed;
            }
            if let Some(consumed) = self.try_table_digit_suffix(&k) {
                return consumed;
            }
            if let Some(consumed) = self.try_table_overflow_commit(&k, t_total) {
                return consumed;
            }
        }

        let old_state = self.store.get();
        // Space：候选确认（可 Freeze）；Enter：raw preedit 上屏（不转换）。
        let space_confirm = k.key_char == ' ' && !k.is_key_release;
        let enter_confirm = matches!(k.key_char, '\n' | '\r') && !k.is_key_release;
        let keyval = k.keyval;

        let policy = self.effective_policy();
        let temporal = self.temporal_snapshot();
        let ft = fact_transition_with_rules(
            &old_state,
            &CoreEvent::Key(k),
            &policy,
            &temporal,
            self.composition_rules(),
        );
        self.commit_temporal(&ft);
        let output = ReduceOutput {
            state: ft.state,
            commands: ft.effects,
        };
        let handled = matches!(ft.disposition, InputDisposition::Consumed(_));

        self.finalize_key_reduce(
            t_total,
            old_state,
            output,
            handled,
            space_confirm,
            enter_confirm,
            false,
            keyval,
        )
    }

    /// Shared post-FactTransition path (punct merge → pipeline → commands → present).
    pub(super) fn finalize_key_reduce(
        &self,
        t_total: Instant,
        old_state: Arc<CompositionState>,
        output: ReduceOutput,
        mut handled: bool,
        space_confirm: bool,
        enter_confirm: bool,
        is_focus_out: bool,
        keyval: u32,
    ) -> bool {
        let t_reduce = t_total.elapsed();

        // Native：提交里的半角标点转中文标点（表外符号如 @ 保持半角）。字母数字保持半角。
        // 数字键盘 KP_Decimal 保持原生 `.`，不映射成「。」（与主键盘 `.` 区分）。
        // INV-24: Overlay forbids CJK punct — consume policy, do not re-read LOCK.
        let mut cmds = output.commands.clone();
        if old_state.is_native() && self.effective_policy().chinese_composition_allowed {
            let keep_kp_decimal = keyval == crate::runtime::keyval::XK_KP_DECIMAL;
            for cmd in &mut cmds {
                if let Command::Commit(text) = cmd {
                    if keep_kp_decimal && text == "." {
                        continue;
                    }
                    *text = convert_punct_width(text, PunctWidth::Full);
                }
            }
        }

        // Digit SelectionActivate CommitClause ≡ click / Space：跳过 residual pipeline，
        // 统一走 commit_clause_span（cancel AI → commit → reinstate → snapshot）。
        if !space_confirm && !enter_confirm {
            if let [Command::Commit(text)] = cmds.as_slice() {
                if let Some(end) = Self::clause_commit_absolute_end(&old_state, text) {
                    let mut bridge = (*old_state).clone();
                    bridge.epoch = output.state.epoch;
                    self.sync_composition_generation(&old_state, &bridge);
                    self.store.set(Arc::new(bridge));
                    let current = self.store.get();
                    self.commit_clause_span(&old_state, text, end, &current);
                    self.maybe_apply_pending_config();
                    self.emit_key_node_timing(
                        "clause",
                        self.store.get().epoch,
                        &old_state.preedit_str(),
                        t_reduce,
                        None,
                        None,
                        None,
                        None,
                        &t_total,
                    );
                    return true;
                }
            }
        }

        // 2. Base Pipeline + BaseProjectionApply (still unpublished).
        //    Session Actor publishes once after both phases (INV-05 / Amendment 0001).
        let mut freeze_for_present: Option<(Vec<Candidate>, String)> = None;
        let mut local_pool: Vec<(String, f32)> = Vec::new();
        let mut t_run = std::time::Duration::ZERO;
        let mut preedit_str = output.state.preedit_str();
        let mut plan = InferencePlan::default();

        let fact_state = output.state;
        let final_state = if should_run_base_pipeline(&fact_state, handled) {
            let t_graph = Instant::now();
            let out = self.execute_pipeline(fact_state);
            t_run = t_graph.elapsed();
            local_pool = out.local_pool;
            preedit_str = out.preedit.clone();
            plan = out.plan.clone();
            freeze_for_present = Some((out.freeze_candidates, out.preedit));
            out.state
        } else {
            fact_state
        };

        self.sync_composition_generation(&old_state, &final_state);
        self.store.set(Arc::new(final_state));
        let current = self.store.get();

        if let Some(text) = self.table_auto_commit_text(&current) {
            self.commit_text(&text, &current);
            self.record_commit_learning(&text, &current, true);
            let cleared = reduce_cancel(&current).state.with_pushed_context(&text);
            let epoch = cleared.epoch;
            self.store.set(Arc::new(cleared));
            self.present.clear(epoch);
            return true;
        }

        let t_after_pipeline = t_total.elapsed();

        // ★ 处理 Reducer 输出的副作用指令（Commands）
        //   同一 turn 已发起续写时，后面的 precomposition 分支不得再取消它
        //   （曾：空格提交 → TriggerAiContinuation，随后 precomposition 无条件
        //   cancel_in_flight_ai，把刚发出的请求自己取消）。
        let mut submitted_continuation = false;
        for cmd in &cmds {
            match cmd {
                Command::Commit(text) => {
                    if space_confirm {
                        match self.space_action_for(&old_state) {
                            SpaceAction::EnterPerCharFreeze => {
                                // FullPhrase 流里出现该分类 ⇒ 页首是用户**显式翻页**
                                // 抵达的非 eligible 候选（page 0 头名恒为 eligible，
                                // Stage C rank 保证；无 eligible 时整批走 PerCharFirstSlot
                                // 投影，不经过此分支）。空格必须 ≡ Number(1)：一次上屏
                                // 页首候选本身（reducer Command::Commit 即其文本），
                                // 不得转入逐字冻结。曾：翻到「精帼」后空格进逐字冻结「精」，
                                // 二次空格上屏「精过」≠ 所见页首。
                                //
                                // 但"上屏页首"与"保留未覆盖残部"并不冲突：页首若是**前缀
                                // 候选**（`consumed_end < raw.len()`），未覆盖部分 MUST 放回
                                // 组合态，否则用户显式翻页后按空格会**无声丢弃**未转录部分
                                // （曾：jingguan 第 3 页页首「境」span=4，空格后 preedit
                                // 被整体清空，"guan" 丢失）。走与分段提交同一条路径。
                                let raw = old_state.preedit_str();
                                let focus = old_state.focused_candidate_index().unwrap_or(
                                    old_state
                                        .current_page()
                                        .saturating_mul(old_state.page_size().max(1)),
                                );
                                let consumed = old_state
                                    .candidates()
                                    .get(focus)
                                    .map(|c| c.consumed_end)
                                    .unwrap_or(0);
                                // 候选跨度相对未冻结后缀；切残部时加回已经确认的前缀。
                                let end =
                                    old_state.frozen_prefix_byte_end().saturating_add(consumed);
                                if consumed > 0 && end < raw.len() {
                                    self.commit_clause_span(&old_state, text, end, &current);
                                } else {
                                    self.commit_text(text, &current);
                                }
                            }
                            SpaceAction::CommitClause { consumed_end } => {
                                let end = old_state
                                    .frozen_prefix_byte_end()
                                    .saturating_add(consumed_end);
                                self.commit_clause_span(&old_state, text, end, &current);
                            }
                            SpaceAction::FreezeSpan { .. } => {
                                // reduce_commit 已对 FreezeSpan 走行内冻结（无 Commit
                                // 命令）；若仍落到此处，说明状态机未冻结，不得把前缀
                                // 当 Final 送宿主——交给 reinstate 路径外的 no-op 即可。
                                let _ = text;
                            }
                            SpaceAction::CommitFull | SpaceAction::CommitRawAscii => {
                                self.commit_text(text, &current);
                                self.record_commit_learning(text, &old_state, true);
                                let mut assembled = old_state.assembled_draft();
                                if !assembled.ends_with(text.as_str()) {
                                    if text.starts_with(&assembled) {
                                        assembled = text.clone();
                                    } else {
                                        assembled.push_str(text);
                                    }
                                }
                                let raw_anchor = if !old_state.learning_raw_anchor.is_empty() {
                                    old_state.learning_raw_anchor.clone()
                                } else {
                                    old_state.preedit_str()
                                };
                                // 用户亲手造出的整词进输入历史；用户词典只由显式手动添加/导入。
                                if !old_state.assembled_draft().is_empty() {
                                    self.record_composed_learning(&raw_anchor, &assembled);
                                }
                            }
                        }
                    } else if enter_confirm {
                        // Enter = 上屏原始 preedit（reducer `reduce_enter_verbatim`）：
                        // 不做汉化学习、不分段残部回推、不进逐字冻结。
                        self.commit_text(text, &current);
                    } else {
                        self.commit_text(text, &current);
                        // 数字键 / 候选点击：整段终提交才记段习惯（残部仍在组合中则跳过）。
                        if current.preedit.is_empty() && current.active_candidates().is_empty() {
                            let explicit = old_state
                                .page_candidates()
                                .first()
                                .is_some_and(|head| head.text.as_str() != text)
                                || old_state.current_page() > 0;
                            self.record_commit_learning_with_explicit(
                                text,
                                &old_state,
                                true,
                                Some(explicit),
                            );
                        }
                        // 数字键 / 候选点击的 `Command::Commit`：**只有用户造出的词才学习**。
                        // 前缀分段（CommitClause）此时组合未结束（残部仍在），学它会得到半个词。
                        // 单次点选一个静态整词（如 zhinan 选「直男」）不算造词：它本来就在词库里。
                        if !old_state.assembled_draft().is_empty() {
                            if current.preedit.is_empty() && current.active_candidates().is_empty()
                            {
                                let mut assembled = old_state.assembled_draft();
                                if !assembled.ends_with(text.as_str()) {
                                    if text.starts_with(&assembled) {
                                        assembled = text.clone();
                                    } else {
                                        assembled.push_str(text);
                                    }
                                }
                                let raw_anchor = if !old_state.learning_raw_anchor.is_empty() {
                                    old_state.learning_raw_anchor.clone()
                                } else {
                                    old_state.preedit_str()
                                };
                                // 造词进历史；用户词典只由显式手动添加/导入。
                                self.record_composed_learning(&raw_anchor, &assembled);
                            }
                        }
                    }
                }
                Command::ForwardKey(_) => {
                    handled = false; // 显式透传给应用
                }
                Command::ClearUI => {
                    self.present.clear(current.epoch);
                    // P3-E G17.2：Clear → generation++（Intent 槽位释放复用）
                    self.slab_advance_generation();
                    // ★ D-21：Clear（提交/撤销/密码态）后刷新统一观察点快照（G2）——
                    //   revoke 使 revision/candidate_set_revision 重置，旧 ResultStamp
                    //   的依赖维度立即与当前快照不匹配（迟到异步结果失效）
                    self.present
                        .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
                }
                Command::SetInputMode { is_direct } => {
                    // 与 publish_mode_switch 同幅：模式切换断开单字学习链（防跨模式误组词）。
                    let proto = if *is_direct {
                        InputMode::Direct
                    } else {
                        InputMode::Native
                    };
                    self.input.set_mode(proto);
                    self.present.send_input_mode(*is_direct, current.epoch);
                }
                Command::TriggerAiContinuation { context } => {
                    // 续写仅在用户显式按 Tab（try_tab_idle_continuation）时触发；
                    // 任何旧式提交副作用不再自动触发续写。
                    let _ = (context, &mut submitted_continuation);
                }
                Command::CommitContinuation { text, request_id } => {
                    // 专用来源：只上屏一次，不学习、不再触发续写。
                    if self.continuation_hold().request_id() == Some(*request_id) {
                        self.commit_continuation_hold(*request_id);
                    }
                    let _ = text;
                }
                Command::ClearGhost => {
                    self.present.clear_ghost(current.epoch);
                    self.present
                        .send_suggestions([None, None, None, None, None], current.epoch);
                    // P5：同步清除建议银行（继续打字 / Esc 取消）
                    self.clear_ghost_state();
                }
                Command::EnterPerCharSelecting { pinyin } => {
                    self.handle_enter_per_char(&pinyin, current.epoch);
                }
                Command::NextPerChar {
                    accumulated,
                    remaining,
                } => {
                    self.handle_next_per_char(accumulated, remaining, current.epoch);
                }
                Command::LearnWord { pinyin, text } => {
                    // 历史已在 Commit 路径记录；用户词典不再自动学习。
                    // 保留命令变体以兼容 reducer/ABI 语义，不在这里重复写。
                    let _ = (pinyin, text);
                }
                Command::DeleteSurrounding { .. }
                | Command::SetSelection { .. }
                | Command::SetComposingRegion { .. } => {
                    // Queued in commit_temporal; issued after Base Frame.
                }
            }
        }

        let current = self.store.get();
        // P0: typing never auto-enters PerCharSelecting (projection handles entry).

        // ★ P2 Config 热更新：组合已清空（Commit/Clear）→ 应用挂起的 Deferred 配置
        self.maybe_apply_pending_config();

        // ★ 检测模式变更并通知 UI（中/英文切换）
        // （仅当 reducer 未通过 SetInputMode 命令显式通知时才补发）
        let mode_cmd_sent = output
            .commands
            .iter()
            .any(|c| matches!(c, Command::SetInputMode { .. }));
        if !mode_cmd_sent && old_state.mode != current.mode {
            let is_direct = current.is_direct();
            self.present.send_input_mode(is_direct, current.epoch);
        }

        // ★ D-21：FocusOut = Revoke → 取消在途 AI 任务（A17 Early Exit 资源治理；
        //   迟到结果即使回包也会被 Clear 后的 Epoch 栅栏 / ResultStamp 拒绝）
        if is_focus_out {
            self.cancel_in_flight_ai(current.epoch);
        }

        let t_after_cmds = t_total.elapsed();

        // Direct：跳过 Viterbi 解码流水线。
        // 逐字选择相位：由 reducer/命令环（handle_next_per_char 等）负责渲染；
        // 但 typing 刚经投影进入 PerCharFirstSlot 时 freeze_for_present 仍为 Some，
        // 必须落到 step 4 渲染首音节单字候选（否则候选窗消失）。
        if current.is_direct() || (current.is_per_char_selecting() && freeze_for_present.is_none())
        {
            self.emit_key_node_timing(
                "direct",
                current.epoch,
                &preedit_str,
                t_reduce,
                Some(t_run.as_micros()),
                None,
                None,
                None,
                &t_total,
            );
            return handled;
        }

        // ★ 快速路径：如果按键被透传（如逗号、句号、裸 Ctrl/Alt 等），
        //   跳过 Viterbi 解码流水线——preedit 没变，无需重新解码。
        //   组合中仍须把当前候选/preedit 写回本帧：`begin_frame` 已清空
        //   accumulator，若不 `fast_freeze`，前端按全量替换会把候选窗藏掉
        //   （REQ-2：Ctrl+←/→ 分词跳转前先按下修饰键）。
        if !handled {
            if !current.preedit.is_empty() {
                self.present_current_candidate_page(UpdateFlag::FullRefresh);
                self.publish_preedit_caret();
            }
            self.emit_key_node_timing(
                "forward",
                current.epoch,
                &preedit_str,
                t_reduce,
                None,
                None,
                None,
                None,
                &t_total,
            );
            return false;
        }

        // 3. Native precomposition（空 preedit）：清除 UI 并取消 AI
        if current.is_precomposition() {
            if !submitted_continuation {
                self.cancel_in_flight_ai(current.epoch);
            }
            // Hide candidate window when preedit is empty (BS-to-empty, cancel, …).
            // Idempotent if ClearUI already ran in the command loop.
            self.present.clear(current.epoch);
            // 删空同样记簿：与 ClearUI 对齐——Slab 代次推进（槽位回收）+
            // 统一观察点快照同步（旧 ResultStamp 依赖维度立即失效）。
            self.slab_advance_generation();
            self.present
                .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
            self.emit_key_node_timing(
                "idle",
                current.epoch,
                &preedit_str,
                t_reduce,
                None,
                None,
                None,
                None,
                &t_total,
            );
            return handled;
        }

        // 4. Base Frame materialization (pipeline already applied before publish).
        let Some((freeze_candidates, freeze_preedit)) = freeze_for_present else {
            self.emit_key_node_timing(
                "nofreeze",
                current.epoch,
                &preedit_str,
                t_reduce,
                None,
                None,
                None,
                None,
                &t_total,
            );
            return handled;
        };
        let t_freeze = Instant::now();
        self.present.fast_freeze(
            page_candidates_for_present(
                &freeze_candidates,
                current.current_page(),
                current.page_size(),
            ),
            current.epoch,
            self.paint_preedit(&freeze_preedit),
        );
        self.publish_candidate_highlight();
        let freeze_us = t_freeze.elapsed().as_micros();

        // ★ P3-D G10：统一观察点更新 PresentSink 当前 ApplicabilitySnapshot
        //   （`refine_append_stamped` 的 `ResultStamp::can_apply` 输入）
        self.present
            .set_current_snapshot(Some(self.materialize_applicability_snapshot()));

        let t_arm = Instant::now();
        if !self.is_table() {
            self.arm_post_frame_enhancement(&plan, local_pool, &preedit_str, &current);
            self.sync_post_frame_emoji_suggestion(&current);
            self.sync_post_frame_prefix_completion_candidates(&current, &freeze_candidates);
            self.sync_post_frame_habit_personalization(&current);
        }
        let arm_us = t_arm.elapsed().as_micros();

        // AURI_DEBUG=1 每键一行节点耗时 + preedit（text_diagnostics_allowed 门控，
        // secret 整行静默）。INV-17：默认路径仍禁止文本，本行仅存在于 debug 门后。
        let cmds_us = t_after_cmds.saturating_sub(t_after_pipeline).as_micros();
        self.emit_key_node_timing(
            "full",
            current.epoch,
            &preedit_str,
            t_reduce,
            Some(t_run.as_micros()),
            Some(cmds_us),
            Some(freeze_us),
            Some(arm_us),
            &t_total,
        );

        handled
    }

    /// 语义事件入口（§4.5，P2）—— Platform Adapter 把物理键译为语义事件后调用
    ///
    /// - `CoreEvent::Input` → FactTransition（`reduce_semantic` 仍是实现）。
    /// - 语义编辑路径当前只产生 Commit / ClearUI 两类命令（分段提交）。
    /// - 返回 `handled`：事件被内核消费（disposition=Consumed）或状态已变更（epoch 递增）
    ///   → true（已消费）；仅当既不消费也未变更状态 → false（透传宿主）。
    ///   C-ABI 将本返回值直接映射为 AURI_DISPO_CONSUMED/PASSED_THROUGH：若仅看
    ///   epoch_changed，则「已消费但 epoch 未变」的事件（如组合内光标移动）会被误报为透传。
    pub fn on_semantic_event(&self, event: SemanticInputEvent, _trace_id: TraceId) -> bool {
        if let SemanticInputEvent::InsertText { text } = &event {
            if self.effective_policy().latin_overlay_active() && !self.mode_switch_blocked() {
                if self.store.get().is_direct() {
                    return false;
                }
                if caps_overlay::text_is_overlay_surface(text) {
                    self.overlay_commit_glyph(text);
                    return true;
                }
            }
        }

        // ★ P5 §6.9：→ 在 Ghost 活跃时 = 后缀采纳（与按键路径 try_accept_ghost_key 同语义；
        //   前端仅在无修饰键时把方向键译为语义事件，Ctrl+→ 等应用快捷键透传不受影响）。
        //   其余编辑语义（删除/移动/分段提交）→ 清除 Ghost（旧前端「任意其他按键清除」同语义）。
        if let SemanticInputEvent::MoveCaret {
            direction: MoveDirection::Right,
            ..
        } = &event
        {
            let state = self.store.get();
            let selecting = (state.is_composing() || state.is_per_char_selecting())
                && !state.active_candidates().is_empty();
            if !selecting && self.accept_ghost(GhostAcceptKey::ArrowRight) {
                return true;
            }
        } else if !self.ghost_state.lock().unwrap().is_empty() {
            let epoch = self.store.get().epoch;
            self.present.clear_ghost(epoch);
            self.present
                .send_suggestions([None, None, None, None, None], epoch);
            self.clear_ghost_state();
        }

        let old_state = self.store.get();
        let policy = self.effective_policy();
        let temporal = self.temporal_snapshot();
        let editing = *self.composition_editing_caps.lock().unwrap();
        let ft = fact_transition_with_editing_and_rules(
            &old_state,
            &CoreEvent::Input(event),
            &policy,
            &temporal,
            editing,
            self.composition_rules(),
        );
        self.commit_temporal(&ft);
        let output = ReduceOutput {
            state: ft.state,
            commands: ft.effects,
        };
        let consumed = matches!(ft.disposition, InputDisposition::Consumed(_));
        let mut fact_state = output.state;

        // A12：编辑路径分派（topology_check → EditDispatch；Tier2 执行器未落位，
        // 决策后仍走全量重解码（保守回退，语义正确）；分派结果供遥测/测试观察）
        if !self.is_table() && fact_state.epoch != old_state.epoch {
            let old_lens: Vec<usize> = self
                .input
                .segment(&old_state.preedit_str())
                .quanpin
                .iter()
                .map(|q| q.chars().count())
                .collect();
            let new_lens: Vec<usize> = self
                .input
                .segment(&fact_state.preedit_str())
                .quanpin
                .iter()
                .map(|q| q.chars().count())
                .collect();
            if !old_lens.is_empty() || !new_lens.is_empty() {
                let tier = topology_dispatch(&old_lens, &new_lens);
                self.last_edit_tier.store(
                    match tier {
                        EditPathTier::Tier1FullRedecode => 0,
                        EditPathTier::Tier2MarkovHorizon => 1,
                        EditPathTier::Tier3Resegment => 2,
                    },
                    Ordering::Relaxed,
                );
                debug!(
                    "A12 edit dispatch: {:?} old={:?} new={:?}",
                    tier, old_lens, new_lens
                );
            }
        }

        let mut freeze_for_present: Option<(Vec<Candidate>, String)> = None;
        if should_run_base_pipeline(&fact_state, consumed) && !fact_state.preedit.is_empty() {
            let out = self.execute_pipeline(fact_state);
            freeze_for_present = Some((out.freeze_candidates, out.preedit));
            fact_state = out.state;
        }

        self.sync_composition_generation(&old_state, &fact_state);
        let epoch_changed = fact_state.epoch != old_state.epoch;
        self.store.set(Arc::new(fact_state));
        let current = self.store.get();

        for cmd in &output.commands {
            match cmd {
                Command::Commit(text) => {
                    // 语义提交同样是 Commit：走 commit_text 统一记簿
                    // （G15 anchor 原子捕获 + G17.4 Slab 晋升 + G17.2 代次推进
                    //   + §6.5 L2 观察 + 上屏）。曾裸调 send_commit 使这些记簿全部丢失。
                    self.commit_text(text, &current);
                }
                Command::ClearUI => {
                    self.present.clear(current.epoch);
                    // P3-E G17.2：Clear → generation++（Intent 槽位释放复用）
                    self.slab_advance_generation();
                    // 与按键路径同幅：Clear 后刷新统一观察点快照（G2）
                    self.present
                        .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
                }
                _ => {
                    // 语义编辑路径当前只产生 Commit/ClearUI；其余命令保守忽略
                }
            }
        }

        if let Some((freeze_candidates, preedit)) = freeze_for_present {
            self.present.fast_freeze(
                page_candidates_for_present(
                    &freeze_candidates,
                    current.current_page(),
                    current.page_size(),
                ),
                current.epoch,
                self.paint_preedit(&preedit),
            );
            self.present
                .set_current_snapshot(Some(self.materialize_applicability_snapshot()));
        }

        // P2 Config 热更新：组合清空（CommitClause 清空）→ 应用挂起的 Deferred 配置
        self.maybe_apply_pending_config();

        consumed || epoch_changed
    }

    /// 协议 CoreEvent 派发。
    /// Key / Input 走两阶段事务；Command 的 Clear / Mode / 候选操作保持既有语义。
    /// Outcome / Compensation / Reconciliation 走独立转移族，本切片不发明 PassedThrough。
    pub fn on_core_event(&self, event: CoreEvent) -> bool {
        if !matches!(event, CoreEvent::Outcome(_) | CoreEvent::Reconciliation(_)) {
            self.tick_reconciliation(now_ms());
        }
        match event {
            CoreEvent::Key(k) => self.process_protocol_key(k),
            CoreEvent::Input(e) => self.on_semantic_event(e, TraceId::new()),
            CoreEvent::Command(CommandEvent::Clear) => {
                let old_state = self.store.get();
                let output = reduce_cancel(&old_state);
                let changed = output.state.epoch != old_state.epoch;
                self.publish_mode_switch(output);
                self.invalidate_continuation_request();
                self.cancel_in_flight_ai(self.store.get().epoch);
                changed
            }
            CoreEvent::Command(CommandEvent::ToggleInputMode) => self.apply_toggle_input_mode(),
            CoreEvent::Command(CommandEvent::SetInputMode { mode }) => {
                let before_proto = self.input.input_state().mode;
                let before_writer = self.store.get().mode;
                let _ = self.set_input_mode(mode);
                before_proto != self.input.input_state().mode
                    || before_writer != self.store.get().mode
            }
            CoreEvent::Command(CommandEvent::SelectCandidate { index }) => {
                self.select_candidate(index)
            }
            CoreEvent::Command(CommandEvent::SelectSuggestion { index }) => {
                self.commit_suggestion_slot(index)
            }
            CoreEvent::Command(CommandEvent::AcceptSuggestion { text }) => {
                let channel = self.suggestion_channel_for(&text);
                self.adopt_suggestion(&text, channel)
            }
            CoreEvent::Command(CommandEvent::FlipCandidatePage { delta }) => self.flip_page(delta),
            CoreEvent::Command(CommandEvent::DeleteCandidate { index }) => {
                self.delete_candidate(index)
            }
            CoreEvent::Command(CommandEvent::ReloadConfig) => {
                // Apply is owned by `set_config` (assembly loads CoreConfig first).
                // This event is the Intent-table ConfigReload marker.
                false
            }
            CoreEvent::Command(CommandEvent::TogglePunctWidth) => self.apply_toggle_punct_width(),
            CoreEvent::Command(CommandEvent::ToggleOutputScript) => {
                self.apply_toggle_output_script()
            }
            CoreEvent::Command(CommandEvent::SplitSyllable) => {
                !self.is_table() && self.apply_split_syllable()
            }
            CoreEvent::Context(ctx) => self.apply_context_event(ctx),
            CoreEvent::Outcome(_) | CoreEvent::Reconciliation(_) => self.apply_outcome_event(event),
            CoreEvent::Compensation(ev) => self.apply_compensation(ev),
            CoreEvent::AsyncResult(ev) => self.apply_async_result(ev, None),
            CoreEvent::Runtime(ev) => {
                self.on_runtime_event(ev);
                false
            }
            _ => false,
        }
    }

    /// 时间驱动入口（宿主定时器调用）：决议 pending Shift Tap 到期 + 推进
    /// reconciliation / host-op 超时。返回 true 表示发生了模式切换（宿主需重绘指示器）。
    pub fn advance(&self, now_ms: u64) -> bool {
        let toggled = self.resolve_single_tap_if_due(now_ms);
        self.tick_reconciliation(now_ms);
        if self.expire_suggestion_roles(now_ms) {
            self.present_current_candidate_page(UpdateFlag::FullRefresh);
        }
        toggled
    }
}

// ── Free helper functions (visible across scheduler submodules) ──

/// P3-E G17.4：提交文本 → CompactCandidate payload（≤14B 内联零分配；否则哈希伪 id）
pub(super) fn compact_payload_for(text: &str) -> CandidatePayload {
    let bytes = text.as_bytes();
    if bytes.len() <= 14 {
        let mut buf = [0u8; 14];
        buf[..bytes.len()].copy_from_slice(bytes);
        CandidatePayload::InlineText(buf, bytes.len() as u8)
    } else {
        CandidatePayload::Single(hash_surface(text))
    }
}

/// Whether the cloud-sentence plane may fire for this Base Frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct PostFrameArming {
    /// Cloud whole-sentence recommendation (privacy/policy/config gate only;
    /// the syllable-count trigger is applied by the caller).
    pub cloud_sentence: bool,
}

impl PostFrameArming {
    pub fn any(self) -> bool {
        self.cloud_sentence
    }
}

/// Jobs held between Base Frame paint and post-frame issue.
pub(super) struct PendingEnhancement {
    pub cloud: Option<CloudJob>,
    /// RefinementCache key context (same windows `apply_async_result` uses).
    #[allow(dead_code)] // 历史 cache 键字段；异步端侧池移除后暂无读者
    pub cache_left: String,
    #[allow(dead_code)]
    pub cache_right: String,
}

/// 云语句触发谓词：完整音节数下限（ADR-0019 §5）。
pub(super) const CLOUD_SENTENCE_MIN_SYLLABLES: usize = 4;

/// Cloud-sentence arming (ADR-0019): async neural is cloud-plugin only.
///
/// `llm_ready` ∧ `cloud_allowed` ∧ `CloudSentence::Enabled`
pub(super) fn post_frame_arming(
    plan: &InferencePlan,
    policy: &EffectivePolicySnapshot,
    preedit: &str,
    barrier: bool,
    llm_ready: bool,
) -> PostFrameArming {
    if barrier || preedit.is_empty() {
        return PostFrameArming::default();
    }
    PostFrameArming {
        cloud_sentence: llm_ready && policy.cloud_allowed && plan.cloud_sentence.is_enabled(),
    }
}

/// Enhancement issuance mask for the Base Frame. Zero = Complete.
#[cfg(test)]
pub(super) fn post_frame_refining_mask(
    plan: &InferencePlan,
    policy: &EffectivePolicySnapshot,
    preedit: &str,
    barrier: bool,
    llm_ready: bool,
) -> u32 {
    if !post_frame_arming(plan, policy, preedit, barrier, llm_ready).any() {
        return 0;
    }
    DependencyMask::local_candidate_rerank().0 as u32
}

/// Present only the current UI page, with 1–9 / 0 selection labels.
/// Present **all** candidates in the active scope, with global 1–9/0 labels.
///
/// 宿主（IBus）自己做分页：`LookupTable` 的 `num / page_size` 决定页数，
/// panel 据此画出 ▲/▼ 翻页按钮，点击走 `do_page_up/down` → Runtime 翻页。
/// 若只发当前页切片，宿主永远只看到一页，翻页按钮不会出现。
/// 全长多词整句的默认段：路径上的第一个词。简拼、未覆盖全长、单字整词不切。
pub(super) fn default_segment_head(top: &Candidate, raw_len: usize) -> Option<(usize, String)> {
    if raw_len == 0
        || top.word_count <= 1
        || top.head_end == 0
        || top.head_end >= raw_len
        || top.head_chars == 0
        || top.source.is_abbrev_or_correction()
        || top.text.chars().any(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    let end = if top.consumed_end == 0 {
        raw_len
    } else {
        top.consumed_end
    };
    if end < raw_len {
        return None;
    }
    let head: String = top.text.chars().take(top.head_chars).collect();
    if head.is_empty() {
        None
    } else {
        Some((top.head_end, head))
    }
}

/// 输入历史 / 段习惯可学习的表面：须含非 ASCII 字母或汉字。
/// 纯 ASCII、纯全角标点（组合+逗号二次 Commit「，」）不学。
// Mozc `UserHistoryPredictor` 的 `kMaxStringLength = 256`；
// 同时挡住把整段长文当一条历史/习惯写入。
const MAX_LEARNING_KEY_BYTES: usize = 256;
const MAX_LEARNING_SURFACE_BYTES: usize = 256;

/// 段习惯 / 输入历史共用的学习门：只有「提交文本确实是候选列表里的整段
/// 候选」才允许学习。clause 提交（残部仍在组合中）、raw 直出、无候选、
/// 候选只覆盖前缀，全部拒绝。
pub(super) fn learning_candidate(
    pre_commit: &CompositionState,
    committed: &str,
) -> Option<(String, usize)> {
    if committed.is_empty() || !surface_is_learning_surface(committed) {
        return None;
    }
    let raw = pre_commit.preedit_str();
    if raw.is_empty() {
        return None;
    }
    let key = if !pre_commit.learning_raw_anchor.is_empty() {
        pre_commit.learning_raw_anchor.clone()
    } else {
        raw.clone()
    };
    if key.is_empty() || key.len() > MAX_LEARNING_KEY_BYTES {
        return None;
    }
    let raw_len = raw.len();
    let selected_rank = pre_commit
        .candidates()
        .iter()
        .position(|c| c.text == committed && c.consumed_end == raw_len)?;
    Some((key, selected_rank))
}

/// 对齐 Mozc `AddHistoryEntry`：值必须以有效字母/汉字开头，不能以标点结尾；
/// 只是把「有效字母」扩大到中文，并保留纯 ASCII 不学的隐私约束。
pub(super) fn surface_is_learning_surface(text: &str) -> bool {
    if text.is_empty() || text.len() > MAX_LEARNING_SURFACE_BYTES {
        return false;
    }
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let Some(last) = text.chars().last() else {
        return false;
    };
    if !is_learning_letter(first) || is_learning_punctuation(last) {
        return false;
    }
    text.chars().any(is_learning_content)
}

pub(super) fn is_learning_letter(c: char) -> bool {
    c.is_alphabetic()
}

pub(super) fn is_learning_content(c: char) -> bool {
    !c.is_ascii() && (c.is_alphabetic() || ('\u{4E00}'..='\u{9FFF}').contains(&c))
}

pub(super) fn is_learning_punctuation(c: char) -> bool {
    c.is_ascii_punctuation()
        || c.is_whitespace()
        || matches!(
            c,
            '，' | '。'
                | '！'
                | '？'
                | '；'
                | '：'
                | '、'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '〈'
                | '〉'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '…'
                | '—'
                | '～'
                | '·'
        )
}

pub(super) fn conversion_sentence(candidates: &[Candidate], raw_len: usize) -> String {
    let Some(top) = candidates.first() else {
        return String::new();
    };
    let end = if top.consumed_end == 0 {
        raw_len
    } else {
        top.consumed_end
    };
    if end >= raw_len && !top.text.is_empty() && !top.text.chars().any(|c| c.is_ascii_alphabetic())
    {
        top.text.clone()
    } else {
        String::new()
    }
}

pub(super) fn page_candidates_for_present(
    candidates: &[Candidate],
    _page: usize,
    page_size: usize,
) -> Vec<Candidate> {
    let _ = page_size;
    candidates
        .iter()
        .enumerate()
        .map(|(i, c)| labeled_page_candidate(c.clone(), i % 10))
        .collect()
}

pub(super) fn labeled_page_candidate(mut candidate: Candidate, page_local: usize) -> Candidate {
    let label = match page_local {
        0..=8 => (b'1' + page_local as u8) as char,
        9 => '0',
        _ => {
            return candidate;
        }
    };
    candidate.display_label = Some(label.to_string());
    candidate
}

pub(super) fn resolve_shifted_key_char(k: &ProtocolKey) -> char {
    if !k.modifiers.shift {
        return k.key_char;
    }
    if let Some(ch) = us_qwerty_shift_char(k.key_char) {
        return ch;
    }
    if k.key_char.is_ascii_lowercase() {
        return k.key_char.to_ascii_uppercase();
    }
    k.key_char
}

/// 宿主 surrounding 的 caret/anchor 是 UTF-8 字节偏移。落到码点中间时回退到字符边界。
pub(super) fn clamp_utf8_byte(text: &str, byte: usize) -> usize {
    let bytes = text.as_bytes();
    let mut cut = byte.min(bytes.len());
    while cut > 0 && cut < bytes.len() && (bytes[cut] & 0xC0) == 0x80 {
        cut -= 1;
    }
    cut
}

/// 宿主 surrounding 的 caret 是 UTF-8 字节偏移。按字符数切会把光标后的汉字切进左侧。
pub(super) fn split_surrounding_at_byte(text: &str, caret_byte: usize) -> (String, String) {
    let cut = clamp_utf8_byte(text, caret_byte);
    (text[..cut].to_string(), text[cut..].to_string())
}

/// 从 surrounding + caret/anchor 派生规范化选区与选区文本（UTF-8 安全切片）。
///
/// `TextSelection` 存 `[lo, hi)` 字节区间（anchor ≤ focus）；无选区时 lo == hi == caret。
pub(super) fn slice_surrounding_selection(
    text: &str,
    caret_byte: usize,
    anchor_byte: usize,
) -> (crate::protocol::event::TextSelection, String) {
    let caret = clamp_utf8_byte(text, caret_byte);
    let anchor = clamp_utf8_byte(text, anchor_byte);
    let (lo, hi) = if caret <= anchor {
        (caret, anchor)
    } else {
        (anchor, caret)
    };
    (
        crate::protocol::event::TextSelection::new(lo, hi),
        text[lo..hi].to_string(),
    )
}

/// 云端重排上下文：宿主给了光标前文本就用它，否则退回本次已提交的词。
/// 左右都先截窗口，再脱敏。
pub(super) fn cloud_rerank_windows(
    committed: &[String],
    before: &str,
    after: &str,
) -> (String, String) {
    let joined;
    let left_src: &str = if before.is_empty() {
        joined = committed.join("");
        &joined
    } else {
        before
    };
    (
        anonymize_context(&rerank_left_window(left_src)),
        anonymize_context(&rerank_right_window(after)),
    )
}

/// 从宿主 surrounding_before 提取尾部中文词，注入解码 context。
///
/// 取连续非 ASCII 尾段；长度 ≥2 时优先末二字（常见双字词如「最大」），
/// 并保留整段（≤4 字）供更长短语搭配。
pub(super) fn surrounding_prefix_words(before: &str) -> Vec<String> {
    let trailing: String = before
        .chars()
        .rev()
        .take_while(|c| !c.is_ascii() && !"，。！？；：、“”‘’（）《》【】、—…·".contains(*c))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if trailing.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = trailing.chars().collect();
    let mut out = Vec::new();
    // 较长整段先入；末二字后入，供 effective_prefix / Ghost 的 rev() 优先取双字搭配。
    if chars.len() <= 4 {
        out.push(trailing.clone());
    }
    if chars.len() >= 2 {
        let last2: String = chars[chars.len() - 2..].iter().collect();
        if !out.iter().any(|w| w == &last2) {
            out.push(last2);
        }
    } else if out.is_empty() {
        out.push(trailing);
    }
    out
}

/// 多路候选合并（PresentSink 输入契约）
///
/// 对来自 Sync Lattice / User Dict / Jianpin / Emoji 等来源的候选按文本去重，
/// 先保留更可靠的输入匹配（Exact 优先于 Fuzzy/Correction/Abbreviation），再保留
/// 高优先级来源（`CandidateSource::as_u8()` 小者优先）；同层同源取权重更高者。
/// 保持首次出现顺序。
pub(super) fn merge_candidates(
    list: Vec<Candidate>,
    scheme: InputScheme,
    input_key: &str,
) -> Vec<Candidate> {
    let key = InputKey::new(scheme, input_key);
    let mut order: std::collections::HashMap<CandidateIdentity, usize> =
        std::collections::HashMap::new();
    let mut merged: Vec<Candidate> = Vec::new();

    for mut c in list {
        let identity = CandidateIdentity::with_key(key.clone(), c.text.clone());
        match order.get(&identity).copied() {
            Some(i) => {
                let existing = &mut merged[i];
                let same_span = existing.consumed_end == c.consumed_end;
                let replace = c.match_quality < existing.match_quality
                    || (c.match_quality == existing.match_quality
                        && (c.source.as_u8() < existing.source.as_u8()
                            || (c.source == existing.source && c.weight > existing.weight)));
                if replace {
                    if same_span {
                        if c.syllable_ends.is_empty() && !existing.syllable_ends.is_empty() {
                            c.syllable_ends = std::mem::take(&mut existing.syllable_ends);
                        }
                        if c.reading.is_none()
                            && existing.reading.is_some()
                            && c.match_quality == existing.match_quality
                            && c.word_count == existing.word_count
                        {
                            c.reading = existing.reading.take();
                        }
                    }
                    *existing = c;
                } else if same_span {
                    if existing.syllable_ends.is_empty() && !c.syllable_ends.is_empty() {
                        existing.syllable_ends = c.syllable_ends;
                    }
                    if existing.reading.is_none()
                        && c.reading.is_some()
                        && existing.match_quality == c.match_quality
                        && existing.word_count == c.word_count
                    {
                        existing.reading = c.reading;
                    }
                }
            }
            None => {
                order.insert(identity, merged.len());
                merged.push(c);
            }
        }
    }
    merged
}

/// 协议三族来源映射（G14）—— legacy 来源（词典/简拼/用户词/AI 重排）均出自词法
/// 底物（AI 精排是重排非生成），映射为 `Lexical`；生成/透传族由协议路径物化。
pub(super) fn ranked_source(
    src: crate::foundation::candidate::CandidateSource,
) -> crate::protocol::candidate::CandidateSource {
    let _ = src; // UserDict / Viterbi / AiRerank / Jianpin → Lexical（重排非生成，G14）
    crate::protocol::candidate::CandidateSource::Lexical
}

/// ★ D5：merge → InferenceResult（协议 §4.2 Stage C 输出：Top-K 排序候选 + 置信度 +
/// 来源 + 候选代次）。冻结槽位自 InferenceResult 派生（序 = 合并序）。
///
/// 句柄映射：legacy `Candidate` 未携带 lexical_id（Stage B 词法句柄未物化于解码
/// 输出），以 surface 哈希作 `EphemeralId` 观测身份（G13 三套身份解耦——LexicalId
/// 映射表属 Stage B；此处仅观测，不参与提交正确性）。
/// Phrase: `limit_freeze` 截到 [`FROZEN_SLOT_COUNT`]；Atomic+Complete: 全量保序快照。
pub(super) fn inference_result_from_limited(
    merged: Vec<Candidate>,
    generation: u64,
    limit_freeze: bool,
) -> (InferenceResult, Vec<Candidate>) {
    let ranked: Vec<RankedCandidate> = merged
        .iter()
        .map(|c| RankedCandidate {
            handle: CandidateHandle::EphemeralId(hash_surface(&c.text) as u32),
            score: c.weight,
            confidence: c.weight.clamp(0.0, 1.0),
            source: ranked_source(c.source),
        })
        .collect();
    let result = InferenceResult {
        candidates: ranked,
        candidate_generation: generation,
    };
    let freeze: Vec<Candidate> = if limit_freeze {
        merged.into_iter().take(FROZEN_SLOT_COUNT).collect()
    } else {
        merged
    };
    (result, freeze)
}

impl Scheduler {
    /// Pinyin-only ops; `None` for a table pipeline.
    pub fn phonetic(&self) -> Option<&Arc<dyn PhoneticOps>> {
        match &self.pipeline {
            CompositionPipeline::Phonetic(ops) => Some(ops),
            CompositionPipeline::Table(_) => None,
        }
    }

    /// True when this session was assembled with a table pipeline.
    pub fn is_table(&self) -> bool {
        self.pipeline.is_table()
    }

    /// Rules for the current pipeline, borrowed for one transition.
    fn composition_rules(&self) -> CompositionRules {
        match self.table_profile() {
            Some(profile) => CompositionRules::Table(profile),
            None => CompositionRules::Phonetic,
        }
    }

    fn query_char(&self, syl: &str) -> Vec<Candidate> {
        self.phonetic()
            .map(|ops| ops.query_char(syl))
            .unwrap_or_default()
    }

    fn expand_abbrev_wholes(
        &self,
        abbrev: &str,
        exclude: &[String],
        limit: usize,
    ) -> Vec<Candidate> {
        self.phonetic()
            .map(|ops| ops.expand_abbrev_wholes(abbrev, exclude, limit))
            .unwrap_or_default()
    }

    fn query_pinyin_prefix_completions(
        &self,
        prefix: &str,
        n: usize,
        exclude: &[String],
        personal: &[crate::protocol::stage::PersonalSuggestion],
        context: &[String],
    ) -> Vec<crate::protocol::stage::PrefixCompletion> {
        self.phonetic()
            .map(|ops| ops.query_pinyin_prefix_completions(prefix, n, exclude, personal, context))
            .unwrap_or_default()
    }

    fn estimate_syllables(&self, input: &str) -> usize {
        self.phonetic()
            .map(|ops| ops.estimate_syllables(input))
            .unwrap_or(0)
    }

    fn bigram_fallback(&self) -> Option<Arc<dyn crate::protocol::stage::NgramFallback>> {
        self.phonetic().and_then(|ops| ops.bigram_fallback())
    }

    fn split_syllables(&self, input: &str) -> Vec<String> {
        self.phonetic()
            .map(|ops| ops.split_syllables(input))
            .unwrap_or_default()
    }

    fn user_words_exact(&self, pinyin: &str) -> Vec<(String, u32)> {
        self.decode.user_words_exact(pinyin)
    }
}

impl Scheduler {
    fn table_profile(&self) -> Option<TableProfile> {
        self.is_table()
            .then(|| *self.table_profile.read().unwrap())
    }

    fn table_wildcard_active(&self, state: &CompositionState) -> bool {
        self.table_profile()
            .and_then(|profile| profile.wildcard)
            .is_some_and(|wildcard| state.preedit_str().contains(wildcard))
    }

    fn table_wildcard_in_str(&self, text: &str) -> bool {
        self.table_profile()
            .and_then(|profile| profile.wildcard)
            .is_some_and(|wildcard| text.contains(wildcard))
    }

    fn try_table_repeat_key(&self, k: &ProtocolKey) -> Option<bool> {
        let profile = self.table_profile()?;
        if !matches!(
            profile.z_behavior,
            ZBehavior::Commercial | ZBehavior::Repeat
        ) || k.is_key_release
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
            || !k.key_char.eq_ignore_ascii_case(&'z')
        {
            return None;
        }
        let state = self.store.get();
        if !self.effective_policy().chinese_composition_allowed
            || !state.is_native()
            || state.password_mode
            || !state.preedit.is_empty()
        {
            return None;
        }
        let Some(surface) = self.last_committed_surface.lock().unwrap().clone() else {
            // Commercial alignment: consume the key, never leak a bare `z`.
            return Some(true);
        };
        // Empty state = no CommitIntent and no repeat-slot overwrite. This is
        // deliberately not a learning event. Still record the surface in
        // context so a following code can surface-rerank; never write `z`.
        self.commit_text(&surface, &state);
        let next = (*state).clone().with_pushed_context(&surface);
        self.store.set(Arc::new(next));
        Some(true)
    }

    /// Finish a table commit (candidate [+ selection suffix]) and clear the code
    /// buffer. Selection commits intentionally do not create a learning event.
    fn complete_table_commit(
        &self,
        candidate: &str,
        suffix: Option<char>,
        current: &CompositionState,
    ) {
        match suffix {
            Some(ch) => self.commit_candidate_with_suffix(candidate, &ch.to_string(), current),
            None => self.commit_text(candidate, current),
        }
        // Host commit may include a selection suffix; context only records the
        // candidate surface so the next code's surface scorer sees Han text.
        let cleared = reduce_cancel(current).state.with_pushed_context(candidate);
        let epoch = cleared.epoch;
        self.store.set(Arc::new(cleared));
        self.present.clear(epoch);
    }

    fn try_table_select_key(&self, k: &ProtocolKey) -> Option<bool> {
        let profile = self.table_profile()?;
        if k.is_key_release
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
        {
            return None;
        }
        let target_slot = if k.key_char == profile.select_keys[0] {
            1usize
        } else if k.key_char == profile.select_keys[1] {
            2usize
        } else {
            return None;
        };
        let state = self.store.get();
        if state.preedit.is_empty() {
            return None;
        }
        let candidates = state.candidates();
        if candidates.is_empty() {
            // `;` keeps the composition; `'` is ignored. Both are consumed.
            return Some(true);
        }
        if !profile.select_keys_enabled {
            // Ordinary punctuation path: commit the current top and append the
            // literal punctuation, but never reinterpret it as a slot key.
            let top = candidates[0].text.clone();
            self.complete_table_commit(&top, Some(k.key_char), &state);
            return Some(true);
        }
        let page_start = state.current_page().saturating_mul(state.page_size());
        let selected = candidates
            .get(page_start + target_slot)
            .or_else(|| candidates.get(target_slot))
            .or_else(|| candidates.first())?;
        let suffix = if target_slot == 1 {
            profile.select_keys[0]
        } else {
            profile.select_keys[1]
        };
        self.complete_table_commit(&selected.text, Some(suffix), &state);
        Some(true)
    }

    fn try_table_digit_suffix(&self, k: &ProtocolKey) -> Option<bool> {
        if k.is_key_release
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
            || !matches!(k.key_char, '6' | '7' | '8' | '9' | '0')
        {
            return None;
        }
        let state = self.store.get();
        if state.preedit.is_empty() {
            return None;
        }
        let Some(top) = state.candidates().first().map(|c| c.text.clone()) else {
            return Some(true);
        };
        self.complete_table_commit(&top, Some(k.key_char), &state);
        Some(true)
    }

    fn try_table_overflow_commit(&self, k: &ProtocolKey, t_total: Instant) -> Option<bool> {
        let profile = self.table_profile()?;
        if !profile.top_commit_on_overflow
            || k.is_key_release
            || k.modifiers.ctrl
            || k.modifiers.alt
            || k.modifiers.super_key
        {
            return None;
        }
        profile.normalize_code_char(k.key_char)?;
        let state = self.store.get();
        if self.table_wildcard_active(&state)
            || state.preedit.len() != profile.max_len
            || state.candidates().is_empty()
        {
            return None;
        }
        let top = state.candidates()[0].text.clone();
        // The intent is anchored on the 4-code state; the new 1-code state is
        // produced after the commit in the same key turn. Context must carry
        // the overflow surface into that same-key decode.
        self.commit_text(&top, &state);
        self.record_commit_learning(&top, &state, true);
        let cleared = reduce_cancel(&state).state.with_pushed_context(&top);
        let output = reduce_key_with_rules(&cleared, *k, self.composition_rules());
        Some(self.finalize_key_reduce(t_total, state, output, true, false, false, false, k.keyval))
    }

    fn table_auto_commit_text(&self, current: &CompositionState) -> Option<String> {
        let profile = self.table_profile()?;
        if !profile.auto_commit_unique
            || self.table_wildcard_active(current)
            || current.preedit.len() != profile.max_len
            || current.candidates().len() != 1
        {
            return None;
        }
        let candidate = current.candidates().first()?;
        // Prefix rows carry tier 1; only an exact table row may auto-commit.
        if candidate.table_tier.is_some() {
            return None;
        }
        Some(candidate.text.clone())
    }
}
