//! 输出帧池 —— 零分配 Arena（方案 2 Borrow 深化）。
//!
//! 内存策略（对齐冻结 spec §7.2 + copilot-instructions §2）：
//! * 帧结构体（`auri_output_t` 及其子结构）**内联**在 `FrameArena` 内，不再每键 `Box::new`；
//! * `FrameArena` 由 Session 以 `Box` 持有（堆上、地址稳定），Session 在 HashMap 中移动不影响帧指针；
//! * 候选 items 与字符串字节用 `Vec` 复用：`clear()` 保留 capacity，首次 `reserve` 后每键零分配；
//! * 每键 `render`：先 `reserve` 字符串总字节（一次性），再写入，保证写入期间不 realloc、指针稳定；
//! * 借用契约不变：下一次同 sid 调用即覆盖本帧；Session drop 时 `Box<FrameArena>` 整体回收（无嵌套释放）。
//!
//! 注意：此处「零分配」仅覆盖 **C-ABI 边界层**（帧 + 子结构 + 字符串视图）。
//! 引擎自身的 `fast_freeze` / `send_commit` 仍会在 `FrameAccumulator` 中产生
//! `to_vec()` / `to_string()` 分配——那是引擎层开销，不在本层承诺范围。

use core::mem;
use core::ptr;
use std::borrow::Cow;

use auri_render::{apply_output_script, map_span_bytes};
use kernel::protocol::config::OutputScript;

use crate::abi::{
    auri_candidate_t, auri_candidates_t, auri_commit_t, auri_disposition_t, auri_epoch_t,
    auri_len_t, auri_mode_t, auri_output_t, auri_prediction_t, auri_preedit_t, auri_span_t,
    auri_status_t, auri_string_t, AURI_NO_HIGHLIGHT, AURI_PRED_PHRASE, AURI_SPAN_STYLE_DIM,
    AURI_SPAN_STYLE_UNDERLINE_DOTTED, AURI_SPAN_STYLE_UNDERLINE_SOLID,
};

/// Per-frame identity and generation paint inputs.
pub struct FramePaint {
    pub sid: u64,
    pub context_generation: u64,
    pub composition_generation: u64,
    pub monotonic_seq: u32,
    pub page: u32,
    /// 当前作用域候选总数（跨页）与每页容量。
    ///
    /// 供适配层构造可分页的宿主候选表：只有知道「总数 > 本页条数」，
    /// 宿主才会画出翻页按钮（GNOME IBus panel 的 ▲/▼）。
    pub candidate_total: u32,
    pub page_size: u32,
    pub frame_id: u64,
    pub execution_state: u32,
    /// Axis C: `AURI_LOCK_OBS_*` from KeyboardContext (fail-closed if Unknown).
    pub lock_obs: u32,
    /// Enhancement / FrameReady frames MUST NOT publish a new commit.
    pub omit_commit: bool,
    /// OutputPolicy script. Applied here; Composition stays canonical Simplified.
    pub output_script: OutputScript,
}

use super::frame::FrameState;

/// 一帧内单个候选的三份文本视图（`text` / `label` / `reading`）。
///
/// 均为 `Cow`：Simplified 下零拷贝借用，Traditional 下为转换后的 owned 串。
/// `reading` 在 Traditional 下同样走字表：纯带调拼音是恒等；模糊内嵌
/// 「随(suí)时」含汉字，面板把它当候选文案，必须与 `text` 同脚本。
struct PaintCandidate<'a> {
    text: Cow<'a, str>,
    label: Cow<'a, str>,
    /// 读音（字节规范 §6.4）：仅整词命中的候选非空；空值 = `""`（零长）。
    reading: Cow<'a, str>,
    /// `AURI_MATCH_QUALITY_*` → `auri_candidate_t._reserved0`（WI-P2-1b）。
    match_quality: u32,
}

/// 零分配输出帧池：内联结构体 + 可复用缓冲。
///
/// 字段顺序即渲染顺序：先内联结构体（地址稳定），后可变缓冲（复用）。
pub struct FrameArena {
    frame: auri_output_t,
    preedit: auri_preedit_t,
    commit: auri_commit_t,
    epoch: auri_epoch_t,
    candidates: auri_candidates_t,
    prediction: auri_prediction_t,
    candidate_items: Vec<auri_candidate_t>,
    suggestion_items: Vec<auri_string_t>,
    spans: Vec<auri_span_t>,
    string_arena: Vec<u8>,
}

impl Default for FrameArena {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameArena {
    pub fn new() -> Self {
        Self {
            // SAFETY: auri_*_t 均为 #[repr(C)] POD（裸指针 + 整数，零值合法），zeroed 安全。
            frame: unsafe { mem::zeroed() },
            preedit: unsafe { mem::zeroed() },
            commit: unsafe { mem::zeroed() },
            epoch: unsafe { mem::zeroed() },
            candidates: unsafe { mem::zeroed() },
            prediction: unsafe { mem::zeroed() },
            candidate_items: Vec::new(),
            suggestion_items: Vec::new(),
            spans: Vec::new(),
            string_arena: Vec::new(),
        }
    }

    /// 渲染一帧到 arena，返回借用指针（指向 `self.frame`）。
    ///
    /// 零分配：复用内部缓冲；仅在首次或容量不足时一次性增长（`reserve`）。
    /// 返回指针在下一次 `render`（同 sid 调用）前有效；宿主 MUST NOT 释放。
    pub unsafe fn render(
        &mut self,
        disposition: auri_disposition_t,
        mode: auri_mode_t,
        error: auri_status_t,
        state: &FrameState,
        paint: &FramePaint,
    ) -> *const auri_output_t {
        // OutputPolicy ScriptMapper: decode stays Simplified; this paint is Traditional.
        let script = paint.output_script;
        let commit_text: Option<Cow<str>> = if paint.omit_commit {
            None
        } else {
            state
                .commit
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(|t| apply_output_script(t, script))
        };
        let preedit_text: Option<Cow<str>> = match (&state.preedit, state.clear_requested) {
            (Some(t), false) if !t.is_empty() => Some(apply_output_script(t, script)),
            _ => None,
        };
        // 每个候选的三份文本（text / label / reading），先物化再统计字节数。
        //
        // §6.5：`reading` 与 `text` / `label` **同 arena、同借用寿命**；无值 = 空串
        // （零长，与 label 既有约定一致）。本层 MUST NOT 重新切分或增删空格
        // （§6.3）。纯带调拼音经字表后仍恒等；含汉字的模糊内嵌标注（面板当
        // 候选文案）须与 `text` 同走 OutputPolicy，否则繁体输出下会显示简体。
        let candidate_texts: Vec<PaintCandidate<'_>> = state
            .candidates
            .iter()
            .map(|c| PaintCandidate {
                text: apply_output_script(&c.text, script),
                label: apply_output_script(c.display_label.as_deref().unwrap_or(""), script),
                reading: apply_output_script(c.reading.as_deref().unwrap_or(""), script),
                match_quality: u32::from(c.match_quality as u8),
            })
            .collect();
        let mut total = 0usize;
        if let Some(t) = commit_text.as_deref() {
            total += t.len();
        }
        if let Some(t) = preedit_text.as_deref() {
            total += t.len();
        }
        let composing_text = state.composing.as_deref().filter(|t| !t.is_empty());
        if preedit_text.is_some() {
            if let Some(t) = composing_text {
                total += t.len();
            }
        }
        for pc in &candidate_texts {
            total += pc.text.len();
            total += pc.label.len();
            // MUST：`reading` 字节数计入本次 reserve。漏计会让下面的 push_str
            // 在写入期间触发 realloc，使已交给宿主的指针全部失效（§6.5 硬要求）。
            total += pc.reading.len();
        }
        let prediction_text = state
            .prediction
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(|t| apply_output_script(t, script));
        if let Some(t) = prediction_text.as_deref() {
            total += t.len();
        }
        let suggestion_texts: [Option<String>; 5] = {
            let mut out: [Option<String>; 5] = [None, None, None, None, None];
            for (i, slot) in state.suggestions.iter().enumerate() {
                if let Some(t) = slot.as_deref().filter(|t| !t.is_empty()) {
                    let mapped = apply_output_script(t, script);
                    total += mapped.len();
                    out[i] = Some(mapped.into_owned());
                }
            }
            out
        };

        // ---- 2. reserve（一次性；写入期间不再 realloc，保证指针稳定）----
        self.string_arena.clear();
        self.string_arena.reserve(total);
        self.candidate_items.clear();
        self.suggestion_items.clear();

        // ---- 3. commit ----
        let commit = if let Some(text) = commit_text.as_deref() {
            let (data, len) = push_str(&mut self.string_arena, text);
            self.commit = auri_commit_t {
                size: mem::size_of::<auri_commit_t>() as u32,
                _reserved0: 0,
                text: mk_string(data, len),
                cursor_offset: 0,
                _pad_tail: 0,
            };
            &self.commit as *const auri_commit_t
        } else {
            ptr::null()
        };

        // ---- 4. preedit ----
        self.spans.clear();
        let preedit = if let Some(text) = preedit_text.as_deref() {
            let (data, len) = push_str(&mut self.string_arena, text);
            if len > 0 {
                let original = state.preedit.as_deref().unwrap_or(text);
                if state.preedit_spans.is_empty() {
                    self.spans.push(auri_span_t {
                        size: mem::size_of::<auri_span_t>() as u32,
                        start: 0,
                        end: len,
                        style: AURI_SPAN_STYLE_UNDERLINE_DOTTED,
                    });
                } else {
                    for &(start, end, style) in &state.preedit_spans {
                        let (start, end) =
                            map_span_bytes(original, script, start as usize, end as usize);
                        let nbytes = len as usize;
                        let start = start.min(nbytes);
                        let end = end.min(nbytes);
                        if start >= end
                            || !text.is_char_boundary(start)
                            || !text.is_char_boundary(end)
                        {
                            continue;
                        }
                        // 下划线只留实线/虚线两档。没盖住的拼音是另一条 span，
                        // 不能折进虚线，否则面板分不清 dan'yu 和 an。
                        let style = match style {
                            AURI_SPAN_STYLE_UNDERLINE_SOLID => AURI_SPAN_STYLE_UNDERLINE_SOLID,
                            AURI_SPAN_STYLE_DIM => AURI_SPAN_STYLE_DIM,
                            _ => AURI_SPAN_STYLE_UNDERLINE_DOTTED,
                        };
                        self.spans.push(auri_span_t {
                            size: mem::size_of::<auri_span_t>() as u32,
                            start: start as auri_len_t,
                            end: end as auri_len_t,
                            style,
                        });
                    }
                    if self.spans.is_empty() {
                        self.spans.push(auri_span_t {
                            size: mem::size_of::<auri_span_t>() as u32,
                            start: 0,
                            end: len,
                            style: AURI_SPAN_STYLE_UNDERLINE_DOTTED,
                        });
                    }
                }
            }
            self.preedit = auri_preedit_t {
                size: mem::size_of::<auri_preedit_t>() as u32,
                _reserved0: state.preedit_kind,
                text: mk_string(data, len),
                // REQ-2：本帧 `cursor` 是 CoreState 的**逻辑光标**（组合内编辑位，
                // UTF-8 字节偏移），由 Scheduler 每帧写入 FrameState。适配层把它
                // 折算成行内高亮的字符下标，而写给宿主的**物理** `cursor_pos` 恒为 0，
                // 使宿主 caret 像素矩形钉在组合起始（候选框稳定，方案2）。
                cursor: state.preedit_caret.min(len as usize) as auri_len_t,
                // WI-P2-1d：逻辑呈现面 → Bridge 物理交付（ADR-0013）。
                _reserved1: state.preedit_surfaces,
                spans: if self.spans.is_empty() {
                    ptr::null()
                } else {
                    self.spans.as_ptr() as *const core::ffi::c_void
                },
                span_stride: mem::size_of::<auri_span_t>() as u32,
                num_spans: self.spans.len() as u32,
                _reserved2: 0,
                _pad_tail: 0,
                composing: if let Some(raw) = composing_text {
                    let (cdata, clen) = push_str(&mut self.string_arena, raw);
                    mk_string(cdata, clen)
                } else {
                    mk_string(ptr::null(), 0)
                },
            };
            &self.preedit as *const auri_preedit_t
        } else {
            ptr::null()
        };

        // ---- 5. epoch ----
        self.epoch = auri_epoch_t {
            size: mem::size_of::<auri_epoch_t>() as u32,
            // 每页条数：与 candidate_total 一起让适配层配出可翻页的宿主候选表。
            page_size: paint.page_size,
            session_uid: paint.sid,
            context_generation: paint.context_generation,
            composition_generation: paint.composition_generation,
            monotonic_seq: paint.monotonic_seq,
            // 候选总数（跨页）：适配层据此判断是否需要画翻页按钮。
            candidate_total: paint.candidate_total,
        };

        // ---- 6. 候选 items（§4 哨兵：无高亮 → AURI_NO_HIGHLIGHT）----
        let highlighted = state.highlighted.unwrap_or(AURI_NO_HIGHLIGHT);
        let candidates = if state.candidates.is_empty() {
            ptr::null()
        } else {
            self.candidate_items.reserve(state.candidates.len());
            for pc in &candidate_texts {
                let (tdata, tlen) = push_str(&mut self.string_arena, &pc.text);
                let (ldata, llen) = push_str(&mut self.string_arena, &pc.label);
                // §6.4：无读音 → 零长串（非空指针），宿主 MUST NOT free，
                // 生命周期同 text / label（借用至下一帧）。
                let (rdata, rlen) = push_str(&mut self.string_arena, &pc.reading);
                self.candidate_items.push(auri_candidate_t {
                    size: mem::size_of::<auri_candidate_t>() as u32,
                    _reserved0: pc.match_quality,
                    text: mk_string(tdata, tlen),
                    label: mk_string(ldata, llen),
                    reading: mk_string(rdata, rlen),
                });
            }
            let num = self.candidate_items.len() as u32;
            // NG-8：帧级 provenance 复用 _reserved0（0=词典 1=AI·本地 2=AI·云端）；
            // 不扩大 auri_candidate_t.label（仍为选词数字键）。
            self.candidates = auri_candidates_t {
                size: mem::size_of::<auri_candidates_t>() as u32,
                _reserved0: u32::from(state.enhancement_provenance.as_u8()),
                items: self.candidate_items.as_ptr() as *const core::ffi::c_void,
                item_stride: mem::size_of::<auri_candidate_t>() as u32,
                num,
                page: paint.page,
                highlighted,
            };
            &self.candidates as *const auri_candidates_t
        };

        // ---- 7. Ghost / Speculative → prediction（不得改 preedit / Slot 0）----
        let prediction = if let Some(text) = prediction_text.as_deref() {
            let (data, len) = push_str(&mut self.string_arena, text);
            let mode = if state.prediction_accept_mode == 0 {
                AURI_PRED_PHRASE
            } else {
                state.prediction_accept_mode
            };
            self.prediction = auri_prediction_t {
                size: mem::size_of::<auri_prediction_t>() as u32,
                // 与 candidates._reserved0 同语义，便于无候选页时仍可读角标。
                _reserved0: u32::from(state.enhancement_provenance.as_u8()),
                text: mk_string(data, len),
                accept_mode: mode,
                _pad: 0,
            };
            &self.prediction as *const auri_prediction_t
        } else {
            ptr::null()
        };

        // ---- 7b. ROW3 SuggestionBank → suggestions[5] ----
        let any_suggestion = suggestion_texts.iter().any(|s| s.is_some());
        let (suggestions_ptr, suggestion_count) = if any_suggestion {
            self.suggestion_items.reserve(5);
            for slot in &suggestion_texts {
                if let Some(t) = slot.as_deref() {
                    let (data, len) = push_str(&mut self.string_arena, t);
                    self.suggestion_items.push(mk_string(data, len));
                } else {
                    self.suggestion_items.push(mk_string(ptr::null(), 0));
                }
            }
            (
                self.suggestion_items.as_ptr(),
                self.suggestion_items.len() as auri_len_t,
            )
        } else {
            (ptr::null(), 0)
        };

        // ---- 8. 组装帧 ----
        self.frame = auri_output_t {
            size: mem::size_of::<auri_output_t>() as u32,
            disposition,
            preedit,
            candidates,
            commit,
            epoch: &self.epoch as *const auri_epoch_t,
            mode,
            error,
            frame_id: paint.frame_id,
            execution_state: paint.execution_state,
            lock_obs: paint.lock_obs,
            prediction,
            suggestions: suggestions_ptr,
            suggestion_count,
            _pad_suggestions: 0,
        };

        &self.frame as *const auri_output_t
    }
}

/// 把字符串字节追加到 arena，返回 `(数据指针, 字节长度)`。
///
/// 调用方必须保证：本帧 render 期间 `string_arena` 已 reserve 到总字节数，
/// 追加不触发 realloc，返回指针在本帧内稳定。
unsafe fn push_str(arena: &mut Vec<u8>, s: &str) -> (*const u8, u32) {
    let off = arena.len();
    arena.extend_from_slice(s.as_bytes());
    (arena.as_ptr().add(off), s.len() as u32)
}

/// 构造 arena 借用的 `auri_string_t`（所有权由「Runtime 分配 → Runtime 持有」位置约定决定；
/// 宿主 MUST NOT free。`_reserved0` 恒为 0）。
fn mk_string(data: *const u8, len: u32) -> auri_string_t {
    auri_string_t {
        size: mem::size_of::<auri_string_t>() as u32,
        _reserved0: 0,
        data,
        len,
        _pad_tail: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::AURI_EXEC_COMPLETE;
    use kernel::foundation::candidate::{
        Candidate, CandidateProvenance, CandidateSource, MatchQuality,
    };

    /// arena render → 读取 → 复用 render 的往返：验证零分配复用正确、无泄漏/双释放。
    #[test]
    fn arena_render_roundtrip() {
        unsafe {
            let state = FrameState {
                candidates: vec![
                    Candidate {
                        text: "你好".into(),
                        weight: 1.0,
                        source: CandidateSource::Viterbi,
                        match_quality: MatchQuality::Exact,
                        table_tier: None,
                        consumed_syllable_count: 2,
                        word_count: 1,
                        consumed_end: 5,
                        head_end: 0,
                        head_chars: 0,
                        has_multi_char_word: false,
                        singles_confident: false,
                        display_label: Some("1".into()),
                        reading: Some("nǐhǎo".into()),
                        provenance: CandidateProvenance::Lexical,
                        syllable_ends: Vec::new(),
                        sentence_axis: Default::default(),
                    },
                    Candidate {
                        text: "世界".into(),
                        weight: 0.9,
                        source: CandidateSource::Viterbi,
                        match_quality: MatchQuality::Exact,
                        table_tier: None,
                        consumed_syllable_count: 2,
                        word_count: 1,
                        consumed_end: 5,
                        head_end: 0,
                        head_chars: 0,
                        has_multi_char_word: false,
                        singles_confident: false,
                        display_label: None,
                        reading: None,
                        provenance: CandidateProvenance::Lexical,
                        syllable_ends: Vec::new(),
                        sentence_axis: Default::default(),
                    },
                ],
                preedit: Some("nihao".into()),
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();

            let paint = |seq| FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: seq,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: seq as u64 + 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Simplified,
            };
            let frame = arena.render(0, 0, 0, &state, &paint(0));
            let out = &*frame;
            assert!(!out.candidates.is_null());
            assert!(!out.preedit.is_null());

            let p = &*out.preedit;
            assert_eq!(p.num_spans, 1);
            assert_eq!(p.span_stride, mem::size_of::<auri_span_t>() as u32);
            assert!(!p.spans.is_null());
            let span = &*(p.spans as *const auri_span_t);
            assert_eq!(span.style, AURI_SPAN_STYLE_UNDERLINE_DOTTED);
            assert_eq!(span.start, 0);
            assert_eq!(span.end, 5);

            let c = &*out.candidates;
            assert_eq!(c.num, 2);
            assert_eq!(c.item_stride, mem::size_of::<auri_candidate_t>() as u32);
            assert_eq!(c.highlighted, AURI_NO_HIGHLIGHT);

            let first = &*(c.items as *const auri_candidate_t);
            let text = core::slice::from_raw_parts(first.text.data, first.text.len as usize);
            assert_eq!(text, "你好".as_bytes());
            let label = core::slice::from_raw_parts(first.label.data, first.label.len as usize);
            assert_eq!(label, "1".as_bytes());
            let second = &*(c.items as *const auri_candidate_t).add(1);
            assert_eq!(second.label.len, 0);

            // §6.4/§6.5：整词命中 → `reading` 与 text/label 同 arena 借用；
            // 组合路径（第二个候选）→ 零长串（非空指针），宿主 MUST NOT free。
            let reading =
                core::slice::from_raw_parts(first.reading.data, first.reading.len as usize);
            assert_eq!(reading, "nǐhǎo".as_bytes());
            assert_eq!(second.reading.len, 0, "无读音必须物化为零长串");
            assert!(!second.reading.data.is_null(), "零长串 data 仍指向 arena");

            let pre = &*out.preedit;
            let ptext = core::slice::from_raw_parts(pre.text.data, pre.text.len as usize);
            assert_eq!(ptext, "nihao".as_bytes());
            // REQ-2：帧内 `cursor` 是**逻辑**光标（组合编辑位），写入宿主的
            // 物理 cursor_pos 由适配层固定为 0，候选框因此钉在组合起始。
            // 本用例未显式设置 caret → 0（preedit 首字符处）。
            assert_eq!(
                pre.cursor, 0,
                "preedit cursor carried in the frame is the logical caret"
            );

            // REQ-2：显式设置逻辑光标后必须原样投影（行内编辑位置）。
            let mut moved = state.clone();
            moved.preedit_caret = 2;
            let frame_moved = arena.render(0, 0, 0, &moved, &paint(4));
            let pre_moved = &*(*frame_moved).preedit;
            assert_eq!(
                pre_moved.cursor, 2,
                "FrameState.preedit_caret 必须投影到 auri_preedit_t.cursor"
            );

            // 越界 caret 必须钳制到 preedit 长度，不得越界。
            let mut over = state.clone();
            over.preedit_caret = 999;
            let frame_over = arena.render(0, 0, 0, &over, &paint(5));
            let pre_over = &*(*frame_over).preedit;
            assert_eq!(pre_over.cursor, 5, "caret 越界应钳制到 preedit 长度");

            // 复用 render：空帧覆盖，验证缓冲复用（无泄漏；FrameArena drop 回收 Vec）
            let empty = FrameState::default();
            let frame2 = arena.render(0, 0, 0, &empty, &paint(1));
            assert!((*frame2).candidates.is_null());
            assert!((*frame2).preedit.is_null());
            assert!((*frame2).commit.is_null());

            // 零分配验证：同规模再次 render 后 capacity 不增长（缓冲被复用，无 realloc）
            let cap_str = arena.string_arena.capacity();
            let cap_items = arena.candidate_items.capacity();
            let _ = arena.render(0, 0, 0, &state, &paint(2));
            let _ = arena.render(0, 0, 0, &state, &paint(3));
            assert_eq!(
                arena.string_arena.capacity(),
                cap_str,
                "string_arena 不应 realloc"
            );
            assert_eq!(
                arena.candidate_items.capacity(),
                cap_items,
                "candidate_items 不应 realloc"
            );
        }
    }

    #[test]
    fn enhancement_paint_omits_commit() {
        unsafe {
            let state = FrameState {
                commit: Some("上屏".into()),
                preedit: Some("shang".into()),
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let mut paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 1,
                monotonic_seq: 1,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: 2,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Simplified,
            };
            let sync = &*arena.render(1, 0, 0, &state, &paint);
            assert!(!sync.commit.is_null());

            paint.omit_commit = true;
            paint.frame_id = 3;
            let ready = &*arena.render(1, 0, 0, &state, &paint);
            assert!(ready.commit.is_null());
            assert!(!ready.preedit.is_null());
        }
    }

    #[test]
    fn preedit_surfaces_project_to_reserved1() {
        use crate::abi::{
            preedit_surfaces_for_kind, AURI_PREEDIT_KIND_CONTINUATION_HOLD,
            AURI_PREEDIT_KIND_TEXT, AURI_PREEDIT_SURFACE_PANEL_AUX,
            AURI_PREEDIT_SURFACE_PANEL_COMPOSITION,
        };
        assert_eq!(
            preedit_surfaces_for_kind(AURI_PREEDIT_KIND_TEXT, true),
            AURI_PREEDIT_SURFACE_PANEL_COMPOSITION
        );
        assert_eq!(
            preedit_surfaces_for_kind(AURI_PREEDIT_KIND_CONTINUATION_HOLD, true),
            AURI_PREEDIT_SURFACE_PANEL_AUX
        );
        unsafe {
            let text_surfaces = preedit_surfaces_for_kind(AURI_PREEDIT_KIND_TEXT, true);
            let state = FrameState {
                preedit: Some("ni".into()),
                preedit_kind: AURI_PREEDIT_KIND_TEXT,
                preedit_surfaces: text_surfaces,
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: 1,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Simplified,
            };
            let frame = arena.render(0, 0, 0, &state, &paint);
            let pre = &*(*frame).preedit;
            assert_eq!(pre._reserved0, AURI_PREEDIT_KIND_TEXT);
            assert_eq!(pre._reserved1, AURI_PREEDIT_SURFACE_PANEL_COMPOSITION);
        }
    }

    #[test]
    fn active_segment_span_is_solid() {
        unsafe {
            let state = FrameState {
                preedit: Some("你好世界".into()),
                preedit_spans: vec![(0, "你好".len() as u32, AURI_SPAN_STYLE_UNDERLINE_SOLID)],
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: 1,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Simplified,
            };
            let frame = arena.render(0, 0, 0, &state, &paint);
            let marked = &*(*frame).preedit;
            assert_eq!(marked.num_spans, 1);
            let active = &*(marked.spans as *const auri_span_t);
            assert_eq!(active.style, AURI_SPAN_STYLE_UNDERLINE_SOLID);
            assert_eq!(active.start, 0);
            assert_eq!(active.end, "你好".len() as u32);
        }
    }

    #[test]
    fn uncovered_tail_span_stays_dim() {
        unsafe {
            let text = "dan'yu'an";
            let tail = (text.len() - "an".len()) as u32;
            let state = FrameState {
                preedit: Some(text.into()),
                preedit_spans: vec![
                    (0, text.len() as u32, AURI_SPAN_STYLE_UNDERLINE_DOTTED),
                    (tail, text.len() as u32, AURI_SPAN_STYLE_DIM),
                ],
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: 1,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Simplified,
            };
            let frame = arena.render(0, 0, 0, &state, &paint);
            let marked = &*(*frame).preedit;
            assert_eq!(marked.num_spans, 2);
            let spans = std::slice::from_raw_parts(marked.spans as *const auri_span_t, 2);
            assert_eq!(spans[0].style, AURI_SPAN_STYLE_UNDERLINE_DOTTED);
            assert_eq!(spans[1].style, AURI_SPAN_STYLE_DIM);
            assert_eq!(spans[1].start, tail);
            assert_eq!(&text[spans[1].start as usize..spans[1].end as usize], "an");
        }
    }

    #[test]
    fn composing_pinyin_stays_when_preedit_is_the_sentence() {
        unsafe {
            let state = FrameState {
                preedit: Some("你好世界".into()),
                composing: Some("nihaoshijie".into()),
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: 1,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Simplified,
            };
            let frame = arena.render(0, 0, 0, &state, &paint);
            let marked = &*(*frame).preedit;
            let shown = std::slice::from_raw_parts(marked.text.data, marked.text.len as usize);
            let raw =
                std::slice::from_raw_parts(marked.composing.data, marked.composing.len as usize);
            assert_eq!(shown, "你好世界".as_bytes());
            assert_eq!(raw, b"nihaoshijie");
        }
    }

    #[test]
    fn traditional_paint_converts_commit_and_candidates() {
        unsafe {
            let state = FrameState {
                commit: Some("中国".into()),
                preedit: Some("nihao".into()),
                candidates: vec![Candidate {
                    text: "学习".into(),
                    weight: 1.0,
                    source: CandidateSource::Viterbi,
                    match_quality: MatchQuality::Exact,
                        table_tier: None,
                    consumed_syllable_count: 2,
                    word_count: 1,
                    consumed_end: 5,
                    head_end: 0,
                    head_chars: 0,
                    has_multi_char_word: false,
                    singles_confident: false,
                    display_label: Some("门".into()),
                    // 纯带调拼音：字表无命中，Traditional 下仍恒等。
                    reading: Some("xuéxí".into()),
                    provenance: CandidateProvenance::Lexical,
                    syllable_ends: Vec::new(),
                    sentence_axis: Default::default(),
                }],
                highlighted: Some(0),
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: 0,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Traditional,
            };
            let out = &*arena.render(0, 0, 0, &state, &paint);
            let commit = &*out.commit;
            let ctext = core::slice::from_raw_parts(commit.text.data, commit.text.len as usize);
            assert_eq!(ctext, "中國".as_bytes());
            let first = &*((*out.candidates).items as *const auri_candidate_t);
            let text = core::slice::from_raw_parts(first.text.data, first.text.len as usize);
            assert_eq!(text, "學習".as_bytes());
            let label = core::slice::from_raw_parts(first.label.data, first.label.len as usize);
            assert_eq!(label, "門".as_bytes());
            let reading =
                core::slice::from_raw_parts(first.reading.data, first.reading.len as usize);
            assert_eq!(reading, "xuéxí".as_bytes(), "纯拼音读音经字表仍恒等");
            let pre = &*out.preedit;
            let ptext = core::slice::from_raw_parts(pre.text.data, pre.text.len as usize);
            assert_eq!(ptext, "nihao".as_bytes());
        }
    }

    #[test]
    fn traditional_paint_converts_inline_fuzzy_reading() {
        unsafe {
            let state = FrameState {
                candidates: vec![Candidate {
                    text: "随时".into(),
                    weight: 1.0,
                    source: CandidateSource::Viterbi,
                    match_quality: MatchQuality::Fuzzy,
                    table_tier: None,
                    consumed_syllable_count: 2,
                    word_count: 1,
                    consumed_end: 7,
                    head_end: 0,
                    head_chars: 0,
                    has_multi_char_word: true,
                    singles_confident: false,
                    display_label: None,
                    // 面板把内嵌读音当候选文案；繁体输出须与 text 同脚本。
                    reading: Some("随(suí)时".into()),
                    provenance: CandidateProvenance::Lexical,
                    syllable_ends: Vec::new(),
                    sentence_axis: Default::default(),
                }],
                highlighted: Some(0),
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: 0,
                page: 0,
                candidate_total: 1,
                page_size: 5,
                frame_id: 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Traditional,
            };
            let out = &*arena.render(0, 0, 0, &state, &paint);
            let first = &*((*out.candidates).items as *const auri_candidate_t);
            let text = core::slice::from_raw_parts(first.text.data, first.text.len as usize);
            assert_eq!(text, "隨時".as_bytes());
            let reading =
                core::slice::from_raw_parts(first.reading.data, first.reading.len as usize);
            assert_eq!(
                reading,
                "隨(suí)時".as_bytes(),
                "模糊内嵌读音须与候选词同脚本"
            );
        }
    }

    /// §6.5 硬要求：`reading` 字节数 MUST 在 `reserve(total)` 内计入。
    ///
    /// 漏计的后果是写入期间 `string_arena` realloc —— 已发出的 `data` 指针
    /// 全部失效。本用例在**冷** arena 上断言每个字符串的 `data` 恰好等于
    /// 「最终缓冲区基址 + 推入顺序偏移」：只要中途发生 realloc，先推入的
    /// 指针就会指向已释放的旧缓冲区，偏移断言必然失败。
    #[test]
    fn candidate_reading_is_counted_in_reserve_no_realloc() {
        unsafe {
            let state = FrameState {
                candidates: vec![
                    Candidate::new("中国", 1.0, CandidateSource::Viterbi, 2)
                        .with_display_label("1")
                        .with_reading("zhōngguó"),
                    // 组合路径：无读音 → 零长串（不占字节，但仍须推入）。
                    Candidate::new("中", 0.9, CandidateSource::Viterbi, 1).with_display_label("2"),
                ],
                ..FrameState::default()
            };
            let mut arena = FrameArena::new();
            let paint = FramePaint {
                sid: 1,
                context_generation: 0,
                composition_generation: 0,
                monotonic_seq: 0,
                page: 0,
                candidate_total: 0,
                page_size: 0,
                frame_id: 1,
                execution_state: AURI_EXEC_COMPLETE,
                lock_obs: 0,
                omit_commit: false,
                output_script: OutputScript::Simplified,
            };
            let out = &*arena.render(0, 0, 0, &state, &paint);

            // 冷启动：capacity 必须一次 reserve 到含 reading 的总字节数
            // （6 + 1 + 10 + 3 + 1 + 0 = 21），此后写入期间不得再增长。
            let base = arena.string_arena.as_ptr() as usize;
            assert_eq!(arena.string_arena.len(), 21);
            assert!(
                arena.string_arena.capacity() >= 21,
                "reading 字节未计入 reserve ⇒ 写入期间会 realloc"
            );

            let items = (*out.candidates).items as *const auri_candidate_t;
            let first = &*items;
            let second = &*items.add(1);
            // 偏移断言（推入顺序：c0.text, c0.label, c0.reading, c1.text, c1.label, c1.reading）
            assert_eq!(first.text.data as usize, base);
            assert_eq!(first.label.data as usize, base + 6);
            assert_eq!(first.reading.data as usize, base + 7);
            assert_eq!(second.text.data as usize, base + 17);
            assert_eq!(second.label.data as usize, base + 20);
            assert_eq!(second.reading.data as usize, base + 21);

            let r0 = core::slice::from_raw_parts(first.reading.data, first.reading.len as usize);
            assert_eq!(r0, "zhōngguó".as_bytes());
            assert_eq!(second.reading.len, 0);
        }
    }
}
