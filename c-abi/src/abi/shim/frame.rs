//! FrameAccumulator —— 实现 kernel 的 `PresentSink`，把 14 个展示回调
//! 聚合为「一次按键产生的一个输出帧」。
//!
//! 背景：旧核心是**逐条回调**推送输出（`send_commit` / `fast_freeze` / ...），
//! 而冻结 v2 ABI 要求 `process_key` **一次性返回聚合的 `auri_output_t` 帧**。
//! 本结构把同步派发期间触发的回调收进一个 `Mutex<FrameState>`，由 shim 在
//! `on_event` 返回后统一取出、映射为 `auri_output_t`。
//!
//! 骨架阶段：候选→`auri_candidate_t` 的 stride 数组映射留待下一阶段；本结构仅
//! 保存原始 `Candidate` 列表与 preedit/commit/epoch/mode，供 lib.rs 渲染。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use kernel::foundation::candidate::{Candidate, CandidateProvenance, UpdateFlag};
use kernel::protocol::{
    ApplicabilitySnapshot, MergerConfig, PresentSink, ResultStamp, VisualCommitFocus,
};

use crate::abi::{preedit_surfaces_for_kind, AURI_PRED_PHRASE, AURI_PREEDIT_KIND_TEXT};

/// 一次派发产生的输出快照。
///
/// 注意：自零拷贝渲染后，本结构**不再被 clone**——渲染在 [`FrameAccumulator::snapshot`]
/// 返回的锁守卫（MutexGuard）内借用读取，锁释放即结束。`Clone` derive 保留仅为潜在调试用途。
#[derive(Debug, Default, Clone)]
pub struct FrameState {
    /// 待上屏文本（`send_commit` / `send_ghost_adoption_commit`）
    pub commit: Option<String>,
    /// 组合窗文本（`fast_freeze` 的 preedit 或续写 hold）
    pub preedit: Option<String>,
    /// `AURI_PREEDIT_KIND_*`：普通拼音 / 续写待确认组合必须可区分。
    pub preedit_kind: u32,
    /// `AURI_PREEDIT_SURFACE_*` 位掩码（ADR-0013 / WI-P2-1d）。由策略函数写入；
    /// 投影到 `auri_preedit_t._reserved1`。无 preedit 时为 0。
    pub preedit_surfaces: u32,
    /// 组合内**逻辑光标**（preedit 的 UTF-8 字节偏移；REQ-2 行内编辑位置）。
    ///
    /// 由 Scheduler 在派发后从 CoreState 写入（`set_preedit_caret`）。
    /// 适配层把它作为写给宿主的真实 `cursor_pos`；候选框由自绘面板锚定组合起点。
    pub preedit_caret: usize,
    /// 组合区下划线。字节区间相对 `preedit`（简体原文）。空表示整段虚线。
    /// 三元组为 `(start, end, style)`，style 与 `auri_span_style_t` 一致。
    pub preedit_spans: Vec<(u32, u32, i32)>,
    /// 正在组合的原始拼音。组合区可以已经是整句汉字。
    pub composing: Option<String>,
    /// 候选列表（`fast_freeze`；骨架阶段不映射为 auri_candidate_t）
    pub candidates: Vec<Candidate>,
    /// 高亮候选索引（None = 无高亮；编码为 AURI_NO_HIGHLIGHT，见 §4 哨兵）
    pub highlighted: Option<u32>,
    /// 输出代次（最近一次回调携带的 epoch）
    pub epoch: u64,
    /// `send_input_mode`：true = Direct
    pub mode_is_direct: bool,
    /// 本次派发是否触发了 `send_input_mode`
    pub mode_touched: bool,
    /// 本次派发是否触发了 `clear`（清组合窗）
    pub clear_requested: bool,
    /// Ghost / Speculative 建议文本（映射 `auri_output_t.prediction`；不进 preedit / Slot 0）。
    ///
    /// 跨 `begin_frame` 粘滞，直至 `clear_ghost` / Commit / `clear`。
    /// 兼容：等于 `suggestions` 中首个已填槽。
    pub prediction: Option<String>,
    /// ROW3：五个建议槽（键 6/7/8/9/0）；跨 `begin_frame` 粘滞。
    pub suggestions: [Option<String>; 5],
    /// `AURI_PRED_PHRASE` | `AURI_PRED_SUFFIX`
    pub prediction_accept_mode: u32,
    /// NG-8：帧级 Enhancement provenance → `auri_candidates_t._reserved0`。
    /// 跨 `begin_frame` 粘滞；`set_enhancement_provenance` 只升不降
    ///（NeuralCloud > NeuralLocal > Lexical），`clear_ghost` / Commit / `clear` 复位。
    pub enhancement_provenance: CandidateProvenance,
}

/// 展示回调 → 帧聚合器（Mutex 保护，Scheduler 单线程同步派发，锁竞争可忽略）。
pub struct FrameAccumulator {
    state: Mutex<FrameState>,
    /// `CapabilitySnapshot::host_preedit_writable()`；未知/不可见 → false。
    /// 由 Session::publish_platform_caps 刷新，供 surfaces 写入口读取。
    host_preedit_writable: AtomicBool,
}

impl Default for FrameAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameAccumulator {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FrameState::default()),
            // fail closed until CapabilitySnapshot 解码出可见可写 preedit
            host_preedit_writable: AtomicBool::new(false),
        }
    }

    /// 刷新 HOST 门控（ADR-0013 / WI-P2-1d：Capability 驱动 surfaces）。
    pub fn set_host_preedit_writable(&self, writable: bool) {
        self.host_preedit_writable
            .store(writable, Ordering::Relaxed);
    }

    fn host_ok(&self) -> bool {
        self.host_preedit_writable.load(Ordering::Relaxed)
    }

    /// 每次派发前调用：清空上一帧残留。
    ///
    /// 复用 `candidates` 的 Vec capacity（`clear` 保留分配），避免每键重新分配候选数组；
    /// 候选字符串堆内存仍随 `Candidate` drop 释放（引擎层物化分配见 `fast_freeze`）。
    pub fn begin_frame(&self) {
        let mut s = self.state.lock().unwrap();
        s.candidates.clear();
        s.commit = None;
        s.preedit = None;
        s.preedit_kind = AURI_PREEDIT_KIND_TEXT;
        s.preedit_surfaces = 0;
        s.preedit_caret = 0;
        s.preedit_spans.clear();
        s.composing = None;
        s.highlighted = None;
        s.epoch = 0;
        s.mode_is_direct = false;
        s.mode_touched = false;
        s.clear_requested = false;
        // prediction / enhancement_provenance 粘滞：异步精排在按键间隙仍可见；
        // provenance 另经 max-merge 只升不降，直至 clear_ghost / Commit / clear。
    }

    /// 记录本帧组合窗的逻辑光标（preedit 的 UTF-8 字节偏移）。
    ///
    /// Scheduler 在每次派发前用 CoreState 的 caret 调用；REQ-2 的行内编辑
    /// （方向键 / 中间插入删除）因此能反映到宿主的高亮属性上。
    pub fn set_preedit_caret(&self, caret_bytes: usize) {
        self.state.lock().unwrap().preedit_caret = caret_bytes;
    }

    pub fn set_composing_pinyin(&self, raw: &str) {
        self.state.lock().unwrap().composing = if raw.is_empty() {
            None
        } else {
            Some(raw.to_string())
        };
    }

    pub fn set_preedit_spans(&self, spans: &[(usize, usize, i32)]) {
        let mut guard = self.state.lock().unwrap();
        guard.preedit_spans.clear();
        guard.preedit_spans.extend(
            spans
                .iter()
                .map(|&(start, end, style)| (start as u32, end as u32, style)),
        );
    }

    /// 派发后调用：取聚合帧的**锁内借用**（零 clone；guard drop 时释放锁）。
    ///
    /// 返回的 `MutexGuard` 解引用即 `&FrameState`，可在锁内直接渲染；
    /// 锁在 guard 离开作用域时自动释放，不产生任何帧副本。
    pub fn snapshot(&self) -> MutexGuard<'_, FrameState> {
        self.state.lock().unwrap()
    }
}

impl PresentSink for FrameAccumulator {
    /// REQ-2：帧内逻辑光标（组合内编辑位），适配层据此画行内高亮。
    fn set_preedit_caret(&self, caret_bytes: usize) {
        self.set_preedit_caret(caret_bytes);
    }

    fn set_preedit_spans(&self, spans: &[(usize, usize, i32)]) {
        self.set_preedit_spans(spans);
    }

    fn set_highlighted(&self, index: Option<u32>) {
        self.state.lock().unwrap().highlighted = index;
    }

    fn send_commit(&self, text: String, epoch: u64) {
        let mut s = self.state.lock().unwrap();
        // 零拷贝：提交文本由引擎 owned move 注入。提交结束组合，不得残留预编辑。
        //
        // §31A Host Output Ordering（I22）：同一按键可产生**有序多条** Commit
        // （组合中按标点 = clause/final 文本 then punct）。v2 ABI 每帧只有单一
        // commit 通道，故按文档序连接为一条提交串——相邻提交之间没有 residual
        // 上屏，顺序等价（Host 逐字上屏与单串等价）。旧实现直接覆盖，致 clause
        // 文本被标点顶掉，只剩最后一个 Commit（"你好"+"," 只剩 "，"）。
        match s.commit.take() {
            Some(mut existing) => {
                existing.push_str(&text);
                s.commit = Some(existing);
            }
            None => s.commit = Some(text),
        }
        s.preedit = None;
        s.preedit_kind = AURI_PREEDIT_KIND_TEXT;
        s.preedit_surfaces = 0;
        s.preedit_spans.clear();
        s.candidates.clear();
        s.prediction = None;
        s.suggestions = [None, None, None, None, None];
        s.prediction_accept_mode = AURI_PRED_PHRASE;
        s.enhancement_provenance = CandidateProvenance::Lexical;
        s.clear_requested = true;
        s.epoch = epoch;
    }

    fn send_ghost_adoption_commit(&self, text: String, epoch: u64) {
        // 与 send_commit 同幅清窗：建议采纳后不得残留 preedit / 候选 / Ghost。
        // 曾只清 prediction，组合窗与候选表留在宿主上。
        let mut s = self.state.lock().unwrap();
        s.commit = Some(text);
        s.preedit = None;
        s.preedit_kind = AURI_PREEDIT_KIND_TEXT;
        s.preedit_surfaces = 0;
        s.candidates.clear();
        s.highlighted = None;
        s.prediction = None;
        s.suggestions = [None, None, None, None, None];
        s.prediction_accept_mode = AURI_PRED_PHRASE;
        s.enhancement_provenance = CandidateProvenance::Lexical;
        s.clear_requested = true;
        s.epoch = epoch;
    }

    fn send_input_mode(&self, is_direct: bool, epoch: u64) {
        let mut s = self.state.lock().unwrap();
        s.mode_is_direct = is_direct;
        s.mode_touched = true;
        s.epoch = epoch;
    }

    fn send_ghost_text(&self, text: String, _confidence: f32, _is_streaming: bool, epoch: u64) {
        let mut s = self.state.lock().unwrap();
        if text.is_empty() {
            s.prediction = None;
        } else {
            // 首槽兼容：prediction = 银行首个已填文本（ROW3 数字采纳）
            s.prediction = Some(text);
            s.prediction_accept_mode = AURI_PRED_PHRASE;
        }
        s.epoch = epoch;
    }

    fn send_suggestions(&self, texts: [Option<String>; 5], epoch: u64) {
        let mut s = self.state.lock().unwrap();
        s.suggestions = texts;
        s.prediction = s
            .suggestions
            .iter()
            .find_map(|t| t.as_ref().cloned());
        s.prediction_accept_mode = AURI_PRED_PHRASE;
        s.epoch = epoch;
    }

    fn clear(&self, epoch: u64) {
        let mut s = self.state.lock().unwrap();
        s.clear_requested = true;
        s.preedit = None;
        s.preedit_kind = AURI_PREEDIT_KIND_TEXT;
        s.preedit_surfaces = 0;
        s.prediction = None;
        s.suggestions = [None, None, None, None, None];
        s.prediction_accept_mode = AURI_PRED_PHRASE;
        s.enhancement_provenance = CandidateProvenance::Lexical;
        s.epoch = epoch;
    }

    fn show_continuation_hold(&self, text: &str, epoch: u64) {
        let mut s = self.state.lock().unwrap();
        // Hold → PANEL_AUX（建议行）；无拼音、无候选、无 prediction。
        // 逻辑面由 preedit_surfaces 表达，Bridge 不得再猜「宿主 vs 面板」。
        s.commit = None;
        s.preedit = Some(text.to_string());
        s.preedit_kind = crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD;
        s.preedit_surfaces = preedit_surfaces_for_kind(
            crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD,
            self.host_ok(),
        );
        s.preedit_caret = text.len();
        s.preedit_spans.clear();
        s.composing = None;
        s.candidates.clear();
        s.highlighted = None;
        s.prediction = None;
        s.suggestions = [None, None, None, None, None];
        s.prediction_accept_mode = AURI_PRED_PHRASE;
        s.enhancement_provenance = CandidateProvenance::Lexical;
        // Hold is a new visible projection, not the tail of a commit/clear frame.
        s.clear_requested = false;
        s.epoch = epoch;
    }

    fn clear_continuation_hold(&self, epoch: u64) {
        let mut s = self.state.lock().unwrap();
        if s.preedit_kind != crate::abi::AURI_PREEDIT_KIND_CONTINUATION_HOLD {
            return;
        }
        s.preedit = None;
        s.preedit_kind = AURI_PREEDIT_KIND_TEXT;
        s.preedit_surfaces = 0;
        s.preedit_caret = 0;
        s.epoch = epoch;
    }

    fn clear_ghost(&self, _epoch: u64) {
        let mut s = self.state.lock().unwrap();
        s.prediction = None;
        s.suggestions = [None, None, None, None, None];
        s.prediction_accept_mode = AURI_PRED_PHRASE;
        // 建议区清空后复位，避免 max-merge 把上一轮云端/本地角标粘到新的词库建议。
        s.enhancement_provenance = CandidateProvenance::Lexical;
    }

    fn set_enhancement_provenance(&self, provenance: CandidateProvenance) {
        // 面板 ROW3 只有一个来源角标：云端 > 本地 > 词库，只升不降。
        let mut s = self.state.lock().unwrap();
        if provenance.as_u8() > s.enhancement_provenance.as_u8() {
            s.enhancement_provenance = provenance;
        }
    }

    fn fast_freeze(&self, candidates: Vec<Candidate>, epoch: u64, preedit: String) {
        let mut s = self.state.lock().unwrap();
        // 零拷贝：候选 + preedit 由引擎 owned move 注入，不再 to_vec()/to_string() 物化
        s.highlighted = if candidates.is_empty() { None } else { Some(0) };
        s.candidates = candidates;
        s.preedit = Some(preedit);
        s.preedit_kind = AURI_PREEDIT_KIND_TEXT;
        s.preedit_surfaces = preedit_surfaces_for_kind(AURI_PREEDIT_KIND_TEXT, self.host_ok());
        s.clear_requested = false;
        s.epoch = epoch;
    }

    fn fast_freeze_with_flag(
        &self,
        candidates: Vec<Candidate>,
        epoch: u64,
        preedit: String,
        _flag: UpdateFlag,
    ) {
        self.fast_freeze(candidates, epoch, preedit);
    }

    fn refine_append(
        &self,
        _ai_candidates: Vec<Candidate>,
        _source_epoch: u64,
        _ai_latency_ms: u64,
    ) {
        // 骨架：AI 精排暂不聚合。
    }

    fn refine_append_stamped(
        &self,
        _ai_candidates: Vec<Candidate>,
        _source_epoch: u64,
        _ai_latency_ms: u64,
        _stamp: Option<ResultStamp>,
    ) {
        // 骨架：AI 精排暂不聚合。
    }

    fn page_lock(&self, _epoch: u64) {}

    fn set_current_snapshot(&self, _snapshot: Option<ApplicabilitySnapshot>) {}

    fn set_config(&self, _config: MergerConfig) {}

    fn set_focus_locked(&self, _locked: bool) {}

    fn is_focus_locked(&self) -> bool {
        false
    }

    fn last_commit_focus(&self) -> VisualCommitFocus {
        VisualCommitFocus::StableSlot
    }

    fn present_frame_acked(&self, _last_presented_frame_id: u64) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{
        preedit_surfaces_for_kind, preedit_surfaces_with_host, AURI_PREEDIT_KIND_TEXT,
        AURI_PREEDIT_SURFACE_HOST, AURI_PREEDIT_SURFACE_PANEL_COMPOSITION,
    };

    #[test]
    fn product_text_surfaces_stay_panel_without_host() {
        assert_eq!(
            preedit_surfaces_for_kind(AURI_PREEDIT_KIND_TEXT, true),
            AURI_PREEDIT_SURFACE_PANEL_COMPOSITION
        );
        assert_eq!(
            preedit_surfaces_for_kind(AURI_PREEDIT_KIND_TEXT, false),
            AURI_PREEDIT_SURFACE_PANEL_COMPOSITION
        );
    }

    #[test]
    fn host_capability_gates_dual_channel_host_bit() {
        assert_eq!(
            preedit_surfaces_with_host(AURI_PREEDIT_KIND_TEXT, true),
            AURI_PREEDIT_SURFACE_PANEL_COMPOSITION | AURI_PREEDIT_SURFACE_HOST
        );
        assert_eq!(
            preedit_surfaces_with_host(AURI_PREEDIT_KIND_TEXT, false),
            AURI_PREEDIT_SURFACE_PANEL_COMPOSITION
        );
    }

    #[test]
    fn accumulator_uses_capability_host_gate() {
        let acc = FrameAccumulator::new();
        assert!(!acc.host_ok());
        acc.set_host_preedit_writable(true);
        assert!(acc.host_ok());
        acc.fast_freeze(Vec::new(), 1, "ni".into());
        let snap = acc.snapshot();
        assert_eq!(
            snap.preedit_surfaces,
            AURI_PREEDIT_SURFACE_PANEL_COMPOSITION,
            "AuriType 产品仍 panel-first；HOST 仅能力门控，默认不 OR"
        );
    }

    #[test]
    fn enhancement_provenance_max_merges_cloud_over_local_over_lexical() {
        let acc = FrameAccumulator::new();
        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::Lexical);
        assert_eq!(
            acc.snapshot().enhancement_provenance,
            CandidateProvenance::Lexical
        );

        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::NeuralLocal);
        assert_eq!(
            acc.snapshot().enhancement_provenance,
            CandidateProvenance::NeuralLocal
        );

        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::NeuralCloud);
        assert_eq!(
            acc.snapshot().enhancement_provenance,
            CandidateProvenance::NeuralCloud
        );

        // 后写词库不得压过云端。
        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::Lexical);
        assert_eq!(
            acc.snapshot().enhancement_provenance,
            CandidateProvenance::NeuralCloud
        );
    }

    #[test]
    fn enhancement_provenance_local_not_downgraded_by_lexical() {
        let acc = FrameAccumulator::new();
        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::NeuralLocal);
        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::Lexical);
        assert_eq!(
            acc.snapshot().enhancement_provenance,
            CandidateProvenance::NeuralLocal
        );
    }

    #[test]
    fn clear_ghost_resets_enhancement_provenance() {
        let acc = FrameAccumulator::new();
        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::NeuralCloud);
        PresentSink::clear_ghost(&acc, 1);
        assert_eq!(
            acc.snapshot().enhancement_provenance,
            CandidateProvenance::Lexical
        );
        // 清空后再写词库可以露出「来自词库」。
        PresentSink::set_enhancement_provenance(&acc, CandidateProvenance::Lexical);
        assert_eq!(
            acc.snapshot().enhancement_provenance,
            CandidateProvenance::Lexical
        );
    }
}
