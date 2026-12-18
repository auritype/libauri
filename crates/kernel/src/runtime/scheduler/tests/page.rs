//! Page / presentation-window tests.

use super::*;

/// L0=16 简拼整词接近末页时，翻页触发 L1 追加且不踢回首页。
#[test]
fn flip_page_expands_abbrev_wholes_l1_near_end() {
    let (sched, store, _rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "js".chars().collect();
    st.candidate.set_page_size(7);
    st.epoch = 1;
    let l0: Vec<CandidateEntry> = (0..16)
        .map(|i| {
            CandidateEntry::new(format!("L0{i}"), 1, i)
                .with_consumed_end(2)
                .with_word_count(1)
                .with_multi_char_word(true)
        })
        .collect();
    store.set(Arc::new(st.with_candidates(l0)));
    assert_eq!(store.get().total_pages(), 3);
    assert_eq!(store.get().current_page(), 0);

    // 首页 Next：尚未到末两页，不拉 L1。
    assert!(sched.flip_page(1));
    let mid = store.get();
    assert_eq!(mid.current_page(), 1);
    assert_eq!(mid.active_candidates().len(), 16);

    // 末两页内 Next：追加 L1，页码前进且列表变长。
    assert!(sched.flip_page(1));
    let after = store.get();
    assert_eq!(after.current_page(), 2);
    assert!(
        after.active_candidates().len() > 16,
        "L1 应追加简拼整词: {}",
        after.active_candidates().len()
    );
    assert!(
        after.active_candidates().iter().any(|e| e.text == "结束语"),
        "Mock L1 应含「结束语」"
    );
    // 再翻一次不应重复追加（同 preedit 只尝试一次）。
    let n = after.active_candidates().len();
    assert!(sched.flip_page(1));
    assert_eq!(store.get().active_candidates().len(), n);
}

#[test]
fn abbrev_l1_inserts_before_leading_initial_chars() {
    let (sched, store, _rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "js".chars().collect();
    st.candidate.set_page_size(7);
    st.epoch = 1;
    let mut l0: Vec<CandidateEntry> = (0..16)
        .map(|i| {
            CandidateEntry::new(format!("L0{i}"), 1, i)
                .with_consumed_end(2)
                .with_word_count(1)
                .with_multi_char_word(true)
        })
        .collect();
    l0.push(
        CandidateEntry::new("结", 1, 16)
            .with_consumed_end(1)
            .with_word_count(1),
    );
    store.set(Arc::new(st.with_candidates(l0)));

    assert!(sched.flip_page(1));
    assert!(sched.flip_page(1));
    let after = store.get();
    let texts: Vec<&str> = after
        .active_candidates()
        .iter()
        .map(|e| e.text.as_str())
        .collect();
    let l1 = texts.iter().position(|t| *t == "结束语").expect("L1");
    let ch = texts.iter().position(|t| *t == "结").expect("首声母单字");
    assert!(l1 < ch, "简拼整词应插在首声母单字之前: {texts:?}");
    assert_eq!(texts.last().copied(), Some("结"));
}

#[test]
fn habit_personalization_fills_first_free_slot_when_not_on_page() {
    let (mut sched, store, _rec) = mk_scheduler();
    bind_habit(&mut sched, "gao", "搞");
    seed_candidate_texts(&store, "gao", &["高", "告"]);
    let current = store.get();
    sched.sync_post_frame_habit_personalization(&current);
    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("搞"));
    assert_eq!(
        bank.get(0).map(|g| g.channel),
        Some(crate::runtime::admission::SuggestionChannel::HabitPersonalization)
    );
}

/// 回归：去重只看**可见页**。偏好字在词库块里（第 6 条以后）但不在 1–5 时，
/// 必须进入建议槽；历史 bug 用全量候选过滤，导致单音节永远无法推荐。
#[test]
fn habit_personalization_uses_only_visible_page() {
    let (mut sched, store, _rec) = mk_scheduler();
    bind_habit(&mut sched, "gao", "搞");
    seed_candidate_texts(&store, "gao", &["高", "告", "糕", "郜", "皋", "搞"]);
    let current = store.get();
    assert_eq!(current.page_candidates().len(), 5);
    sched.sync_post_frame_habit_personalization(&current);
    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(
        bank.get(0).map(|g| g.text.as_str()),
        Some("搞"),
        "第 6 条候选不在可见页，应作为习惯推荐占槽"
    );
}
