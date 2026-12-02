//! Stage Provider 契约（G0-Rev1 §4.7 依赖倒置，2026-08-18 scheduler 拆除）
//!
//! `kernel/runtime` 的 Scheduler 编排**只依赖本模块**的 traits 与值类型；
//! 具体实现位于各 stage crate（decoder / lexical / input / ranking / memory /
//! capabilities），由 `platform/abi`（C-ABI Provider，L0）组装注入。
//!
//! 设计纪律：
//! - 本模块不得引用任何 L2 / L3 / Plane crate 的具体类型（A11）；
//!   仅依赖 `crate::foundation`（F0 纯原语，收编自 auri-common）与本协议内部类型。
//! - `CoreConfig` / `LlmConfig` 等配置值类型已迁入 `protocol/config`（A11）。
//! - `EnhancementJob`（现为云端平面 `CloudJob`；端侧异步已移除）由 Scheduler
//!   （发送方）与装配层 worker（消费方）共享；结果经 mailbox 回投，依赖倒置。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::foundation::candidate::{Candidate, CandidateProvenance, UpdateFlag};
use serde::{Deserialize, Serialize};

use crate::protocol::capability::Constraints;
use crate::protocol::config::{AiContinuationConfig, CoreConfig, LlmConfig};
use crate::protocol::epoch::{ConfigEpoch, ContinuationRequestId, SessionId};
use crate::protocol::frame::VisualCommitFocus;
use crate::protocol::hardware::{HardwareGateSnapshot, HardwareSensor};
use crate::protocol::lexical::preference::UserPreferenceEvidence;
use crate::protocol::mode::{InputMode, InputScheme, InputState, ShuangpinScheme};
use crate::protocol::query::CorrectionPolicy;
use crate::protocol::stamp::{ApplicabilitySnapshot, ResultStamp};

// ─────────────────────────────────────────────────────────────
// 值类型
// ─────────────────────────────────────────────────────────────

/// 展示融合器配置（原 auri-ranking `MergerConfig`；协议值类型，A11）
///
/// Slot 0 override fields remain for config/ABI compatibility. INV-07 forbids
/// async refinement from replacing StableSlot; Merger ignores these thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MergerConfig {
    /// Compatibility: previously ΔScore to replace Slot 0. Unused (INV-07).
    pub first_slot_override_threshold: f32,
    /// Compatibility: previously max latency to replace Slot 0. Unused (INV-07).
    pub max_override_latency_ms: u64,
}

impl Default for MergerConfig {
    fn default() -> Self {
        Self {
            first_slot_override_threshold: 0.5,
            max_override_latency_ms: 50,
        }
    }
}

/// 短语路径冻结槽位数（Top-N；原 auri-ranking `FROZEN_SLOT_COUNT` 协议化）。
///
/// **仅约束 Phrase**。Atomic + Complete 完整枚举旁路本上限，全量写入
/// CompositionState（见 `docs/architecture/atomic-enumeration.md`）。
///
/// 历史：45 → 90 → 200；受 AI 槽位 `slot_index: u8` 约束
/// `FROZEN_SLOT_COUNT + AI(≤16) < 256`，短语窗 200 为安全上限。
pub const FROZEN_SLOT_COUNT: usize = 200;

/// Stage-0 本地候选池上界（≤64；AI 请求 `local_pool` 契约；原 auri-ranking `NEURAL_POOL_TOP_N`）
pub const NEURAL_POOL_TOP_N: usize = 64;

/// 能力阶段描述（协议值类型；替代 auri-capabilities `CapabilityMeta` 暴露）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityStage {
    /// 唯一标识（如 "Trie" / "Emoji"）
    pub id: &'static str,
    /// 是否同步能力（Fast Path）
    pub is_sync: bool,
    /// 排序优先级（越小越靠前）
    pub priority: u8,
}

/// Emoji 检索命中（协议值类型；替代 auri-capabilities `EmojiMatch` 暴露）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmojiHit {
    pub emoji: String,
    pub description: String,
    /// `EmojiCatalog::search` 的匹配分：3 = 关键词完全匹配，2 = 包含/前缀。
    /// 内联入口只接受 3（或 description 完全匹配）。
    pub score: u8,
}

/// 分段拼音结果（协议值类型；`SegmentedGraph` 的协议镜像）
///
/// Stage A 分段在 `InputService::segment` 产出（auri-input）；Stage B/C 解码
/// （auri-decoder）消费本值——避免 decoder→input（L2 平级不互依）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SegmentedPinyin {
    /// 原始输入（preedit；简拼兜底 `query_initials` 用）
    pub preedit: String,
    /// 全拼流（多个候选，每个是一个完整的拼音串）
    pub quanpin: Vec<String>,
    /// 是否启用简拼（首字母）查询
    pub jianpin: bool,
}

/// 解码请求（A13，owned 值类型）—— Stage A 产物物化形态，供 `DecodeService::decode` 消费。
///
/// `QueryPlan<'a>` 为 Stage A scratch（借用生命周期），无法穿越
/// `Arc<dyn DecodeService>` trait 对象，故落本 owned 类型（协议值类型，serde）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodeRequest {
    /// 输入方案（FullPinyin / Abbreviation / Shuangpin；scheme 语义下发入口）
    pub scheme: InputScheme,
    /// 输入模式（Chinese / English）
    pub mode: InputMode,
    /// 原始输入串（preedit；简拼兜底 `query_initials` 用）
    pub preedit: String,
    /// 全拼流（Stage A 分段产物，不含模糊变体）
    pub quanpin: Vec<String>,
    /// 是否启用简拼兜底
    pub jianpin: bool,
    /// 纠错策略（P3-A CorrectionHypothesis 边门控元数据）
    pub correction_policy: CorrectionPolicy,
    /// 候选上限（budget；0 = 由 CoreConfig 派生）
    pub candidate_limit: u32,
    /// 生成时配置代次（Stage B/C 校验）
    pub config_epoch: ConfigEpoch,
    /// ★ D6（2026-08-19）：LatencyBudget 进入解码执行面——本键 Critical Path
    ///   延迟预算（µs；0 = 不设限）。解码器预算触顶停止展开（「预算内找足够好」，
    ///   §4.2 CorrectionPolicy deadline_us 同源语义）。additive 字段，
    ///   `#[serde(default)]` 线格式向后兼容。
    #[serde(default)]
    pub latency_budget_us: u32,
}

impl DecodeRequest {
    /// Stage A 物化入口：方案/模式 × 分段产物 × 纠错策略 × 候选上限 × 配置代次
    /// × 延迟预算（D6）
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        scheme: InputScheme,
        mode: InputMode,
        seg: SegmentedPinyin,
        correction_policy: CorrectionPolicy,
        candidate_limit: u32,
        config_epoch: ConfigEpoch,
        latency_budget_us: u32,
    ) -> Self {
        Self {
            scheme,
            mode,
            preedit: seg.preedit,
            quanpin: seg.quanpin,
            jianpin: seg.jianpin,
            correction_policy,
            candidate_limit,
            config_epoch,
            latency_budget_us,
        }
    }
}

/// N-gram 续写回退模型契约（auri-decoder `BigramModel` 实现）。
/// 由 DecodeService 注入、装配层 Worker 在云端无输出时调用。
/// Cloud 平面不得依赖具体 BigramModel。
pub trait NgramFallback: Send + Sync {
    /// 预测上下文末尾的后继词（按共现频率降序；Top-N）
    fn predict_next(&self, context: &str, top_n: usize) -> Vec<(String, f32)>;
}

/// 延迟记录契约（AI Worker 经此上报阶段延迟；auri-capabilities `LatencyTracker` 实现）
pub trait LatencySink: Send + Sync {
    fn record(&self, latency_ms: u16);
}

/// 一条个人化建议（输入历史 / 用户词库），供 ROW3 前缀补全的个人层。
///
/// `key` 是该语言项的完整拼音键（`surface` 的读音），不是用户的键入前缀；
/// 排序用它做音节边界校验，接受后也用它作为学习事件的 `input_key`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonalSuggestion {
    pub key: String,
    pub surface: String,
}

/// 前缀补全结果来自哪一层（个人层优先于静态词库）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixCompletionSource {
    /// 输入历史（用户自己敲过并上屏过）。
    History,
    /// 用户词典 / 段学习词条。
    UserDict,
    /// 静态词库（受词频下限约束）。
    Lexicon,
}

/// ROW3 前缀补全的一条结果（已按权威排序产出）。
#[derive(Debug, Clone, PartialEq)]
pub struct PrefixCompletion {
    pub text: String,
    /// 完整拼音码（无撇号）。接受补全时作为学习事件的 `input_key`，
    /// 保证历史里「键 = 该 surface 的完整读音」，不会被 lattice 误当成整段候选。
    pub code: String,
    pub score: f32,
    pub source: PrefixCompletionSource,
}

// ─────────────────────────────────────────────────────────────
// Stage Provider traits
// ─────────────────────────────────────────────────────────────

/// 解码服务（L2+L3 核心，所有输入法族共用）：词库装载、同步解码、配置与诊断。
///
/// 由 `auri-decoder` 的 `DecodeEngine` 或码表 `TableDecodeService` 实现。
/// 拼音专属能力拆到 [`PhoneticOps`]，码表会话不持有它。
pub trait DecodeService: Send + Sync {
    /// 加载列式词典（可重复调用替换；失败返回错误描述）。
    ///
    /// 兼容旧路径：加载到 `InputScheme::FullPinyin` 槽位。测试/bench 用单文件路径。
    /// 生产使用 `load_lexicons` 自动发现多词库。
    fn load_dict(&self, path: &str) -> Result<(), String>;

    /// 从词库根目录自动发现并加载所有可用词库。
    ///
    /// `{root}/pinyin` 是 AURILEX 发布根（manifest.json → 段），
    /// FullPinyin / Abbreviation / Shuangpin 共用。
    ///
    /// 缺失不阻断（best-effort）。可重复调用替换已加载词库。
    fn load_lexicons(&self, root: &str) -> Result<(), String>;

    /// 词典词条总数。
    fn entry_count(&self) -> usize;

    /// 同步解码 Fast Path（run_sync_stages「Trie」分支：分段 + 长度归一化 +
    /// Beam 剪枝 Viterbi + 模糊/纠错边 + 简拼兜底）
    ///
    /// A13：输入升级为 `DecodeRequest`（Stage A 物化形态；scheme 语义下发）。
    fn decode(&self, req: &DecodeRequest, cfg: &CoreConfig, context: &[String]) -> Vec<Candidate>;

    /// 最近一次 `decode` 的任务 Scope（Decoder 判定；≠ Completeness）。
    fn last_candidate_scope(&self) -> crate::foundation::decode_policy::CandidateScope {
        crate::foundation::decode_policy::CandidateScope::Phrase
    }

    /// 最近一次 Atomic 枚举完备性（Lexical 事实；Phrase → NotApplicable）。
    fn last_enumeration_completeness(
        &self,
    ) -> crate::foundation::decode_policy::EnumerationCompleteness {
        crate::foundation::decode_policy::EnumerationCompleteness::NotApplicable
    }

    /// 应用引擎配置（有状态部分：模糊音匹配器随配置热更新重建）
    fn apply_config(&self, cfg: &CoreConfig);

    /// 设置用户词典持久化路径（目录；非阻塞后台加载/交换，WAL + mmap 双缓冲）
    fn set_user_dict_path(&self, dir: &str);

    /// 打开 `{root}/{space}`。默认忽略，测试桩不必实现。
    fn bind_user_dict(&self, root: &str, space: crate::protocol::mode::CodeSpace) {
        let _ = (root, space);
    }

    /// 空闲落盘（msync）：用户词库快照写盘并重建 mmap
    fn flush_user_dict(&self) -> Result<(), String>;

    /// 本会话码空间的精确用户词。默认空。
    fn user_words_exact(&self, _key: &str) -> Vec<(String, u32)> {
        Vec::new()
    }
}

/// 拼音专属能力（音节切分、逐字候选、简拼/前缀扩展、用户词典读写）。
///
/// 只有 `CompositionPipeline::Phonetic` 会话持有；码表会话不可达。
pub trait PhoneticOps: Send + Sync {
    /// 单音节/逐字候选（EnterPerChar 路径；`query_char_candidates` 逻辑）
    fn query_char(&self, syl: &str) -> Vec<Candidate>;

    /// 简拼整词 L1：在 initials Top-16（L0）之外再取一批多字词。
    ///
    /// 默认空；DecodeEngine 实现。`exclude` 为已展示文本，避免重复追加。
    /// 翻页接近末屏时由 Scheduler 调用，不抬 sidecar `INITIAL_TOP_N`（RSS）。
    fn expand_abbrev_wholes(
        &self,
        _abbrev: &str,
        _exclude: &[String],
        _limit: usize,
    ) -> Vec<Candidate> {
        Vec::new()
    }

    /// ROW3 拼音前缀补全侧车：码的音节序列以键入音节序列开头且多出音节的 Top-`n`。
    ///
    /// `prefix` 保留用户显式撇号（音节边界），实现方须按该边界切音节、只与词库行
    /// 自带的真实切分比对；仅在查词库码时去撇号。
    ///
    /// 排序（单层权威，调用方不得再排）：个人层（`personal` 传入序 → 用户词库按权重）
    /// → 静态词库（WM 秩 = 词频降序 + 上文搭配加权，且词频 ≥ 实现方下限）。
    /// 个人层同样要过节流（音节边界 + 排除集 + 文本长度），不因"是用户词"而绕过。
    ///
    /// `context` 是上文字（远 → 近，与 `decode` 的 `context` 同序）。实现方**只**
    /// 用它做静态层内部的搭配加权：个人层优先地位不因上文变化而翻转，也不得以
    /// 上下文为由放宽词频下限或音节边界。
    ///
    /// **不得**写入主解码 lattice / ROW2。默认空。
    fn query_pinyin_prefix_completions(
        &self,
        _prefix: &str,
        _n: usize,
        _exclude: &[String],
        _personal: &[PersonalSuggestion],
        _context: &[String],
    ) -> Vec<PrefixCompletion> {
        Vec::new()
    }

    /// 用户词典前缀扫描：`(完整拼音键, 词, 用户权重)`。
    ///
    /// 供 ROW3 前缀补全的个人层使用；键可能是用户当次键入的原始串（含撇号）。
    /// 默认空。
    fn user_words_prefix(&self, _prefix: &str, _limit: usize) -> Vec<(String, String, u32)> {
        Vec::new()
    }

    /// 粗略统计输入覆盖的最少音节数（AI 候选元数据 consumed_syllable_count）
    fn estimate_syllables(&self, input: &str) -> usize;

    /// AI 续写本地兜底模型（P4-A；None = 无本地回退 → 断网/超时无 Ghost）
    fn bigram_fallback(&self) -> Option<Arc<dyn NgramFallback>>;

    /// 音节切分（EnterPerChar 逐字选择路径；音节 trie 在 DecodeEngine 内部）
    fn split_syllables(&self, input: &str) -> Vec<String>;

    /// 用户词典：添加词条（正式 UserLexicon + Delta persistent）
    fn add_user_word(&self, pinyin: &str, text: &str, freq: u32);

    /// 用户词典：删除词条（按文本，跨拼音）；true=已删除
    fn remove_user_word(&self, text: &str) -> bool;

    /// 用户词精确查询：`(词, 用户权重)`，按键（完整拼音串）精确匹配。
    ///
    /// 用于"学过就该排在前面"：用户显式造过的词，在同一个拼音键下必须比静态词条优先
    /// （微软拼音/搜狗/Mozc 一致）。只有精确同键才生效，不会污染其它输入。
    fn user_words_exact(&self, pinyin: &str) -> Vec<(String, u32)>;
}

/// 展示/呈现服务（L2 ranking：`Merger` 实现）
///
/// Scheduler 与 AI Worker 经本契约发布 PresentationEvent；`platform/abi` 构造
/// `Merger`（注入 crossbeam 通道）后注入。
pub trait PresentSink: Send + Sync {
    fn send_commit(&self, text: String, epoch: u64);
    fn send_ghost_adoption_commit(&self, text: String, epoch: u64);
    fn send_input_mode(&self, is_direct: bool, epoch: u64);
    fn send_ghost_text(&self, text: String, confidence: f32, is_streaming: bool, epoch: u64);
    /// ROW3：五个建议槽文本（与 `prediction`/首槽兼容并存）。默认 no-op。
    fn send_suggestions(&self, _texts: [Option<String>; 5], _epoch: u64) {}
    fn clear(&self, epoch: u64);
    fn clear_ghost(&self, epoch: u64);
    /// RFC R1：把待确认续写作为独立宿主 preedit 呈现（不是拼音 preedit）。
    /// 默认 no-op；C-ABI 适配层在阶段 2/3 覆写为 `CONTINUATION_HOLD` 投影。
    fn show_continuation_hold(&self, _text: &str, _epoch: u64) {}
    /// RFC R1：清除宿主 preedit。确认/取消/失焦都必须显式调用，内部状态清空不够。
    fn clear_continuation_hold(&self, _epoch: u64) {}
    /// REQ-2：记录组合内**逻辑光标**（preedit UTF-8 字节偏移）。
    ///
    /// 不是提交/H；只影响本帧呈现（适配层据此画行内高亮）。
    /// 默认 no-op，保持既有 PresentSink 实现无需改动即可编译。
    fn set_preedit_caret(&self, _caret_bytes: usize) {}
    /// 组合区下划线。区间是 `display_preedit` 上的 UTF-8 字节，style 为 1 实线 / 2 虚线。
    fn set_preedit_spans(&self, _spans: &[(usize, usize, i32)]) {}
    /// 候选窗高亮下标（页内相对；`None` = 无高亮哨兵）。
    ///
    /// `fast_freeze` 默认把高亮钉在 0；←/→ 选词后由 Scheduler 覆盖为本值。
    /// 默认 no-op，保持既有 PresentSink 实现可编译。
    fn set_highlighted(&self, _index: Option<u32>) {}
    fn fast_freeze(&self, candidates: Vec<Candidate>, epoch: u64, preedit: String);
    fn fast_freeze_with_flag(
        &self,
        candidates: Vec<Candidate>,
        epoch: u64,
        preedit: String,
        flag: UpdateFlag,
    );
    fn refine_append(&self, ai_candidates: Vec<Candidate>, source_epoch: u64, ai_latency_ms: u64);
    fn refine_append_stamped(
        &self,
        ai_candidates: Vec<Candidate>,
        source_epoch: u64,
        ai_latency_ms: u64,
        stamp: Option<ResultStamp>,
    );
    /// ★ 阶段 2（additive，2026-08-19）：stamped 注入并返回准入判定。
    ///
    /// 默认实现委托 `refine_append_stamped` 并恒返回 true（旧实现无准入反馈）；
    /// `Merger` 覆写为「Epoch 栅栏 + ResultStamp::can_apply 均通过才 true」。
    /// 消费方（AI Worker / 外部注入）仅在返回 true 时向平台回调派发结果——
    /// 被拒绝的迟到结果不再送达前端（协议-preserving：additive 新方法）。
    fn try_refine_append_stamped(
        &self,
        ai_candidates: Vec<Candidate>,
        source_epoch: u64,
        ai_latency_ms: u64,
        stamp: Option<ResultStamp>,
    ) -> bool {
        self.refine_append_stamped(ai_candidates, source_epoch, ai_latency_ms, stamp);
        true
    }
    fn page_lock(&self, epoch: u64);
    fn set_current_snapshot(&self, snapshot: Option<ApplicabilitySnapshot>);
    fn set_config(&self, config: MergerConfig);
    fn set_focus_locked(&self, locked: bool);
    fn is_focus_locked(&self) -> bool;
    fn last_commit_focus(&self) -> VisualCommitFocus;
    fn present_frame_acked(&self, last_presented_frame_id: u64);
    /// Phase C：G7∨G9 允许时标记 Speculative **视觉焦点**（动画完成）。
    /// Space 仍走 CommitAnchor/Stable；仅影响 `commit_focus` 诊断与 Ghost 强调。
    /// 默认 no-op。
    fn set_speculative_visual_focus(&self, _focused: bool) {}
    /// NG-8：帧级 Enhancement provenance（Lexical / NeuralLocal / NeuralCloud）。
    /// 宿主经 C-ABI `auri_candidates_t._reserved0` 露出角标；默认 no-op。
    ///
    /// 实现侧应对齐面板单角标语义：NeuralCloud > NeuralLocal > Lexical，
    /// 写入只升不降；建议区 / 组合清空时再复位为 Lexical。
    fn set_enhancement_provenance(
        &self,
        _provenance: crate::foundation::candidate::CandidateProvenance,
    ) {
    }
}

/// 段习惯服务（跨会话同码候选重排；**不是** SessionMemory / 用户词典）。
///
/// 契约见 `docs/governance/rfc/user-segment-habit.md`。默认 Noop。
pub trait SegmentHabitService: Send + Sync {
    /// 显式改选后写入 / 强化（full-key 或 clause prefix-key）。
    fn record(&self, key: &str, surface: &str, now_ms: u64);
    /// P4 scheme-scoped 写入；默认退回未分 scheme 的旧实现。
    fn record_scoped(&self, _scheme: InputScheme, key: &str, surface: &str, now_ms: u64) {
        self.record(key, surface, now_ms);
    }
    /// 当前双拼键位。非双拼方案忽略。配置提交时更新，含与拼音共用本服务的表码会话。
    fn set_learning_shuangpin(&self, _layout: ShuangpinScheme) {}
    /// 槽 0 原样上屏：接口保留；R2 学习门不再调用（避免反复确认刷新 LRU）。
    fn touch(&self, key: &str, surface: &str, now_ms: u64) {
        let _ = (key, surface, now_ms);
    }
    /// 仅重排已有候选；禁止 inject。
    fn reorder(&self, key: &str, candidates: &mut Vec<crate::foundation::candidate::Candidate>);
    /// P4 scheme-scoped full-key 重排；默认退回旧实现。
    fn reorder_scoped(
        &self,
        _scheme: InputScheme,
        key: &str,
        candidates: &mut Vec<crate::foundation::candidate::Candidate>,
    ) {
        self.reorder(key, candidates);
    }
    /// 同键习惯 TOP-1 surface（hits / last_access）；无命中或全 dismiss 时 `None`。
    /// 默认 no-op；真实现供单音节建议区个性化（到达序占槽），不 inject 进 ROW2。
    fn top_surface_scoped(&self, _scheme: InputScheme, _key: &str) -> Option<String> {
        None
    }
    /// P2-B3a：只读 Preferred 证据；不得写存储、不得改候选顺序。
    fn preference_evidence_scoped(
        &self,
        _scheme: InputScheme,
        _key: &str,
        _surfaces: &[&str],
    ) -> Vec<UserPreferenceEvidence> {
        Vec::new()
    }
    /// 分段前缀重排：按候选的 `consumed_end` 分组，用当前段前缀 key 查习惯；
    /// 只调整同 span 组内顺序，默认 no-op。
    fn reorder_prefixes(
        &self,
        _raw: &str,
        _candidates: &mut Vec<crate::foundation::candidate::Candidate>,
    ) {
    }
    /// P4 scheme-scoped prefix 重排；默认退回旧实现。
    fn reorder_prefixes_scoped(
        &self,
        _scheme: InputScheme,
        raw: &str,
        candidates: &mut Vec<crate::foundation::candidate::Candidate>,
    ) {
        self.reorder_prefixes(raw, candidates);
    }
    /// P6 Dismiss：停止该条改选偏好参与重排，但保留记录。默认 no-op。
    fn dismiss_scoped(&self, _scheme: InputScheme, _key: &str, _surface: &str) -> bool {
        false
    }
    /// P6 Forget：删除该条改选偏好。默认 no-op。
    fn forget_scoped(&self, _scheme: InputScheme, _key: &str, _surface: &str) -> bool {
        false
    }
    /// P2-B3b：显式 Pin 一个 key-scoped 偏好。默认 no-op。
    fn pin_scoped(&self, _scheme: InputScheme, _key: &str, _surface: &str) -> bool {
        false
    }
    /// P2-B3b：取消 Pin。默认 no-op。
    fn unpin_scoped(&self, _scheme: InputScheme, _key: &str, _surface: &str) -> bool {
        false
    }
    fn is_pinned_scoped(&self, _scheme: InputScheme, _key: &str, _surface: &str) -> bool {
        false
    }
    /// 消费设置页控制队列（Dismiss/Forget）；默认 0。
    fn drain_control_inbox(&self) -> usize {
        0
    }
    fn clear(&self) {}
    /// 打开 / 重载目录（`habit.bin`）；失败时实现可保持原状。
    fn open_path(&self, _dir: &str) {}
    /// 尽力同步落盘（FocusOut / 退出前）；默认 no-op。
    fn flush(&self) {}
    fn len(&self) -> usize {
        0
    }
}

/// 空实现（单测 / 未注入时）。
#[derive(Debug, Default)]
pub struct NoopSegmentHabit;

impl SegmentHabitService for NoopSegmentHabit {
    fn record(&self, _key: &str, _surface: &str, _now_ms: u64) {}
    fn reorder(&self, _key: &str, _candidates: &mut Vec<crate::foundation::candidate::Candidate>) {}
}

/// 近期使用聚合样本（ADR-0012 §5.4）：`(scheme, canonical key, surface)` 的 `u_eff`。
///
/// History store 已按 scheme 过滤并完成时间衰减；ranker 只消费分数。
#[derive(Debug, Clone, PartialEq)]
pub struct RecentUsageSample {
    pub key: String,
    pub surface: String,
    /// 已衰减的 `u_eff(now)`。
    pub score: f32,
}

/// 单次排名最多消费的近期使用样本数（有界，避免全表进入热路径）。
pub const RECENT_USAGE_SAMPLE_LIMIT: usize = 64;

/// 输入历史服务（跨会话说法插队；**可 inject**；不是段习惯 / 用户词典）。
///
/// 契约见 `docs/governance/rfc/user-input-history.md`。默认 Noop。
pub trait InputHistoryService: Send + Sync {
    fn record(&self, key: &str, surface: &str, now_ms: u64);
    /// P4 scheme-scoped 写入；默认退回旧实现。
    fn record_scoped(&self, _scheme: InputScheme, key: &str, surface: &str, now_ms: u64) {
        self.record(key, surface, now_ms);
    }
    /// 当前双拼键位。非双拼方案忽略。配置提交时更新，含与拼音共用本服务的表码会话。
    fn set_learning_shuangpin(&self, _layout: ShuangpinScheme) {}
    /// 将历史表面插入候选列表前端（已有表面跳过）；排序仍由 CandidatePolicy 决定。
    fn inject(&self, query: &str, candidates: &mut Vec<crate::foundation::candidate::Candidate>);
    /// P4 scheme-scoped inject；默认退回旧实现。
    fn inject_scoped(
        &self,
        _scheme: InputScheme,
        query: &str,
        candidates: &mut Vec<crate::foundation::candidate::Candidate>,
    ) {
        self.inject(query, candidates);
    }
    /// P2 近期使用快照：只读，不增加 shown、不落盘。默认空。
    fn recent_usage_scoped(
        &self,
        _scheme: InputScheme,
        _now_ms: u64,
        _limit: usize,
    ) -> Vec<RecentUsageSample> {
        Vec::new()
    }
    /// P2 近期使用：只查询给定 surface（排序前 base 候选），避免全表克隆。
    /// 默认退回空；真实实现应做单遍扫描。
    fn recent_usage_for_scoped(
        &self,
        _scheme: InputScheme,
        _now_ms: u64,
        _surfaces: &[&str],
    ) -> Vec<RecentUsageSample> {
        Vec::new()
    }
    /// P6 Dismiss：用户明确不喜欢该历史候选。停止召回、清除派生近期证据，
    /// 但不删除用户曾使用过的记录。返回是否发生变化。默认 no-op。
    fn dismiss_scoped(&self, _scheme: InputScheme, _key: &str, _surface: &str) -> bool {
        false
    }
    /// P6 Forget：删除该条历史并同步快照。默认 no-op。
    fn forget_scoped(&self, _scheme: InputScheme, _key: &str, _surface: &str) -> bool {
        false
    }
    /// 消费设置页控制队列（Dismiss/Forget）；默认 0。
    fn drain_control_inbox(&self) -> usize {
        0
    }
    /// P4 统一 retrieval：返回 History 候选，不修改 base 列表。
    /// 默认空；真实实现负责 shown 计数。
    fn retrieve_scoped(
        &self,
        _scheme: InputScheme,
        _query: &str,
    ) -> Vec<crate::foundation::candidate::Candidate> {
        Vec::new()
    }
    /// ROW3 前缀补全的个人层：按 `query`（键入拼音）取前缀历史，**不动 shown 计数**。
    ///
    /// 与 [`Self::retrieve_scoped`] 的区别：这是只读排序线索，不产生候选、不计数曝光。
    /// 调用方还须自己按音节边界复核（`key` 是该条目的完整读音，可能与键入音节切分不同）。
    /// 默认空。
    fn suggest_prefix_scoped(
        &self,
        _scheme: InputScheme,
        _query: &str,
        _limit: usize,
    ) -> Vec<crate::protocol::stage::PersonalSuggestion> {
        Vec::new()
    }
    fn clear(&self) {}
    fn open_path(&self, _dir: &str) {}
    /// 尽力同步落盘（FocusOut / 退出前）；默认 no-op。
    fn flush(&self) {}
    fn len(&self) -> usize {
        0
    }
}

#[derive(Debug, Default)]
pub struct NoopInputHistory;

impl InputHistoryService for NoopInputHistory {
    fn record(&self, _key: &str, _surface: &str, _now_ms: u64) {}
    fn inject(&self, _query: &str, _candidates: &mut Vec<crate::foundation::candidate::Candidate>) {
    }
}

/// 输入/模式服务（L2 Stage A：`ModeController` + 分段实现）
pub trait InputService: Send + Sync {
    fn toggle(&self) -> InputMode;
    fn set_mode(&self, mode: InputMode) -> InputMode;
    fn set_scheme(&self, scheme: InputScheme) -> InputScheme;
    fn input_state(&self) -> InputState;
    fn scheme(&self) -> InputScheme;

    /// Double-pinyin layout. Ignored unless scheme is `Shuangpin`.
    fn set_shuangpin_scheme(&self, _scheme: ShuangpinScheme) {}
    fn shuangpin_scheme(&self) -> ShuangpinScheme {
        ShuangpinScheme::Mspy
    }

    /// 分段（Stage A）：preedit → 全拼流 + 简拼标志（`SegmentedGraph` 协议镜像）
    fn segment(&self, preedit: &str) -> SegmentedPinyin;

    /// Composition-window text. CoreState keeps raw keys; this is paint-only.
    fn display_preedit(&self, raw: &str, show_raw: bool) -> String {
        if self.scheme() != InputScheme::Shuangpin || show_raw || raw.is_empty() {
            return raw.to_string();
        }
        self.segment(raw)
            .quanpin
            .into_iter()
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw.to_string())
    }
}

/// 能力服务（P Capability Plane：registry + emoji + 延迟遥测）
///
/// 动态流水线编排：Scheduler 按 `filter` 返回的阶段序调用 `decode` /
/// `search_emoji`，并记录各阶段延迟（供策略排序）。
pub trait CapabilityService: Send + Sync {
    /// 按约束过滤同步能力阶段（如 "Trie" / "Emoji"）
    fn filter(&self, constraints: &Constraints) -> Vec<CapabilityStage>;

    /// Emoji 检索。
    ///
    /// `query` 是**已解码词面**（如「微笑」「高兴」），不是键入拼音——候选词
    /// 直接输出 Emoji 图标走这条通道。调用方只把高置信命中放进 ROW3 建议区，
    /// 不得塞进 ROW2 正常候选页。
    fn search_emoji(&self, query: &str) -> Vec<EmojiHit>;

    /// 记录阶段延迟（ms）—— 动态流水线排序依据
    fn record_latency(&self, stage_id: &str, latency_ms: u64);

    /// AI 阶段延迟上报（registry 中 "AI" 能力 tracker；None = 未注册）
    fn ai_tracker(&self) -> Option<Arc<dyn LatencySink>>;

    /// E4-A：注入硬件传感器（Thermal/Battery；None = 无传感器不额外限制；默认空实现 = 关停）
    fn set_hardware_sensor(&self, _sensor: Option<Arc<dyn HardwareSensor>>) {}

    /// E4-A：硬件观察快照（Hard Gate 判定输入；默认 None = 无传感器）
    fn hardware_snapshot(&self) -> Option<HardwareGateSnapshot> {
        None
    }
}

// ─────────────────────────────────────────────────────────────
// AI 异步任务（协议 DTO）
// ─────────────────────────────────────────────────────────────

/// AI 任务请求 —— 通过 `std::sync::mpsc` 通道投递到后台 AI Worker
///
/// ★ 铁律（CORE-INDEPENDENCE 指令 5）：`on_event` 调用链禁止 tokio/async；
///    AI 推理通过此通道异步投递，同步路径仅做 O(1) channel send。
/// ★ 依赖倒置：`continuation_bigram` 为 `Arc<dyn NgramFallback>`（非具体 BigramModel）。
/// ★ INV-08/09：neural Slot overlay 经 `admit` 投递 Session Actor mailbox。
/// Neural admit mailbox poster for the **on-device** plane (and RefinementCache replay).
/// Last arg is NG-8 provenance; live on-device jobs always pass `NeuralLocal`.
/// Cloud sentence results use [`CloudSentenceAdmit`], never this.
pub type NeuralAdmit =
    Arc<dyn Fn(Vec<(String, f32)>, u64, Option<ResultStamp>, CandidateProvenance) + Send + Sync>;

/// Ghost Text delivery. Not Composition / Slot 0 / AdmissionApply overlay.
#[derive(Debug, Clone)]
pub enum GhostDelivery {
    Text {
        text: String,
        confidence: f32,
        streaming: bool,
        epoch: u64,
    },
    Clear {
        epoch: u64,
    },
}

pub type GhostPost = Arc<dyn Fn(GhostDelivery) + Send + Sync>;

/// RFC R1：续写请求的唯一终态。Worker 只投递一次；Actor 排空后安装。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContinuationTerminal {
    Succeeded {
        request_id: ContinuationRequestId,
        delta: String,
    },
    Empty {
        request_id: ContinuationRequestId,
    },
    Failed {
        request_id: ContinuationRequestId,
    },
    Cancelled {
        request_id: ContinuationRequestId,
    },
    TimedOut {
        request_id: ContinuationRequestId,
    },
}

impl ContinuationTerminal {
    pub fn request_id(&self) -> ContinuationRequestId {
        match self {
            Self::Succeeded { request_id, .. }
            | Self::Empty { request_id }
            | Self::Failed { request_id }
            | Self::Cancelled { request_id }
            | Self::TimedOut { request_id } => *request_id,
        }
    }
}

pub type ContinuationPost = Arc<dyn Fn(ContinuationTerminal) + Send + Sync>;

/// 云端语句结果投递：`(text, score, epoch, stamp)`（整句 TOP-1；Session Actor mailbox）。
///
/// 与 [`NeuralAdmit`] 刻意分开（ADR-0019 交叉禁令 2：云结果不走 `admit_neural`）。
pub type CloudSentenceAdmit =
    Arc<dyn Fn(String, f32, u64, Option<ResultStamp>) + Send + Sync>;

/// 云端平面载荷（整句推荐 / 续写 / 取消）。互斥，编译期不可混载端侧池。
pub enum CloudPayload {
    /// 脱敏上下文 + 归一化拼音 → TOP-1 整句。`left`/`right` 已截窗并脱敏。
    SentenceRecommend {
        left: String,
        right: String,
        normalized_pinyin: String,
        stamp: Option<ResultStamp>,
    },
    /// 空闲 Tab 续写（RFC R1）；终态经 `continuation` 投递且仅一次。
    Continuation {
        left: String,
        right: String,
        /// 宿主 `field_purpose`（空 / `normal` 折叠为空串）；原样进 wire `task_context`。
        task_context: String,
        request_id: ContinuationRequestId,
        /// `idle_trigger_ms` 即防抖时间（mux 负责等待并响应 `cancel_flag`）。
        continuation_config: AiContinuationConfig,
        continuation: ContinuationPost,
    },
    /// 取消该会话在途云端任务（无其它字段有意义）。
    CancelInFlight,
}

impl std::fmt::Debug for CloudPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print user text.
        match self {
            Self::SentenceRecommend { .. } => f.write_str("CloudPayload::SentenceRecommend"),
            Self::Continuation { request_id, .. } => {
                write!(f, "CloudPayload::Continuation({})", request_id.0)
            }
            Self::CancelInFlight => f.write_str("CloudPayload::CancelInFlight"),
        }
    }
}

/// 云端平面任务。不含端侧候选池 / 神经策略。
pub struct CloudJob {
    pub session_id: SessionId,
    /// 组合语义代次（`composition_generation`；Cancel 围栏用）
    pub generation: u64,
    /// 会话内单调票据（`Cancel { up_to_ticket }`）
    pub ticket: u64,
    pub cancel_flag: Arc<AtomicBool>,
    /// 共享端点配置（Arc；不含凭证）。TODO(sidecar-helper): helper 接管配置后删除。
    pub endpoint: Arc<LlmConfig>,
    /// 整句结果投递；仅 `SentenceRecommend` 使用。
    pub sentence_post: Option<CloudSentenceAdmit>,
    pub payload: CloudPayload,
}

/// 后台增强任务：仅云端平面（本地 4M 走同步滤波，不再经此通道）。
pub type EnhancementJob = CloudJob;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_request_materializes_stage_a_output() {
        // A13：DecodeRequest::new 把 Stage A 产物（scheme/mode/分段/策略/上限/代次）
        // 物化为 owned 值类型（穿越 Arc<dyn DecodeService> trait 对象）
        let seg = SegmentedPinyin {
            preedit: "nihao".into(),
            quanpin: vec!["nihao".into()],
            jianpin: false,
        };
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            seg,
            CorrectionPolicy::default(),
            64,
            ConfigEpoch(3),
            2000,
        );
        assert_eq!(req.scheme, InputScheme::FullPinyin);
        assert_eq!(req.mode, InputMode::Native);
        assert_eq!(req.quanpin, vec!["nihao".to_string()]);
        assert_eq!(req.preedit, "nihao");
        assert_eq!(req.candidate_limit, 64);
        assert_eq!(req.config_epoch, ConfigEpoch(3));
        assert_eq!(req.latency_budget_us, 2000);

        // serde 往返（协议值类型）
        let json = serde_json::to_string(&req).unwrap();
        let back: DecodeRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, back);

        // ★ D6：additive 字段线格式向后兼容——旧 JSON（无 latency_budget_us）可反序列化，
        //   `#[serde(default)]` → 0（不设限）
        let mut legacy_json = serde_json::to_value(&req).unwrap();
        legacy_json
            .as_object_mut()
            .unwrap()
            .remove("latency_budget_us");
        let legacy: DecodeRequest = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy.latency_budget_us, 0, "旧线格式缺省 → 0（不设限）");
        assert_eq!(legacy.preedit, "nihao");
    }
}

/// Why a synchronous filter run left the candidates untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFilterSkip {
    /// Fewer than two tagged full sentences to compare.
    TooFew,
    /// First decision of the session would pay the full cold cost.
    ColdModel,
    /// Input jumped (paste / replace) so no keystroke cache is reusable.
    PasteBurst,
    /// Planned forward cost exceeds the remaining frame budget.
    InsufficientBudget,
    /// Model missing or lock poisoned.
    Unavailable,
}

/// Why slot 0 stayed first when a challenger existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StableProtection {
    /// Slot 0 was the reference or no typed challenger outscored it.
    #[default]
    NotChallenged,
    /// An untyped fallback outscored the reference; it cannot delete slot 0.
    UntypedOpponent,
    /// A typed challenger led by less than the stable margin.
    Margin,
    /// A typed challenger led enough, but stable override is disabled.
    OverrideDisabled,
    /// P4-C optional SyncSlot0 experiment: the stable family was removed.
    Overridden,
    /// A truncated/representative run kept slot 0.
    Truncated,
}

/// Result of one synchronous filter run: the whole run, a deterministic
/// budget-sized subset, or a pre-inference skip. Family members are never
/// split across the boundary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SyncFilterOutcome {
    Applied {
        scored: usize,
        dropped: usize,
        positions: usize,
        /// True when only a deterministic budget-sized subset ran.
        truncated: bool,
        /// Full-sentence candidates left untouched because the subset was
        /// budget-sized; `scored + skipped_candidates` equals the eligible set.
        skipped_candidates: usize,
        elapsed_us: u64,
        /// Full-sentence candidates without decoder axis tags. They are left
        /// untouched, but the count is exposed for telemetry/regression tests.
        untagged_full_sentences: usize,
        /// Candidates that the replacement-boundary local check added beyond
        /// the family policy. Zero when the local pass is disabled or
        /// fail-open.
        local_dropped: usize,
        /// Why slot 0 was kept when a challenger existed.
        stable_protection: StableProtection,
        /// True only when the P4-C optional SyncSlot0 experiment explicitly
        /// allowed removing the current synchronous slot 0. Default and
        /// budget-degraded paths keep it false.
        stable_dropped: bool,
        /// The estimate fit the budget but the run did not; results are
        /// still used (the cost is already paid) and the estimator adapts.
        over_budget: bool,
    },
    Skipped {
        reason: SyncFilterSkip,
        planned_positions: usize,
        budget_us: u64,
    },
}

/// Shadow observation for the future contextual rerank. This is never used to
/// mutate `CompositionState`; it only records whether the 4M order would move
/// the current display anchor.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncRerankPlan {
    /// Candidate index of the decoder/base display anchor.
    pub base_index: usize,
    /// Candidate index of the highest-scoring 4M candidate.
    pub neural_index: usize,
    pub base_score: f32,
    pub neural_score: f32,
    pub score_margin: f32,
    pub would_change: bool,
    pub scored: usize,
    /// Length-calibrated 4M scores, keyed by surface. Means are scaled by
    /// `chars / shortest_exact_chars` so longer DifferentSegmentation rows do
    /// not win on average-per-token alone. The scheduler may fuse a lexical
    /// prior and apply this order to the final ranked full-sentence group; it
    /// never uses it for partial candidates or commits.
    pub scores: Vec<(String, f32)>,
    /// >0：的/地/得 短词三选一改序的 neural 提升门槛（空上文 0.2 / 有上文 0.1）。
    /// 0：整句展示改序路径（无额外门槛，靠词法融合）。
    pub promote_margin: f32,
}

/// Canary counters for the default contextual display rerank. These are
/// process-local observability counters, not a quality metric by themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncRerankCanaryStats {
    pub frames: u64,
    pub plans: u64,
    pub would_change: u64,
    pub applied: u64,
}

/// Single-key synchronous candidate filter.
///
/// Injected by the assembly layer (C-ABI) so the kernel never depends on a
/// specific neural crate. Implementations MUST be fail-open: an unavailable
/// model, cold cache or insufficient budget leaves `candidates` unchanged,
/// and that decision is made before inference.
pub trait SyncCandidateFilter: Send + Sync {
    /// `raw_input` has no syllable separators; `context` is committed text.
    /// `budget_us` is the remaining frame budget the implementation may spend.
    fn filter(
        &self,
        raw_input: &str,
        context: &str,
        candidates: &mut Vec<Candidate>,
        budget_us: u64,
    ) -> SyncFilterOutcome;

    /// C1 shadow observation. Implementations that do not compute a rerank
    /// shadow return `None`; this must never change the candidate order.
    fn rerank_plan(&self) -> Option<SyncRerankPlan> {
        None
    }
}

/// Character-surface scorer for table (Wubi) exact multi-char rows.
///
/// Injected by the assembly layer so the kernel never depends on
/// `auri_neural`. Fail-open: over-budget, unknown characters, or a zero
/// deadband leave the page unchanged. Each consumer holds its own EWMA /
/// `Reranker`; weights may be shared via `load_cached`.
pub trait TableSurfaceScorer: Send + Sync {
    /// Every character of `text` is in the model vocabulary.
    fn knows_all(&self, text: &str) -> bool;

    /// Forward positions `log_probabilities` would run right now (no side effects).
    fn planned_positions(&self, context: &str, texts: &[&str]) -> usize;

    /// µs estimate for scoring `texts` under `context` (consumer EWMA × positions).
    fn estimate_us(&self, context: &str, texts: &[&str]) -> u64;

    /// Mean log-probability per character, one score per input text.
    fn log_probabilities(&self, context: &str, texts: &[&str]) -> Vec<f32>;

    /// Minimum score gap to promote a later row over an earlier one.
    /// `<= 0` means the slice must leave the page unchanged (not calibrated).
    fn score_deadband(&self) -> f32;
}
