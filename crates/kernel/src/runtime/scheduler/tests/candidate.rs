//! Candidate ordering / merge tests.

use super::*;

#[test]
fn merge_same_surface_keeps_exact_path_over_higher_score_fuzzy_path() {
    use crate::foundation::candidate::MatchQuality;
    let merged = merge_candidates(
        vec![
            Candidate::new("分析", 100.0, CandidateSource::Viterbi, 2)
                .with_match_quality(MatchQuality::Fuzzy),
            Candidate::new("分析", -10.0, CandidateSource::Viterbi, 2)
                .with_match_quality(MatchQuality::Exact),
        ],
        InputScheme::FullPinyin,
        "fenxi",
    );
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].match_quality, MatchQuality::Exact);
    assert_eq!(merged[0].weight, -10.0);
}

#[test]
fn local_generative_oov_reaches_suggestion_without_memory() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    assert!(sched.offer_local_generative("好", "hao", false, 0.4, 0.0, false));
    assert_eq!(
        store
            .get()
            .speculative_slot()
            .as_ref()
            .map(|slot| slot.text.as_str()),
        Some("好")
    );
    assert_eq!(store.get().candidates()[0].text, "你");
    assert!(!sched.offer_local_generative("安", "an", false, 0.4, 0.0, false));
}

#[test]
fn surrounding_prefix_words_takes_trailing_cjk() {
    // 末二字在末尾，供 context.rev() / Ghost 优先取双字搭配。
    assert_eq!(
        surrounding_prefix_words("峰值最大"),
        vec!["峰值最大".to_string(), "最大".to_string()]
    );
    assert_eq!(surrounding_prefix_words("最大"), vec!["最大".to_string()]);
    assert!(surrounding_prefix_words("hello").is_empty());
    assert_eq!(
        surrounding_prefix_words("说：最大"),
        vec!["最大".to_string()]
    );
}

#[test]
fn empty_identity_keeps_the_shared_mode_across_focus() {
    let (sched, store, _rec) = mk_scheduler();
    let _ = sched.toggle_input_mode();
    assert!(store.get().is_direct());
    let _ = sched.focus_out();
    let _ = sched.focus_in();
    assert!(
        store.get().is_direct(),
        "空身份在共享策略下不把英文打回中文"
    );
}

#[test]
fn per_app_focus_restores_each_application() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_mode_scope(crate::runtime::mode_memory::ModeScope::PerApp);
    sched.set_raw_app_identity(auri_protocol::RawAppIdentity {
        process_name: Some("code".into()),
        ..auri_protocol::RawAppIdentity::default()
    });
    let _ = sched.focus_in();
    let _ = sched.toggle_input_mode();
    assert!(store.get().is_direct());

    sched.set_raw_app_identity(auri_protocol::RawAppIdentity {
        process_name: Some("wechat".into()),
        ..auri_protocol::RawAppIdentity::default()
    });
    let _ = sched.focus_in();
    assert!(store.get().is_native());

    sched.set_raw_app_identity(auri_protocol::RawAppIdentity {
        process_name: Some("code".into()),
        ..auri_protocol::RawAppIdentity::default()
    });
    let _ = sched.focus_in();
    assert!(store.get().is_direct());
}

#[test]
fn password_secret_does_not_write_direct() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_host_field_type_usable(true);
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "email".into(),
    }));
    assert!(store.get().is_direct());
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SecurityContextChanged {
        envelope: PrivacyEnvelope::Secret,
    }));
    assert!(store.get().password_mode);
    assert!(
        store.get().is_native(),
        "Secret leaves host overlay and restores stash; must not paint Direct"
    );
    assert!(!sched.host_direct_overlay_active());
}

/// `Agu`：字面前缀 + 拼音尾巴；已知搭配 A股 第一，原文第二，其余汉字候选在后。
#[test]
fn mixed_case_agu_puts_known_collocation_then_raw() {
    let (sched, store, rec) = mk_scheduler();
    assert!(sched.process_protocol_key(mk_shift_key('a')));
    assert!(sched.process_protocol_key(mk_key('g', 'g' as u32)));
    assert!(sched.process_protocol_key(mk_key('u', 'u' as u32)));

    let st = store.get();
    assert_eq!(st.preedit_str(), "Agu", "组合区必须保留用户敲的大写");
    assert_eq!(
        st.candidates()
            .iter()
            .map(|c| c.text.as_str())
            .take(4)
            .collect::<Vec<_>>(),
        vec!["A股", "Agu", "A古", "A故"],
        "已知搭配优先，原文固定第二"
    );
    assert!(rec.committed.lock().unwrap().is_empty());
    assert_eq!(st.mode, InputMode::Native);

    assert!(sched.process_protocol_key(mk_key(' ', 0x20)));
    assert_eq!(
        rec.committed.lock().unwrap().last().map(String::as_str),
        Some("A股"),
        "空格上屏焦点候选 A股"
    );
}

/// `fenxiAI`：拼音前缀 + 全大写缩写；混排第一、原文第二、纯拼音第三。
#[test]
fn mixed_case_fenxi_ai_projects_mixed_raw_and_pure() {
    let (sched, store, rec) = mk_scheduler();
    for c in "fenxi".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    assert!(sched.process_protocol_key(mk_shift_key('a')));
    assert!(sched.process_protocol_key(mk_shift_key('i')));

    let st = store.get();
    assert_eq!(st.preedit_str(), "fenxiAI");
    assert_eq!(
        st.candidates()
            .iter()
            .map(|c| c.text.as_str())
            .take(3)
            .collect::<Vec<_>>(),
        vec!["分析AI", "fenxiAI", "分析爱"],
        "混排 > 原文 > 纯拼音"
    );
    assert!(rec.committed.lock().unwrap().is_empty());

    assert!(sched.process_protocol_key(mk_key('2', 0x32)));
    assert_eq!(
        rec.committed.lock().unwrap().last().map(String::as_str),
        Some("fenxiAI"),
        "数字 2 选原文候选，必须保留大小写"
    );
}

/// `macOS`：整串 camelCase 没有可解析拼音，只给原文；不生成 马cOS。
#[test]
fn mixed_case_macos_is_raw_only() {
    let (sched, store, rec) = mk_scheduler();
    for c in "mac".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    assert!(sched.process_protocol_key(mk_shift_key('o')));
    assert!(sched.process_protocol_key(mk_shift_key('s')));

    let st = store.get();
    assert_eq!(st.preedit_str(), "macOS");
    assert_eq!(
        st.candidates()
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>(),
        vec!["macOS"],
        "没有拼音解释时不得硬造混排"
    );
    assert!(sched.process_protocol_key(mk_key(' ', 0x20)));
    assert_eq!(
        rec.committed.lock().unwrap().last().map(String::as_str),
        Some("macOS")
    );
}

/// `eBay`：单字母前缀的 camelCase；即使小写视图可解，也只给原文。
#[test]
fn mixed_case_one_letter_prefix_is_raw_only() {
    let (sched, store, rec) = mk_scheduler();
    assert!(sched.process_protocol_key(mk_key('e', 'e' as u32)));
    assert!(sched.process_protocol_key(mk_shift_key('b')));
    for c in "ay".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let st = store.get();
    assert_eq!(st.preedit_str(), "eBay");
    assert_eq!(
        st.candidates()
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>(),
        vec!["eBay"]
    );
    assert!(sched.process_protocol_key(mk_key(' ', 0x20)));
    assert_eq!(
        rec.committed.lock().unwrap().last().map(String::as_str),
        Some("eBay")
    );
}

/// `niHao`：小写开头且整串能按拼音解；汉字第一，原文第二/回车。
#[test]
fn mixed_case_ni_hao_prefers_pure_pinyin_then_raw() {
    let (sched, store, rec) = mk_scheduler();
    for c in "ni".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    assert!(sched.process_protocol_key(mk_shift_key('h')));
    for c in "ao".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }

    let st = store.get();
    assert_eq!(st.preedit_str(), "niHao");
    assert_eq!(
        st.candidates()
            .iter()
            .map(|c| c.text.as_str())
            .take(2)
            .collect::<Vec<_>>(),
        vec!["你好", "niHao"],
        "不生成 你Hao；汉字优先，原文保留"
    );
    assert!(sched.process_protocol_key(mk_key('\n', 0xFF0D)));
    assert_eq!(
        rec.committed.lock().unwrap().last().map(String::as_str),
        Some("niHao")
    );
}

/// `Zhong`：有结构切分但没有已知搭配；原文第一，纯拼音第二，混排第三。
#[test]
fn mixed_case_without_collocation_keeps_raw_first() {
    let (sched, store, _rec) = mk_scheduler();
    assert!(sched.process_protocol_key(mk_shift_key('z')));
    for c in "hong".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }

    let st = store.get();
    assert_eq!(st.preedit_str(), "Zhong");
    assert_eq!(
        st.candidates()
            .iter()
            .map(|c| c.text.as_str())
            .take(3)
            .collect::<Vec<_>>(),
        vec!["Zhong", "中", "Z红"],
        "没有搭配信号时不要把 Z红 顶到原文前面"
    );
}

/// 字面前缀 + 拼音尾巴的另一条常见形态：AI分析。
#[test]
fn mixed_case_known_prefix_terms_order_mixed_first() {
    let (sched, store, _rec) = mk_scheduler();
    assert!(sched.process_protocol_key(mk_shift_key('a')));
    assert!(sched.process_protocol_key(mk_shift_key('i')));
    for c in "fenxi".chars() {
        assert!(sched.process_protocol_key(mk_key(c, c as u32)));
    }
    let st = store.get();
    assert_eq!(st.preedit_str(), "AIfenxi");
    assert_eq!(st.candidates()[0].text, "AI分析");
    assert_eq!(st.candidates()[1].text, "AIfenxi");
}

#[test]
fn experiment_ctrl_right_falls_back_to_surrounding_before() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation_ready(&sched);
    let text = "本报告主要研究";
    let caret = text.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: text.into(),
        caret,
        anchor: caret,
    }));

    let consumed =
        with_experiment_ctrl_right(true, || sched.process_protocol_key(ctrl_right_key()));

    assert!(consumed);
    assert!(sched.continuation_pending());
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    let req =
        as_continuation(rx.try_recv().expect("continuation job")).expect("continuation payload");
    assert_eq!(req.left, "本报告主要研究");
}

#[test]
fn experiment_ctrl_right_passthrough_without_context() {
    let (sched, _store, _rec) = mk_scheduler();
    enable_continuation_ready(&sched);

    let consumed =
        with_experiment_ctrl_right(true, || sched.process_protocol_key(ctrl_right_key()));

    assert!(!consumed, "无选区且无前文时应透传");
    assert!(!sched.continuation_pending());
}

#[test]
fn experiment_ctrl_right_disabled_by_default() {
    let (sched, _store, _rec) = mk_scheduler();
    enable_continuation_ready(&sched);
    let text = "有前文";
    let caret = text.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: text.into(),
        caret,
        anchor: caret,
    }));

    let consumed =
        with_experiment_ctrl_right(false, || sched.process_protocol_key(ctrl_right_key()));
    assert!(!consumed, "未开实验开关不得劫持 Ctrl+Right");
    assert!(!sched.continuation_pending());
}

#[test]
fn identical_surrounding_echo_does_not_bump_context_epoch() {
    let (sched, _store, _rec) = mk_scheduler();
    let text = "成语接龙：一切顺利";
    let caret = text.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: text.into(),
        caret,
        anchor: caret,
    }));
    let epoch1 = sched
        .context_snapshot()
        .as_ref()
        .map(|s| s.epoch)
        .expect("context after first surrounding");
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: text.into(),
        caret,
        anchor: caret,
    }));
    let epoch2 = sched
        .context_snapshot()
        .as_ref()
        .map(|s| s.epoch)
        .expect("context after identical echo");
    assert_eq!(
        epoch1, epoch2,
        "unchanged surrounding must not advance ContextEpoch"
    );
}

#[test]
fn merge_and_ranker_supplements_preserve_syllable_ends_for_focused_preedit() {
    use crate::foundation::candidate::{Candidate, CandidateSource};
    use crate::protocol::mode::InputScheme;
    use crate::runtime::candidate_rank::{CandidateRankRequest, CandidateRanker};
    use crate::runtime::scheduler::merge_candidates;
    use crate::state::composition::{CandidateEntry, CompositionState};

    let raw = "shurufahouxuanci";
    // 1. merge_candidates：高优先级无切点副本替换同名解码候选时，不得抹掉已有 `syllable_ends`。
    let viterbi = Candidate::new("输入法后续按次", 1.0, CandidateSource::Viterbi, 7)
        .with_consumed_end(raw.len())
        .with_word_count(3)
        .with_multi_char_word(true)
        .with_syllable_ends(vec![3, 5, 7, 10, 12, 14, 16]);
    let bare_user = Candidate::new("输入法后续按次", 10.0, CandidateSource::UserDict, 0)
        .with_consumed_end(raw.len())
        .with_word_count(1)
        .with_multi_char_word(true);
    let merged = merge_candidates(vec![viterbi, bare_user], InputScheme::FullPinyin, raw);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].source, CandidateSource::UserDict);
    assert_eq!(merged[0].syllable_ends, vec![3, 5, 7, 10, 12, 14, 16]);

    // 2. CandidateRanker：纯 History / UserDict / Continuation 补充候选无码元表时，全拼按汉字数补齐切点。
    let history = Candidate::new("输入法后续按次", 5.0, CandidateSource::History, 0)
        .with_consumed_end(raw.len())
        .with_word_count(1)
        .with_multi_char_word(true);
    let ranked = CandidateRanker::rank(CandidateRankRequest {
        candidates: vec![
            Candidate::new("输入法候选词", 10.0, CandidateSource::Viterbi, 6)
                .with_consumed_end(raw.len())
                .with_word_count(2)
                .with_multi_char_word(true)
                .with_syllable_ends(vec![3, 5, 7, 10, 14, 16]),
        ],
        raw,
        scheme: InputScheme::FullPinyin,
        habit: None,
        history_candidates: vec![history],
        recent_usage: Vec::new(),
        userdict: Vec::new(),
        sentence_slot: None,
        continuation: None,
    });
    let hist_idx = ranked
        .iter()
        .position(|c| c.text == "输入法后续按次")
        .expect("history supplement present");
    assert_eq!(
        ranked[hist_idx].syllable_ends,
        vec![3, 5, 7, 10, 12, 14, 16]
    );

    let mut st = CompositionState::new();
    st.preedit = raw.chars().collect();
    st.candidate.set_candidates(std::sync::Arc::from(
        ranked
            .iter()
            .enumerate()
            .map(|(i, c)| CandidateEntry::from_candidate(c, i))
            .collect::<Vec<_>>(),
    ));
    assert_eq!(st.display_preedit_str(), "shu'ru'fa'hou'xuan'ci");
    st.candidate
        .set_candidate_selection(Some((hist_idx, hist_idx + 1)));
    assert_eq!(st.display_preedit_str(), "shu'ru'fa'hou'xu'an'ci");

    // 3. 双拼不把双拼键串误当全拼切分。
    let sp_ranked = CandidateRanker::rank(CandidateRankRequest {
        candidates: Vec::new(),
        raw: "xian",
        scheme: InputScheme::Shuangpin,
        habit: None,
        history_candidates: Vec::new(),
        recent_usage: Vec::new(),
        userdict: vec![
            Candidate::new("西安", 5.0, CandidateSource::UserDict, 0).with_consumed_end(4)
        ],
        sentence_slot: None,
        continuation: None,
    });
    assert!(sp_ranked[0].syllable_ends.is_empty());
}
