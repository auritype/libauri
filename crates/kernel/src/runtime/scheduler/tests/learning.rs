//! Learning / habit / history / userdict tests.

use super::*;

/// 纯 ASCII（邮箱/URL/代码/拉丁词）不是词汇：用户词典只收含汉字的词条。
#[test]
fn learn_user_word_rejects_ascii_only_text() {
    let (sched, _store, rec) = mk_scheduler();
    sched.learn_user_word("zhangsan@example.com", "zhangsan@example.com");
    sched.learn_user_word("www.example.com", "www.example.com");
    sched.learn_user_word("h264", "H264");
    assert!(
        user_words(&rec).is_empty(),
        "ASCII 不应写入用户词库: {:?}",
        user_words(&rec)
    );
    sched.learn_user_word("xiangmendou", "祥门陡");
    assert_eq!(
        user_words(&rec),
        vec![(
            "xiangmendou".to_string(),
            "祥门陡".to_string(),
            USER_WORD_LEARN_WEIGHT
        )]
    );
}

/// REQ-2 回归：Home 路径**早退**，必须自己把逻辑光标发布到帧。
///
/// 曾经缺陷：`intercept_caret_navigation` 直接 `return Some(true)`，绕过了
/// `dispatch_and_frame` 的收尾，于是 `preedit.cursor` 停在旧值，宿主的高亮
/// 位置永远不动。裸 ←/→ 已改为选词，本回归改测 Home。
/// 显式手动添加入口：一次就落库；重复添加累加权重。
#[test]
fn manual_user_word_add_starts_at_50_and_accumulates() {
    let (sched, _store, rec) = mk_scheduler();
    sched.learn_user_word("xiangmendou", "祥门陡");
    assert_eq!(
        user_words(&rec),
        vec![("xiangmendou".to_string(), "祥门陡".to_string(), 50)],
        "首次显式选择必须立刻写入用户词（w=50），不再需要第二次确认"
    );

    sched.learn_user_word("xiangmendou", "祥门陡");
    assert_eq!(
        user_words(&rec).last(),
        Some(&("xiangmendou".to_string(), "祥门陡".to_string(), 50)),
        "重复使用按次累加（由持久层完成），调用方不重复自增"
    );
}

/// 现场回归（数字键路径！）：逐字用**数字键**选中三段，整词必须入库。
///
/// 曾经的缺陷：数字键产生的 `Command::Commit` 走的是按键路径的 else 分支，
/// 那里只有 `commit_text`，**没有任何学习调用**；只有空格提交（CommitFull）才学。
/// 于是"空格打词能记住、数字键逐字选永远记不住"，且既有 ABI 用例用的是
/// `Command::SelectCandidate`（点击路径）而漏掉了键盘路径。
#[test]
fn digit_keys_record_assembled_word_in_history() {
    let (mut sched, store, rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    // ① 祥：数字键 1（页内第 1 条）→ 前缀分段，不学
    seed_composition(&store, "xiangmendou", "祥", 5);
    assert!(sched.process_protocol_key(mk_key('1', 0x0031)));
    assert_eq!(store.get().accumulated_chars, vec!["祥".to_string()]);
    assert!(user_words(&rec).is_empty(), "前缀分段不得学习半个词");

    // ② 门：继续分段
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.candidate.set_char_candidates(std::sync::Arc::new([]));
    st.remaining_syllables.clear();
    let entry = crate::state::CandidateEntry::new("门", 1, 0)
        .with_consumed_end(3)
        .with_word_count(1);
    store.set(std::sync::Arc::new(st.with_candidates(vec![entry])));
    assert!(sched.process_protocol_key(mk_key('1', 0x0031)));
    assert!(user_words(&rec).is_empty(), "第二段仍不得学习");

    // ③ 陡：末段，组合结束 → 记录整词历史
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.candidate.set_char_candidates(std::sync::Arc::new([]));
    st.remaining_syllables.clear();
    let entry = crate::state::CandidateEntry::new("陡", 1, 0)
        .with_consumed_end(3)
        .with_word_count(1);
    store.set(std::sync::Arc::new(st.with_candidates(vec![entry])));
    assert!(sched.process_protocol_key(mk_key('1', 0x0031)));
    assert!(user_words(&rec).is_empty(), "用户词典不再自动学习");
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[("xiangmendou".to_string(), "祥门陡".to_string())],
        "数字键逐字选完必须把整词送入输入历史（锚点=整段拼音）"
    );
}

/// 学习只记录"用户亲手造出来的词"：静态词库整词（无论空格还是数字键选）都不入库。
///
/// 现场反馈：`zhinan` 空格上屏「指南」后，用户词库里多出一条 `zhinan→指南`——
/// 该词本来就在静态词库且是槽 0，学习它只会污染用户词库。
#[test]
fn static_lexicon_words_are_not_learned_by_default_commit() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "zhinan", "指南", 6);
    assert!(
        sched.process_protocol_key(mk_key(' ', 0x20)),
        "空格应被消费"
    );
    assert!(user_words(&rec).is_empty(), "空格提交静态整词不得入库");

    // 数字键显式选同一个静态词同样不算造词。
    seed_composition(&store, "zhinan", "指南", 6);
    assert!(sched.process_protocol_key(mk_key('1', 0x0031)));
    assert!(
        user_words(&rec).is_empty(),
        "数字键选静态整词不得入库: {:?}",
        user_words(&rec)
    );
}

/// P3a：改选次候选 → record；同键 reorder 置顶；未改选不抬新键。
#[test]
fn segment_habit_records_rerank_and_skips_top1() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );

    // 两候选：槽 0=你好，槽 1=泥壕；数字键 2 改选。
    let mut st = (*store.get()).clone();
    st.preedit = "nihao".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(5),
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('2', 0x0032)));
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("nihao".to_string(), "泥壕".to_string())],
        "改选必须写入段习惯"
    );

    // 始终上屏槽 0：不得 record，也不得刷新 LRU。
    habit.recorded.lock().unwrap().clear();
    let mut st = (*store.get()).clone();
    st.preedit = "nihao".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(5),
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('1', 0x0031)));
    assert!(
        habit.recorded.lock().unwrap().is_empty(),
        "未改选不得抬新键: {:?}",
        habit.recorded.lock().unwrap()
    );
    assert!(
        habit.touched.lock().unwrap().is_empty(),
        "槽 0 原样上屏不得刷新 LRU: {:?}",
        habit.touched.lock().unwrap()
    );
}

#[test]
fn explicit_reselection_learns_habit_when_top_is_only_a_prefix() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    let mut st = (*store.get()).clone();
    st.preedit = "xiangmendou".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("祥门", 0, 0).with_consumed_end(8),
        CandidateEntry::new("想门", 0, 1).with_consumed_end(8),
        CandidateEntry::new("祥门陡", 0, 2).with_consumed_end(11),
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('3', 0x0033)));
    assert!(
        store.get().preedit.is_empty(),
        "selection must commit, preedit={:?} cands={}",
        store.get().preedit_str(),
        store.get().candidates().len()
    );
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("xiangmendou".to_string(), "祥门陡".to_string())],
        "top 是前缀时，显式选择完整自造词仍须写段习惯"
    );
}

#[test]
fn explicit_display_slot_records_habit_even_if_canonical_rank_is_zero() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    let mut st = (*store.get()).clone();
    st.preedit = "xiangmendou".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("祥门陡", 0, 0).with_consumed_end(11),
        CandidateEntry::new("相门都", 0, 1).with_consumed_end(11),
    ]));
    store.set(Arc::new(st));
    let st = store.get();
    sched.record_commit_learning_with_explicit("祥门陡", &st, true, Some(true));
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("xiangmendou".to_string(), "祥门陡".to_string())],
        "display 显式选择不能因 canonical rank=0 丢 habit"
    );
}

#[test]
fn explicit_third_slot_full_candidate_records_habit() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    let mut st = (*store.get()).clone();
    st.preedit = "xiangmendou".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("祥门都", 0, 0).with_consumed_end(11),
        CandidateEntry::new("想门都", 0, 1).with_consumed_end(11),
        CandidateEntry::new("祥门陡", 0, 2).with_consumed_end(11),
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('3', 0x0033)));
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("xiangmendou".to_string(), "祥门陡".to_string())],
        "槽 3 完整候选必须写段习惯"
    );
}

/// P2：一次整段提交产生一个 LearningEvent，由 dispatcher 同时投影到
/// History 与 Habit（仅显式改选）；普通 Top-1 只进 History。
#[test]
fn one_commit_event_projects_history_and_explicit_reselection_to_habit() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    let hist = MockInputHistory::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );

    let seed = |surface: &str| {
        let mut st = (*store.get()).clone();
        st.preedit = "nihao".chars().collect();
        st.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
            CandidateEntry::new(surface, 0, 1).with_consumed_end(5),
        ]));
        store.set(Arc::new(st));
    };

    // 数字键 2：显式改选 → Habit + History。
    seed("泥壕");
    assert!(sched.process_protocol_key(mk_key('2', 0x0032)));
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("nihao".to_string(), "泥壕".to_string())]
    );
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[("nihao".to_string(), "泥壕".to_string())]
    );

    // 数字键 1：普通 Top-1 提交 → 只进 History，不得强化 Habit。
    seed("泥壕");
    assert!(sched.process_protocol_key(mk_key('1', 0x0031)));
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("nihao".to_string(), "泥壕".to_string())],
        "普通 Top-1 不得写 Habit"
    );
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[
            ("nihao".to_string(), "泥壕".to_string()),
            ("nihao".to_string(), "你好".to_string()),
        ]
    );
}

/// P3a：learning_allowed=false 不写段习惯。
#[test]
fn segment_habit_respects_learning_allowed_gate() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    // Secret / 密码：关掉学习门（与 userdict 共用 learning_allowed）
    {
        let mut cfg = sched.config();
        cfg.user_learning_enabled = false;
        let _ = sched.set_config(cfg);
    }
    let mut st = (*store.get()).clone();
    st.preedit = "nihao".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(5),
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('2', 0x0032)));
    assert!(
        habit.recorded.lock().unwrap().is_empty(),
        "learning_allowed=false 不得写入"
    );
}

#[test]
fn replay_capture_writes_base_candidates_on_commit() {
    use crate::foundation::candidate::{Candidate, CandidateSource};

    let (mut sched, store, _rec) = mk_scheduler();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("replay.jsonl");
    sched.replay = crate::runtime::calibration::ReplayCapture::new(path.clone(), 10);
    sched.replay.observe_rank(
        crate::protocol::mode::InputScheme::FullPinyin,
        "nihao",
        &[
            Candidate::new("你好".to_string(), 1.0, CandidateSource::Viterbi, 0),
            Candidate::new("泥壕".to_string(), 0.95, CandidateSource::Viterbi, 0),
        ],
        &[],
    );
    let mut st = (*store.get()).clone();
    st.preedit = "nihao".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(5),
    ]));
    sched.record_commit_learning("泥壕", &st, true);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("\"chosen\":\"泥壕\""), "{text}");
    assert!(text.contains("\"weight\":0.95"), "{text}");
}

/// 学习门：clause / raw / 非候选文本 / 前缀候选 / 标点收尾都不学。
#[test]
fn learning_gate_rejects_partial_non_candidate_and_punctuation() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    let hist = MockInputHistory::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );

    let mut st = (*store.get()).clone();
    st.preedit = "nihao".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(5),
    ]));

    // clause / raw 提交：full_commit=false。
    sched.record_commit_learning("泥壕", &st, false);
    assert!(habit.recorded.lock().unwrap().is_empty());
    assert!(hist.recorded.lock().unwrap().is_empty());

    // 提交文本不在候选列表里。
    sched.record_commit_learning("别的", &st, true);
    assert!(habit.recorded.lock().unwrap().is_empty());
    assert!(hist.recorded.lock().unwrap().is_empty());

    // Top-1 只覆盖前缀：整段候选不可信。
    let mut partial = st.clone();
    partial.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(2),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(2),
    ]));
    sched.record_commit_learning("泥壕", &partial, true);
    assert!(habit.recorded.lock().unwrap().is_empty());
    assert!(hist.recorded.lock().unwrap().is_empty());

    // 造词路径（assembled 非空）与段习惯互斥，避免双写。
    let mut composed = st.clone();
    composed.committed_clauses = vec!["祥".into()];
    sched.record_commit_learning("泥壕", &composed, true);
    assert!(habit.recorded.lock().unwrap().is_empty());
    assert!(hist.recorded.lock().unwrap().is_empty());

    // 标点收尾（Mozc AddHistoryEntry 的 EndsWithPunctuation）。
    let mut punct = st.clone();
    punct.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好，", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕，", 0, 1).with_consumed_end(5),
    ]));
    sched.record_commit_learning("泥壕，", &punct, true);
    assert!(habit.recorded.lock().unwrap().is_empty());
    assert!(hist.recorded.lock().unwrap().is_empty());
}

#[test]
fn learning_surface_rejects_ascii_punctuation_edges_and_long_text() {
    assert!(surface_is_learning_surface("你好"));
    assert!(!surface_is_learning_surface("abc"));
    assert!(!surface_is_learning_surface("，你好"));
    assert!(!surface_is_learning_surface("你好，"));
    assert!(!surface_is_learning_surface("你好 "));
    let long = "你".repeat(MAX_LEARNING_SURFACE_BYTES);
    assert!(!surface_is_learning_surface(&long), "超过 Mozc 256B 上限");
}

/// 分段前缀习惯：key 只取 clause 消耗的当前段拼音，不含残部；
/// 同 span 的 Top-1 不写，非 Top-1 显式改选才写。
#[test]
fn clause_prefix_habit_uses_consumed_key_and_skips_same_span_top1() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );

    let make_state = || {
        let mut st = (*store.get()).clone();
        st.preedit = "jiangsushengk".chars().collect();
        st.epoch = 1;
        st.candidate.set_candidates(Arc::from(vec![
            CandidateEntry::new("江苏省", 1, 0)
                .with_consumed_end(12)
                .with_word_count(1),
            CandidateEntry::new("江苏生", 1, 1)
                .with_consumed_end(12)
                .with_word_count(1),
        ]));
        Arc::new(st)
    };

    // 选同 span 的第 2 条：写 ("jiangsusheng", "江苏生")，不写全串 key。
    store.set(make_state());
    assert!(sched.select_candidate(1), "前缀候选应被消费");
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("jiangsusheng".to_string(), "江苏生".to_string())],
        "key 必须是当前段消耗拼音，不含 kunshan 残留"
    );

    // 同 span Top-1 原样选中：不再写。
    store.set(make_state());
    assert!(sched.select_candidate(0), "前缀候选应被消费");
    assert_eq!(
        habit.recorded.lock().unwrap().len(),
        1,
        "同段 Top-1 不得自我强化"
    );

    // 单字 prefix 不写：即使它相对同段 Top-1 是显式改选。
    let mut single = (*store.get()).clone();
    single.preedit = "nik".chars().collect();
    single.epoch = 1;
    single.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你", 1, 0)
            .with_consumed_end(2)
            .with_word_count(1),
        CandidateEntry::new("妮", 1, 1)
            .with_consumed_end(2)
            .with_word_count(1),
    ]));
    store.set(Arc::new(single));
    assert!(sched.select_candidate(1), "单字前缀候选应被消费");
    assert_eq!(
        habit.recorded.lock().unwrap().len(),
        1,
        "单字 prefix 不应写入（prefix 要求 >=2 字）"
    );
}

/// 单字显式改选写入段习惯（供建议区同音 TOP-1）；Input History 仍收。
#[test]
fn single_char_explicit_change_writes_habit_and_history() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    let mut st = (*store.get()).clone();
    st.preedit = "ni".chars().collect();
    st.epoch = 1;
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你", 1, 0)
            .with_consumed_end(2)
            .with_word_count(1),
        CandidateEntry::new("妮", 1, 1)
            .with_consumed_end(2)
            .with_word_count(1),
    ]));
    store.set(Arc::new(st));
    assert!(sched.select_candidate(1), "整段单字改选应被消费");
    assert_eq!(
        habit.recorded.lock().unwrap().as_slice(),
        &[("ni".to_string(), "妮".to_string())],
        "full-key 单字显式改选应写段习惯"
    );
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[("ni".to_string(), "妮".to_string())],
        "输入历史仍应记录单字改选"
    );
}

/// P3-C：整段上屏记历史；inject 可补列表没有的表面；不再测试用户词硬压。
#[test]
fn input_history_records_and_injects_supplement() {
    let (mut sched, store, _rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );

    let mut st = (*store.get()).clone();
    st.preedit = "nihao".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(5),
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('2', 0x0032)));
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[("nihao".to_string(), "泥壕".to_string())]
    );

    // 列表只有「你好」时，inject 应补上「泥壕」
    hist.entries
        .lock()
        .unwrap()
        .push(("nihao".into(), "泥壕".into()));
    let mut merged = vec![Candidate::new(
        "你好".to_string(),
        100.0,
        CandidateSource::Viterbi,
        0,
    )];
    // 回归：默认整句槽 0 先归位，历史再 inject；否则历史会被顶到次选槽。
    place_at_front(
        &mut merged,
        Candidate::new("你好".to_string(), 100.0, CandidateSource::Viterbi, 0),
    );
    hist.inject("nihao", &mut merged);
    assert_eq!(merged[0].text, "泥壕");
    assert_eq!(merged[0].source, CandidateSource::History);
}

/// 组合+逗号的第二次 Commit「，」不得记成拼音→标点。
#[test]
fn input_history_skips_punctuation_only_commit() {
    let (mut sched, store, _rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    let mut st = (*store.get()).clone();
    st.preedit = "ni".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你", 0, 0).with_consumed_end(2)
    ]));
    store.set(Arc::new(st));
    // 模拟 reducer 的第二段：只上屏全角逗号（preedit 已在同帧清空路径上）。
    // 直接走 maybe_record：标点必须被拒。
    let pre = store.get();
    sched.record_commit_learning("，", &pre, true);
    sched.record_commit_learning(",", &pre, true);
    assert!(
        hist.recorded.lock().unwrap().is_empty(),
        "纯标点不得入历史: {:?}",
        hist.recorded.lock().unwrap()
    );
    sched.record_commit_learning("你", &pre, true);
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[("ni".to_string(), "你".to_string())]
    );
}

#[test]
fn delete_candidate_dismisses_history_entry() {
    let (mut sched, store, _rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    seed_composition(&store, "nihao", "泥壕", 5);
    assert!(sched.delete_candidate(0));
    assert_eq!(
        hist.dismissed.lock().unwrap().as_slice(),
        &[("nihao".to_string(), "泥壕".to_string())]
    );
}

/// P6：删除候选同时对当前键下的 Habit 记录执行 Dismiss。
#[test]
fn delete_candidate_dismisses_habit_entry() {
    let (mut sched, store, _rec) = mk_scheduler();
    let habit = MockSegmentHabit::new();
    sched.bind_segment_habit(
        Arc::clone(&habit) as Arc<dyn crate::protocol::stage::SegmentHabitService>
    );
    seed_composition(&store, "nihao", "泥壕", 5);
    assert!(sched.delete_candidate(0));
    assert_eq!(
        habit.dismissed.lock().unwrap().as_slice(),
        &[("nihao".to_string(), "泥壕".to_string())]
    );
}

/// P3b：learning_allowed=false 不写输入历史。
#[test]
fn input_history_respects_learning_allowed_gate() {
    let (mut sched, store, _rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    {
        let mut cfg = sched.config();
        cfg.user_learning_enabled = false;
        let _ = sched.set_config(cfg);
    }
    let mut st = (*store.get()).clone();
    st.preedit = "nihao".chars().collect();
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("你好", 0, 0).with_consumed_end(5),
        CandidateEntry::new("泥壕", 0, 1).with_consumed_end(5),
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('2', 0x0032)));
    assert!(hist.recorded.lock().unwrap().is_empty());
}

/// 显式手动添加不依赖自动学习开关；导入/手动添加是用户意图。
#[test]
fn manual_user_word_add_ignores_auto_learning_switch() {
    let (sched, _store, rec) = mk_scheduler();
    sched.config.write().unwrap().user_learning_enabled = false;
    sched.learn_user_word("xiangmendou", "祥门陡");
    assert_eq!(
        user_words(&rec),
        vec![("xiangmendou".to_string(), "祥门陡".to_string(), 50)]
    );
}

/// 单字不入库：单字选择是主要噪声源（「打这/是载/我是」一类）。
#[test]
fn single_character_selection_is_not_learned() {
    let (sched, _store, rec) = mk_scheduler();
    sched.learn_user_word("xiang", "祥");
    sched.learn_user_word("dou", "陡");
    assert!(user_words(&rec).is_empty(), "单字不得写入用户词库");
}

/// 关闭学习 / 空输入：零副作用。
#[test]
fn learning_gate_and_empty_input_are_noops() {
    let (sched, _store, rec) = mk_scheduler();
    sched.learn_user_word("", "祥门陡");
    sched.learn_user_word("xiangmendou", "");
    assert!(user_words(&rec).is_empty());
}

#[test]
fn multi_char_selection_learns_only_the_word_never_single_chars() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(sched.select_candidate(0));
    seed_composition(&store, "henhao", "很好", 6);
    assert!(sched.select_candidate(0));
    seed_composition(&store, "zou", "走", 3);
    assert!(sched.select_candidate(0));
    let commits = rec.committed.lock().unwrap().clone();
    assert_eq!(
        commits,
        vec!["你".to_string(), "很好".to_string(), "走".to_string()],
        "三段提交文本"
    );
    // 只有用户逐段/逐字**造出来**的词才学习：单次点选静态整词（「很好」本来就在
    // 词库里）与单字都不入库，更不得跨提交拼词。
    assert!(
        user_words(&rec).is_empty(),
        "单次点选静态整词不得入库: {:?}",
        user_words(&rec)
    );
}

#[test]
fn cancel_keeps_single_chars_out_of_userdict() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(sched.select_candidate(0));
    seed_composition(&store, "hao", "好", 3);
    assert!(
        sched.process_protocol_key(mk_key('\u{001b}', 0xFF1B)),
        "Esc 应被内核消费（取消组合）"
    );
    seed_composition(&store, "zou", "走", 3);
    assert!(sched.select_candidate(0));
    assert!(
        user_words(&rec).is_empty(),
        "Esc 取消后单字也不得入库: {:?}",
        user_words(&rec)
    );
}

#[test]
fn focus_out_keeps_single_chars_out_of_userdict() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(sched.select_candidate(0));
    sched.focus_out();
    seed_composition(&store, "zou", "走", 3);
    assert!(sched.select_candidate(0));
    assert!(
        user_words(&rec).is_empty(),
        "focus_out 后单字也不得入库: {:?}",
        user_words(&rec)
    );
}

#[test]
fn backspace_to_empty_keeps_single_chars_out_of_userdict() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(sched.select_candidate(0));
    seed_composition(&store, "n", "你", 1);
    assert!(
        sched.process_protocol_key(mk_key('\u{0008}', 0xFF08)),
        "Backspace 应被内核消费"
    );
    assert!(store.get().preedit.is_empty(), "删空 preedit");
    seed_composition(&store, "zou", "走", 3);
    assert!(sched.select_candidate(0));
    assert!(
        user_words(&rec).is_empty(),
        "删空取消后不得继续单字链: {:?}",
        user_words(&rec)
    );
}

/// 逐字最终提交：必须走 `commit_text` 统一记簿——G15 CommitAnchor 原子捕获
/// （不得残留上一次提交的旧 anchor）、G17.4 晋升持久区、G17.2 代次推进、
/// G10 组合语义代次随清空递增。
#[test]
fn per_char_final_commit_follows_ledger_and_records_history() {
    let (mut sched, store, rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    let epoch = seed_per_char(&store, "pipeng", &["批"], &["peng"], &["评", "朋"]);
    let g0 = sched.composition_generation();
    let rg0 = sched.slab_ring_generation();
    let pl0 = sched.slab_persistent_len();
    assert!(sched.select_candidate(0), "最后一个音节应被消费");
    assert_eq!(
        *rec.committed.lock().unwrap(),
        vec!["批评".to_string()],
        "提交文本 = accumulated 拼接"
    );
    assert!(user_words(&rec).is_empty(), "用户词典不再自动学习");
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[("pipeng".to_string(), "批评".to_string())],
        "逐字最终上屏必须把所选整词送入输入历史"
    );
    assert!(store.get().preedit.is_empty(), "最终提交后组合清空");
    let anchor = sched
        .last_commit_anchor()
        .expect("G15：Commit 必须原子捕获 CommitAnchor（逐字提交也不例外）");
    assert_eq!(anchor.input_event_seq, epoch, "anchor 绑定本次提交的 epoch");
    assert_eq!(anchor.selected_candidate, CandidateHandle::Inline);
    assert_eq!(
        sched.slab_persistent_len(),
        pl0 + 1,
        "G17.4：Commit 候选应晋升持久区"
    );
    assert_eq!(
        sched.slab_ring_generation(),
        rg0.wrapping_add(1),
        "G17.2：Commit → 代次推进（Intent 槽位释放复用）"
    );
    assert_eq!(
        sched.composition_generation(),
        CompositionGeneration(g0.0 + 1),
        "G10：Commit → 新组合，composition_generation 应 +1"
    );
}

#[test]
fn disabling_user_learning_stops_new_per_char_learning() {
    let (sched, store, rec) = mk_scheduler();
    let mut config = CoreConfig::default();
    config.user_learning_enabled = false;
    sched.set_config(config);
    assert!(!sched.effective_policy().learning_allowed);

    seed_per_char(&store, "pipeng", &["批"], &["peng"], &["评", "朋"]);
    assert!(sched.select_candidate(0));
    assert!(
        user_words(&rec).is_empty(),
        "disabling learning must not remove the commit but must stop recording it"
    );
}

/// 回归（用户实测「祥门陡」打不出来）：多段选词（行内冻结）的最终提交
/// 必须学习**拼接后的整词**，且锚点是整段原始拼音。
#[test]
fn clause_commits_record_assembled_word_in_history() {
    let (mut sched, store, rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    // ① 选「祥」（xiang，5 字节）→ 行内冻结，残部 mendou
    seed_composition(&store, "xiangmendou", "祥", 5);
    assert!(sched.select_candidate(0), "前缀候选应被消费");
    assert_eq!(store.get().accumulated_chars, vec!["祥".to_string()]);
    assert!(
        user_words(&rec).is_empty(),
        "冻结阶段不得提前学习（未上屏前不写用户词）"
    );

    // ② 选「门」（men）→ 继续冻结
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.candidate.set_char_candidates(Arc::new([]));
    st.remaining_syllables.clear();
    let entry = CandidateEntry::new("门", 1, 0)
        .with_consumed_end(3)
        .with_word_count(1);
    store.set(Arc::new(st.with_candidates(vec![entry])));
    assert!(sched.select_candidate(0), "第二段应被消费");
    assert_eq!(
        store.get().accumulated_chars,
        vec!["祥".to_string(), "门".to_string()]
    );
    assert!(
        user_words(&rec).is_empty(),
        "冻结阶段不得提前学习（未上屏前不写用户词）"
    );

    // ③ 末段选「陡」→ 整段提交完成，记录整词历史
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.candidate.set_char_candidates(Arc::new([]));
    st.remaining_syllables.clear();
    let entry = CandidateEntry::new("陡", 1, 0)
        .with_consumed_end(3)
        .with_word_count(1);
    store.set(Arc::new(st.with_candidates(vec![entry])));
    assert!(sched.select_candidate(0), "末段应被消费");
    assert!(user_words(&rec).is_empty(), "用户词典不再自动学习");
    assert_eq!(
        hist.recorded.lock().unwrap().as_slice(),
        &[("xiangmendou".to_string(), "祥门陡".to_string())],
        "造词必须进输入历史，且是拼接后的整词"
    );
}

/// 隐私边界：密码字段上下文 → Secret 信封 → 不学习任何词条。
#[test]
fn password_field_context_never_learns_user_words() {
    let (sched, store, rec) = mk_scheduler();
    let mut host = HostContext::default();
    host.privacy_flags = HostContext::PRIVACY_PASSWORD;
    let mut snapshot = ContextSnapshot::new(
        ContextEpoch(1),
        FocusGeneration(0),
        0,
        ContextFreshness::Fresh,
        host,
        TextContext::default(),
    );
    snapshot.keyboard = KeyboardContext::default();
    sched.update_context(snapshot);
    assert!(
        !sched.effective_policy().learning_allowed,
        "密码字段必须关闭学习（Secret 信封）"
    );

    seed_per_char(&store, "pipeng", &["批"], &["peng"], &["评", "朋"]);
    assert!(sched.select_candidate(0), "提交本身仍须上屏");
    assert_eq!(
        *rec.committed.lock().unwrap(),
        vec!["批评".to_string()],
        "隐私只禁学习，不得吞掉上屏"
    );
    assert!(
        user_words(&rec).is_empty(),
        "密码字段不得写入用户词学习链: {:?}",
        user_words(&rec)
    );
}

/// Phase 4：长句自学习事务（Learning Transaction）闭环
/// 分段提交 prefix 时严禁提前 finalize staging；最终段提交（FinalCommit）时原子沉淀整句。
#[test]
fn long_sentence_history_finalizes_on_full_commit() {
    let (mut sched, store, rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    // 1. 输入长句 jiangsushengkunshan，呈现候选 [江苏省(12B)]
    seed_composition(&store, "jiangsushengkunshan", "江苏省", 12);
    assert!(sched.select_candidate(0), "前缀选词消费");
    // 此时行内冻结，宿主不上屏，残部「kunshan」继续
    assert_eq!(&store.get().preedit_str()[12..], "kunshan");
    assert_eq!(store.get().accumulated_chars, vec!["江苏省".to_string()]);
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "FrozenSpan 不向宿主提前提交"
    );
    // 验证：分段冻结严禁提前 Staging 写入
    assert!(
        user_words(&rec).is_empty(),
        "FrozenSpan 绝不能提前写入用户词"
    );

    // 2. 残部 kunshan 产生短语候选 [昆山(7B)]
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables.clear();
    st.candidate.set_char_candidates(Arc::new([]));
    let entry = CandidateEntry::new("昆山", 1, 0)
        .with_consumed_end(7)
        .with_word_count(1);
    store.set(Arc::new(st.with_candidates(vec![entry])));

    // 3. 用户选择尾部词，触发 FinalCommit
    assert!(sched.select_candidate(0), "尾部候选消费");
    // 4. 验证整句历史原子终态：拼音锚点为完整原串，整词为分段拼装结果
    assert!(user_words(&rec).is_empty(), "用户词典不再自动学习");
    let staged = hist.recorded.lock().unwrap();
    assert_eq!(staged.len(), 1, "最终提交必须且仅触发一次整句历史记录");
    assert_eq!(
        staged[0].0, "jiangsushengkunshan",
        "历史锚点必须是长句全串拼音"
    );
    assert_eq!(
        staged[0].1, "江苏省昆山",
        "历史词必须包含所有分段及最终上屏词"
    );
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["江苏省昆山".to_string()]
    );
}

/// Phase 4：长句输入中途取消（Esc/Clear）原子撤回事务（Revoke），不落入脏数据
#[test]
fn long_sentence_learning_transaction_revokes_on_cancel() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "jiangsushengkunshan", "江苏省", 12);
    assert!(sched.select_candidate(0));
    assert_eq!(&store.get().preedit_str()[12..], "kunshan");
    assert_eq!(store.get().accumulated_chars, vec!["江苏省".to_string()]);

    // 用户按 Esc / 发送 Clear 撤销
    sched.on_core_event(CoreEvent::Command(CommandEvent::Clear));
    assert!(store.get().preedit.is_empty());
    assert!(store.get().accumulated_chars.is_empty());
    assert!(
        user_words(&rec).is_empty(),
        "中途取消不得向用户词库写入任何脏数据"
    );
}

/// Phase 5 Vector 2：分段确认（FrozenSpan 行内冻结）与全句终结流
#[test]
fn long_sentence_vector2_clause_commit_then_residual_history() {
    let (mut sched, store, rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    let py = "jiangsushengkunshanshiyushanzheng";
    // 呈现前缀候选「江苏省」（12字节）
    seed_composition(&store, py, "江苏省", 12);

    // 1. 用户选择前缀候选（数字键/鼠标）
    assert!(sched.select_candidate(0), "前缀选词消费");
    assert_eq!(&store.get().preedit_str()[12..], "kunshanshiyushanzheng");
    assert_eq!(store.get().accumulated_chars, vec!["江苏省".to_string()]);
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "FrozenSpan 不向宿主提前提交"
    );
    assert!(
        user_words(&rec).is_empty(),
        "行内冻结阶段严禁提前自学习落库"
    );

    // 2. 残部重解码得到「昆山市玉山镇」（20字节），用户按空格完成全句提交
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables.clear();
    st.candidate.set_char_candidates(Arc::new([]));
    let entry = CandidateEntry::new("昆山市玉山镇", 1, 0)
        .with_consumed_end(21)
        .with_word_count(2)
        .with_multi_char_word(true);
    store.set(Arc::new(st.with_candidates(vec![entry])));

    assert!(
        sched.process_protocol_key(mk_key(' ', 0x20)),
        "空格提交全句"
    );
    assert!(store.get().preedit.is_empty(), "全句终结后 preedit 清空");
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["江苏省昆山市玉山镇".to_string()]
    );
    assert!(user_words(&rec).is_empty(), "用户词典不再自动学习");
    let staged = hist.recorded.lock().unwrap();
    assert_eq!(staged.len(), 1, "最终提交必须且仅触发一次历史记录");
    assert_eq!(staged[0].0, py);
    assert_eq!(staged[0].1, "江苏省昆山市玉山镇");
}

/// 用户输入 "jiangsusheng"，候选含全词 "江苏省"(12) 与局部前缀 "江苏"(7)。
/// 用户选 2 号候选「江苏」，进入行内冻结并保留残部 "sheng"，最终提交「江苏省」。
#[test]
fn jiangsusheng_select_prefix_then_record_history() {
    let (mut sched, store, rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    let py = "jiangsusheng";
    let mut st = (*store.get()).clone();
    st.preedit = py.chars().collect();
    st.epoch = 1;
    let cands = vec![
        CandidateEntry::new("江苏省", 1, 0)
            .with_consumed_end(12)
            .with_word_count(1)
            .with_multi_char_word(true),
        CandidateEntry::new("江苏", 1, 1)
            .with_consumed_end(7)
            .with_word_count(1)
            .with_multi_char_word(true),
    ];
    store.set(Arc::new(st.with_candidates(cands)));

    // 用户选择候选 1（「江苏」，consumed_end = 7）
    assert!(sched.select_candidate(1), "选择局部前缀「江苏」");
    assert_eq!(
        &store.get().preedit_str()[7..],
        "sheng",
        "残部拼音应为 sheng"
    );
    assert_eq!(store.get().accumulated_chars, vec!["江苏".to_string()]);
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "FreezeSpan 不提前向宿主提交"
    );

    // 残部重解码得到「省」（5 字节），用户按空格终结全句提交
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables.clear();
    st.candidate.set_char_candidates(Arc::new([]));
    let entry = CandidateEntry::new("省", 1, 0)
        .with_consumed_end(5)
        .with_word_count(1)
        .with_multi_char_word(false);
    store.set(Arc::new(st.with_candidates(vec![entry])));

    assert!(
        sched.process_protocol_key(mk_key(' ', 0x20)),
        "空格提交全句"
    );
    assert!(store.get().preedit.is_empty(), "提交后 preedit 清空");
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["江苏省".to_string()]
    );
    assert!(user_words(&rec).is_empty(), "用户词典不再自动学习");
    let staged = hist.recorded.lock().unwrap();
    assert_eq!(staged.len(), 1, "最终提交触发一次历史记录");
    assert_eq!(staged[0].0, py);
    assert_eq!(staged[0].1, "江苏省");
}

/// 用户交互实测：长句多步行内冻结选词（江苏省 -> 昆山市 -> 玉 -> 山 -> 镇）
/// 验证在第四步面对 "shanzhen" 时，能够先选 "shan"（山），再选 "zhen"（镇）
#[test]
fn long_sentence_multi_step_freeze_records_history() {
    let (mut sched, store, rec) = mk_scheduler();
    let hist = MockInputHistory::new();
    sched.bind_input_history(
        Arc::clone(&hist) as Arc<dyn crate::protocol::stage::InputHistoryService>
    );
    let py = "jiangsushengkunshanshiyushanzhen";

    // 初始状态：输入整句
    let mut st = (*store.get()).clone();
    st.preedit = py.chars().collect();
    st.epoch = 1;
    // 步骤 1：候选包含「江苏省」(12)，用户选中「江苏省」
    let cands = vec![CandidateEntry::new("江苏省", 1, 0)
        .with_consumed_end(12)
        .with_word_count(1)];
    store.set(Arc::new(st.with_candidates(cands)));
    assert!(sched.select_candidate(0), "选中「江苏省」");
    assert_eq!(&store.get().preedit_str()[12..], "kunshanshiyushanzhen");
    assert_eq!(store.get().accumulated_chars, vec!["江苏省".to_string()]);
    assert_eq!(
        store.get().display_preedit_str(),
        "江苏省kun'shan'shi'yu'shan'zhen"
    );

    // 步骤 2：重解码后候选包含「昆山市」(10)，用户选中「昆山市」
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables.clear();
    st.candidate.set_char_candidates(Arc::new([]));
    let cands = vec![CandidateEntry::new("昆山市", 1, 0)
        .with_consumed_end(10)
        .with_word_count(1)];
    store.set(Arc::new(st.with_candidates(cands)));
    let res = sched.select_candidate(0);
    assert!(res, "选中「昆山市」");
    assert_eq!(&store.get().preedit_str()[22..], "yushanzhen");
    assert_eq!(
        store.get().accumulated_chars,
        vec!["江苏省".to_string(), "昆山市".to_string()]
    );
    assert_eq!(
        store.get().display_preedit_str(),
        "江苏省昆山市yu'shan'zhen"
    );

    // 步骤 3：重解码后候选包含单字「玉」(2)，用户选中「玉」
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables.clear();
    st.candidate.set_char_candidates(Arc::new([]));
    let cands = vec![CandidateEntry::new("玉", 1, 0)
        .with_consumed_end(2)
        .with_word_count(1)];
    store.set(Arc::new(st.with_candidates(cands)));
    assert!(sched.select_candidate(0), "选中「玉」");
    assert_eq!(&store.get().preedit_str()[24..], "shanzhen");
    assert_eq!(
        store.get().accumulated_chars,
        vec!["江苏省".to_string(), "昆山市".to_string(), "玉".to_string()]
    );
    assert_eq!(store.get().display_preedit_str(), "江苏省昆山市玉shan'zhen");

    // 步骤 4：面对残部 "shanzhen"（8字节），候选包含全词及首音节单字「山」(4字节)
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables.clear();
    st.candidate.set_char_candidates(Arc::new([]));
    let cands = vec![
        CandidateEntry::new("善珍", 1, 0).with_consumed_end(8),
        CandidateEntry::new("山珍", 1, 1).with_consumed_end(8),
        CandidateEntry::new("山", 1, 2).with_consumed_end(4), // 首音节单字
    ];
    store.set(Arc::new(st.with_candidates(cands)));
    // 用户选择候选 2（「山」，consumed_end = 4）
    assert!(sched.select_candidate(2), "先选「shan」对应单字「山」");
    assert_eq!(
        &store.get().preedit_str()[28..],
        "zhen",
        "残部拼音精准切分为 zhen"
    );
    assert_eq!(
        store.get().accumulated_chars,
        vec![
            "江苏省".to_string(),
            "昆山市".to_string(),
            "玉".to_string(),
            "山".to_string()
        ]
    );
    assert_eq!(store.get().display_preedit_str(), "江苏省昆山市玉山zhen");
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "依然在行内冻结中，不提前提交"
    );

    // 步骤 5：面对最后残部 "zhen"（4字节），候选包含「镇」(4字节)
    let mut st = (*store.get()).clone();
    st.epoch = store.epoch().saturating_add(1);
    st.remaining_syllables.clear();
    st.candidate.set_char_candidates(Arc::new([]));
    st.sentence = "镇".into();
    let cands = vec![CandidateEntry::new("镇", 1, 0)
        .with_consumed_end(4)
        .with_word_count(1)];
    store.set(Arc::new(st.with_candidates(cands)));
    // 用户按空格终结全句提交
    assert!(
        sched.process_protocol_key(mk_key(' ', 0x20)),
        "空格提交全句"
    );
    assert!(store.get().preedit.is_empty(), "全句终结后 preedit 清空");
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["江苏省昆山市玉山镇".to_string()]
    );
    assert!(user_words(&rec).is_empty(), "用户词典不再自动学习");
    let staged = hist.recorded.lock().unwrap();
    assert_eq!(staged.len(), 1, "最终提交触发唯一一次历史记录");
    assert_eq!(staged[0].0, py);
    assert_eq!(staged[0].1, "江苏省昆山市玉山镇");
}

#[test]
fn idle_tab_falls_back_to_committed_history_when_surrounding_empty() {
    let (sched, store, rec) = mk_scheduler();
    enable_continuation_ready(&sched);
    let mut st = (*store.get()).clone();
    st.context = std::sync::Arc::from(vec!["今天".to_string(), "天气不错".to_string()]);
    store.set(std::sync::Arc::new(st));

    assert!(sched.process_protocol_key(mk_key('\t', 0xFF09)));
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    let req = as_continuation(rx.try_recv().expect("continuation job"))
        .expect("continuation payload");
    assert_eq!(req.left, "今天天气不错");
}

/// 回归：逐字选择相位（单音节投影进 PerCharFirstSlot）同样是单字输入，
/// 不得因 `is_per_char_selecting` 被整体跳过。
#[test]
fn habit_personalization_works_in_per_char_selecting() {
    let (mut sched, store, _rec) = mk_scheduler();
    bind_habit(&mut sched, "zhen", "圳");
    seed_per_char_texts(&store, "zhen", &["真", "针", "镇"]);
    let current = store.get();
    assert!(current.is_per_char_selecting());
    sched.sync_post_frame_habit_personalization(&current);
    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("圳"));
}

#[test]
fn habit_personalization_requires_single_syllable() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "gaoxing", "高兴", 7);
    let current = store.get();
    sched.sync_post_frame_habit_personalization(&current);
    assert!(
        !sched
            .ghost_state
            .lock()
            .unwrap()
            .has_channel(crate::runtime::admission::SuggestionChannel::HabitPersonalization),
        "多音节不得写入习惯推荐槽"
    );
}
