//! Commit / selection / caret tests.

use super::*;

/// 数字键盘 `.`（KP_Decimal）保持半角字面；主键盘 `.` 仍映射「。」。
/// 覆盖组合中提交路径与空闲 `intercept_output_width` 路径。
#[test]
fn keypad_decimal_stays_halfwidth_main_period_becomes_cn() {
    use crate::runtime::keyval::XK_KP_DECIMAL;
    let (sched, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "ni".chars().collect();
    st.epoch = store.epoch().saturating_add(1);
    st.candidate.set_candidates(std::sync::Arc::from(vec![
        CandidateEntry::new("你", 1, 0).with_consumed_end(2)
    ]));
    store.set(Arc::new(st));
    assert!(sched.process_protocol_key(mk_key('.', XK_KP_DECIMAL)));
    assert_eq!(
        *rec.committed.lock().unwrap(),
        vec!["你".to_string(), ".".to_string()],
        "组合中 KP_Decimal 必须输出半角 '.'"
    );

    let (sched2, store2, rec2) = mk_scheduler();
    let mut st2 = CompositionState::new();
    st2.mode = InputMode::Native;
    st2.preedit = "ni".chars().collect();
    st2.epoch = store2.epoch().saturating_add(1);
    st2.candidate.set_candidates(std::sync::Arc::from(vec![
        CandidateEntry::new("你", 1, 0).with_consumed_end(2)
    ]));
    store2.set(Arc::new(st2));
    assert!(sched2.process_protocol_key(mk_key('.', 0x002E)));
    assert_eq!(
        *rec2.committed.lock().unwrap(),
        vec!["你".to_string(), "。".to_string()],
        "主键盘 '.' 仍映射中文句号"
    );

    // 空闲：此前 intercept_output_width 只看字符 `.`，会把 KP_Decimal 误映射成「。」。
    let (sched3, store3, rec3) = mk_scheduler();
    let mut st3 = CompositionState::new();
    st3.mode = InputMode::Native;
    st3.epoch = store3.epoch().saturating_add(1);
    store3.set(Arc::new(st3));
    assert!(sched3.process_protocol_key(mk_key('.', XK_KP_DECIMAL)));
    assert_eq!(
        *rec3.committed.lock().unwrap(),
        vec![".".to_string()],
        "空闲 KP_Decimal 必须输出半角小数点 '.'"
    );

    let (sched4, store4, rec4) = mk_scheduler();
    let mut st4 = CompositionState::new();
    st4.mode = InputMode::Native;
    st4.epoch = store4.epoch().saturating_add(1);
    store4.set(Arc::new(st4));
    assert!(sched4.process_protocol_key(mk_key('.', 0x002E)));
    assert_eq!(
        *rec4.committed.lock().unwrap(),
        vec!["。".to_string()],
        "空闲主键盘 '.' 仍映射中文句号"
    );
}

/// Composition Key Ownership：组合中数字未命中 → Consume + No-op，保持组合。
#[test]
fn digit_miss_while_composing_keeps_composition() {
    let (sched, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "gaoxingde".chars().collect();
    st.candidate.set_page_size(5);
    st.epoch = store.epoch().saturating_add(1);
    st.candidate.set_candidates(std::sync::Arc::from(vec![
        CandidateEntry::new("高兴的", 1, 0).with_consumed_end(9),
        CandidateEntry::new("高兴地", 1, 1).with_consumed_end(9),
        CandidateEntry::new("高兴得", 1, 2).with_consumed_end(9),
        CandidateEntry::new("高兴", 1, 3).with_consumed_end(6),
        CandidateEntry::new("高兴啊", 1, 4).with_consumed_end(9),
    ]));
    store.set(Arc::new(st));
    let before = store.get().preedit_str();
    let before_epoch = store.get().epoch;
    assert!(
        sched.process_protocol_key(mk_key('6', 0x0036)),
        "未命中数字 6 必须由 IME 消费"
    );
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "未命中不得提交: {:?}",
        rec.committed.lock().unwrap()
    );
    assert_eq!(store.get().preedit_str(), before, "未命中不得改写组合文本");
    assert_eq!(
        store.get().epoch,
        before_epoch,
        "Consume+No-op 不推进 epoch"
    );
    assert!(sched.process_protocol_key(mk_key('0', 0x0030)));
    assert!(rec.committed.lock().unwrap().is_empty());
    assert_eq!(store.get().preedit_str(), before);
}

/// Native 不做邮箱内容猜测：空闲 `@` 一律立即上屏（URL/Email 靠宿主临时 Direct）。
#[test]
fn idle_at_always_commits_immediately() {
    let (sched, store, rec) = mk_scheduler();
    store.set(Arc::new(CompositionState::new()));
    assert!(sched.process_protocol_key(mk_key('@', 0x40)));
    assert_eq!(*rec.committed.lock().unwrap(), vec!["@".to_string()]);
    assert!(store.get().preedit.is_empty());
}

#[test]
fn emoji_suggestion_digit_commits_glyph_only() {
    let (sched, store, rec) = mk_scheduler_with_capability(Arc::new(MockEmojiCapability {
        hit_query: "高兴",
        emoji: "😊",
        score: 3,
    }));
    for c in "gaoxing".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    // ROW3 首槽 = 数字键 6；直接上屏图形本身，不带描述。
    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        &["😊".to_string()],
        "选中 Emoji 建议只上屏图标本身"
    );
    assert!(store.get().preedit_str().is_empty());
}

#[test]
fn req2_caret_navigation_publishes_logical_cursor() {
    let (scheduler, store, rec) = mk_scheduler();
    seed_composition(&store, "nihao", "你好", 5);
    rec.carets.lock().unwrap().clear();

    let consumed = scheduler.on_core_event(CoreEvent::Key(mk_key(
        '\0',
        crate::runtime::keyval::XK_HOME,
    )));
    assert!(consumed, "组合中 Home 必须被吞噬");
    assert_eq!(
        store.get().caret.offset,
        0,
        "nihao| → |nihao（Home 跳到首位）"
    );
    assert_eq!(
        rec.carets.lock().unwrap().last().copied(),
        Some(0),
        "Home 路径必须把新 caret 发布到帧（否则行内高亮不动）"
    );
}

/// REQ-2：空闲（无 preedit）方向键不吞噬，交给宿主。
#[test]
fn req2_caret_navigation_passes_through_when_idle() {
    let (scheduler, store, _rec) = mk_scheduler();
    store.set(Arc::new(CompositionState::new()));
    let consumed = scheduler.on_core_event(CoreEvent::Key(mk_key(
        '\0',
        crate::runtime::keyval::XK_LEFT,
    )));
    assert!(!consumed, "空闲方向键必须透传宿主");
}

/// 组合中无候选时裸 ←/→ 仍必须吞噬并移 caret，不得透传导致宿主上屏。
///
/// 复现：`lujing` 退格成 `lujin` 后若候选空窗，旧逻辑把方向键交给宿主，
/// 宿主挪光标即结束组合并提交拼音。
#[test]
fn composing_without_candidates_arrows_move_caret_not_commit() {
    let (scheduler, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "lujin".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
    st.epoch = 1;
    store.set(Arc::new(st));
    assert!(store.get().active_candidates().is_empty());
    rec.committed.lock().unwrap().clear();

    assert!(
        scheduler.on_core_event(CoreEvent::Key(mk_key(
            '\0',
            crate::runtime::keyval::XK_LEFT
        ))),
        "组合中 ← 必须吞噬"
    );
    assert_eq!(store.get().preedit_str(), "lujin");
    assert_eq!(store.get().caret.offset, 4);
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "← 不得上屏，got {:?}",
        rec.committed.lock().unwrap()
    );

    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(
        '\0',
        crate::runtime::keyval::XK_RIGHT
    ))));
    assert_eq!(store.get().caret.offset, 5);
    assert_eq!(store.get().preedit_str(), "lujin");
    assert!(rec.committed.lock().unwrap().is_empty());
}

/// 裸 ←/→：有候选时移动焦点，不改组合内 caret。
#[test]
fn left_right_move_candidate_focus_not_caret() {
    let (scheduler, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "nihao".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
    st.candidate.set_page_size(5);
    st.epoch = 1;
    let st = st.with_candidates(vec![
        CandidateEntry::new("你好", 1, 0).with_consumed_end(5),
        CandidateEntry::new("昵称", 1, 1).with_consumed_end(5),
        CandidateEntry::new("泥沼", 1, 2).with_consumed_end(5),
    ]);
    store.set(Arc::new(st));
    rec.highlights.lock().unwrap().clear();

    let caret_before = store.get().caret.offset;
    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(
        '\0',
        crate::runtime::keyval::XK_RIGHT
    ))));
    assert_eq!(
        store.get().caret.offset,
        caret_before,
        "←/→ 不得移动组合内光标"
    );
    assert_eq!(store.get().candidate_selection(), Some((1, 2)));
    assert_eq!(
        rec.highlights.lock().unwrap().last().copied().flatten(),
        Some(1),
        "高亮须发到帧"
    );

    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(
        '\0',
        crate::runtime::keyval::XK_RIGHT
    ))));
    assert_eq!(store.get().candidate_selection(), Some((2, 3)));

    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(
        '\0',
        crate::runtime::keyval::XK_LEFT
    ))));
    assert_eq!(store.get().candidate_selection(), Some((1, 2)));
}

/// `lujing` 退格成 `lujin` 后，→ 选下一个候选。
/// Ghost 不得抢走这一键；抬起也必须吞噬，否则宿主结束组合上屏。
#[test]
fn lujin_right_arrow_selects_next_candidate_not_commit() {
    let (scheduler, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "lujin".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
    st.candidate.set_page_size(5);
    st.epoch = 1;
    let st = st.with_candidates(vec![
        CandidateEntry::new("路径", 1, 0).with_consumed_end(5),
        CandidateEntry::new("陆金", 1, 1).with_consumed_end(5),
    ]);
    store.set(Arc::new(st));
    scheduler.activate_ghost("路径", 0.9, false, 1);
    rec.committed.lock().unwrap().clear();

    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(
        '\0',
        crate::runtime::keyval::XK_RIGHT
    ))));
    assert_eq!(store.get().preedit_str(), "lujin");
    assert_eq!(store.get().candidate_selection(), Some((1, 2)));
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "→ 不得上屏，got {:?}",
        rec.committed.lock().unwrap()
    );

    let mut release = mk_key('\0', crate::runtime::keyval::XK_RIGHT);
    release.is_key_release = true;
    assert!(
        scheduler.on_core_event(CoreEvent::Key(release)),
        "组合中 → 抬起必须吞噬"
    );
    assert_eq!(store.get().preedit_str(), "lujin");
    assert_eq!(store.get().candidate_selection(), Some((1, 2)));
    assert!(rec.committed.lock().unwrap().is_empty());
}

/// Space 提交当前焦点候选（非页首硬编码）。
#[test]
fn space_commits_focused_candidate() {
    let (scheduler, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "nihao".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
    st.candidate.set_page_size(5);
    st.epoch = 1;
    let st = st
        .with_candidates(vec![
            CandidateEntry::new("你好", 1, 0).with_consumed_end(5),
            CandidateEntry::new("昵称", 1, 1).with_consumed_end(5),
        ])
        .with_candidate_selection(Some((1, 2)));
    store.set(Arc::new(st));
    rec.committed.lock().unwrap().clear();

    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(' ', 0x0020))));
    assert_eq!(
        rec.committed.lock().unwrap().last().map(String::as_str),
        Some("昵称"),
        "Space 须提交焦点候选"
    );
}

/// 纯简拼翻到前缀词或首声母单字：与全拼对齐行内冻结残部（多声母）或分段回推（单声母）。
#[test]
fn space_on_abbrev_initial_char_keeps_the_tail_composing() {
    let (scheduler, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "fdsf".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 4);
    st.sentence = "发电示范".into();
    st.candidate.set_page_size(5);
    st.candidate.set_current_page(1);
    st.epoch = 1;
    let mut entries: Vec<CandidateEntry> = (0..5)
        .map(|i| {
            CandidateEntry::new(format!("词{i}"), 1, i)
                .with_consumed_end(4)
                .with_word_count(1)
                .with_multi_char_word(true)
        })
        .collect();
    entries.push(
        CandidateEntry::new("发", 1, 5)
            .with_consumed_end(1)
            .with_word_count(1),
    );
    let st = st
        .with_candidates(entries)
        .with_candidate_selection(Some((5, 6)));
    store.set(Arc::new(st));
    rec.committed.lock().unwrap().clear();

    assert!(scheduler.process_protocol_key(mk_key(' ', 0x0020)));
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "多声母残部 dsf 应与全拼同幅行内冻结"
    );
    let after = store.get();
    assert_eq!(after.accumulated_chars, vec!["发".to_string()]);
    assert_eq!(after.frozen_prefix_byte_end(), 1);
    assert_eq!(after.preedit_str(), "fdsf");
    assert!(after.display_preedit_str().starts_with("发"));
    drop(after);

    // 单声母残部（3 音节前缀盖住 fds，余 f）：CommitClause 上屏前缀并将 caret 置于残部末尾。
    let (sched2, store2, rec2) = mk_scheduler();
    let mut st2 = CompositionState::new();
    st2.mode = InputMode::Native;
    st2.preedit = "fdsf".chars().collect();
    st2.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 4);
    st2.sentence = "发电示范".into();
    st2.candidate.set_page_size(5);
    st2.epoch = 1;
    let st2 = st2
        .with_candidates(vec![
            CandidateEntry::new("发电示范", 1, 0)
                .with_consumed_end(4)
                .with_word_count(1)
                .with_multi_char_word(true),
            CandidateEntry::new("发大水", 1, 1)
                .with_consumed_end(3)
                .with_word_count(1)
                .with_multi_char_word(true),
        ])
        .with_candidate_selection(Some((1, 2)));
    store2.set(Arc::new(st2));
    assert!(sched2.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(
        rec2.committed.lock().unwrap().as_slice(),
        ["发大水".to_string()]
    );
    assert_eq!(store2.get().preedit_str(), "f");
    assert_eq!(
        store2.get().caret.offset,
        1,
        "残部 f 的光标须在末尾以便继续编辑"
    );
}

/// 焦点在只盖住前缀的词上时，空格与数字键同幅行内冻结；最终空格一次上屏整段。
#[test]
fn space_on_prefix_candidate_leaves_the_uncovered_syllable() {
    let (scheduler, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "danyuan".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 7);
    st.sentence = "单元".into();
    st.candidate.set_page_size(7);
    st.epoch = 1;
    let st = st
        .with_candidates(vec![
            CandidateEntry::new("单元", 1, 0)
                .with_consumed_end(7)
                .with_word_count(1)
                .with_reading("dānyuán"),
            CandidateEntry::new("丹羽", 1, 1)
                .with_consumed_end(5)
                .with_word_count(1),
        ])
        .with_candidate_selection(Some((1, 2)));
    store.set(Arc::new(st));
    assert_eq!(store.get().display_preedit_str(), "dan'yu'an");
    rec.committed.lock().unwrap().clear();

    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(' ', 0x0020))));
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "第一次空格应 FreezeSpan，不得提前宿主提交，got {:?}",
        rec.committed.lock().unwrap()
    );
    let after = store.get();
    assert_eq!(after.accumulated_chars, vec!["丹羽".to_string()]);
    assert_eq!(after.preedit_str(), "danyuan");
    assert!(
        after.display_preedit_str().starts_with("丹羽"),
        "组合区保留冻结前缀 + 残部拼音"
    );
    drop(after);

    let mut next = (*store.get()).clone();
    next.sentence = "按".into();
    next.remaining_syllables.clear();
    next.candidate.set_char_candidates(Arc::new([]));
    next.candidate
        .set_candidates(Arc::from(vec![CandidateEntry::new("按", 1, 0)
            .with_consumed_end(2)
            .with_word_count(1)]));
    next.candidate.set_candidate_selection(None);
    next.candidate.set_current_page(0);
    store.set(Arc::new(next));
    assert!(scheduler.on_core_event(CoreEvent::Key(mk_key(' ', 0x0020))));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["丹羽按".to_string()],
        "最终空格一次上屏冻结前缀 + 残部"
    );
}

#[test]
fn caps_flush_commits_confirmed_prefix_and_defers_lamp_to_release() {
    let (sched, store, rec) = mk_scheduler();
    seed_confirmed_prefix(&store);

    // Caps DOWN turning the lamp on: the event's LOCK is pre-toggle (0).
    assert!(!sched.process_protocol_key(mk_caps_key(false, false)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["你好".to_string()],
        "only the confirmed prefix commits"
    );
    assert!(!rec.cleared.lock().unwrap().is_empty());
    assert!(store.get().preedit.is_empty());
    assert!(store.get().accumulated_chars.is_empty());
    assert!(
        !sched.caps_lamp_known_on(),
        "flush frame keeps the pre-toggle lamp (L=0)"
    );

    // Caps UP publishes the post-toggle lamp (L=1).
    assert!(!sched.process_protocol_key(mk_caps_key(true, true)));
    assert!(sched.caps_lamp_known_on(), "release publishes L=1");
}

#[test]
fn caps_without_confirmed_prefix_clears_and_publishes_lamp_on_press() {
    let (sched, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "nihao".chars().collect();
    st.epoch = store.epoch() + 1;
    store.set(Arc::new(st));

    assert!(!sched.process_protocol_key(mk_caps_key(false, false)));
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "no confirmed prefix → no commit"
    );
    assert!(store.get().preedit.is_empty());
    assert!(
        sched.caps_lamp_known_on(),
        "no commit → lamp publishes on press"
    );
}

#[test]
fn caps_repeat_does_not_commit_twice() {
    let (sched, store, rec) = mk_scheduler();
    seed_confirmed_prefix(&store);
    assert!(!sched.process_protocol_key(mk_caps_key(false, false)));
    assert_eq!(rec.committed.lock().unwrap().len(), 1);

    // Repeat DOWN while held: identity, no second flush.
    assert!(!sched.process_protocol_key(mk_caps_key(true, false)));
    assert_eq!(
        rec.committed.lock().unwrap().len(),
        1,
        "repeat must not flush again"
    );

    assert!(!sched.process_protocol_key(mk_caps_key(true, true)));
    assert!(sched.caps_lamp_known_on());
}

/// 按下帧带模糊读音；IBus 随后的 KeyRelease 会按已存候选重画。
/// 重画帧必须仍是 `(suí yuán)`，否则面板上的「随缘」没有音标。
#[test]
fn key_release_keeps_fuzzy_reading() {
    let (sched, store, rec) = mk_scheduler();
    for c in "shuiyuan".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let mut release = mk_key('n', b'n' as u32);
    release.is_key_release = true;
    assert!(!sched.process_protocol_key(release));

    let stored = store.get().active_candidates().to_vec();
    let entry = stored
        .iter()
        .find(|c| c.text == "随缘")
        .expect("随缘 stays in the stored candidate list");
    assert_eq!(entry.reading, "(suí yuán)");

    let frames = rec.shown.lock().unwrap();
    assert!(
        frames.len() >= 2,
        "press and release each publish a candidate frame"
    );
    let last = frames.last().expect("release frame");
    let shown = last
        .iter()
        .find(|(text, _)| text == "随缘")
        .expect("随缘 is on the release frame");
    assert_eq!(shown.1.as_deref(), Some("(suí yuán)"));
}

/// Alt+←/→ 不移动预编辑光标，键交给宿主。
#[test]
fn alt_arrows_pass_preedit_caret_through() {
    let (sched, store, _rec) = mk_scheduler();
    for c in "nihao".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let before = store.get().caret.offset;
    let mut alt_left = mk_key('\0', crate::runtime::keyval::XK_LEFT);
    alt_left.modifiers.alt = true;
    assert!(
        !sched.process_protocol_key(alt_left),
        "Alt+左到达引擎后透传"
    );
    assert_eq!(store.get().caret.offset, before);
    assert!(!store.get().segment_adjusted);
}

/// Shift+←/→ 按音节改段，组合区光标要落到新的段尾。
#[test]
fn shift_arrows_move_preedit_caret_with_the_segment() {
    let (sched, store, rec) = mk_scheduler();
    for c in "shuiyuan".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    assert_eq!(store.get().caret.offset, 8);

    let mut left = mk_key('\0', crate::runtime::keyval::XK_LEFT);
    left.modifiers.shift = true;
    rec.carets.lock().unwrap().clear();
    assert!(sched.process_protocol_key(left));
    assert_eq!(store.get().segment_end, 4, "shui|yuan");
    assert_eq!(store.get().caret.offset, 4);
    assert_eq!(
        rec.carets.lock().unwrap().last().copied(),
        Some("shui'".len()),
        "帧里的光标在音节分隔符之后"
    );

    let mut right = mk_key('\0', crate::runtime::keyval::XK_RIGHT);
    right.modifiers.shift = true;
    assert!(sched.process_protocol_key(right));
    assert_eq!(store.get().segment_end, 8);
    assert_eq!(store.get().caret.offset, 8);
    assert_eq!(
        rec.carets.lock().unwrap().last().copied(),
        Some("shui'yuan".len())
    );
}

/// jiangsussheng 切不出音节。Shift+←/→ 仍要按字符移动光标，才能删掉多出来的 s。
#[test]
fn shift_arrows_step_a_character_when_syllables_do_not_cover() {
    let (sched, store, rec) = mk_scheduler();
    for c in "jiangsussheng".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    assert_eq!(store.get().caret.offset, 13);
    assert!(
        sched.split_syllables("jiangsussheng").is_empty(),
        "这串不是完整拼音，不能按音节跳"
    );

    let mut left = mk_key('\0', crate::runtime::keyval::XK_LEFT);
    left.modifiers.shift = true;
    rec.carets.lock().unwrap().clear();
    assert!(sched.process_protocol_key(left));
    assert_eq!(store.get().caret.offset, 12);
    assert_eq!(rec.carets.lock().unwrap().last().copied(), Some(14));
    assert!(
        !store.get().segment_adjusted,
        "逐字符改光标不把整段标成已改段"
    );

    assert!(sched.process_protocol_key(left));
    assert_eq!(store.get().caret.offset, 11);

    let mut right = mk_key('\0', crate::runtime::keyval::XK_RIGHT);
    right.modifiers.shift = true;
    assert!(sched.process_protocol_key(right));
    assert_eq!(store.get().caret.offset, 12);
    assert_eq!(rec.carets.lock().unwrap().last().copied(), Some(14));
}

/// shegn → 光标移到 g 后删掉 g → 移到 n 后输入 g，应得 sheng。
#[test]
fn shift_then_delete_then_type_rewrites_shegn_into_sheng() {
    let (sched, store, _rec) = mk_scheduler();
    for c in "shegn".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let mut left = mk_key('\0', crate::runtime::keyval::XK_LEFT);
    left.modifiers.shift = true;
    assert!(sched.process_protocol_key(left));
    assert_eq!(store.get().preedit_str(), "shegn");
    assert_eq!(store.get().caret.offset, 4, "sheg|n");

    assert!(sched.process_protocol_key(mk_key('\u{0008}', 0xFF08)));
    assert_eq!(store.get().preedit_str(), "shen");
    assert_eq!(store.get().caret.offset, 3, "she|n");

    let mut right = mk_key('\0', crate::runtime::keyval::XK_RIGHT);
    right.modifiers.shift = true;
    assert!(sched.process_protocol_key(right));
    assert_eq!(store.get().preedit_str(), "shen");
    assert_eq!(store.get().caret.offset, 4, "shen|");

    assert!(sched.process_protocol_key(mk_key('g', b'g' as u32)));
    assert_eq!(store.get().preedit_str(), "sheng");
    assert_eq!(store.get().caret.offset, 5);
}

/// 逐字中间锁定（还有剩余音节）：accumulated/remaining 是
/// `composition_semantic_changed` 的显式维度 → composition_generation 必须 ++。
#[test]
fn per_char_intermediate_select_bumps_composition_generation() {
    let (sched, store, rec) = mk_scheduler();
    seed_per_char(&store, "nihao", &[], &["ni", "hao"], &["你", "尼"]);
    let g0 = sched.composition_generation();
    assert!(sched.select_candidate(0), "逐字相位选字应被消费");
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "还有剩余音节，不得提交"
    );
    assert_eq!(
        sched.composition_generation(),
        CompositionGeneration(g0.0 + 1),
        "逐字中间锁定改变了 accumulated/remaining → 代次应 +1"
    );
}

/// 进入逐字（可切分）：remaining_syllables 被填充是语义变更 → 代次应 +1。
#[test]
fn per_char_enter_setup_bumps_composition_generation() {
    let (sched, store, _rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "pi".chars().collect();
    st.epoch = store.epoch().saturating_add(1);
    store.set(Arc::new(st));
    let epoch = store.epoch();
    let g0 = sched.composition_generation();
    sched.handle_enter_per_char("pi", epoch);
    assert_eq!(
        sched.composition_generation(),
        CompositionGeneration(g0.0 + 1),
        "进入逐字填充了 remaining → 代次应 +1"
    );
}

/// 进入逐字的退化分支（不可切分 → 直接上屏原始输入）同样是 Commit，
/// 必须记 G15 anchor + G17 晋升（曾裸 send_commit 绕过 commit_text）。
#[test]
fn per_char_enter_degenerate_commit_follows_ledger() {
    let (sched, store, rec) = mk_scheduler();
    const RAW: &str = "xqzq";
    assert!(
        split_syllables(&build_syllable_trie(), RAW).is_empty(),
        "前置条件：{RAW} 必须不可切分才会走退化提交"
    );
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = RAW.chars().collect();
    st.epoch = store.epoch().saturating_add(1);
    store.set(Arc::new(st));
    let epoch = store.epoch();
    sched.handle_enter_per_char(RAW, epoch);
    assert_eq!(*rec.committed.lock().unwrap(), vec![RAW.to_string()]);
    let anchor = sched
        .last_commit_anchor()
        .expect("退化提交也必须记 G15 anchor");
    assert_eq!(anchor.input_event_seq, epoch);
    assert_eq!(sched.slab_persistent_len(), 1, "退化提交也应晋升持久区");
}

/// 缺陷5（G17.2/G2 同源记簿）：语义退格删空同样记簿——
/// Slab 代次推进（槽位回收）+ 统一观察点快照同步（与 ClearUI 对齐）。
#[test]
fn semantic_delete_to_empty_syncs_slab_and_snapshot() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "n", "你", 1);
    let slab0 = sched.slab_ring_generation();
    let snap0 = snapshot_syncs(&rec);
    assert!(
        sched.on_semantic_event(
            SemanticInputEvent::DeleteBackward { count: 1 },
            TraceId::new()
        ),
        "语义退格删空应被消费"
    );
    assert!(store.get().preedit.is_empty(), "删空进入 precomposition");
    assert_eq!(
        sched.slab_ring_generation(),
        slab0.wrapping_add(1),
        "删空必须推进 Slab 代次（G17.2 槽位回收）"
    );
    assert!(
        snapshot_syncs(&rec) > snap0,
        "删空必须同步统一观察点快照，使旧 ResultStamp 依赖维度失效（G2）"
    );
}

/// 缺陷1：语义分段提交（on_semantic_event 的 Command::Commit）必须走 commit_text
/// 统一记簿（L2 观察 + Slab 代次推进 + G15 anchor），不得裸调 send_commit。
#[test]
fn semantic_commit_follows_commit_ledger() {
    let (sched, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "nihao".chars().collect();
    st.caret = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
    st.epoch = store.epoch().saturating_add(1);
    store.set(Arc::new(st));

    let slab0 = sched.slab_ring_generation();
    let snap0 = snapshot_syncs(&rec);
    assert!(
        sched.on_semantic_event(
            SemanticInputEvent::CommitClause {
                range: crate::protocol::event::CommitRange { start: 0, end: 2 },
            },
            TraceId::new(),
        ),
        "语义分段提交应被消费"
    );
    assert!(
        sched.slab_ring_generation() != slab0,
        "语义提交必须推进 Slab 代次（G17.2）"
    );
    assert!(
        sched.last_commit_anchor().is_some(),
        "语义提交必须捕获 CommitAnchor（G15）"
    );
    assert!(snapshot_syncs(&rec) > snap0, "语义提交后必须同步快照");
}

/// 数字键 CommitClause 与鼠标 click 同幅：残部 / snapshot / 后帧增强一致。
#[test]
fn digit_and_click_commit_clause_share_lifecycle() {
    fn arm_cloud(sched: &Scheduler) {
        let mut cfg = CoreConfig::default();
        cfg.llm.enabled = true;
        cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
        cfg.llm.model = "test-model".to_string();
        // 端侧异步已废弃；短残部不会武装云语句（≥4 音节）。
        cfg.neural_rerank.mode = NeuralMode::Opportunistic;
        cfg.fallback.prefer_local = true;
        cfg.fallback.local_model_path = Some("/tmp/auri-test-local-model".into());
        sched.set_config(cfg);
        sched.dispatch_force_state(crate::protocol::dispatch::ControlState::Normal);
    }

    // Click path
    let (sched_click, store_click, rec_click) = mk_scheduler();
    arm_cloud(&sched_click);
    seed_composition(&store_click, "nih", "你", 2);
    assert!(sched_click.select_candidate(0));
    let click_preedit = store_click.get().preedit_str();
    let click_revision = store_click.get().revision;
    let click_snap = last_snap_revision(&rec_click);
    let click_exec = sched_click.paint_execution_state();
    let click_commit = rec_click.committed.lock().unwrap().clone();

    // Digit path（同一 seed：页内索引 0 → 键 '1'）
    let (sched_digit, store_digit, rec_digit) = mk_scheduler();
    arm_cloud(&sched_digit);
    seed_composition(&store_digit, "nih", "你", 2);
    assert!(
        sched_digit.process_protocol_key(mk_key('1', 0x31)),
        "数字键 1 应消费为 CommitClause"
    );
    let digit_preedit = store_digit.get().preedit_str();
    let digit_revision = store_digit.get().revision;
    let digit_snap = last_snap_revision(&rec_digit);
    let digit_exec = sched_digit.paint_execution_state();
    let digit_commit = rec_digit.committed.lock().unwrap().clone();

    assert_eq!(click_preedit, "h");
    assert_eq!(digit_preedit, click_preedit, "残部 preedit 必须一致");
    assert_eq!(digit_commit, click_commit, "宿主上屏前缀必须一致");
    assert_eq!(
        digit_snap,
        Some(digit_revision),
        "数字键 clause 后 snapshot 须对齐 revision"
    );
    assert_eq!(
        click_snap,
        Some(click_revision),
        "click clause 后 snapshot 须对齐 revision"
    );
    assert_eq!(click_exec, 0, "短残部 + prefer_local 不得武装端侧异步");
    assert_eq!(
        digit_exec, click_exec,
        "数字键与 click 的后帧增强装配须同幅"
    );
}

/// 缺陷4：逐字相位呈现新帧（进入逐字）与最终清空都必须刷新统一观察点快照。
#[test]
fn per_char_flow_syncs_unified_snapshot() {
    let (sched, store, _rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "pi".chars().collect();
    st.epoch = store.epoch().saturating_add(1);
    store.set(Arc::new(st));
    let epoch = store.epoch();
    let snap0 = snapshot_syncs(&_rec);
    sched.handle_enter_per_char("pi", epoch);
    assert!(
        snapshot_syncs(&_rec) > snap0,
        "进入逐字呈现单字候选必须同步快照"
    );

    seed_per_char(&store, "peng", &["批"], &["peng"], &["评"]);
    let snap1 = snapshot_syncs(&_rec);
    assert!(sched.select_candidate(0), "最后音节选字应被消费");
    assert!(
        snapshot_syncs(&_rec) > snap1,
        "逐字最终清空必须刷新快照使旧 ResultStamp 失效"
    );
}

/// 缺陷5：中英文模式切换必须断开单字组词学习链（防跨模式误组词）。
#[test]
fn mode_switch_breaks_char_commit_chain() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(sched.select_candidate(0), "单字提交应被消费");
    // 链上残留「你」：切英文再切回中文（空 preedit 仅发 SetInputMode，无 ClearUI）。
    // （注：MockInput::input_state 恒返 Native，返回值不反映切换；断链效果由末尾
    //   user_words 断言验证——若 SetInputMode 未断链，则下两个字会被误学为「你走」。）
    sched.set_input_mode(InputMode::Direct);
    sched.set_input_mode(InputMode::Native);
    seed_composition(&store, "zou", "走", 3);
    assert!(sched.select_candidate(0), "第二个单字提交应被消费");
    assert!(
        user_words(&rec).is_empty(),
        "模式切换必须中断单字链，不得跨模式误学「你走」: {:?}",
        user_words(&rec)
    );
}

/// Phase 5 Vector 1：全句一键流（空格提交长句最优候选）
#[test]
fn long_sentence_vector1_happy_path_space_commits_full() {
    let (sched, store, rec) = mk_scheduler();
    let py = "jiangsushengkunshanshiyushanzheng";
    let full_text = "江苏省昆山市玉山镇";
    seed_composition(&store, py, full_text, py.len());

    // 用户按空格一键上屏
    assert!(
        sched.process_protocol_key(mk_key(' ', 0x20)),
        "空格键应被消费"
    );
    // 宿主接收到完整提交
    let commits = rec.committed.lock().unwrap().clone();
    assert_eq!(commits, vec![full_text.to_string()]);
    // 输入法内部清空
    assert!(store.get().preedit.is_empty());
    // 整句直出**不是**用户造词：不得写入用户词库（曾把 19 字整句学成一个"词"）。
    assert!(
        user_words(&rec).is_empty(),
        "整句空格提交不得进入用户词库: {:?}",
        user_words(&rec)
    );
}

/// 整串无法解释时，即使解码器吐出「汉字+残段」，面板也只留原文。
#[test]
fn unexplained_residue_keeps_literal_and_drops_mixed_candidates() {
    let (sched, store, _rec) = mk_scheduler();
    for c in "uuuuuuuuuu".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let texts: Vec<String> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    assert_eq!(texts, vec!["uuuuuuuuuu".to_string()]);

    let (sched, store, _rec) = mk_scheduler();
    for c in "nihaoxxx".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let texts: Vec<String> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    assert_eq!(
        texts,
        vec!["nihaoxxx".to_string()],
        "不得留下「你好」或「你好xxx」"
    );
}

/// `nihoa` 只差一个字节。纠错关着时仍是原文；打开后才允许进词网格。
/// 大段残段即使打开纠错也不进。
#[test]
fn near_miss_enters_lattice_only_when_correction_is_on() {
    let (sched, store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.correction_enabled = false;
    sched.set_config(cfg);
    for c in "nihoa".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let texts: Vec<String> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    assert_eq!(texts, vec!["nihoa".to_string()]);

    let (sched, store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.correction_enabled = true;
    sched.set_config(cfg);
    for c in "nihoa".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let texts: Vec<String> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    assert!(
        texts.iter().any(|t| t == "你好"),
        "纠错打开时差一点的残段要进词网格，得到 {texts:?}"
    );

    let (sched, store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.correction_enabled = true;
    sched.set_config(cfg);
    for c in "uuuuuuuuuu".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let texts: Vec<String> = store
        .get()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();
    assert_eq!(texts, vec!["uuuuuuuuuu".to_string()]);
}

/// Phase 5 Vector 3：残部拼音退格隔离流（不向宿主发送伪退格，仅内部删词）
#[test]
fn long_sentence_vector3_clause_commit_then_backspace_consumes_residual_only() {
    let (sched, store, rec) = mk_scheduler();
    let py = "jiangsushengkunshanshiyushanzheng";
    seed_composition(&store, py, "江苏省", 12);
    assert!(sched.select_candidate(0));
    assert_eq!(&store.get().preedit_str()[12..], "kunshanshiyushanzheng");
    assert_eq!(store.get().accumulated_chars, vec!["江苏省".to_string()]);
    assert!(rec.committed.lock().unwrap().is_empty());

    // 用户在残部拼音上按 Backspace
    assert!(
        sched.process_protocol_key(mk_key('\u{0008}', 0xFF08)),
        "退格键应被消费"
    );
    // 残部删去末尾字符 'g'
    assert_eq!(&store.get().preedit_str()[12..], "kunshanshiyushanzhen");
    // 宿主未收到任何伪退格或多余提交
    assert!(rec.committed.lock().unwrap().is_empty());
    // accumulated_chars 保持不变
    assert_eq!(store.get().accumulated_chars, vec!["江苏省".to_string()]);
}

/// Phase 5 Vector 4：中途标点流（断句上屏，全词先行，标点跟随）
#[test]
fn long_sentence_vector4_punct_commits_full_phrase_then_punct() {
    let (sched, store, rec) = mk_scheduler();
    let py = "jiangsushengkunshan";
    seed_composition(&store, py, "江苏省昆山", py.len());

    // 用户输入逗号 ',' 断句
    assert!(
        sched.process_protocol_key(mk_key(',', 0x2C)),
        "标点应被消费"
    );
    assert!(store.get().preedit.is_empty(), "标点提交后 preedit 清空");
    let commits = rec.committed.lock().unwrap().clone();
    assert_eq!(commits.len(), 2, "应依序提交全句与标点");
    assert_eq!(commits[0], "江苏省昆山");
    assert_eq!(commits[1], "，", "中文态半角标点转为全角");
}

/// 双流分页交织：首屏 Slot 0/1 整词，Slot 2/3 首字单字；按数字键 3 定字后 Preedit 呈「山zhen」并继续定字
#[test]
fn test_interleaved_candidates_digit_select_and_commit() {
    let (sched, store, rec) = mk_scheduler();
    for c in "shanzhen".chars() {
        sched.process_protocol_key(mk_key(c, c as u32));
    }

    // 1. 验证首屏候选交织契约：前两位整词，后两位首音节单字
    let st = store.get();
    assert_eq!(st.display_preedit_str(), "shan'zhen");
    assert!(st.candidates().len() >= 4);
    assert_eq!(st.candidates()[0].text, "山珍");
    assert_eq!(st.candidates()[0].consumed_end, 8);
    assert_eq!(st.candidates()[1].text, "山镇");
    assert_eq!(st.candidates()[1].consumed_end, 8);
    assert_eq!(st.candidates()[2].text, "山");
    assert_eq!(st.candidates()[2].consumed_end, 4);
    assert_eq!(st.candidates()[3].text, "善");
    assert_eq!(st.candidates()[3].consumed_end, 4);

    // 2. 按数字键 '3' 选择 Slot 2（「山」）
    let consumed = sched.process_protocol_key(mk_key('3', 0x33));
    assert!(consumed, "数字键 3 应被消费用于选定首音节单字「山」");

    // 3. 验证进入行内冻结态：Preedit 呈现「山zhen」，候选刷新为残部 zhen 的候选
    let st = store.get();
    assert_eq!(st.accumulated_chars, vec!["山".to_string()]);
    assert_eq!(st.display_preedit_str(), "山zhen");
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "行内冻结时不提前上屏"
    );
    assert!(st.candidates().len() >= 4);
    // 整句「山珍」的残部「珍」作为首选保留，随后是 zhen 的单字。
    assert_eq!(st.candidates()[0].text, "珍");
    assert_eq!(st.candidates()[1].text, "真");
    assert_eq!(st.candidates()[2].text, "针");
    assert_eq!(st.candidates()[3].text, "镇");

    // 4. 按数字键 '4' 选择「镇」（残部耗尽，终结提交）
    let consumed = sched.process_protocol_key(mk_key('4', 0x34));
    assert!(consumed, "数字键 3 应确认「镇」并原子提交整句");

    // 5. 验证最终提交「山镇」，Preedit 清空
    let st = store.get();
    assert!(st.preedit.is_empty(), "提交后 preedit 清空");
    let commits = rec.committed.lock().unwrap().clone();
    assert_eq!(
        commits,
        vec!["山镇".to_string()],
        "最终提交文本应为「山镇」"
    );
}

#[test]
fn surrounding_split_uses_utf8_byte_caret() {
    let (before, after) = split_surrounding_at_byte("妈妈今天", "妈妈".len());
    assert_eq!(before, "妈妈");
    assert_eq!(after, "今天");
    let (ascii_before, ascii_after) = split_surrounding_at_byte("hello", 5);
    assert_eq!(ascii_before, "hello");
    assert_eq!(ascii_after, "");
}

#[test]
fn surrounding_selection_slice_is_utf8_safe() {
    let text = "妈妈今天去医院";
    let caret = "妈妈".len();
    let anchor = "妈妈今天".len();
    let (sel, selected) = slice_surrounding_selection(text, caret, anchor);
    assert_eq!(selected, "今天");
    assert_eq!(sel.anchor, caret);
    assert_eq!(sel.focus, anchor);
    assert!(!sel.is_caret());

    let (empty_sel, empty_text) = slice_surrounding_selection(text, caret, caret);
    assert!(empty_text.is_empty());
    assert!(empty_sel.is_caret());

    // Mid-codepoint offset clamps back to a char boundary.
    let mid = caret + 1;
    let (_, mid_selected) = slice_surrounding_selection(text, mid, anchor);
    assert_eq!(mid_selected, "今天");
}

#[test]
fn surrounding_observation_writes_selected_text_into_context() {
    let (sched, _store, _rec) = mk_scheduler();
    let text = "妈妈今天去医院";
    let caret = "妈妈".len();
    let anchor = "妈妈今天".len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: text.into(),
        caret,
        anchor,
    }));
    let snap = sched.context_snapshot().expect("context after surrounding");
    assert_eq!(snap.text.surrounding_before, "妈妈");
    assert_eq!(snap.text.surrounding_after, "今天去医院");
    assert_eq!(snap.text.selected_text, "今天");
    assert!(!snap.text.selection.is_caret());
}

/// Space 有建议时仍只提交 ROW2 候选，不采纳建议。
#[test]
fn space_with_suggestions_commits_row2_only() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    sched.activate_ghost("泥", 0.9, false, store.get().epoch);
    assert!(sched.process_protocol_key(mk_key(' ', b' ' as u32)));
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["你".to_string()],
        "Space 只提交 Stable/ROW2"
    );
    assert!(sched.ghost_state.lock().unwrap().is_empty());
}

/// 空建议槽数字 6：Consume+No-op，preedit 不变。
#[test]
fn digit6_empty_suggestion_slot_consumes_noop() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(sched.ghost_state.lock().unwrap().is_empty());
    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert!(rec.committed.lock().unwrap().is_empty());
    assert_eq!(store.get().preedit_str(), "ni");
    assert_eq!(store.get().candidates()[0].text, "你");
}

/// 行内冻结退格防呆对称：先删残部拼音，删空后回滚解冻已定单字
#[test]
fn test_interleaved_freeze_backspace_unfreezes_char() {
    let (sched, store, _rec) = mk_scheduler();
    for c in "shanzhen".chars() {
        sched.process_protocol_key(mk_key(c, c as u32));
    }

    // 按 '3' 选定「山」，进入「山zhen」
    assert!(sched.process_protocol_key(mk_key('3', 0x33)));
    assert_eq!(store.get().display_preedit_str(), "山zhen");

    // 退格 4 次依次删除残部 "zhen"
    for _ in 0..4 {
        assert!(sched.process_protocol_key(mk_key('\u{0008}', 0xFF08)));
    }
    assert_eq!(store.get().display_preedit_str(), "山");

    // 第 5 次退格：残部已空，解冻「山」，恢复首音节拼音 shan
    assert!(sched.process_protocol_key(mk_key('\u{0008}', 0xFF08)));
    let st = store.get();
    assert!(st.accumulated_chars.is_empty(), "「山」被解冻撤回");
    assert_eq!(st.display_preedit_str(), "shan");
}

#[test]
fn replacing_the_identity_table_keeps_the_mode_record() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_mode_scope(crate::runtime::mode_memory::ModeScope::PerApp);
    sched.set_raw_app_identity(auri_protocol::RawAppIdentity {
        app_id: Some("com.visualstudio.code".into()),
        ..auri_protocol::RawAppIdentity::default()
    });
    let mut alias = std::collections::BTreeMap::new();
    alias.insert("com.visualstudio.code".into(), "code".into());
    sched.replace_app_identity(auri_protocol::AppIdentitySnapshot::new(
        alias,
        std::collections::BTreeSet::new(),
        std::collections::BTreeSet::new(),
    ));
    let _ = sched.focus_in();
    let _ = sched.toggle_input_mode();
    assert!(store.get().is_direct());

    let mut alias = std::collections::BTreeMap::new();
    alias.insert("com.visualstudio.code".into(), "code".into());
    let mut surface = std::collections::BTreeSet::new();
    surface.insert("ukui-control-center".into());
    sched.replace_app_identity(auri_protocol::AppIdentitySnapshot::new(
        alias,
        std::collections::BTreeSet::new(),
        surface,
    ));
    let _ = sched.focus_in();
    assert!(
        store.get().is_direct(),
        "换表不清除已有记录；同一条原始身份仍是英文"
    );
}

#[test]
fn native_digit_still_selects_candidate() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(
        sched.process_protocol_key(mk_key('1', 0x31)),
        "Native composing digit must select candidate"
    );
    assert!(
        store.get().preedit.is_empty()
            || !store.get().accumulated_chars.is_empty()
            || !_rec.committed.lock().unwrap().is_empty(),
        "digit select must commit or freeze"
    );
}

#[test]
fn experiment_ctrl_right_prefers_selected_text_context() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation_ready(&sched);
    let text = "本报告主要研究输入法续写";
    let caret = "本报告".len();
    let anchor = text.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: text.into(),
        caret,
        anchor,
    }));

    let consumed =
        with_experiment_ctrl_right(true, || sched.process_protocol_key(ctrl_right_key()));

    assert!(consumed, "有选区时应消费 Ctrl+Right");
    assert!(sched.continuation_pending(), "应武装续写 hold");
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    let req =
        as_continuation(rx.try_recv().expect("continuation job")).expect("continuation payload");
    assert_eq!(req.left, "主要研究输入法续写");
}

#[test]
fn idle_tab_cuts_preceding_text_at_sentence_boundary() {
    let (sched, _store, rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg.continuation.enabled = true;
    cfg.continuation.context_window_chars = 100;
    let _ = sched.set_config(cfg);
    sched.set_continuation_host_profile(true, true);

    // 100 字窗口从甲句中间开始；应丢半句，从「乙…」整句开始。
    let full_before = format!("{}。{}", "甲".repeat(50), "乙".repeat(80));
    let caret = full_before.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: full_before,
        caret,
        anchor: caret,
    }));

    assert!(sched.process_protocol_key(mk_key('\t', 0xFF09)));
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    let req =
        as_continuation(rx.try_recv().expect("continuation job")).expect("continuation payload");
    assert_eq!(req.left, "乙".repeat(80));
}

#[test]
fn idle_tab_passes_through_without_context() {
    let (sched, _store, _rec) = mk_scheduler();
    enable_continuation_ready(&sched);
    assert!(!sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert!(!sched.continuation_pending());
}
