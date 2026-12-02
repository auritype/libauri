//! Scheduler tests (R3 split). Test names are unchanged.
//!
//! Shared fixtures/mocks/helpers live here; topic modules only hold `#[test]` fns.

use crate::runtime::scheduler::*;

mod async_tests;
mod candidate;
mod commit;
mod learning;
mod page;
mod projection;
mod table;

use crate::foundation::syllables::{build_syllable_trie, split_syllables, SyllableTrie};

use crate::protocol::capability::Constraints;

use crate::protocol::event::{CaretCoordinateSpace, CaretPosition, KeyEvent, KeyModifiers};

use crate::protocol::frame::VisualCommitFocus;

use crate::protocol::stage::{
    DecodeService, EmojiHit, InputHistoryService, LatencySink, NgramFallback, PersonalSuggestion,
    PhoneticOps, PrefixCompletion, PrefixCompletionSource, SegmentedPinyin,
};

#[derive(Default)]
struct Recorder {
    committed: Mutex<Vec<String>>,
    cleared: Mutex<Vec<u64>>,
    user_words: Mutex<Vec<(String, String, u32)>>,
    /// 统一观察点快照同步次数（set_current_snapshot(Some(..))）
    snapshot_syncs: Mutex<usize>,
    /// 最后一次同步到 PresentSink 的快照 revision（验证 revision++ 后是否刷新）
    last_snap_revision: Mutex<Option<u64>>,
    /// 保活 AI 接收端，避免 Scheduler 投递 AI 请求时 send 失败。
    _ai_rx: Mutex<Option<std::sync::mpsc::Receiver<EnhancementJob>>>,
    /// REQ-2：每次发布到 PresentSink 的组合内逻辑光标。
    carets: Mutex<Vec<usize>>,
    /// ←/→ 选词：每次发布到 PresentSink 的页内高亮下标。
    highlights: Mutex<Vec<Option<u32>>>,
    /// 每次呈现的候选 (文本, 读音)。按下带读音，抬起重画必须仍带读音。
    shown: Mutex<Vec<Vec<(String, Option<String>)>>>,
    /// RFC R1：每次交给宿主 preedit 的待确认续写文本。
    hold_shown: Mutex<Vec<String>>,
    /// RFC R1：宿主 preedit 清除次数。
    hold_cleared: Mutex<usize>,
    /// ROW3 prefix-completion queries (prefix, n, exclude).
    prefix_queries: Mutex<Vec<(String, usize, Vec<String>)>>,
    /// ROW3 个人层线索（每次查库时调度器交给解码器的 `personal`）。
    prefix_personal: Mutex<Vec<Vec<PersonalSuggestion>>>,
    /// ROW3 上文（每次查库时调度器交给解码器的 `context`）。
    prefix_context: Mutex<Vec<Vec<String>>>,
}

/// Test view of a cloud continuation job (text fields + request id).
struct ContReq {
    left: String,
    right: String,
    task_context: String,
    request_id: ContinuationRequestId,
    continuation_config: crate::protocol::config::AiContinuationConfig,
}

/// `Some` iff `job` is a cloud `Continuation` payload.
fn as_continuation(job: EnhancementJob) -> Option<ContReq> {
    match job {
        CloudJob {
            payload:
                CloudPayload::Continuation {
                    left,
                    right,
                    task_context,
                    request_id,
                    continuation_config,
                    ..
                },
            ..
        } => Some(ContReq {
            left,
            right,
            task_context,
            request_id,
            continuation_config,
        }),
        _ => None,
    }
}

struct MockDecode {
    rec: Arc<Recorder>,
    trie: SyllableTrie,
}

/// 输入历史 mock：记录写入 + 可预置前缀线索。
#[derive(Default)]
struct MockHistory {
    writes: Mutex<Vec<(String, String)>>,
    queries: Mutex<Vec<String>>,
    hints: Mutex<Vec<PersonalSuggestion>>,
}

impl InputHistoryService for MockHistory {
    fn record(&self, key: &str, surface: &str, _now_ms: u64) {
        self.writes
            .lock()
            .unwrap()
            .push((key.to_string(), surface.to_string()));
    }
    fn inject(&self, _query: &str, _candidates: &mut Vec<Candidate>) {}
    fn len(&self) -> usize {
        // 非空：让调度器的「空历史快路径」不挡掉本 mock 的查询观察点。
        1
    }
    fn suggest_prefix_scoped(
        &self,
        _scheme: crate::protocol::mode::InputScheme,
        query: &str,
        _limit: usize,
    ) -> Vec<PersonalSuggestion> {
        self.queries.lock().unwrap().push(query.to_string());
        self.hints.lock().unwrap().clone()
    }
}

impl MockDecode {
    fn load_dict(&self, _path: &str) -> Result<(), String> {
        Ok(())
    }
    fn load_lexicons(&self, _root: &str) -> Result<(), String> {
        Ok(())
    }
    fn entry_count(&self) -> usize {
        0
    }
    fn query_char(&self, syl: &str) -> Vec<Candidate> {
        match syl {
            "shan" => vec![
                Candidate::new("山", 100.0, CandidateSource::Jianpin, 1),
                Candidate::new("善", 90.0, CandidateSource::Jianpin, 1),
            ],
            "zhen" => vec![
                Candidate::new("真", 100.0, CandidateSource::Jianpin, 1),
                Candidate::new("针", 90.0, CandidateSource::Jianpin, 1),
                Candidate::new("镇", 80.0, CandidateSource::Jianpin, 1),
            ],
            _ => Vec::new(),
        }
    }
    fn decode(
        &self,
        req: &DecodeRequest,
        _cfg: &CoreConfig,
        _context: &[String],
    ) -> Vec<Candidate> {
        if req.preedit == "nihoa" {
            vec![Candidate::new("你好", 10.0, CandidateSource::Correction, 2)
                .with_consumed_end(req.preedit.len())
                .with_word_count(1)
                .with_multi_char_word(true)]
        } else if req.preedit == "nihaoxxx" || req.preedit == "uuuuuuuuuu" {
            vec![
                Candidate::new("你好xxx", 10.0, CandidateSource::Viterbi, 2)
                    .with_consumed_end(req.preedit.len())
                    .with_word_count(1),
                Candidate::new("你好", 9.0, CandidateSource::Viterbi, 2)
                    .with_consumed_end(5)
                    .with_word_count(1)
                    .with_multi_char_word(true),
            ]
        } else if req.preedit == "shanzhen" {
            vec![
                Candidate::new("山珍", 100.0, CandidateSource::Viterbi, 2)
                    .with_consumed_end(8)
                    .with_word_count(1)
                    .with_multi_char_word(true),
                Candidate::new("山镇", 95.0, CandidateSource::Viterbi, 2)
                    .with_consumed_end(8)
                    .with_word_count(1)
                    .with_multi_char_word(true),
                Candidate::new("山", 90.0, CandidateSource::Jianpin, 1)
                    .with_consumed_end(4)
                    .with_word_count(1),
                Candidate::new("善", 85.0, CandidateSource::Jianpin, 1)
                    .with_consumed_end(4)
                    .with_word_count(1),
            ]
        } else if req.preedit == "shen" {
            vec![Candidate::new("深", 1.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(4)
                .with_word_count(1)]
        } else if req.preedit == "shuiyuan" {
            vec![Candidate::new("随缘", 1.0, CandidateSource::Viterbi, 2)
                .with_consumed_end(8)
                .with_word_count(1)
                .with_multi_char_word(true)
                .with_reading("(suí yuán)")]
        } else if req.preedit == "zhen" {
            vec![
                Candidate::new("真", 100.0, CandidateSource::Jianpin, 1)
                    .with_consumed_end(4)
                    .with_word_count(1),
                Candidate::new("针", 90.0, CandidateSource::Jianpin, 1)
                    .with_consumed_end(4)
                    .with_word_count(1),
                Candidate::new("镇", 80.0, CandidateSource::Jianpin, 1)
                    .with_consumed_end(4)
                    .with_word_count(1),
            ]
        } else if req.preedit == "gu" {
            // 故意把「股」放在最后：验证已知搭配 A股 会被提到第一，而不是
            // 只靠解码器原始顺序。
            vec![
                Candidate::new("古", 100.0, CandidateSource::Viterbi, 1)
                    .with_consumed_end(2)
                    .with_word_count(1),
                Candidate::new("故", 90.0, CandidateSource::Viterbi, 1)
                    .with_consumed_end(2)
                    .with_word_count(1),
                Candidate::new("股", 80.0, CandidateSource::Viterbi, 1)
                    .with_consumed_end(2)
                    .with_word_count(1),
            ]
        } else if req.preedit == "fenxi" {
            // 「芬西」在前，验证已知搭配「分析AI」会被提到第一。
            vec![
                Candidate::new("芬西", 100.0, CandidateSource::Viterbi, 2)
                    .with_consumed_end(5)
                    .with_word_count(1)
                    .with_multi_char_word(true),
                Candidate::new("分析", 80.0, CandidateSource::Viterbi, 2)
                    .with_consumed_end(5)
                    .with_word_count(1)
                    .with_multi_char_word(true),
            ]
        } else if req.preedit == "fenxiai" {
            vec![
                Candidate::new("分析爱", 100.0, CandidateSource::Viterbi, 3)
                    .with_consumed_end(7)
                    .with_word_count(2)
                    .with_multi_char_word(true),
                Candidate::new("分喜爱", 80.0, CandidateSource::Viterbi, 3)
                    .with_consumed_end(7)
                    .with_word_count(2)
                    .with_multi_char_word(true),
            ]
        } else if req.preedit == "nihao" {
            vec![Candidate::new("你好", 100.0, CandidateSource::Viterbi, 2)
                .with_consumed_end(5)
                .with_word_count(1)
                .with_multi_char_word(true)]
        } else if req.preedit == "gaoxing" || req.preedit == "gao'xing" {
            vec![Candidate::new("高兴", 100.0, CandidateSource::Viterbi, 2)
                .with_consumed_end(7)
                .with_word_count(1)
                .with_multi_char_word(true)]
        } else if req.preedit == "gao" {
            vec![Candidate::new("高", 100.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(3)
                .with_word_count(1)]
        } else if req.preedit == "zhong" {
            vec![Candidate::new("中", 100.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(5)
                .with_word_count(1)]
        } else if req.preedit == "hong" {
            vec![Candidate::new("红", 100.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(4)
                .with_word_count(1)]
        } else if req.preedit == "wangluo" {
            vec![Candidate::new("网络", 100.0, CandidateSource::Viterbi, 2)
                .with_consumed_end(7)
                .with_word_count(1)
                .with_multi_char_word(true)]
        } else if req.preedit == "pan" {
            vec![Candidate::new("盘", 100.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(3)
                .with_word_count(1)]
        } else if req.preedit == "xu" {
            vec![Candidate::new("恤", 100.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(2)
                .with_word_count(1)]
        } else if req.preedit == "a" {
            vec![Candidate::new("啊", 100.0, CandidateSource::Viterbi, 1)
                .with_consumed_end(1)
                .with_word_count(1)]
        } else if req.preedit == "macos" {
            // 故意让整串小写视图可解，验证 camelCase 的连续大写会压掉纯拼音候选。
            vec![Candidate::new("马超是", 100.0, CandidateSource::Viterbi, 3)
                .with_consumed_end(5)
                .with_word_count(3)
                .with_multi_char_word(true)]
        } else if req.preedit == "ebay" {
            // 单字母前缀的 camelCase 也不应让纯拼音抢占原文。
            vec![Candidate::new("饿百", 100.0, CandidateSource::Viterbi, 2)
                .with_consumed_end(4)
                .with_word_count(2)
                .with_multi_char_word(true)]
        } else {
            Vec::new()
        }
    }
    fn expand_abbrev_wholes(
        &self,
        abbrev: &str,
        exclude: &[String],
        limit: usize,
    ) -> Vec<Candidate> {
        if abbrev != "js" || limit == 0 {
            return Vec::new();
        }
        ["结束语", "金属", "竞赛", "计算"]
            .into_iter()
            .filter(|t| !exclude.iter().any(|e| e == t))
            .take(limit)
            .enumerate()
            .map(|(i, text)| {
                Candidate::new(
                    text.to_string(),
                    50.0 - i as f32,
                    CandidateSource::Jianpin,
                    abbrev.len(),
                )
                .with_word_count(1)
                .with_consumed_end(abbrev.len())
                .with_multi_char_word(true)
            })
            .collect()
    }
    fn query_pinyin_prefix_completions(
        &self,
        prefix: &str,
        n: usize,
        exclude: &[String],
        personal: &[PersonalSuggestion],
        context: &[String],
    ) -> Vec<PrefixCompletion> {
        self.rec
            .prefix_queries
            .lock()
            .unwrap()
            .push((prefix.to_string(), n, exclude.to_vec()));
        self.rec
            .prefix_personal
            .lock()
            .unwrap()
            .push(personal.to_vec());
        self.rec
            .prefix_context
            .lock()
            .unwrap()
            .push(context.to_vec());
        let normalized: String = prefix.chars().filter(|c| *c != '\'').collect();
        if normalized != "gaoxing" || n == 0 {
            return Vec::new();
        }
        let codes = ["gaoxingdi", "gaoxingqilai"];
        ["高兴地", "高兴起来"]
            .into_iter()
            .enumerate()
            .filter(|(i, t)| !exclude.iter().any(|e| e == t) && *i < codes.len())
            .take(n)
            .map(|(i, t)| PrefixCompletion {
                text: t.to_string(),
                code: codes[i].to_string(),
                score: 90.0 - i as f32,
                source: PrefixCompletionSource::Lexicon,
            })
            .collect()
    }
    fn estimate_syllables(&self, input: &str) -> usize {
        split_syllables(&self.trie, input).len()
    }
    fn bigram_fallback(&self) -> Option<Arc<dyn NgramFallback>> {
        None
    }
    fn split_syllables(&self, input: &str) -> Vec<String> {
        split_syllables(&self.trie, input)
    }
    fn apply_config(&self, _cfg: &CoreConfig) {}
    fn set_user_dict_path(&self, _dir: &str) {}
    fn flush_user_dict(&self) -> Result<(), String> {
        Ok(())
    }
    fn add_user_word(&self, pinyin: &str, text: &str, freq: u32) {
        self.rec
            .user_words
            .lock()
            .unwrap()
            .push((pinyin.to_string(), text.to_string(), freq));
    }
    fn remove_user_word(&self, _text: &str) -> bool {
        false
    }
    fn user_words_exact(&self, pinyin: &str) -> Vec<(String, u32)> {
        self.rec
            .user_words
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _, _)| p == pinyin)
            .map(|(_, text, weight)| (text.clone(), *weight))
            .collect()
    }
}

struct MockPresent {
    rec: Arc<Recorder>,
}

impl MockPresent {
    fn note_shown(&self, candidates: &[Candidate]) {
        let rows = candidates
            .iter()
            .map(|c| (c.text.clone(), c.reading.clone()))
            .collect();
        self.rec.shown.lock().unwrap().push(rows);
    }
}


impl DecodeService for MockDecode {
    fn load_dict(&self, path: &str) -> Result<(), String> {
        MockDecode::load_dict(self, path)
    }

    fn load_lexicons(&self, root: &str) -> Result<(), String> {
        MockDecode::load_lexicons(self, root)
    }

    fn entry_count(&self) -> usize {
        MockDecode::entry_count(self)
    }

    fn decode(&self, req: &DecodeRequest, cfg: &CoreConfig, context: &[String]) -> Vec<Candidate> {
        MockDecode::decode(self, req, cfg, context)
    }

    fn apply_config(&self, cfg: &CoreConfig) {
        MockDecode::apply_config(self, cfg)
    }

    fn set_user_dict_path(&self, dir: &str) {
        MockDecode::set_user_dict_path(self, dir)
    }

    fn flush_user_dict(&self) -> Result<(), String> {
        MockDecode::flush_user_dict(self)
    }
}

impl PhoneticOps for MockDecode {
    fn query_char(&self, syl: &str) -> Vec<Candidate> {
        MockDecode::query_char(self, syl)
    }

    fn expand_abbrev_wholes(
        &self,
        abbrev: &str,
        exclude: &[String],
        limit: usize,
    ) -> Vec<Candidate> {
        MockDecode::expand_abbrev_wholes(self, abbrev, exclude, limit)
    }

    fn query_pinyin_prefix_completions(
        &self,
        prefix: &str,
        n: usize,
        exclude: &[String],
        personal: &[PersonalSuggestion],
        context: &[String],
    ) -> Vec<PrefixCompletion> {
        MockDecode::query_pinyin_prefix_completions(self, prefix, n, exclude, personal, context)
    }

    fn estimate_syllables(&self, input: &str) -> usize {
        MockDecode::estimate_syllables(self, input)
    }

    fn bigram_fallback(&self) -> Option<Arc<dyn NgramFallback>> {
        MockDecode::bigram_fallback(self)
    }

    fn split_syllables(&self, input: &str) -> Vec<String> {
        MockDecode::split_syllables(self, input)
    }

    fn add_user_word(&self, pinyin: &str, text: &str, freq: u32) {
        MockDecode::add_user_word(self, pinyin, text, freq)
    }

    fn remove_user_word(&self, text: &str) -> bool {
        MockDecode::remove_user_word(self, text)
    }

    fn user_words_exact(&self, pinyin: &str) -> Vec<(String, u32)> {
        MockDecode::user_words_exact(self, pinyin)
    }
}

impl PresentSink for MockPresent {
    /// REQ-2：记录发布的逻辑光标，用于验证方向键路径确实回写帧。
    fn set_preedit_caret(&self, caret_bytes: usize) {
        self.rec.carets.lock().unwrap().push(caret_bytes);
    }
    fn set_highlighted(&self, index: Option<u32>) {
        self.rec.highlights.lock().unwrap().push(index);
    }
    fn send_commit(&self, text: String, _epoch: u64) {
        self.rec.committed.lock().unwrap().push(text);
    }
    fn send_ghost_adoption_commit(&self, text: String, _epoch: u64) {
        self.rec.committed.lock().unwrap().push(text);
    }
    fn send_input_mode(&self, _is_direct: bool, _epoch: u64) {}
    fn send_ghost_text(&self, _text: String, _c: f32, _s: bool, _epoch: u64) {}
    fn clear(&self, epoch: u64) {
        self.rec.cleared.lock().unwrap().push(epoch);
    }
    fn clear_ghost(&self, _epoch: u64) {}
    fn show_continuation_hold(&self, text: &str, _epoch: u64) {
        self.rec.hold_shown.lock().unwrap().push(text.to_string());
    }
    fn clear_continuation_hold(&self, _epoch: u64) {
        *self.rec.hold_cleared.lock().unwrap() += 1;
    }
    fn fast_freeze(&self, candidates: Vec<Candidate>, _epoch: u64, _preedit: String) {
        self.note_shown(&candidates);
    }
    fn fast_freeze_with_flag(
        &self,
        candidates: Vec<Candidate>,
        _epoch: u64,
        _preedit: String,
        _flag: UpdateFlag,
    ) {
        self.note_shown(&candidates);
    }
    fn refine_append(&self, _ai: Vec<Candidate>, _epoch: u64, _latency_ms: u64) {}
    fn refine_append_stamped(
        &self,
        _ai: Vec<Candidate>,
        _epoch: u64,
        _latency_ms: u64,
        _stamp: Option<ResultStamp>,
    ) {
    }
    fn page_lock(&self, _epoch: u64) {}
    fn set_current_snapshot(&self, snapshot: Option<ApplicabilitySnapshot>) {
        if let Some(s) = &snapshot {
            *self.rec.last_snap_revision.lock().unwrap() = Some(s.revision.0);
        }
        if snapshot.is_some() {
            *self.rec.snapshot_syncs.lock().unwrap() += 1;
        }
    }
    fn set_config(&self, _config: MergerConfig) {}
    fn set_focus_locked(&self, _locked: bool) {}
    fn is_focus_locked(&self) -> bool {
        false
    }
    fn last_commit_focus(&self) -> VisualCommitFocus {
        VisualCommitFocus::StableSlot
    }
    fn present_frame_acked(&self, _id: u64) {}
}

/// 可观察的输入历史桩。
struct MockInputHistory {
    recorded: Mutex<Vec<(String, String)>>,
    entries: Mutex<Vec<(String, String)>>,
    dismissed: Mutex<Vec<(String, String)>>,
}

impl MockInputHistory {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::new(Vec::new()),
            entries: Mutex::new(Vec::new()),
            dismissed: Mutex::new(Vec::new()),
        })
    }
}

impl crate::protocol::stage::InputHistoryService for MockInputHistory {
    fn record(&self, key: &str, surface: &str, _now_ms: u64) {
        self.recorded
            .lock()
            .unwrap()
            .push((key.to_ascii_lowercase(), surface.to_string()));
        self.entries
            .lock()
            .unwrap()
            .push((key.to_ascii_lowercase(), surface.to_string()));
    }
    fn inject(&self, query: &str, candidates: &mut Vec<Candidate>) {
        let q = query.to_ascii_lowercase();
        let mut block = Vec::new();
        for (k, s) in self.entries.lock().unwrap().iter() {
            if k == &q && !candidates.iter().any(|c| c.text == *s) {
                block.push(
                    Candidate::new(s.clone(), 1.0, CandidateSource::History, 0)
                        .with_consumed_end(q.len())
                        .with_word_count(1),
                );
            }
        }
        block.append(candidates);
        *candidates = block;
    }
    fn dismiss_scoped(
        &self,
        _scheme: crate::protocol::mode::InputScheme,
        key: &str,
        surface: &str,
    ) -> bool {
        self.dismissed
            .lock()
            .unwrap()
            .push((key.to_ascii_lowercase(), surface.to_string()));
        true
    }
    fn clear(&self) {
        self.recorded.lock().unwrap().clear();
        self.entries.lock().unwrap().clear();
        self.dismissed.lock().unwrap().clear();
    }
    fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }
}

/// 可观察的段习惯桩：记录 record/touch，reorder 按内部 map 前置。
struct MockSegmentHabit {
    recorded: Mutex<Vec<(String, String)>>,
    touched: Mutex<Vec<(String, String)>>,
    /// key → preferred surface（reorder 时置顶）
    prefer: Mutex<std::collections::HashMap<String, String>>,
    dismissed: Mutex<Vec<(String, String)>>,
    enabled_writes: AtomicBool,
}

impl MockSegmentHabit {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::new(Vec::new()),
            touched: Mutex::new(Vec::new()),
            prefer: Mutex::new(std::collections::HashMap::new()),
            dismissed: Mutex::new(Vec::new()),
            enabled_writes: AtomicBool::new(true),
        })
    }
}

impl crate::protocol::stage::SegmentHabitService for MockSegmentHabit {
    fn record(&self, key: &str, surface: &str, _now_ms: u64) {
        if !self.enabled_writes.load(Ordering::Relaxed) {
            return;
        }
        self.recorded
            .lock()
            .unwrap()
            .push((key.to_ascii_lowercase(), surface.to_string()));
        self.prefer
            .lock()
            .unwrap()
            .insert(key.to_ascii_lowercase(), surface.to_string());
    }
    fn touch(&self, key: &str, surface: &str, _now_ms: u64) {
        if !self.enabled_writes.load(Ordering::Relaxed) {
            return;
        }
        self.touched
            .lock()
            .unwrap()
            .push((key.to_ascii_lowercase(), surface.to_string()));
    }
    fn dismiss_scoped(
        &self,
        _scheme: crate::protocol::mode::InputScheme,
        key: &str,
        surface: &str,
    ) -> bool {
        self.dismissed
            .lock()
            .unwrap()
            .push((key.to_ascii_lowercase(), surface.to_string()));
        true
    }
    fn reorder(&self, key: &str, candidates: &mut Vec<Candidate>) {
        let prefer = self.prefer.lock().unwrap();
        let Some(surface) = prefer.get(&key.to_ascii_lowercase()) else {
            return;
        };
        if let Some(i) = candidates.iter().position(|c| c.text == *surface) {
            let c = candidates.remove(i);
            candidates.insert(0, c);
        }
    }
    fn clear(&self) {
        self.recorded.lock().unwrap().clear();
        self.touched.lock().unwrap().clear();
        self.prefer.lock().unwrap().clear();
        self.dismissed.lock().unwrap().clear();
    }
    fn len(&self) -> usize {
        self.prefer.lock().unwrap().len()
    }
    fn top_surface_scoped(
        &self,
        _scheme: crate::protocol::mode::InputScheme,
        key: &str,
    ) -> Option<String> {
        self.prefer
            .lock()
            .unwrap()
            .get(&key.to_ascii_lowercase())
            .cloned()
    }
}

struct MockInput;

impl InputService for MockInput {
    fn toggle(&self) -> InputMode {
        InputMode::Native
    }
    fn set_mode(&self, mode: InputMode) -> InputMode {
        mode
    }
    fn set_scheme(&self, scheme: InputScheme) -> InputScheme {
        scheme
    }
    fn input_state(&self) -> InputState {
        InputState::new(InputMode::Native, InputScheme::FullPinyin)
    }
    fn scheme(&self) -> InputScheme {
        InputScheme::FullPinyin
    }
    fn segment(&self, preedit: &str) -> SegmentedPinyin {
        SegmentedPinyin {
            preedit: preedit.to_string(),
            quanpin: vec![preedit.to_string()],
            jianpin: false,
        }
    }
}

struct MockCapability;

impl CapabilityService for MockCapability {
    fn filter(&self, _constraints: &Constraints) -> Vec<CapabilityStage> {
        vec![CapabilityStage {
            id: "Trie",
            is_sync: true,
            priority: 0,
        }]
    }
    fn search_emoji(&self, _query: &str) -> Vec<EmojiHit> {
        Vec::new()
    }
    fn record_latency(&self, _stage: &str, _latency_ms: u64) {}
    fn ai_tracker(&self) -> Option<Arc<dyn LatencySink>> {
        None
    }
}

/// Emoji 建议桩：只对给定词面返回固定图形，其余为空。
struct MockEmojiCapability {
    hit_query: &'static str,
    emoji: &'static str,
    score: u8,
}

impl CapabilityService for MockEmojiCapability {
    fn filter(&self, _constraints: &Constraints) -> Vec<CapabilityStage> {
        vec![
            CapabilityStage {
                id: "Trie",
                is_sync: true,
                priority: 1,
            },
            CapabilityStage {
                id: "Emoji",
                is_sync: true,
                priority: 2,
            },
        ]
    }
    fn search_emoji(&self, query: &str) -> Vec<EmojiHit> {
        if query == self.hit_query {
            vec![EmojiHit {
                emoji: self.emoji.to_string(),
                description: "测试表情".to_string(),
                score: self.score,
            }]
        } else {
            Vec::new()
        }
    }
    fn record_latency(&self, _stage: &str, _latency_ms: u64) {}
    fn ai_tracker(&self) -> Option<Arc<dyn LatencySink>> {
        None
    }
}

fn mk_scheduler() -> (Scheduler, Arc<StateStore>, Arc<Recorder>) {
    mk_scheduler_with_capability(Arc::new(MockCapability))
}

fn mk_scheduler_with_capability(
    capability: Arc<dyn CapabilityService>,
) -> (Scheduler, Arc<StateStore>, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    let store = Arc::new(StateStore::new());
    let (ai_tx, ai_rx) = std::sync::mpsc::channel();
    *rec._ai_rx.lock().unwrap() = Some(ai_rx);
    let decode = Arc::new(MockDecode {
        rec: Arc::clone(&rec),
        trie: build_syllable_trie(),
    });
    let decode_service: Arc<dyn DecodeService> = decode.clone();
    let phonetic: Arc<dyn PhoneticOps> = decode;
    let scheduler = Scheduler::new(
        Arc::clone(&store),
        decode_service,
        CompositionPipeline::Phonetic(phonetic),
        Arc::new(MockPresent {
            rec: Arc::clone(&rec),
        }),
        Arc::new(MockInput),
        capability,
        ai_tx,
    );
    (scheduler, store, rec)
}

/// 预置「Native 组合中 + 单个候选」状态（等价于用户键入 preedit、候选已呈现）。
fn seed_composition(store: &StateStore, preedit: &str, text: &str, consumed_end: usize) {
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = preedit.chars().collect();
    st.caret = CaretPosition::new(
        CaretCoordinateSpace::PinyinSyllable,
        preedit.chars().count(),
    );
    st.epoch = store.epoch().saturating_add(1);
    let entry = CandidateEntry::new(text, 1, 0)
        .with_consumed_end(consumed_end)
        .with_word_count(1);
    store.set(Arc::new(st.with_candidates(vec![entry])));
}

fn user_words(rec: &Recorder) -> Vec<(String, String, u32)> {
    rec.user_words.lock().unwrap().clone()
}

fn snapshot_syncs(rec: &Recorder) -> usize {
    *rec.snapshot_syncs.lock().unwrap()
}

fn last_snap_revision(rec: &Recorder) -> Option<u64> {
    *rec.last_snap_revision.lock().unwrap()
}

fn mk_key(key_char: char, keyval: u32) -> KeyEvent {
    KeyEvent {
        key_char,
        keyval,
        key_code: 0,
        modifiers: KeyModifiers::none(),
        is_key_release: false,
    }
}

fn mk_key_release(key_char: char, keyval: u32) -> KeyEvent {
    KeyEvent {
        key_char,
        keyval,
        key_code: 0,
        modifiers: KeyModifiers::none(),
        is_key_release: true,
    }
}

fn mk_shift_key(key_char: char) -> KeyEvent {
    KeyEvent {
        key_char,
        keyval: key_char as u32,
        key_code: 0,
        modifiers: KeyModifiers {
            shift: true,
            ..KeyModifiers::none()
        },
        is_key_release: false,
    }
}

fn mk_caps_key(pre_lock_on: bool, is_release: bool) -> KeyEvent {
    KeyEvent {
        key_char: '\0',
        keyval: 0xFFE5,
        key_code: 0,
        modifiers: KeyModifiers {
            caps_lock: pre_lock_on,
            ..KeyModifiers::none()
        },
        is_key_release: is_release,
    }
}

fn seed_confirmed_prefix(store: &StateStore) {
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "nihaoshijie".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, st.preedit.len());
    st.accumulated_chars = vec!["你好".into()];
    st.sentence = "世界".into();
    st.epoch = store.epoch() + 1;
    store.set(Arc::new(st));
}

/// 预置「逐字选择相位」状态：`remaining_syllables` + `char_candidates`
/// （等价于已进入 PerChar、正在逐音节锁字）。
fn seed_per_char(
    store: &StateStore,
    preedit: &str,
    accumulated: &[&str],
    remaining: &[&str],
    char_cands: &[&str],
) -> u64 {
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = preedit.chars().collect();
    st.epoch = store.epoch().saturating_add(1);
    st.accumulated_chars = accumulated.iter().map(|s| s.to_string()).collect();
    st.remaining_syllables = remaining.iter().map(|s| s.to_string()).collect();
    st.candidate.set_char_candidates(std::sync::Arc::from(
        char_cands
            .iter()
            .enumerate()
            .map(|(i, t)| CandidateEntry::new(*t, 0, i).with_consumed(1))
            .collect::<Vec<_>>(),
    ));
    let epoch = st.epoch;
    store.set(Arc::new(st));
    epoch
}

fn enable_cloud(sched: &Scheduler) {
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    sched.set_config(cfg);
}

fn cloud_result(
    store: &StateStore,
    level: EffectLevel,
    candidates: Vec<(&str, f32)>,
    ttl_ms: Option<u64>,
) -> RuntimeEvent {
    let state = store.get();
    RuntimeEvent::CloudResult {
        intent: IntentToken(0),
        revision: CompositionRevision(state.revision),
        core_epoch: CoreEpoch(state.epoch),
        effect_level: Some(level),
        candidates: candidates
            .into_iter()
            .map(|(text, score)| (text.to_string(), score))
            .collect(),
        ttl_ms,
    }
}

fn enable_continuation(sched: &Scheduler) {
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.continuation.enabled = true;
    let _ = sched.set_config(cfg);
    sched.set_continuation_host_profile(true, true);
}

fn enable_continuation_ready(sched: &Scheduler) {
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg.continuation.enabled = true;
    let _ = sched.set_config(cfg);
    sched.set_continuation_host_profile(true, true);
}

fn ctrl_right_key() -> KeyEvent {
    let mut k = mk_key('\0', crate::runtime::keyval::XK_RIGHT);
    k.modifiers.ctrl = true;
    k
}

/// 实验开关读进程环境变量；并行单测必须串行化 set/clear。
fn with_experiment_ctrl_right<R>(enabled: bool, f: impl FnOnce() -> R) -> R {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if enabled {
        std::env::set_var("AURI_EXPERIMENT_CTRL_RIGHT_CONTINUATION", "1");
    } else {
        std::env::remove_var("AURI_EXPERIMENT_CTRL_RIGHT_CONTINUATION");
    }
    let out = f();
    std::env::remove_var("AURI_EXPERIMENT_CTRL_RIGHT_CONTINUATION");
    out
}

fn seed_hold(sched: &Scheduler, kind: &str, text: &str, id: u64, deadline: u64) {
    let state = sched.store.get();
    let ticket = ContinuationTicket {
        request_id: ContinuationRequestId(id),
        core_epoch: CoreEpoch(state.epoch),
        intent: IntentToken(sched.intent_token.load(Ordering::Relaxed)),
        context_generation: sched.context_generation(),
        context_epoch: sched
            .context_snapshot()
            .as_ref()
            .map(|s| s.epoch)
            .unwrap_or(ContextEpoch(0)),
        focus_generation: sched.current_focus_generation(),
        input_mode: state.mode,
    };
    *sched.continuation_hold.lock().unwrap() = match kind {
        "requesting" => ContinuationHold::Requesting {
            ticket,
            deadline_ms: deadline,
        },
        "ready" => ContinuationHold::Ready {
            ticket,
            text: text.to_string(),
        },
        _ => ContinuationHold::Idle,
    };
}

fn hold_shown(rec: &Recorder) -> Vec<String> {
    rec.hold_shown.lock().unwrap().clone()
}

fn hold_clears(rec: &Recorder) -> usize {
    *rec.hold_cleared.lock().unwrap()
}

fn post_terminal(sched: &Scheduler, terminal: ContinuationTerminal) {
    sched.continuation_poster()(terminal);
}

fn sync_prefix(sched: &Scheduler, store: &StateStore, page: &[&str]) {
    let current = store.get();
    let texts: Vec<String> = page.iter().map(|s| (*s).to_string()).collect();
    sched.sync_post_frame_prefix_completion(&current, &texts);
}

/// 预置 Native 组合 + 指定候选列（可见页 = 前 `page_size` 条）。
fn seed_candidate_texts(store: &StateStore, preedit: &str, texts: &[&str]) {
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = preedit.chars().collect();
    st.caret = CaretPosition::new(
        CaretCoordinateSpace::PinyinSyllable,
        preedit.chars().count(),
    );
    st.epoch = store.epoch().saturating_add(1);
    st.candidate.set_candidates(std::sync::Arc::from(
        texts
            .iter()
            .enumerate()
            .map(|(i, t)| {
                CandidateEntry::new(*t, 1, i)
                    .with_consumed_end(preedit.len())
                    .with_word_count(1)
            })
            .collect::<Vec<_>>(),
    ));
    store.set(Arc::new(st));
}

/// 预置逐字选择相位（`char_candidates` 才是 ROW2）。
fn seed_per_char_texts(store: &StateStore, preedit: &str, texts: &[&str]) {
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = preedit.chars().collect();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables = vec![preedit.to_string()];
    st.candidate.set_char_candidates(std::sync::Arc::from(
        texts
            .iter()
            .enumerate()
            .map(|(i, t)| {
                CandidateEntry::new(*t, 1, i)
                    .with_consumed(1)
                    .with_consumed_end(preedit.len())
                    .with_word_count(1)
            })
            .collect::<Vec<_>>(),
    ));
    store.set(Arc::new(st));
}

fn bind_habit(sched: &mut Scheduler, key: &str, surface: &str) -> Arc<MockSegmentHabit> {
    let habit = MockSegmentHabit::new();
    habit
        .prefer
        .lock()
        .unwrap()
        .insert(key.into(), surface.into());
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    habit
}
