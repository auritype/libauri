use crate::foundation::candidate::CandidateProvenance;
use crate::protocol::config::DEFAULT_PAGE_SIZE;
use crate::protocol::epoch::{CompositionConfigEpoch, CompositionRevision, CoreEpoch, IntentToken};
use crate::protocol::event::{CaretCoordinateSpace, CaretPosition, TextSelection};
pub use crate::protocol::mode::InputMode;
use crate::protocol::mode::{InputScheme, InputState};
use crate::protocol::segment::SegmentModel;
use crate::protocol::state::{
    CandidateState as CoreCandidateState, CompositionSubstate, CoreState, DocumentContext,
    SelectionState,
};
use im::Vector;
use std::sync::Arc;

/// 活跃 CoreState 规范别名（LiveCoreState）。
///
/// 架构关系：
/// - [`CoreState`]：不可变的规范五子态协议表示（输入态 · 文档上下文 · 组合子态 · 候选态 · 选择态）。
/// - [`CompositionState`]（即本类型）：Session Actor 在热路径上单写持有的结构共享实现容器（`im::Vector` / `Arc`），
///   负责低分配 O(1) 状态推进，并通过 [`CompositionState::to_core_state`] 投影为规范的 [`CoreState`]。
pub type LiveCoreState = CompositionState;

/// R2：候选相关状态的独立子结构（`CompositionState.candidate`）。
///
/// 与 `crate::protocol::state::CandidateState`（CoreState 的规范候选子态）不同：
/// 本类型是 Session Actor 热路径持有的可变存储。迁移期 `CompositionState` 通过
/// `Deref` 只提供只读兼容；写必须显式经过 `state.candidate` 或本类型方法。
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateState {
    /// 候选词列表（仅同步 Fast Path 候选；异步 AI 候选由 Merger 管理）
    candidates: Arc<[CandidateEntry]>,
    /// ★ 逐字选择：当前音节单字候选
    char_candidates: Arc<[CandidateEntry]>,
    /// 当前候选页索引（0-based）
    current_page: usize,
    /// 每页候选词数量
    page_size: usize,
    /// ★ P3-D §4.3-6/G10/G15：候选代次（CommitAnchor 捕获；每次候选集刷新 ++）
    candidate_generation: u64,
    /// ★ P3-D G10：候选集代次（ApplicabilitySnapshot 维度；异步结果准入）
    candidate_set_revision: u64,
    /// ★ 阶段 6（SelectRange 语义化）：候选槽位选区（绝对索引半开区间 [anchor, focus)；
    ///   I20 CandidateNavigating——纯交互态，不撤销意图/修订（冻结表 same|same|+1）；
    ///   None = 无选中（默认/撤销后）
    candidate_selection: Option<(usize, usize)>,
    /// AdmissionApply overlay for Slot 1..N. Never StableSlot / `candidates[0]`.
    refinement_overlay: Vec<CandidateEntry>,
    /// AdmissionApply speculative suggestion. Separate from StableSlot.
    speculative_slot: Option<CandidateEntry>,
}

/// `CandidateState` 的初始化载体：字段公开只用于构造，不能借此修改已存在的状态。
#[derive(Debug, Clone)]
pub struct CandidateStateInit {
    pub candidates: Arc<[CandidateEntry]>,
    pub char_candidates: Arc<[CandidateEntry]>,
    pub current_page: usize,
    pub page_size: usize,
    pub candidate_generation: u64,
    pub candidate_set_revision: u64,
    pub candidate_selection: Option<(usize, usize)>,
    pub refinement_overlay: Vec<CandidateEntry>,
    pub speculative_slot: Option<CandidateEntry>,
}

impl Default for CandidateStateInit {
    fn default() -> Self {
        let state = CandidateState::default();
        Self {
            candidates: state.candidates,
            char_candidates: state.char_candidates,
            current_page: state.current_page,
            page_size: state.page_size,
            candidate_generation: state.candidate_generation,
            candidate_set_revision: state.candidate_set_revision,
            candidate_selection: state.candidate_selection,
            refinement_overlay: state.refinement_overlay,
            speculative_slot: state.speculative_slot,
        }
    }
}

impl From<CandidateState> for CandidateStateInit {
    fn from(state: CandidateState) -> Self {
        Self {
            candidates: state.candidates,
            char_candidates: state.char_candidates,
            current_page: state.current_page,
            page_size: state.page_size,
            candidate_generation: state.candidate_generation,
            candidate_set_revision: state.candidate_set_revision,
            candidate_selection: state.candidate_selection,
            refinement_overlay: state.refinement_overlay,
            speculative_slot: state.speculative_slot,
        }
    }
}

impl From<CandidateStateInit> for CandidateState {
    fn from(init: CandidateStateInit) -> Self {
        Self {
            candidates: init.candidates,
            char_candidates: init.char_candidates,
            current_page: init.current_page,
            page_size: init.page_size,
            candidate_generation: init.candidate_generation,
            candidate_set_revision: init.candidate_set_revision,
            candidate_selection: init.candidate_selection,
            refinement_overlay: init.refinement_overlay,
            speculative_slot: init.speculative_slot,
        }
    }
}

impl Default for CandidateState {
    fn default() -> Self {
        Self {
            candidates: Arc::new([]),
            char_candidates: Arc::new([]),
            current_page: 0,
            page_size: DEFAULT_PAGE_SIZE,
            candidate_generation: 0,
            candidate_set_revision: 0,
            candidate_selection: None,
            refinement_overlay: Vec::new(),
            speculative_slot: None,
        }
    }
}

impl CandidateState {
    /// 下一个候选代次（不写入；供 builder 使用）。
    pub fn next_generation(&self) -> u64 {
        self.candidate_generation.saturating_add(1)
    }

    /// 下一个候选集代次（不写入；供 builder 使用）。
    pub fn next_set_revision(&self) -> u64 {
        self.candidate_set_revision.saturating_add(1)
    }

    /// 恢复/派生候选代次（快照恢复、逐字投影）。
    pub fn set_generation(&mut self, generation: u64) {
        self.candidate_generation = generation;
    }

    /// 候选集刷新：代次单调递增。
    pub fn advance_generation(&mut self) -> u64 {
        self.candidate_generation = self.candidate_generation.saturating_add(1);
        self.candidate_generation
    }

    /// 候选集内容变化：set revision 单调递增。
    pub fn advance_set_revision(&mut self) -> u64 {
        self.candidate_set_revision = self.candidate_set_revision.saturating_add(1);
        self.candidate_set_revision
    }

    /// 清空候选列并回到首页；不清 generation / set revision。
    pub fn clear_candidates(&mut self) {
        self.candidates = Arc::new([]);
        self.char_candidates = Arc::new([]);
        self.current_page = 0;
        self.candidate_selection = None;
    }

    /// 清空异步 overlay；不动稳定候选。
    pub fn clear_overlay(&mut self) {
        self.refinement_overlay.clear();
        self.speculative_slot = None;
    }

    // ---- 只读 accessor ----

    pub fn candidates(&self) -> &Arc<[CandidateEntry]> {
        &self.candidates
    }

    pub fn char_candidates(&self) -> &Arc<[CandidateEntry]> {
        &self.char_candidates
    }

    pub fn current_page(&self) -> usize {
        self.current_page
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn candidate_generation(&self) -> u64 {
        self.candidate_generation
    }

    pub fn candidate_set_revision(&self) -> u64 {
        self.candidate_set_revision
    }

    pub fn candidate_selection(&self) -> Option<(usize, usize)> {
        self.candidate_selection
    }

    pub fn refinement_overlay(&self) -> &Vec<CandidateEntry> {
        &self.refinement_overlay
    }

    pub fn speculative_slot(&self) -> &Option<CandidateEntry> {
        &self.speculative_slot
    }

    // ---- 写入口：唯一允许的字段写 API ----

    pub fn set_candidates(&mut self, candidates: Arc<[CandidateEntry]>) {
        self.candidates = candidates;
    }

    pub fn set_char_candidates(&mut self, char_candidates: Arc<[CandidateEntry]>) {
        self.char_candidates = char_candidates;
    }

    pub fn set_current_page(&mut self, page: usize) {
        self.current_page = page;
    }

    pub fn set_page_size(&mut self, page_size: usize) {
        self.page_size = page_size;
    }

    pub fn set_candidate_generation(&mut self, generation: u64) {
        self.candidate_generation = generation;
    }

    pub fn set_candidate_set_revision(&mut self, revision: u64) {
        self.candidate_set_revision = revision;
    }

    pub fn set_candidate_selection(&mut self, selection: Option<(usize, usize)>) {
        self.candidate_selection = selection;
    }

    pub fn set_refinement_overlay(&mut self, overlay: Vec<CandidateEntry>) {
        self.refinement_overlay = overlay;
    }

    pub fn clear_refinement_overlay(&mut self) {
        self.refinement_overlay.clear();
    }

    pub fn set_speculative_slot(&mut self, slot: Option<CandidateEntry>) {
        self.speculative_slot = slot;
    }
}

/// How the composition window renders raw preedit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreeditLayout {
    /// Pinyin layout: insert `'` between syllables for display.
    #[default]
    Pinyin,
    /// Table layout: render the raw code verbatim.
    Raw,
}

/// Live CoreState writer used by Scheduler / FactTransition / BaseProjectionApply.
///
/// Architecture 3.3 names this CoreState (A1).
///
/// 状态所有权与字段分类：
/// - **权威交互事实**：`preedit`、`caret`、`selection`、`revision`、`segment_model`、
///   `mode`、`epoch`、`context`、`committed_clauses`、`learning_raw_anchor`、
///   `sentence`、`segment_*`；唯一由 Session Actor 串行写入。
/// - **候选子状态**：`candidate`（候选列、分页、generation / set revision、选区、
///   异步 overlay）；owner 是候选投影 / 准入路径，见 [`CandidateState`]。
/// - **派生投影**：[`display_preedit_str`]、[`display_caret_utf8_offset`]、
///   [`active_candidates`]。
/// - **增强覆盖层**：`candidate.refinement_overlay` / `candidate.speculative_slot`、
///   `enhancement_provenance`、`speculative_emphasized`。
/// - **瞬态标志**：`password_mode`、`shift_pressed_alone`。
///
/// Each `reduce()` returns a new `CompositionState`; inner collections share
/// storage to avoid hot-path heap churn.
#[derive(Debug, Clone)]
pub struct CompositionState {
    /// 预编辑文本（拼音/笔画等正在组合中的字符）
    pub preedit: Vector<char>,

    /// R2：候选相关状态（列表、分页、代次、选区、异步 overlay）。
    pub candidate: CandidateState,

    /// 上下文历史 —— 最近上屏的文本
    /// 限制最大 20 条
    pub context: Arc<[String]>,

    /// 当前状态版本号（单调递增）
    pub epoch: u64,

    /// InputMode: Native (Chinese composition) or Direct (IME on, Latin).
    /// Not composition phase. Password/Secret does not write this field.
    pub mode: InputMode,

    /// Paint-only layout for the composition window; CoreState stays raw.
    pub preedit_layout: PreeditLayout,

    /// Legacy Shift-click flag. Live detection is Scheduler-ephemeral
    /// (`shift_click_armed`); this field is not a CoreState substate and
    /// FactTransition MUST NOT write it on `PASSED_THROUGH` Shift keys.
    pub shift_pressed_alone: bool,

    /// Password-field overlay of IME suppression (Amendment 0005).
    /// Unclaimed keys, no toggle, no candidates. MUST NOT assign `mode`.
    pub password_mode: bool,

    /// ★ 逐字选择：已累计选中的字符
    pub accumulated_chars: Vec<String>,
    /// ★ 逐字选择：剩余待选音节（左起队列，[0] 为当前音节）
    pub remaining_syllables: Vec<String>,
    /// ★ P2 §4.5：Caret（三坐标空间，非裸 usize；直接影响 Segmentation/Correction/Lattice/CommitRange）
    pub caret: CaretPosition,
    /// ★ P2 §4.5：文本选区（anchor ≤ focus；空选区 = 光标）
    pub selection: TextSelection,
    /// ★ P2 §4.5：CompositionRevision（Clause Commit++，旧异步结果失效，§4.3-11）
    pub revision: u64,
    /// ★ P2 §4.5：分段结构（Mutable/Frozen/Committed span 约束集）
    pub segment_model: SegmentModel,
    /// NG-8：最近一次 Enhancement 的 provenance（供投影角标）。
    pub enhancement_provenance: CandidateProvenance,
    /// Phase C：G7∨G9 允许 Speculative **视觉强调**（非 Stable 写入）。
    pub speculative_emphasized: bool,

    /// Spec §2A.2.1: Host-committed clause texts in the open Learning TX (ordered).
    /// Not preview selection. Cleared on Finalize / Revoke / Idle.
    pub committed_clauses: Vec<String>,
    /// RawText anchor for the open Learning TX (set on first clause / composition).
    pub learning_raw_anchor: String,

    /// 组合区整句。空表示这次输入还没有盖住全部音节的汉字转换。
    pub sentence: String,
    /// 用户用 Shift+方向键改过当前转换段。
    pub segment_adjusted: bool,
    /// 当前转换段在 raw preedit 上的字节终点。0 表示段就是整段拼音。
    pub segment_end: usize,
    /// 当前段在组合区里的汉字。长句默认段也会写下路径上的第一个词。
    pub segment_surface: String,
}

// 读兼容：`Deref` 只提供只读访问。`CandidateState` 字段已私有，写只能通过
// 本模块的 setter / clear / advance 方法；DerefMut 已移除。
impl std::ops::Deref for CompositionState {
    type Target = CandidateState;

    fn deref(&self) -> &Self::Target {
        &self.candidate
    }
}

/// 候选词条目
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateEntry {
    /// 候选词显示文本
    pub text: String,
    /// 来源标识（用于 Token 生成）
    pub source_id: u8,
    /// 候选来源（UserDict / Viterbi / History / ...）；与 source_id 正交。
    pub source: crate::foundation::candidate::CandidateSource,
    /// 本地/端侧神经/云端神经 provenance。
    pub provenance: crate::foundation::candidate::CandidateProvenance,
    /// 在来源内部的索引
    pub index: usize,
    /// Lattice `consumed_syllable_count`. 0 = unknown; span checks fall back
    /// to CJK character length.
    pub consumed_syllable_count: usize,
    /// 1 = dictionary whole word; >1 = Viterbi concatenation; 0 = unknown.
    pub word_count: usize,
    /// Bytes of raw preedit covered. 0 = unknown.
    pub consumed_end: usize,
    /// Path has a multi-han lexicon word.
    pub has_multi_char_word: bool,
    /// Stage C ConfidentSingles (Seen→τ or backoff Top-N).
    pub singles_confident: bool,
    /// 展示读音。单错：`随(suí)时`；多错/对不齐：`随时(suí shí)`；
    /// 精确整词是紧凑带调拼音。空串表示没有。
    /// 提交用 `text`，读音只在重画候选窗时交回面板。
    pub reading: String,
    /// 与解码 `Candidate.match_quality` 同语义；缺省 Exact。
    /// Bridge 靠它区分内嵌读音候选与精确整词。
    pub match_quality: crate::foundation::candidate::MatchQuality,
    /// 这条路径在键入串上的音节结束字节。空表示没有。
    pub syllable_ends: Vec<usize>,
    /// 内部码表层级：None = exact 行，Some(1) = prefix 行。
    pub table_tier: Option<u8>,
    /// 本地候选是同步分；增强覆盖是神经分。缺省 0。
    pub weight: f32,
}

impl CandidateEntry {
    pub fn new(text: impl Into<String>, source_id: u8, index: usize) -> Self {
        Self {
            text: text.into(),
            source_id,
            source: crate::foundation::candidate::CandidateSource::Viterbi,
            provenance: crate::foundation::candidate::CandidateProvenance::Lexical,
            index,
            consumed_syllable_count: 0,
            word_count: 0,
            consumed_end: 0,
            has_multi_char_word: false,
            singles_confident: false,
            reading: String::new(),
            match_quality: crate::foundation::candidate::MatchQuality::Exact,
            syllable_ends: Vec::new(),
            table_tier: None,
            weight: 0.0,
        }
    }

    /// `Candidate` → `CandidateEntry` 的完整映射（Base / 大小写混排 / 追加路径）。
    ///
    /// `source_id` 由 `CandidateSource` 推导；`index` 是候选在当前列表中的位置。
    /// 路径特有的覆盖（如逐字路径的 `source_id=0`）由调用方显式设置。
    pub fn from_candidate(
        candidate: &crate::foundation::candidate::Candidate,
        index: usize,
    ) -> Self {
        Self {
            text: candidate.text.clone(),
            source_id: crate::foundation::candidate::source_id_from(candidate.source),
            source: candidate.source,
            provenance: candidate.provenance,
            index,
            consumed_syllable_count: candidate.consumed_syllable_count,
            word_count: candidate.word_count,
            consumed_end: candidate.consumed_end,
            has_multi_char_word: candidate.has_multi_char_word,
            singles_confident: candidate.singles_confident,
            reading: candidate.reading.clone().unwrap_or_default(),
            match_quality: candidate.match_quality,
            syllable_ends: candidate.syllable_ends.clone(),
            table_tier: candidate.table_tier,
            weight: candidate.weight,
        }
    }

    /// 逐字候选的最小映射：只保留单字选择/展示需要的字段。
    ///
    /// 与 [`Self::from_candidate`] 的差异是刻意的：逐字候选不带 weight/source/
    /// provenance/singles/syllable_ends，`source_id` 固定 0（与既有
    /// `handle_enter_per_char` / `PerCharFirstSlot` 行为一致）。
    pub fn from_char_candidate(
        candidate: &crate::foundation::candidate::Candidate,
        index: usize,
    ) -> Self {
        Self {
            text: candidate.text.clone(),
            source_id: 0,
            source: crate::foundation::candidate::CandidateSource::Viterbi,
            provenance: crate::foundation::candidate::CandidateProvenance::Lexical,
            index,
            consumed_syllable_count: candidate.consumed_syllable_count,
            word_count: candidate.word_count,
            consumed_end: candidate.consumed_end,
            has_multi_char_word: false,
            singles_confident: false,
            reading: candidate.reading.clone().unwrap_or_default(),
            match_quality: candidate.match_quality,
            syllable_ends: Vec::new(),
            table_tier: None,
            weight: 0.0,
        }
    }

    pub fn with_weight(mut self, weight: f32) -> Self {
        self.weight = weight;
        self
    }

    pub fn with_origin(
        mut self,
        source: crate::foundation::candidate::CandidateSource,
        provenance: crate::foundation::candidate::CandidateProvenance,
    ) -> Self {
        self.source = source;
        self.provenance = provenance;
        self
    }

    pub fn with_consumed(mut self, consumed_syllable_count: usize) -> Self {
        self.consumed_syllable_count = consumed_syllable_count;
        self
    }

    pub fn with_word_count(mut self, word_count: usize) -> Self {
        self.word_count = word_count;
        self
    }

    pub fn with_consumed_end(mut self, consumed_end: usize) -> Self {
        self.consumed_end = consumed_end;
        self
    }

    pub fn with_multi_char_word(mut self, has_multi_char_word: bool) -> Self {
        self.has_multi_char_word = has_multi_char_word;
        self
    }

    pub fn with_singles_confident(mut self, singles_confident: bool) -> Self {
        self.singles_confident = singles_confident;
        self
    }

    pub fn with_reading(mut self, reading: impl Into<String>) -> Self {
        self.reading = reading.into();
        self
    }

    pub fn with_match_quality(
        mut self,
        match_quality: crate::foundation::candidate::MatchQuality,
    ) -> Self {
        self.match_quality = match_quality;
        self
    }

    pub fn with_syllable_ends(mut self, syllable_ends: Vec<usize>) -> Self {
        self.syllable_ends = syllable_ends;
        self
    }
}

/// Derived composition phase. Defined only when IME is Engaged and Native.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositionPhase {
    Precomposition,
    Composition,
    Conversion,
    PerCharSelecting,
}

impl Default for CompositionState {
    fn default() -> Self {
        Self {
            preedit: Vector::new(),
            candidate: CandidateState::default(),
            context: Arc::new([]),
            epoch: 0,
            mode: InputMode::Native,
            preedit_layout: PreeditLayout::Pinyin,
            shift_pressed_alone: false,
            password_mode: false,
            accumulated_chars: Vec::new(),
            remaining_syllables: Vec::new(),
            caret: CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 0),
            selection: TextSelection::new(0, 0),
            revision: 0,
            segment_model: SegmentModel::new(),
            enhancement_provenance: CandidateProvenance::Lexical,
            speculative_emphasized: false,
            committed_clauses: Vec::new(),
            learning_raw_anchor: String::new(),
            sentence: String::new(),
            segment_adjusted: false,
            segment_end: 0,
            segment_surface: String::new(),
        }
    }
}

impl CompositionState {
    /// 创建初始状态
    pub fn new() -> Self {
        Self::default()
    }

    /// 投影为权威的不可变 CoreState（五子态规范模型）。
    ///
    /// 默认 scheme 为 FullPinyin，intent 为 0。
    pub fn to_core_state(&self) -> CoreState {
        self.to_core_state_with(InputScheme::FullPinyin, IntentToken(0))
    }

    /// 投影为携带指定输入方案与输入意图的权威 CoreState。
    pub fn to_core_state_with(&self, scheme: InputScheme, intent: IntentToken) -> CoreState {
        CoreState {
            input: InputState::new(self.mode, scheme),
            document: DocumentContext {
                committed_history: self.context.iter().cloned().collect(),
                session_context: self.committed_clauses.clone(),
            },
            composition: CompositionSubstate {
                raw_input: self.preedit.iter().copied().collect(),
                caret: self.caret,
                selection: self.selection,
                revision: CompositionRevision(self.revision),
                composition_config_epoch: CompositionConfigEpoch(0),
                segment_model: self.segment_model.clone(),
                rendered_preedit: self.display_preedit_str(),
            },
            candidate: CoreCandidateState {
                candidate_generation: self.candidate.candidate_generation,
                selected_index: self.candidate.candidate_selection.map(|(s, _)| s),
            },
            selection: SelectionState {
                semantic_selection: if self.selection.is_caret() {
                    None
                } else {
                    Some(self.selection)
                },
            },
            core_epoch: CoreEpoch(self.epoch),
            intent,
        }
    }

    /// 从权威 CoreState 构造活跃 CompositionState（单测、快照恢复与确定性回放用）。
    pub fn from_core_state(core: &CoreState) -> Self {
        let mut state = Self::default();
        state.preedit = im::Vector::from_iter(core.composition.raw_input.iter().copied());
        state.caret = core.composition.caret;
        state.selection = core.composition.selection;
        state.revision = core.composition.revision.as_u64();
        state.segment_model = core.composition.segment_model.clone();
        state.epoch = core.core_epoch.as_u64();
        state.mode = core.input.mode;
        state
            .candidate
            .set_candidate_generation(core.candidate.candidate_generation);
        state
            .candidate
            .set_candidate_selection(core.candidate.selected_index.map(|i| (i, i + 1)));
        state.context = Arc::from(core.document.committed_history.as_slice());
        state.committed_clauses = core.document.session_context.clone();
        state
    }

    pub fn is_native(&self) -> bool {
        self.mode.is_native()
    }

    pub fn is_direct(&self) -> bool {
        self.mode.is_direct()
    }

    /// 含大写的字母/数字预编辑（词级拉丁或大小写混排）。
    ///
    /// 拼音组合不再保证全小写：`niHao`、`fenxiAI` 也命中这里。解码层用
    /// `project_case_mixed` 的小写视图，候选层保留 raw 大小写；本谓词只用于
    /// 数字续写判定等历史路径，不再代表“这是英文词而非拼音”。
    pub fn is_latin_word(&self) -> bool {
        !self.preedit.is_empty()
            && !self.is_per_char_selecting()
            && self.preedit.iter().any(|c| c.is_ascii_uppercase())
            && self.preedit.iter().all(|c| c.is_ascii_alphanumeric())
    }

    /// 有预编辑文本、已确认前缀或非空候选列表——可交互的 composition 内容。
    pub fn has_composition_content(&self) -> bool {
        !self.preedit.is_empty()
            || !self.accumulated_chars.is_empty()
            || !self.candidates.is_empty()
            || !self.char_candidates.is_empty()
    }

    /// 有活跃候选（逐字选择用 `char_candidates`，短语组合用 `candidates`）。
    pub fn has_active_candidates(&self) -> bool {
        !self.active_candidates().is_empty()
    }

    /// Password-field overlay of IME suppression. Scheduler also treats Secret.
    pub fn is_ime_suppressed(&self) -> bool {
        self.password_mode
    }

    pub fn is_per_char_selecting(&self) -> bool {
        self.is_native()
            && !self.is_ime_suppressed()
            && (!self.remaining_syllables.is_empty() || !self.char_candidates.is_empty())
    }

    /// 当前 UI 翻页/选中所针对的候选列。
    /// PerCharSelecting（含 PerCharFirstSlot 投影）把单字放在 `char_candidates`，
    /// `candidates` 为空；短语组合相位则相反。
    pub fn active_candidates(&self) -> &[CandidateEntry] {
        if self.is_per_char_selecting() {
            &self.char_candidates
        } else {
            &self.candidates
        }
    }

    /// Spec §2A.2.1 Logical User Composition Output (clauses + frozen/accumulated only).
    pub fn assembled_draft(&self) -> String {
        let mut s = String::new();
        for c in &self.committed_clauses {
            s.push_str(c);
        }
        for c in &self.accumulated_chars {
            s.push_str(c);
        }
        s
    }

    /// 组合区：已经局部上屏的字，加上还没确认的拼音。
    /// 整句转换不画进这里。
    pub fn display_preedit_str(&self) -> String {
        self.paint_preedit().text
    }

    /// 用户选择冻结前缀在 raw preedit 上的 UTF-8 字节终点（无冻结 → 0）。
    pub fn frozen_prefix_byte_end(&self) -> usize {
        self.segment_model
            .constraints
            .iter()
            .filter(|c| {
                c.mode == crate::protocol::segment::SpanMode::Frozen
                    && c.source == crate::protocol::segment::SpanSource::UserSelection
            })
            .map(|c| c.span.end)
            .max()
            .unwrap_or(0)
    }

    /// 逻辑光标 → **display_preedit_str** 上的 UTF-8 字节偏移（ABI `auri_preedit_t.cursor`）。
    ///
    /// `caret.offset` 是 raw `preedit` 的 Unicode 标量下标；帧文本可能是
    /// `accumulated_chars + residual`，二者错位时若原样下发会导致适配层
    /// `byte_to_char_offset` 切在汉字码点中间并中断整帧绘制（候选窗停在旧页）。
    pub fn display_caret_utf8_offset(&self) -> usize {
        let display = self.display_preedit_str();
        if display.is_empty() {
            return 0;
        }
        let raw_full = self.preedit_str();
        let caret_chars = self.caret.offset.min(self.preedit.len());
        let han = self.confirmed_han();
        let byte = if han.is_empty() {
            let layout = self.layout_open(&raw_full);
            layout
                .caret_at
                .get(caret_chars)
                .copied()
                .unwrap_or(display.len())
        } else if !self.sentence.is_empty() && caret_chars >= self.preedit.len() {
            display.len()
        } else {
            let frozen_end = self.frozen_prefix_byte_end();
            let caret_raw_bytes = self
                .preedit
                .iter()
                .take(caret_chars)
                .collect::<String>()
                .len();
            if caret_raw_bytes <= frozen_end {
                han.len()
            } else {
                let residual = if frozen_end < raw_full.len() {
                    &raw_full[frozen_end..]
                } else {
                    ""
                };
                let into_bytes = caret_raw_bytes - frozen_end;
                let into_chars = residual[..into_bytes.min(residual.len())].chars().count();
                let layout = self.layout_open(residual);
                let mapped = layout.caret_at.get(into_chars).copied().unwrap_or(0);
                let max_residual = display.len().saturating_sub(han.len());
                han.len() + mapped.min(max_residual)
            }
        };
        // 拼音字节落进汉字时要补到该字末尾，否则宿主会从码点中间切开并停住绘制。
        snap_forward_char_boundary(&display, byte)
    }

    /// 组合区下划线，字节区间相对 [`Self::display_preedit_str`]。
    ///
    /// `2` 虚线是还没上屏的拼音。已经局部上屏的字不划线。
    /// 数值与 `auri_span_style_t` 一致。
    pub fn display_preedit_spans(&self) -> Vec<(usize, usize, i32)> {
        const SOLID: i32 = 1;
        const DOTTED: i32 = 2;
        /// 当前候选没有盖住的拼音。数值不与实线/虚线冲突，面板据此改用次级色。
        const DIM: i32 = 4;
        let paint = self.paint_preedit();
        if paint.text.is_empty() {
            return Vec::new();
        }
        let mut spans = Vec::new();
        push_preedit_span(
            &mut spans,
            &paint.text,
            paint.solid_start,
            paint.solid_end,
            SOLID,
        );
        if paint.dotted_start < paint.text.len() {
            push_preedit_span(
                &mut spans,
                &paint.text,
                paint.dotted_start,
                paint.text.len(),
                DOTTED,
            );
        }
        if paint.uncovered < paint.text.len() {
            push_preedit_span(
                &mut spans,
                &paint.text,
                paint.uncovered,
                paint.text.len(),
                DIM,
            );
        }
        spans
    }

    /// 焦点在第 1 条、段没有被改过、并且已经有整句转换时，空格上屏组合区整句。
    /// 前面已经确认的字算在这句里面。
    pub fn commits_composition_sentence(&self) -> bool {
        let focus = self
            .focused_candidate_index()
            .unwrap_or(self.current_page.saturating_mul(self.page_size.max(1)));
        !self.segment_adjusted && focus == 0 && !self.sentence.is_empty()
    }

    /// 焦点不在第 1 条、且这条候选正好盖住当前段时，用它替换段内汉字。
    fn focused_segment_text(&self, segment_bytes: usize) -> Option<&str> {
        let idx = self.focused_candidate_index()?;
        if idx == 0 {
            return None;
        }
        let entry = self.active_candidates().get(idx)?;
        if entry.consumed_end == 0
            || entry.text.is_empty()
            || entry.text.chars().any(|c| c.is_ascii_alphabetic())
        {
            return None;
        }
        let covered = entry.consumed_end;
        let frozen = self.frozen_prefix_byte_end();
        if frozen + covered != segment_bytes && covered != segment_bytes {
            return None;
        }
        Some(entry.text.as_str())
    }

    /// 画在拼音前面的已确认汉字。
    ///
    /// 行内冻结走 `accumulated_chars`。分段上屏之后这段已经进了文档，
    /// `accumulated_chars` 清空，组合区仍把子句留在未覆盖拼音前面
    /// （配合宿主按 `AURI_CAUSE_IM` 重选，见 `commit-presentation`）。
    fn confirmed_han(&self) -> String {
        if !self.accumulated_chars.is_empty() {
            return self.accumulated_chars.join("");
        }
        if self.preedit.is_empty() {
            return String::new();
        }
        self.committed_clauses.join("")
    }

    fn paint_preedit(&self) -> PreeditPaint {
        let open = self.paint_open_preedit();
        let han = self.confirmed_han();
        if han.is_empty() {
            return open;
        }
        let solid = open.solid_end > open.solid_start;
        let dotted = open.dotted_start < open.text.len();
        let text = format!("{han}{}", open.text);
        // 已经上屏的字留在前面。后面的拼音按这一次焦点候选重新算盖住范围，
        // 盖住的部分铺组合底，没盖住的尾部才变淡。
        let uncovered = if open.uncovered < open.text.len() {
            han.len() + open.uncovered
        } else {
            text.len()
        };
        PreeditPaint {
            solid_start: if solid {
                han.len() + open.solid_start
            } else {
                0
            },
            solid_end: if solid { han.len() + open.solid_end } else { 0 },
            dotted_start: if dotted {
                han.len() + open.dotted_start
            } else {
                text.len()
            },
            uncovered,
            text,
        }
    }

    /// 首条候选的读音。音节切分与它对齐；空读音则按贪心最长。
    pub(crate) fn preferred_reading(&self) -> Option<&str> {
        let reading = self.active_candidates().first()?.reading.as_str();
        if reading.is_empty() {
            None
        } else {
            Some(reading)
        }
    }

    fn open_preedit_raw(&self) -> String {
        let raw_full = self.preedit_str();
        let origin = self.frozen_prefix_byte_end();
        if origin > 0 && origin < raw_full.len() {
            raw_full[origin..].to_string()
        } else if origin >= raw_full.len() && !self.accumulated_chars.is_empty() {
            String::new()
        } else {
            raw_full
        }
    }

    fn layout_open(&self, raw: &str) -> OpenLayout {
        if self.preedit_layout == PreeditLayout::Raw {
            let mut caret_at = Vec::with_capacity(raw.chars().count() + 1);
            caret_at.push(0);
            let mut disp = 0usize;
            for ch in raw.chars() {
                disp += ch.len_utf8();
                caret_at.push(disp);
            }
            return OpenLayout {
                text: raw.to_string(),
                caret_at,
                uncovered: 0,
            };
        }
        if self.open_preedit_raw() == raw {
            if let Some(layout) = self.layout_from_focused_cuts(raw) {
                return layout;
            }
        }
        if let Some(cut) = self.focused_uncovered_cut(raw) {
            // 盖住段跟焦点候选切分；残余未确认，保持原串、不再贪心插 `'`。
            // 例：输 盖住 shu → `shu'rufahouxuan`（浅底只在 shu）。
            let head = crate::foundation::syllables::layout_pinyin(&raw[..cut]);
            let tail = raw_residual_layout(&raw[cut..]);
            return join_focused_layout(head, tail);
        }
        let (text, caret_at) =
            crate::foundation::syllables::layout_pinyin_aligned(raw, self.focused_reading());
        let uncovered = text.len();
        OpenLayout {
            text,
            caret_at,
            uncovered,
        }
    }

    /// 焦点候选自己的读音。空读音交给贪心切分，不再借第 1 条的隔音。
    pub(crate) fn focused_reading(&self) -> Option<&str> {
        let idx = self.focused_candidate_index()?;
        let reading = self.active_candidates().get(idx)?.reading.as_str();
        if reading.is_empty() {
            None
        } else {
            Some(reading)
        }
    }

    /// 焦点候选自己的音节结束字节。仅当码元读音自身能对齐当前键入串时才让位给读音对齐；
    /// 模糊/内嵌标注读音或用户已键入 `'` 时仍使用候选记录的路径切点。
    fn focused_syllable_ends<'a>(&'a self, raw: &str) -> Option<&'a [usize]> {
        if self.is_per_char_selecting()
            || !raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'')
        {
            return None;
        }
        if self
            .focused_reading()
            .and_then(|reading| crate::foundation::syllables::aligned_pieces(raw, reading))
            .is_some()
        {
            return None;
        }
        let idx = self.focused_candidate_index()?;
        let entry = self.active_candidates().get(idx)?;
        if entry.consumed_end > raw.len() {
            return None;
        }
        let ends = entry.syllable_ends.as_slice();
        if !syllable_ends_fit(raw, ends) {
            return None;
        }
        Some(ends)
    }

    fn layout_from_focused_cuts(&self, raw: &str) -> Option<OpenLayout> {
        let ends = self.focused_syllable_ends(raw)?;
        layout_from_ends(raw, ends)
    }

    /// 光标按音节跳时用的字符边界。没有路径切分时返回 `None`。
    pub(crate) fn focused_cut_char_bounds(&self) -> Option<Vec<usize>> {
        if self.frozen_prefix_byte_end() > 0 {
            return None;
        }
        let raw = self.preedit_str();
        let ends = self.focused_syllable_ends(&raw)?;
        let total = raw.chars().count();
        let mut bounds = vec![0usize];
        let mut chars = 0usize;
        let mut byte = 0usize;
        for &end in ends {
            chars += raw[byte..end].chars().count();
            if chars < total {
                bounds.push(chars);
            }
            byte = end;
        }
        if byte < raw.len() {
            let trie = crate::foundation::syllables::shared_syllable_trie();
            for syl in crate::foundation::syllables::split_syllables(trie, &raw[byte..]) {
                chars += syl.chars().count();
                if chars < total {
                    bounds.push(chars);
                }
            }
        }
        if bounds.last().copied() != Some(total) {
            bounds.push(total);
        }
        bounds.dedup();
        (bounds.len() >= 2).then_some(bounds)
    }

    /// 焦点候选盖不住的起点（相对这次排版的 raw）。盖满或未知跨度不切开。
    ///
    /// 逐字 / `PerCharFirstSlot` 也必须切开：候选窗只剩首音节单字时，
    /// 组合区仍要跟短语窗里点选短词一样——只给盖住的音节铺底，残余 DIM。
    pub(crate) fn focused_uncovered_cut(&self, raw: &str) -> Option<usize> {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_lowercase()) {
            return None;
        }
        let idx = self.focused_candidate_index()?;
        let end = self.active_candidates().get(idx)?.consumed_end;
        if end == 0 || end >= raw.len() || !raw.is_char_boundary(end) {
            return None;
        }
        Some(end)
    }

    fn paint_open_preedit(&self) -> PreeditPaint {
        let raw = self.open_preedit_raw();
        let layout = self.layout_open(&raw);
        PreeditPaint {
            text: layout.text,
            solid_start: 0,
            solid_end: 0,
            dotted_start: 0,
            uncovered: layout.uncovered,
        }
    }

    /// 标点上屏用的汉字。组合区仍是拼音；这里只决定提交哪一句。
    pub fn han_commit_text(&self) -> Option<String> {
        if self.sentence.is_empty() || self.segment_adjusted {
            return None;
        }
        let raw_full = self.preedit_str();
        let origin = self.frozen_prefix_byte_end();
        let segment_inside = self.segment_end > origin && self.segment_end < raw_full.len();
        let body = if segment_inside
            && !self.segment_surface.is_empty()
            && self.sentence.starts_with(&self.segment_surface)
            && self.segment_surface.len() < self.sentence.len()
        {
            let head = self
                .focused_segment_text(self.segment_end)
                .unwrap_or(self.segment_surface.as_str());
            format!("{head}{}", &self.sentence[self.segment_surface.len()..])
        } else {
            let segment_bytes = if origin > 0 {
                raw_full.len()
            } else {
                raw_full.len().saturating_sub(origin)
            };
            self.focused_segment_text(segment_bytes)
                .unwrap_or(self.sentence.as_str())
                .to_string()
        };
        let han = self.accumulated_chars.join("");
        if han.is_empty() || body.starts_with(&han) {
            Some(body)
        } else {
            Some(format!("{han}{body}"))
        }
    }

    /// `None` when Direct or IME-suppressed (phase is undefined there).
    pub fn composition_phase(&self) -> Option<CompositionPhase> {
        if self.is_ime_suppressed() || self.is_direct() {
            return None;
        }
        if self.is_per_char_selecting() {
            return Some(CompositionPhase::PerCharSelecting);
        }
        if self.preedit.is_empty() {
            return Some(CompositionPhase::Precomposition);
        }
        if self.candidate_selection.is_some() {
            return Some(CompositionPhase::Conversion);
        }
        Some(CompositionPhase::Composition)
    }

    pub fn is_precomposition(&self) -> bool {
        matches!(
            self.composition_phase(),
            Some(CompositionPhase::Precomposition)
        )
    }

    /// Native with non-empty preedit, not per-char (Composition or Conversion).
    pub fn is_composing(&self) -> bool {
        matches!(
            self.composition_phase(),
            Some(CompositionPhase::Composition) | Some(CompositionPhase::Conversion)
        )
    }

    /// 获取当前 preedit 字符串
    pub fn preedit_str(&self) -> String {
        self.preedit.iter().collect()
    }

    /// 获取上下文最大长度限制
    pub const MAX_CONTEXT_LEN: usize = 20;

    /// Append a committed surface to the left-context window (≤ [`Self::MAX_CONTEXT_LEN`]).
    ///
    /// Table selection suffixes (`;` / `'` / `6`–`0`) stay on the host commit
    /// string and must not be passed here — only the candidate surface.
    pub fn with_pushed_context(mut self, surface: impl Into<String>) -> Self {
        let mut context = self.context.to_vec();
        context.push(surface.into());
        if context.len() > Self::MAX_CONTEXT_LEN {
            context.remove(0);
        }
        self.context = Arc::from(context);
        self
    }

    /// 带 epoch 递增的新状态构建器
    pub fn with_epoch(mut self, epoch: u64) -> Self {
        self.epoch = epoch;
        self
    }

    /// P3-D：候选代次（CommitAnchor 捕获维度；每次候选集刷新调用方 ++）
    pub fn with_candidate_generation(&self, generation: u64) -> Self {
        let mut s = self.clone();
        s.candidate.set_candidate_generation(generation);
        s
    }

    /// P3-D G10：候选集代次（ApplicabilitySnapshot 维度；异步结果准入）
    pub fn with_candidate_set_revision(&self, revision: u64) -> Self {
        let mut s = self.clone();
        s.candidate.set_candidate_set_revision(revision);
        s
    }

    /// ★ 阶段 6：设置候选槽位选区（绝对索引半开区间 [anchor, focus)）
    pub fn with_candidate_selection(&self, range: Option<(usize, usize)>) -> Self {
        let mut s = self.clone();
        s.candidate.set_candidate_selection(range);
        s
    }

    /// 当前焦点候选的绝对索引（无选区 → 当前页首；无候选 → None）。
    pub fn focused_candidate_index(&self) -> Option<usize> {
        let total = self.active_candidates().len();
        if total == 0 {
            return None;
        }
        let idx = match self.candidate_selection {
            Some((a, _)) => a.min(total - 1),
            None => {
                let start = self.current_page * self.page_size.max(1);
                start.min(total - 1)
            }
        };
        Some(idx)
    }

    /// 焦点在当前页内的相对下标（ABI `highlighted`；宿主再叠 `page * page_size`）。
    pub fn focused_page_local_index(&self) -> Option<usize> {
        let global = self.focused_candidate_index()?;
        let page_size = self.page_size.max(1);
        let page_start = self.current_page * page_size;
        Some(
            global
                .saturating_sub(page_start)
                .min(page_size.saturating_sub(1)),
        )
    }

    /// ←/→ 移动候选焦点；越页时同步翻页，边界饱和。
    pub fn with_focus_delta(&self, delta: isize) -> Self {
        let total = self.active_candidates().len();
        if total == 0 {
            return self.clone();
        }
        let cur = self.focused_candidate_index().unwrap_or(0);
        let next = if delta >= 0 {
            (cur + delta as usize).min(total - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        let page_size = self.page_size.max(1);
        let new_page = next / page_size;
        let mut next_state = self.clone();
        next_state.candidate.set_current_page(new_page);
        next_state
            .candidate
            .set_candidate_selection(Some((next, next + 1)));
        next_state
    }

    /// Drop async overlay. BaseProjectionApply uses this when writing a new revision base.
    pub fn cleared_overlay(&self) -> Self {
        let mut s = self.clone();
        s.candidate.clear_refinement_overlay();
        s.candidate.set_speculative_slot(None);
        s.enhancement_provenance = CandidateProvenance::Lexical;
        s.speculative_emphasized = false;
        s
    }

    /// 附加候选列表（同步 Fast Path 结果；供 reducer 在下一次提交/选择时取用）
    ///
    /// 候选条目 `(index, source_id)` 必须与展示层 OpaqueToken 对齐
    /// （见 `foundation::candidate::source_id_from` / `fast_freeze`），否则 reducer
    /// 的 Select token 查找会失败并回退到 preedit。
    ///
    /// 注意：若新候选数量或内容发生变化（如 AI 异步重排同数不同词），
    /// 自动重置分页到第 0 页，避免用户看到新候选列表的非首页。
    pub fn with_candidates(&self, candidates: Vec<CandidateEntry>) -> Self {
        let content_changed = candidates.len() != self.candidates.len()
            || candidates
                .iter()
                .zip(self.candidates.iter())
                .any(|(a, b)| a.text != b.text);
        let new_page = if content_changed {
            0 // 候选集内容发生变化 → 重置到首页
        } else {
            self.current_page
        };
        let mut next = self.clone();
        next.candidate.set_candidates(Arc::from(candidates));
        next.candidate.set_current_page(new_page);
        // 候选内容变了 → 焦点回到页首，避免旧绝对下标指到错误词。
        if content_changed {
            next.candidate.set_candidate_selection(None);
        }
        next
    }

    /// 翻页（上一页/下一页）。边界饱和，不越界。翻页后选中当前页第一项。
    pub fn with_page(&self, delta: isize) -> Self {
        let total_pages = self.total_pages();
        let new_page = if delta > 0 {
            (self.current_page + delta as usize).min(total_pages.saturating_sub(1))
        } else {
            self.current_page.saturating_sub((-delta) as usize)
        };
        let page_start = new_page * self.page_size;
        let selection = if page_start < self.active_candidates().len() {
            Some((page_start, page_start + 1))
        } else {
            None
        };
        let mut next = self.clone();
        next.candidate.set_current_page(new_page);
        next.candidate.set_candidate_selection(selection);
        next
    }

    /// 计算总页数（ceil division）
    pub fn total_pages(&self) -> usize {
        let total = self.active_candidates().len();
        if total == 0 || self.page_size == 0 {
            return 0;
        }
        (total + self.page_size - 1) / self.page_size
    }

    /// 获取当前页偏移范围内的候选词
    pub fn page_candidates(&self) -> &[CandidateEntry] {
        slice_page(self.active_candidates(), self.current_page, self.page_size)
    }

    /// 当前页内的相对索引 → 全量候选绝对索引（越界 None）。
    pub fn page_local_to_global(&self, local: usize) -> Option<usize> {
        if local >= self.page_candidates().len() {
            return None;
        }
        Some(self.current_page * self.page_size + local)
    }

    /// Activate/deactivate password-field IME suppression.
    /// Clears preedit/candidates. Does **not** write `InputMode` (Amendment 0005).
    pub fn with_password_mode(&self, active: bool) -> Self {
        // 旧实现以 Default 为底，只保留 page_size / epoch / mode；保持该语义。
        let mut next = Self::default();
        next.candidate.set_page_size(self.candidate.page_size);
        next.epoch = self.epoch + 1;
        next.mode = self.mode;
        next.password_mode = active;
        next
    }
}

impl From<&CompositionState> for CoreState {
    fn from(state: &CompositionState) -> Self {
        state.to_core_state()
    }
}

impl From<CompositionState> for CoreState {
    fn from(state: CompositionState) -> Self {
        state.to_core_state()
    }
}

fn snap_forward_char_boundary(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    if text.is_char_boundary(byte) {
        return byte;
    }
    let mut i = byte + 1;
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    i.min(text.len())
}

struct OpenLayout {
    text: String,
    caret_at: Vec<usize>,
    /// 未覆盖拼音的字节起点。等于 `text.len()` 表示整段都被当前候选盖住。
    uncovered: usize,
}

/// 盖住的一段和剩下的一段各自切分，中间补一个隔音符。
fn syllable_ends_fit(raw: &str, ends: &[usize]) -> bool {
    let mut prev = 0usize;
    for &end in ends {
        if end <= prev || end > raw.len() || !raw.is_char_boundary(end) {
            return false;
        }
        prev = end;
    }
    match ends.last() {
        Some(&last) if last < raw.len() || ends.len() >= 2 => true,
        _ => false,
    }
}

fn layout_from_ends(raw: &str, ends: &[usize]) -> Option<OpenLayout> {
    let mut parts = Vec::new();
    let mut prev = 0usize;
    for &end in ends {
        if end <= prev || end > raw.len() || !raw.is_char_boundary(end) {
            return None;
        }
        parts.push(crate::foundation::syllables::layout_pinyin(&raw[prev..end]));
        prev = end;
    }
    let uncovered_from = parts.len();
    if prev < raw.len() {
        // 与 focused_uncovered_cut 一致：未覆盖尾部不二次贪心切分。
        parts.push(raw_residual_layout(&raw[prev..]));
    }
    if parts.is_empty() {
        return None;
    }
    Some(chain_layouts(&parts, uncovered_from))
}

/// 未覆盖拼音的排版：原样保留字母，只提供等宽光标映射。
fn raw_residual_layout(raw: &str) -> (String, Vec<usize>) {
    let chars: Vec<char> = raw.chars().collect();
    let mut caret_at = vec![0usize; chars.len() + 1];
    let mut disp = 0usize;
    for (i, ch) in chars.iter().enumerate() {
        caret_at[i] = disp;
        disp += ch.len_utf8();
        caret_at[i + 1] = disp;
    }
    (raw.to_string(), caret_at)
}

fn chain_layouts(parts: &[(String, Vec<usize>)], uncovered_from: usize) -> OpenLayout {
    let mut text = String::new();
    let mut caret_at = Vec::new();
    let mut uncovered = None;
    for (i, (part, carets)) in parts.iter().enumerate() {
        if i > 0 {
            // remapped `syllable_ends` 常把用户 `'` 吞进上一段（`xi'an` →
            // `"xi'"` + `"an"`）；这里再插一个会变成 `xi''an`。
            if !text.ends_with('\'') {
                text.push('\'');
            }
        }
        if i == uncovered_from {
            uncovered = Some(text.len());
        }
        let base = text.len();
        if caret_at.is_empty() {
            caret_at.extend(carets.iter().map(|c| base + c));
        } else {
            if let Some(last) = caret_at.last_mut() {
                *last = base;
            }
            caret_at.extend(carets.iter().skip(1).map(|c| base + c));
        }
        text.push_str(part);
    }
    OpenLayout {
        uncovered: uncovered.unwrap_or(text.len()),
        text,
        caret_at,
    }
}

fn join_focused_layout(head: (String, Vec<usize>), tail: (String, Vec<usize>)) -> OpenLayout {
    let (head_text, head_caret) = head;
    let (tail_text, tail_caret) = tail;
    if tail_text.is_empty() {
        let uncovered = head_text.len();
        return OpenLayout {
            text: head_text,
            caret_at: head_caret,
            uncovered,
        };
    }
    if head_text.is_empty() {
        return OpenLayout {
            text: tail_text,
            caret_at: tail_caret,
            uncovered: 0,
        };
    }
    let mut text = head_text;
    if !text.ends_with('\'') {
        text.push('\'');
    }
    let uncovered = text.len();
    text.push_str(&tail_text);
    let mut caret_at = head_caret;
    if let Some(last) = caret_at.last_mut() {
        *last = uncovered;
    }
    for byte in tail_caret.iter().skip(1) {
        caret_at.push(uncovered + byte);
    }
    OpenLayout {
        text,
        caret_at,
        uncovered,
    }
}

struct PreeditPaint {
    text: String,
    /// 实线起点。与 `solid_end` 相等表示没有实线。
    solid_start: usize,
    /// 实线终点。
    solid_end: usize,
    /// 虚线起点。等于 `text.len()` 表示后面没有未转换拼音。
    dotted_start: usize,
    /// 当前候选没盖住的拼音起点。等于 `text.len()` 表示没有这段。
    uncovered: usize,
}

fn push_preedit_span(
    out: &mut Vec<(usize, usize, i32)>,
    text: &str,
    start: usize,
    end: usize,
    style: i32,
) {
    if start < end
        && end <= text.len()
        && text.is_char_boundary(start)
        && text.is_char_boundary(end)
    {
        out.push((start, end, style));
    }
}

/// Slice `items` to one UI page. Empty when `page_size == 0` or `page` is past the end.
pub fn slice_page<T>(items: &[T], page: usize, page_size: usize) -> &[T] {
    if page_size == 0 {
        return &[];
    }
    let start = page.saturating_mul(page_size);
    if start >= items.len() {
        return &[];
    }
    let end = (start + page_size).min(items.len());
    &items[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    // ===== P3-D：候选代次 / 候选集代次（2026-08-17）=====

    #[test]
    fn p3_candidate_generation_defaults_and_builders() {
        let s = CompositionState::new();
        assert_eq!(s.candidate_generation, 0, "候选代次默认 0");
        assert_eq!(s.candidate_set_revision, 0, "候选集代次默认 0");
        assert_eq!(s.candidate_selection, None, "候选选区默认无选中");
        let s2 = s
            .with_candidate_generation(5)
            .with_candidate_set_revision(3)
            .with_candidate_selection(Some((1, 3)));
        assert_eq!(s2.candidate_generation, 5);
        assert_eq!(s2.candidate_set_revision, 3);
        assert_eq!(s2.candidate_selection, Some((1, 3)), "候选选区 [1,3)");
        // 原状态不变（结构共享）
        assert_eq!(s.candidate_generation, 0);
        assert_eq!(s.candidate_set_revision, 0);
        assert_eq!(s.candidate_selection, None);
    }

    fn entry(text: &str, index: usize) -> CandidateEntry {
        CandidateEntry::new(text, 1, index)
    }

    #[test]
    fn with_page_clamps_and_selects_first_of_page() {
        let mut s = CompositionState::new();
        s.candidate.set_page_size(2);
        let s = s.with_candidates(vec![
            entry("a", 0),
            entry("b", 1),
            entry("c", 2),
            entry("d", 3),
            entry("e", 4),
        ]);
        assert_eq!(s.total_pages(), 3);
        let p1 = s.with_page(1);
        assert_eq!(p1.current_page, 1);
        assert_eq!(
            p1.page_candidates()
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "d"]
        );
        assert_eq!(p1.candidate_selection, Some((2, 3)));
        assert_eq!(p1.page_local_to_global(0), Some(2));
        assert_eq!(p1.page_local_to_global(1), Some(3));
        assert_eq!(p1.page_local_to_global(2), None);
        let p2 = p1.with_page(1);
        assert_eq!(p2.current_page, 2);
        assert_eq!(p2.candidate_selection, Some((4, 5)));
        let past_end = p2.with_page(1);
        assert_eq!(past_end.current_page, 2, "边界饱和");
        let back = p2.with_page(-10);
        assert_eq!(back.current_page, 0);
        assert_eq!(back.candidate_selection, Some((0, 1)));
    }

    #[test]
    fn with_focus_delta_moves_highlight_and_pages() {
        let mut s = CompositionState::new();
        s.candidate.set_page_size(2);
        let s = s.with_candidates(vec![
            entry("a", 0),
            entry("b", 1),
            entry("c", 2),
            entry("d", 3),
        ]);
        assert_eq!(s.focused_candidate_index(), Some(0));
        assert_eq!(s.focused_page_local_index(), Some(0));
        let right = s.with_focus_delta(1);
        assert_eq!(right.candidate_selection, Some((1, 2)));
        assert_eq!(right.current_page, 0);
        assert_eq!(right.focused_page_local_index(), Some(1));
        let next_page = right.with_focus_delta(1);
        assert_eq!(next_page.candidate_selection, Some((2, 3)));
        assert_eq!(next_page.current_page, 1);
        assert_eq!(next_page.focused_page_local_index(), Some(0));
        let clamp = next_page.with_focus_delta(99);
        assert_eq!(clamp.candidate_selection, Some((3, 4)));
        assert_eq!(clamp.current_page, 1);
        let left = clamp.with_focus_delta(-1);
        assert_eq!(left.candidate_selection, Some((2, 3)));
    }

    #[test]
    fn per_char_active_candidates_drive_paging() {
        let mut s = CompositionState::new();
        s.candidate.set_page_size(2);
        s.preedit = "pi'ao".chars().collect();
        s.remaining_syllables = vec!["ao".into()];
        s.accumulated_chars = vec!["皮".into()];
        s.candidate.set_candidates(Arc::new([]));
        s.candidate.set_char_candidates(Arc::from(vec![
            entry("袄", 0),
            entry("奥", 1),
            entry("澳", 2),
            entry("傲", 3),
            entry("熬", 4),
        ]));
        assert!(s.is_per_char_selecting());
        assert!(!s.is_composing());
        assert_eq!(s.active_candidates().len(), 5);
        assert_eq!(s.total_pages(), 3);
        let p1 = s.with_page(1);
        assert_eq!(p1.current_page, 1);
        assert_eq!(
            p1.page_candidates()
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["澳", "傲"]
        );
        assert_eq!(p1.candidate_selection, Some((2, 3)));
    }

    #[test]
    fn default_is_native_precomposition() {
        let s = CompositionState::new();
        assert_eq!(s.mode, InputMode::Native);
        assert_eq!(
            s.composition_phase(),
            Some(CompositionPhase::Precomposition)
        );
        assert!(!s.is_direct());
        assert!(!s.is_ime_suppressed());
    }

    #[test]
    fn password_mode_does_not_write_input_mode() {
        let mut native = CompositionState::new();
        native.preedit = "ni".chars().collect();
        native.mode = InputMode::Native;
        let suppressed = native.with_password_mode(true);
        assert!(suppressed.password_mode);
        assert!(suppressed.preedit.is_empty());
        assert_eq!(suppressed.mode, InputMode::Native);
        assert!(suppressed.composition_phase().is_none());

        let mut direct = CompositionState::new();
        direct.mode = InputMode::Direct;
        let suppressed = direct.with_password_mode(true);
        assert_eq!(suppressed.mode, InputMode::Direct);
        let restored = suppressed.with_password_mode(false);
        assert!(!restored.password_mode);
        assert_eq!(restored.mode, InputMode::Direct);
    }

    #[test]
    fn phase_from_facts_not_mode_tags() {
        let mut s = CompositionState::new();
        s.preedit = "ni".chars().collect();
        assert_eq!(s.composition_phase(), Some(CompositionPhase::Composition));
        s.candidate.set_candidate_selection(Some((0, 1)));
        assert_eq!(s.composition_phase(), Some(CompositionPhase::Conversion));
        s.remaining_syllables = vec!["hao".into()];
        assert_eq!(
            s.composition_phase(),
            Some(CompositionPhase::PerCharSelecting)
        );
        s.mode = InputMode::Direct;
        assert!(s.composition_phase().is_none());
    }

    #[test]
    fn latin_word_preedit_has_no_syllable_separator() {
        let mut s = CompositionState::new();
        s.preedit = "Shift".chars().collect();
        assert_eq!(s.display_preedit_str(), "Shift");
        s.preedit = "Agu".chars().collect();
        assert_eq!(s.display_preedit_str(), "Agu");
        s.preedit = "CPU".chars().collect();
        assert_eq!(s.display_preedit_str(), "CPU");
    }

    #[test]
    fn raw_layout_keeps_table_code_verbatim() {
        let mut s = CompositionState::new();
        s.preedit = "aaaa".chars().collect();
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 4);
        s.preedit_layout = PreeditLayout::Raw;
        assert_eq!(s.display_preedit_str(), "aaaa");
        assert_eq!(s.display_caret_utf8_offset(), 4);
    }

    #[test]
    fn display_preedit_follows_slot0_reading() {
        let mut s = CompositionState::new();
        s.preedit = "hunan".chars().collect();
        assert_eq!(s.display_preedit_str(), "hun'an");
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("湖南", 0, 0).with_reading("húnán")
        ]));
        assert_eq!(s.display_preedit_str(), "hu'nan");
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 2);
        assert_eq!(s.display_caret_utf8_offset(), "hu'".len());
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("昏暗", 0, 0).with_reading("hūn'àn")
        ]));
        assert_eq!(s.display_preedit_str(), "hun'an");
    }

    /// 用户键入的 `'` 被 remap 进 `syllable_ends` 后，面板不得再插一个变成 `xi''an`。
    #[test]
    fn display_preedit_keeps_single_user_apostrophe_with_syllable_ends() {
        let mut s = CompositionState::new();
        s.preedit = "xi'an".chars().collect();
        // lattice remap：字母 ends [2,4] → raw [3,5]，上一段含用户 `'`。
        s.candidate
            .set_candidates(Arc::from(vec![CandidateEntry::new("西安", 0, 0)
                .with_consumed_end(5)
                .with_syllable_ends(vec![3, 5])
                .with_multi_char_word(true)]));
        assert_eq!(s.display_preedit_str(), "xi'an");
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 3);
        assert_eq!(
            s.display_caret_utf8_offset(),
            "xi'".len(),
            "光标停在用户隔音后应仍对齐音节边界"
        );
    }



    #[test]
    fn per_char_first_slot_dims_residual_like_short_phrase_focus() {
        // PerCharFirstSlot：窗内只剩首音节单字。组合区不得整段铺底，
        // 应与短语窗点选短词一致：shu 有浅底，残余 DIM。
        let mut s = CompositionState::new();
        s.preedit = "shurufahouxuan".chars().collect();
        s.remaining_syllables = vec![
            "shu".into(),
            "ru".into(),
            "fa".into(),
            "hou".into(),
            "xuan".into(),
        ];
        s.candidate.set_candidates(Arc::new([]));
        s.candidate.set_char_candidates(Arc::from(vec![
            CandidateEntry::new("输", 0, 0).with_consumed_end(3),
            CandidateEntry::new("数", 0, 1).with_consumed_end(3),
            CandidateEntry::new("书", 0, 2).with_consumed_end(3),
        ]));
        assert!(s.is_per_char_selecting());
        assert_eq!(s.display_preedit_str(), "shu'rufahouxuan");
        let dim = s
            .display_preedit_spans()
            .into_iter()
            .find(|span| span.2 == 4)
            .expect("PerCharFirstSlot must emit DIM on residual");
        let shown = s.display_preedit_str();
        assert_eq!(&shown[..dim.0], "shu'");
        assert_eq!(&shown[dim.0..dim.1], "rufahouxuan");
    }

    #[test]
    fn focused_prefix_splits_off_the_uncovered_syllable() {
        let mut s = CompositionState::new();
        s.preedit = "danyuan".chars().collect();
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("单元", 0, 0)
                .with_consumed_end(7)
                .with_reading("dānyuán"),
            CandidateEntry::new("丹羽", 0, 1).with_consumed_end(5),
        ]));
        assert_eq!(s.display_preedit_str(), "dan'yuan");
        s.candidate.set_candidate_selection(Some((1, 2)));
        assert_eq!(s.display_preedit_str(), "dan'yu'an");
        let dim = s
            .display_preedit_spans()
            .into_iter()
            .find(|span| span.2 == 4)
            .expect("uncovered span");
        let shown = s.display_preedit_str();
        assert_eq!(&shown[dim.0..dim.1], "an");

        s.candidate.set_candidate_selection(None);
        s.committed_clauses = vec!["丹羽".into()];
        s.preedit = "an".chars().collect();
        s.candidate
            .set_candidates(Arc::from(vec![CandidateEntry::new("按", 0, 0)
                .with_consumed_end(2)
                .with_reading("àn")]));
        assert_eq!(s.display_preedit_str(), "丹羽an");
        let shown = s.display_preedit_str();
        assert!(
            s.display_preedit_spans().iter().all(|span| span.2 != 4),
            "按盖住了 an，剩下的拼音按组合样式铺底"
        );
        let dotted = s
            .display_preedit_spans()
            .into_iter()
            .find(|span| span.2 == 2)
            .expect("an stays an uncommitted composition");
        assert_eq!(&shown[dotted.0..dotted.1], "an");
    }

    #[test]
    fn focused_user_word_follows_its_own_syllable_ends() {
        let mut s = CompositionState::new();
        s.preedit = "danyutan".chars().collect();
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("但愿谈", 0, 0)
                .with_consumed_end(8)
                .with_syllable_ends(vec![3, 5, 8]),
            CandidateEntry::new("但与它嗯", 0, 1)
                .with_consumed_end(8)
                .with_syllable_ends(vec![3, 5, 7, 8]),
        ]));
        assert_eq!(s.display_preedit_str(), "dan'yu'tan");
        assert!(s.display_preedit_spans().iter().all(|span| span.2 != 4));
        s.candidate.set_candidate_selection(Some((1, 0)));
        assert_eq!(s.display_preedit_str(), "dan'yu'ta'n");
        assert!(s.display_preedit_spans().iter().all(|span| span.2 != 4));
    }

    #[test]
    fn focused_candidate_switches_between_houxuanci_and_houxuan_ci_and_survives_frozen_prefix() {
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        let mut s = CompositionState::new();
        s.preedit = "shurufahouxuanci".chars().collect();
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("输入法候选词", 0, 0)
                .with_consumed_end(16)
                .with_syllable_ends(vec![3, 5, 7, 10, 14, 16]),
            CandidateEntry::new("输入法后续按次", 0, 1)
                .with_consumed_end(16)
                .with_syllable_ends(vec![3, 5, 7, 10, 12, 14, 16]),
        ]));
        assert_eq!(s.display_preedit_str(), "shu'ru'fa'hou'xuan'ci");
        s.candidate.set_candidate_selection(Some((1, 2)));
        assert_eq!(s.display_preedit_str(), "shu'ru'fa'hou'xu'an'ci");

        // 模糊内嵌读音无法对齐原始字母串时，不得屏蔽候选自身的 `syllable_ends`。
        s.preedit = "surufahouxuanci".chars().collect();
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("输入法后续按次", 0, 0)
                .with_consumed_end(15)
                .with_reading("输(shū)入法后续按次")
                .with_syllable_ends(vec![2, 4, 6, 9, 11, 13, 15]),
        ]));
        s.candidate.set_candidate_selection(None);
        assert_eq!(s.display_preedit_str(), "su'ru'fa'hou'xu'an'ci");

        // 行内冻结前缀后，残部候选的 `syllable_ends` 相对残部 `raw` 仍生效。
        s.preedit = "nihaoshurufahouxuanci".chars().collect();
        s.accumulated_chars = vec!["你好".into()];
        s.segment_model = SegmentModel::new().freeze(Span::new(0, 5), SpanSource::UserSelection);
        s.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("输入法后续按次", 0, 0)
                .with_consumed_end(16)
                .with_syllable_ends(vec![3, 5, 7, 10, 12, 14, 16]),
        ]));
        assert_eq!(s.display_preedit_str(), "你好shu'ru'fa'hou'xu'an'ci");
    }

    #[test]
    fn display_preedit_stays_pinyin_until_partial_commit() {
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        let mut s = CompositionState::new();
        s.preedit = "nihaoshijie".chars().collect();
        s.sentence = "你好世界".into();
        s.segment_end = "nihao".len();
        s.segment_surface = "你好".into();
        assert_eq!(s.display_preedit_str(), "ni'hao'shi'jie");
        assert_eq!(
            s.display_preedit_spans(),
            vec![(0, "ni'hao'shi'jie".len(), 2)]
        );
        s.segment_adjusted = true;
        assert_eq!(s.display_preedit_str(), "ni'hao'shi'jie");

        s.segment_adjusted = false;
        s.accumulated_chars = vec!["你号".into()];
        s.segment_model = SegmentModel::new().freeze(Span::new(0, 5), SpanSource::UserSelection);
        s.sentence = "世界".into();
        assert_eq!(s.display_preedit_str(), "你号shi'jie");
        assert_eq!(
            s.display_preedit_spans(),
            vec![("你号".len(), "你号shi'jie".len(), 2)]
        );
        assert!(s.commits_composition_sentence());
    }

    #[test]
    fn display_caret_utf8_plain_ascii_matches_char_index() {
        let mut s = CompositionState::new();
        s.preedit = "shuru".chars().collect();
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
        assert_eq!(s.display_preedit_str(), "shu'ru");
        assert_eq!(s.display_caret_utf8_offset(), 6);
        assert_eq!(s.display_preedit_spans(), vec![(0, "shu'ru".len(), 2)]);
    }

    #[test]
    fn display_caret_utf8_han_residual_never_mid_codepoint() {
        // 复现：冻结「输」后 display=「输ru」；若把 caret.offset=1 当 UTF-8 字节下发，
        // 适配层 byte_to_char_offset 会切在「输」中间并中断候选绘制。
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        let mut s = CompositionState::new();
        s.preedit = "shuru".chars().collect();
        s.accumulated_chars = vec!["输".into()];
        s.segment_model = SegmentModel::new().freeze(Span::new(0, 3), SpanSource::UserSelection);
        assert_eq!(s.display_preedit_str(), "输ru");
        assert_eq!(
            s.display_preedit_spans(),
            vec![("输".len(), "输ru".len(), 2)]
        );

        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 1);
        let cur = s.display_caret_utf8_offset();
        assert_eq!(cur, "输".len(), "冻结区内光标应落到汉字后");
        assert_ne!(cur, 1, "不得再下发 raw 字符下标 1");
        assert!(std::str::from_utf8(&s.display_preedit_str().as_bytes()[..cur]).is_ok());

        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 4);
        let cur = s.display_caret_utf8_offset();
        assert_eq!(cur, "输r".len());
        assert!(std::str::from_utf8(&s.display_preedit_str().as_bytes()[..cur]).is_ok());
    }

    #[test]
    fn display_caret_utf8_输ur_residual_is_boundary() {
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        let mut s = CompositionState::new();
        // raw「shuur」冻结「shu」→ display「输ur」（日志中的失败形态）
        s.preedit = "shuur".chars().collect();
        s.accumulated_chars = vec!["输".into()];
        s.segment_model = SegmentModel::new().freeze(Span::new(0, 3), SpanSource::UserSelection);
        assert_eq!(s.display_preedit_str(), "输ur");
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 1);
        let cur = s.display_caret_utf8_offset();
        assert_eq!(cur, "输".len());
        assert!(std::str::from_utf8(&s.display_preedit_str().as_bytes()[..cur]).is_ok());
    }

    #[test]
    fn candidate_entry_keeps_source_and_provenance() {
        use crate::foundation::candidate::{CandidateProvenance, CandidateSource};
        let e = CandidateEntry::new("你好", 5, 0)
            .with_origin(CandidateSource::History, CandidateProvenance::NeuralCloud);
        assert_eq!(e.source, CandidateSource::History);
        assert_eq!(e.provenance, CandidateProvenance::NeuralCloud);
        assert_eq!(e.source_id, 5);
    }

    #[test]
    fn display_caret_on_pinyin_and_committed_han_stays_on_a_character() {
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};
        let mut s = CompositionState::new();
        s.preedit = "nihaoshijie".chars().collect();
        s.sentence = "你好世界".into();
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
        assert_eq!(s.display_preedit_str(), "ni'hao'shi'jie");
        assert_eq!(s.display_caret_utf8_offset(), "ni'hao'".len());

        s.accumulated_chars = vec!["你号".into()];
        s.segment_model = SegmentModel::new().freeze(Span::new(0, 5), SpanSource::UserSelection);
        s.sentence = "世界".into();
        s.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 7);
        let cur = s.display_caret_utf8_offset();
        assert_eq!(s.display_preedit_str(), "你号shi'jie");
        assert_eq!(cur, "你号sh".len());
        assert!(s.display_preedit_str().is_char_boundary(cur));
    }

    #[test]
    fn test_composition_state_to_core_state_projection() {
        use crate::protocol::epoch::{CompositionRevision, CoreEpoch, IntentToken};
        use crate::protocol::mode::{InputMode, InputScheme};
        use crate::protocol::segment::{SegmentModel, Span, SpanSource};

        let mut s = CompositionState::new();
        s.preedit = "nihao".chars().collect();
        s.mode = InputMode::Native;
        s.epoch = 42;
        s.revision = 3;
        s.candidate.set_candidate_generation(7);
        s.candidate.set_candidate_selection(Some((2, 3)));
        s.context = Arc::new(["第一句".into(), "第二句".into()]);
        s.committed_clauses = vec!["已提交子句".into()];
        s.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 4);
        s.selection = TextSelection::new(2, 4);
        s.segment_model = SegmentModel::new().freeze(Span::new(0, 2), SpanSource::UserSelection);

        // UI 派生字段（不应渗入 CoreState）
        s.candidate.set_current_page(2);
        s.candidate.set_page_size(5);
        s.password_mode = true;

        let core: CoreState = s.to_core_state_with(InputScheme::Shuangpin, IntentToken(99));

        // 1. 输入态
        assert_eq!(core.input.mode, InputMode::Native);
        assert_eq!(core.input.scheme, InputScheme::Shuangpin);

        // 2. 文档上下文
        assert_eq!(core.document.committed_history, vec!["第一句", "第二句"]);
        assert_eq!(core.document.session_context, vec!["已提交子句"]);

        // 3. 组合子态
        assert_eq!(core.composition.raw_input, vec!['n', 'i', 'h', 'a', 'o']);
        assert_eq!(
            core.composition.caret,
            CaretPosition::new(CaretCoordinateSpace::RawKey, 4)
        );
        assert_eq!(core.composition.selection, TextSelection::new(2, 4));
        assert_eq!(core.composition.revision, CompositionRevision(3));
        assert_eq!(core.composition.rendered_preedit, s.display_preedit_str());
        assert_eq!(core.composition.segment_model, s.segment_model);

        // 4. 候选态
        assert_eq!(core.candidate.candidate_generation, 7);
        assert_eq!(core.candidate.selected_index, Some(2));

        // 5. 选择态
        assert_eq!(
            core.selection.semantic_selection,
            Some(TextSelection::new(2, 4))
        );

        // 6. 系统与意图代次
        assert_eq!(core.core_epoch, CoreEpoch(42));
        assert_eq!(core.intent, IntentToken(99));

        // 7. From 转换特征
        let core_from_ref: CoreState = (&s).into();
        assert_eq!(core_from_ref.core_epoch, CoreEpoch(42));
        assert_eq!(
            core_from_ref.composition.raw_input,
            vec!['n', 'i', 'h', 'a', 'o']
        );
    }

    #[test]
    fn test_core_state_round_trip() {
        use crate::protocol::epoch::IntentToken;
        use crate::protocol::mode::InputScheme;

        let mut s = CompositionState::new();
        s.preedit = "chonggou".chars().collect();
        s.epoch = 10;
        s.revision = 2;
        s.candidate.set_candidate_generation(5);
        s.candidate.set_candidate_selection(Some((0, 1)));
        s.context = Arc::new(["测试上下文".into()]);
        s.committed_clauses = vec!["测试子句".into()];
        s.caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 8);

        let core = s.to_core_state_with(InputScheme::FullPinyin, IntentToken(12));
        let restored = CompositionState::from_core_state(&core);

        // 权威字段往返一致
        assert_eq!(restored.preedit, s.preedit);
        assert_eq!(restored.epoch, s.epoch);
        assert_eq!(restored.revision, s.revision);
        assert_eq!(restored.candidate_generation, s.candidate_generation);
        assert_eq!(restored.candidate_selection, s.candidate_selection);
        assert_eq!(restored.context, s.context);
        assert_eq!(restored.committed_clauses, s.committed_clauses);
        assert_eq!(restored.caret, s.caret);

        // 再次投影 CoreState 严格相等
        let core_again = restored.to_core_state_with(InputScheme::FullPinyin, IntentToken(12));
        assert_eq!(core, core_again);
    }

    #[test]
    fn test_ui_derived_fields_not_in_core_state() {
        let mut s = CompositionState::new();
        s.candidate.set_current_page(3);
        s.candidate.set_page_size(9);
        s.password_mode = true;
        s.shift_pressed_alone = true;

        let core = s.to_core_state();
        let json = serde_json::to_string(&core).unwrap();

        // 验证 UI 派生字段与瞬态标志不渗入 CoreState 序列化
        assert!(!json.contains("current_page"));
        assert!(!json.contains("page_size"));
        assert!(!json.contains("password_mode"));
        assert!(!json.contains("shift_pressed_alone"));
    }

    #[test]
    fn test_candidate_source_and_taxonomy_distinction() {
        use crate::foundation::candidate::CandidateSlotPriority;
        use crate::protocol::candidate::CandidateTaxonomy;

        // 槽位优先级（呈现与排序分层，UserDict/Viterbi 等）
        let slot = CandidateSlotPriority::UserDict;
        assert_eq!(slot as u8, 0);

        // 生成分类（生成器与解码拓扑，Lexical/Synthetic 等）
        let taxon = CandidateTaxonomy::Lexical;
        assert!(taxon.is_lexical_fact());
        assert!(!taxon.is_synthetic());

        let synth = CandidateTaxonomy::Synthetic;
        assert!(synth.is_synthetic());
        assert!(!synth.is_lexical_fact());
    }

    #[test]
    fn candidate_entry_conversion_parity() {
        use crate::foundation::candidate::{
            Candidate, CandidateProvenance, CandidateSource, MatchQuality,
        };

        let candidate = Candidate::new("测试", -1.5, CandidateSource::AiRerank, 3)
            .with_provenance(CandidateProvenance::NeuralCloud)
            .with_match_quality(MatchQuality::Fuzzy)
            .with_word_count(2)
            .with_consumed_end(9)
            .with_multi_char_word(true)
            .with_singles_confident(true)
            .with_reading("cè shì")
            .with_syllable_ends(vec![2, 5]);

        let entry = CandidateEntry::from_candidate(&candidate, 4);

        // 与 R1 之前 execute_base_pipeline 的手工映射逐字段对齐。
        let manual = CandidateEntry::new(candidate.text.clone(), 3, 4)
            .with_origin(candidate.source, candidate.provenance)
            .with_weight(candidate.weight)
            .with_consumed(candidate.consumed_syllable_count)
            .with_word_count(candidate.word_count)
            .with_consumed_end(candidate.consumed_end)
            .with_multi_char_word(candidate.has_multi_char_word)
            .with_singles_confident(candidate.singles_confident)
            .with_reading(candidate.reading.clone().unwrap_or_default())
            .with_match_quality(candidate.match_quality)
            .with_syllable_ends(candidate.syllable_ends.clone());

        assert_eq!(entry, manual);
        assert_eq!(entry.source_id, 3, "AI source keeps its token bucket");
        assert_eq!(entry.consumed_syllable_count, 3);
        assert_eq!(entry.reading, "cè shì");
    }

    #[test]
    fn char_candidate_entry_keeps_minimal_mapping() {
        use crate::foundation::candidate::{
            Candidate, CandidateProvenance, CandidateSource, MatchQuality,
        };

        let candidate = Candidate::new("你", 2.0, CandidateSource::Jianpin, 1)
            .with_word_count(1)
            .with_consumed_end(4)
            .with_multi_char_word(true)
            .with_singles_confident(true)
            .with_reading("nǐ")
            .with_match_quality(MatchQuality::Fuzzy)
            .with_syllable_ends(vec![4]);

        let entry = CandidateEntry::from_char_candidate(&candidate, 2);

        assert_eq!(entry.text, "你");
        assert_eq!(entry.index, 2);
        assert_eq!(entry.source_id, 0);
        assert_eq!(entry.consumed_syllable_count, 1);
        assert_eq!(entry.word_count, 1);
        assert_eq!(entry.consumed_end, 4);
        assert_eq!(entry.reading, "nǐ");
        assert_eq!(entry.match_quality, MatchQuality::Fuzzy);

        // 逐字映射刻意不携带这些展示/排序维度。
        assert_eq!(entry.source, CandidateSource::Viterbi);
        assert_eq!(entry.provenance, CandidateProvenance::Lexical);
        assert!(!entry.has_multi_char_word);
        assert!(!entry.singles_confident);
        assert!(entry.syllable_ends.is_empty());
        assert_eq!(entry.weight, 0.0);
    }

    #[test]
    fn page_navigation_preserves_candidate_state_and_overlay() {
        use crate::state::composition::CandidateEntry;

        let mut state = CompositionState::default();
        state.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("甲", 1, 0),
            CandidateEntry::new("乙", 1, 1),
            CandidateEntry::new("丙", 1, 2),
            CandidateEntry::new("丁", 1, 3),
            CandidateEntry::new("戊", 1, 4),
        ]));
        state.candidate.set_page_size(2);
        state
            .candidate
            .set_refinement_overlay(vec![CandidateEntry::new("overlay", 3, 1)]);
        state
            .candidate
            .set_speculative_slot(Some(CandidateEntry::new("ghost", 3, 0)));

        let next = state.with_page(1);
        assert_eq!(next.current_page, 1);
        assert_eq!(next.candidates.len(), 5);
        assert_eq!(next.candidate_selection, Some((2, 3)));
        assert_eq!(next.refinement_overlay, state.refinement_overlay);
        assert_eq!(next.speculative_slot, state.speculative_slot);

        let focused = state.with_focus_delta(1);
        assert_eq!(focused.candidate_selection, Some((1, 2)));
        assert_eq!(focused.refinement_overlay, state.refinement_overlay);
        assert_eq!(focused.speculative_slot, state.speculative_slot);
    }
}
