//! Presentation / projection / plan tests.

use super::*;

use crate::protocol::runtime::EffectivePolicySnapshot;

#[test]
fn default_plan_is_complete() {
    assert_eq!(
        post_frame_refining_mask(
            &InferencePlan::default(),
            &EffectivePolicySnapshot::default(),
            "ni",
            false,
            false,
        ),
        0
    );
}

#[test]
fn cloud_ready_composing_is_refining() {
    let mut plan = InferencePlan::default();
    plan.cloud_sentence = CloudSentence::Enabled { provider_id: 0 };
    let mut policy = EffectivePolicySnapshot::default();
    policy.cloud_allowed = true;
    let mask = post_frame_refining_mask(&plan, &policy, "ni", false, true);
    assert_ne!(mask, 0);
    assert_eq!(mask, DependencyMask::local_candidate_rerank().0 as u32);
}

#[test]
fn on_device_neural_no_longer_arms() {
    let mut plan = InferencePlan::default();
    plan.neural_rerank = NeuralPolicy {
        mode: NeuralMode::Opportunistic,
        ..NeuralPolicy::default()
    };
    let mut policy = EffectivePolicySnapshot::default();
    policy.neural_allowed = true;
    // 端侧异步已移除；仅云语句平面可武装。
    assert_eq!(
        post_frame_refining_mask(&plan, &policy, "ni", false, false),
        0,
        "纯端侧不得再武装 Enhancement"
    );
    assert_eq!(
        post_frame_refining_mask(&plan, &policy, "ni", false, false),
        0
    );
    plan.neural_rerank.mode = NeuralMode::Disabled;
    assert_eq!(
        post_frame_refining_mask(&plan, &policy, "ni", false, false),
        0
    );
}

#[test]
fn barrier_or_empty_preedit_is_complete() {
    let mut plan = InferencePlan::default();
    plan.cloud_sentence = CloudSentence::Enabled { provider_id: 0 };
    let mut policy = EffectivePolicySnapshot::default();
    policy.cloud_allowed = true;
    assert_eq!(
        post_frame_refining_mask(&plan, &policy, "ni", true, true),
        0
    );
    assert_eq!(
        post_frame_refining_mask(&plan, &policy, "", false, true),
        0
    );
}

#[test]
fn pending_frame_ready_limit_is_two() {
    assert_eq!(PENDING_FRAME_READY_LIMIT, 2);
}

#[test]
fn enhancement_cadence_requires_gap_and_ambiguity() {
    assert!(enhancement_cadence_permits(u64::MAX, true));
    assert!(enhancement_cadence_permits(251, true));
    assert!(!enhancement_cadence_permits(250, true), "须严格大于 250ms");
    assert!(!enhancement_cadence_permits(500, false), "无歧义不武装");
    assert!(!enhancement_cadence_permits(0, true), "连打不武装");
}

#[test]
fn present_page_sends_all_with_global_labels() {
    let all: Vec<Candidate> = (0..11)
        .map(|i| Candidate::new(format!("c{i}"), 1.0, CandidateSource::Viterbi, 1))
        .collect();
    // 宿主自行分页：present 发**全量**列表，标签按 1-9/0 循环（10 条一循环）。
    let painted = page_candidates_for_present(&all, 1, 5);
    assert_eq!(painted.len(), 11, "全量列表交给宿主，由其计算页数");
    assert_eq!(painted[0].text, "c0");
    assert_eq!(painted[0].display_label.as_deref(), Some("1"));
    assert_eq!(painted[4].display_label.as_deref(), Some("5"));
    // 第 10 条回到 "0"（与 Runtime 数字键选词的 1-9/0 映射一致）。
    assert_eq!(painted[9].display_label.as_deref(), Some("0"));
    assert_eq!(painted[10].display_label.as_deref(), Some("1"));
}

/// 逐字相位 present 同样发全量（page_size 由适配层配置宿主表）。
#[test]
fn per_char_present_sends_full_list() {
    let all: Vec<Candidate> = (0..9)
        .map(|i| Candidate::new(format!("字{i}"), 1.0, CandidateSource::Jianpin, 1))
        .collect();
    let painted = page_candidates_for_present(&all, 0, 5);
    assert_eq!(painted.len(), 9);
    assert_eq!(painted[0].display_label.as_deref(), Some("1"));
    assert_eq!(painted[4].display_label.as_deref(), Some("5"));
}

#[test]
/// 默认段只记录路径首词，不把候选收成该段（槽 0 仍是整句，由 place_at_front 钉住）。
fn default_segment_is_the_first_word_and_stays_pinned() {
    let sentence = Candidate::new("你好世界", 1.0, CandidateSource::Viterbi, 4)
        .with_word_count(2)
        .with_consumed_end(11)
        .with_head(5, 2);
    let (end, head) = default_segment_head(&sentence, 11).expect("首词");
    assert_eq!(end, 5);
    assert_eq!(head, "你好");

    let whole = Candidate::new("你好", 1.0, CandidateSource::Viterbi, 2)
        .with_word_count(1)
        .with_consumed_end(5)
        .with_head(5, 2);
    assert!(default_segment_head(&whole, 5).is_none());

    let abbrev = Candidate::new("你好世界", 1.0, CandidateSource::Jianpin, 4)
        .with_word_count(2)
        .with_consumed_end(11)
        .with_head(5, 2);
    assert!(default_segment_head(&abbrev, 11).is_none());
}

#[test]
fn sentence_stays_in_front_of_a_full_word() {
    let sentence = Candidate::new("江苏省昆山市", 1.0, CandidateSource::Viterbi, 6)
        .with_word_count(2)
        .with_consumed_end(22)
        .with_multi_char_word(true);
    let mut list = vec![
        Candidate::new("江苏省", 3.0, CandidateSource::Viterbi, 3)
            .with_word_count(1)
            .with_consumed_end(12)
            .with_multi_char_word(true),
        sentence.clone(),
    ];
    place_at_front(&mut list, sentence);
    assert_eq!(list[0].text, "江苏省昆山市");
    assert_eq!(list[0].consumed_end, 22);
    assert_eq!(list[1].text, "江苏省");
}

/// 高置信 Emoji 只进 ROW3 建议区，不占 ROW2 候选页。
#[test]
fn emoji_suggestion_uses_row3_without_displacing_row2() {
    let (sched, store, rec) = mk_scheduler_with_capability(Arc::new(MockEmojiCapability {
        hit_query: "高兴",
        emoji: "😊",
        score: 3,
    }));
    for c in "gaoxing".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let candidates = store.get().candidates().clone();
    let texts: Vec<&str> = candidates.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(
        texts.first().copied(),
        Some("高兴"),
        "槽 0 仍是整词: {texts:?}"
    );
    assert!(
        !texts.contains(&"😊"),
        "Emoji 不得进入 ROW2 候选: {texts:?}"
    );

    let bank = sched.ghost_state.lock().unwrap();
    let (slot, suggestion) = bank.iter_filled().next().expect("ROW3 应有 Emoji");
    assert_eq!(slot, 0, "空建议银行里先到先得占首槽");
    assert_eq!(suggestion.text, "😊");
    assert_eq!(
        suggestion.channel,
        crate::runtime::admission::SuggestionChannel::Emoji
    );
    drop(bank);

    // 空格仍提交槽 0 的整词，不被 Emoji 抢走。
    assert!(sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        &["高兴".to_string()],
        "空格必须提交槽 0 的整词"
    );
}

/// 多个 Emoji 共享同一完全匹配关键词时，description 完全匹配者优先。
#[test]
fn emoji_description_exact_wins_keyword_exact_tie() {
    struct TieCapability;
    impl CapabilityService for TieCapability {
        fn filter(&self, _constraints: &Constraints) -> Vec<CapabilityStage> {
            vec![
                CapabilityStage {
                    id: "Trie",
                    is_sync: true,
                    priority: 0,
                },
                CapabilityStage {
                    id: "Emoji",
                    is_sync: true,
                    priority: 1,
                },
            ]
        }
        fn search_emoji(&self, query: &str) -> Vec<EmojiHit> {
            if query != "高兴" {
                return Vec::new();
            }
            vec![
                EmojiHit {
                    emoji: "🙂".to_string(),
                    description: "测试表情".to_string(),
                    score: 3,
                },
                EmojiHit {
                    emoji: "😊".to_string(),
                    description: "高兴".to_string(),
                    score: 3,
                },
            ]
        }
        fn record_latency(&self, _stage: &str, _latency_ms: u64) {}
        fn ai_tracker(&self) -> Option<Arc<dyn LatencySink>> {
            None
        }
    }

    let (sched, _store, _rec) = mk_scheduler_with_capability(Arc::new(TieCapability));
    for c in "gaoxing".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let bank = sched.ghost_state.lock().unwrap();
    let (_, suggestion) = bank.iter_filled().next().expect("应有一个 Emoji 建议");
    assert_eq!(
        suggestion.text, "😊",
        "description 完全匹配优先于普通关键词匹配"
    );
}

/// 包含/前缀匹配不得进入内联建议区。
#[test]
fn fuzzy_emoji_match_is_not_inlined() {
    let (sched, store, _rec) = mk_scheduler_with_capability(Arc::new(MockEmojiCapability {
        hit_query: "高兴",
        emoji: "😊",
        score: 2,
    }));
    for c in "gaoxing".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    assert_eq!(
        store.get().candidates().first().map(|c| c.text.as_str()),
        Some("高兴")
    );
    assert!(
        !sched
            .ghost_state
            .lock()
            .unwrap()
            .has_channel(crate::runtime::admission::SuggestionChannel::Emoji),
        "非完全匹配不得占用建议槽"
    );
}

#[test]
fn grouped_duplicate_candidates_share_display_action_map() {
    let (sched, store, rec) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "aihuabing".chars().collect();
    st.caret = CaretPosition::new(
        crate::protocol::event::CaretCoordinateSpace::PinyinSyllable,
        9,
    );
    st.sentence = "爱滑冰".to_string();
    st.candidate.set_page_size(5);
    st.candidate.set_candidates(Arc::from(vec![
        CandidateEntry::new("爱滑冰", 1, 0)
            .with_consumed_end(9)
            .with_word_count(2)
            .with_multi_char_word(true),
        CandidateEntry::new("爱滑冰", 1, 1)
            .with_consumed_end(9)
            .with_word_count(2)
            .with_multi_char_word(true),
        CandidateEntry::new("唉滑冰", 1, 2)
            .with_consumed_end(9)
            .with_word_count(2)
            .with_multi_char_word(true),
    ]));
    store.set(Arc::new(st));

    assert_eq!(sched.active_candidate_total(), 2, "重复 surface 只占一个组");
    assert!(sched.select_candidate(1), "第 2 个展示组应可选");
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["唉滑冰"],
        "display 1 必须映射到 canonical 2"
    );
}

/// 多段混排暂不解析：`AguETF` 原文兜底，防止两段适配器长成通用分段器。
#[test]
fn multi_segment_mixed_falls_back_to_raw() {
    let (sched, store, rec) = mk_scheduler();
    assert!(sched.process_protocol_key(mk_shift_key('a')));
    for c in "gu".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    for c in "ETF".chars() {
        assert!(sched.process_protocol_key(mk_shift_key(c)));
    }
    let st = store.get();
    assert_eq!(st.preedit_str(), "AguETF");
    assert_eq!(
        st.candidates()
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>(),
        vec!["AguETF"]
    );
    assert!(sched.process_protocol_key(mk_key(' ', 0x20)));
    assert_eq!(
        rec.committed.lock().unwrap().last().map(String::as_str),
        Some("AguETF")
    );
}
