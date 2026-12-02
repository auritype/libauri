//! Async / admission / continuation / enhancement tests.

use super::*;

#[test]
fn shadow_replay_matches_seeded_scheduler_state() {
    let (sched, store, _) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "sheji".chars().collect();
    st.candidate.set_page_size(5);
    st.epoch = store.epoch().saturating_add(1);
    st.sentence = "设计".to_string();
    st.candidate.set_candidates(std::sync::Arc::from(vec![
        CandidateEntry::new("设计", 1, 0).with_consumed_end(5),
        CandidateEntry::new("涉及", 1, 1).with_consumed_end(5),
        CandidateEntry::new("设立", 1, 2).with_consumed_end(5),
    ]));
    store.set(std::sync::Arc::new(st));

    let report = sched.shadow_replay();
    assert!(report.is_equivalent(), "{report:?}");
    assert_eq!(report.shadow_anchor.as_deref(), Some("设计"));
    assert_eq!(report.old_sentence, "设计");
}

#[test]
fn shadow_replay_survives_stale_async_admission() {
    let (sched, store, _) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "sheji".chars().collect();
    st.candidate.set_page_size(5);
    st.epoch = store.epoch().saturating_add(1);
    st.sentence = "设计".to_string();
    st.candidate.set_candidates(std::sync::Arc::from(vec![
        CandidateEntry::new("设计", 1, 0).with_consumed_end(5),
        CandidateEntry::new("涉及", 1, 1).with_consumed_end(5),
        CandidateEntry::new("设立", 1, 2).with_consumed_end(5),
    ]));
    store.set(std::sync::Arc::new(st));

    let before = sched.shadow_replay();
    assert!(before.is_equivalent(), "{before:?}");

    let mut stale = sched.capture_result_stamp(DependencyMask::local_candidate_rerank());
    stale.candidate_set_revision = Some(stale.candidate_set_revision.unwrap_or(0) + 7);
    sched.inject_ai_result_stamped(vec![("dirty".to_string(), 0.9)], store.get().epoch, stale);

    let after = sched.shadow_replay();
    assert!(after.is_equivalent(), "{after:?}");
    assert_eq!(after.shadow_anchor, before.shadow_anchor);
    assert!(!store.get().candidates().iter().any(|c| c.text == "dirty"));
    assert!(store
        .get()
        .refinement_overlay()
        .iter()
        .all(|c| c.text != "dirty"));
}

#[test]
fn shadow_replay_projects_userdict_and_history_sources() {
    let (sched, store, _) = mk_scheduler();
    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "sheji".chars().collect();
    st.candidate.set_page_size(5);
    st.epoch = store.epoch().saturating_add(1);
    st.sentence = "设计".to_string();
    st.candidate.set_candidates(std::sync::Arc::from(vec![
        CandidateEntry::new("设计", 1, 0).with_consumed_end(5),
        CandidateEntry::new("涉及", 1, 1)
            .with_consumed_end(5)
            .with_origin(
                crate::foundation::candidate::CandidateSource::UserDict,
                crate::foundation::candidate::CandidateProvenance::Lexical,
            ),
        CandidateEntry::new("设立", 1, 2)
            .with_consumed_end(5)
            .with_origin(
                crate::foundation::candidate::CandidateSource::History,
                crate::foundation::candidate::CandidateProvenance::Lexical,
            ),
    ]));
    store.set(std::sync::Arc::new(st));

    let report = sched.shadow_replay();
    assert!(report.is_equivalent(), "{report:?}");
    let snapshot = sched.shadow_snapshot();
    assert_eq!(
        snapshot.sync.candidates[1].origin,
        crate::runtime::frame_shadow::CandidateOrigin::UserDict
    );
    assert_eq!(
        snapshot.sync.candidates[2].origin,
        crate::runtime::frame_shadow::CandidateOrigin::InputHistory
    );
    assert_eq!(
        snapshot.sync.default_anchor,
        Some(crate::runtime::frame_shadow::CandidateId::new(0))
    );
}

/// P6：删除候选同时对当前键下的 History 记录执行 Dismiss。
#[test]
fn commit_intent_host_outcome_acknowledges_once() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    let state = store.get();
    sched.commit_text("你", &state);
    let commit_id = sched
        .last_commit_intent
        .lock()
        .unwrap()
        .as_ref()
        .expect("candidate commit should create intent")
        .commit_id;
    let _ = sched.on_core_event(CoreEvent::Outcome(OutcomeEvent::CommitIntentOutcome {
        commit_id: commit_id.0,
        success: true,
    }));
    assert_eq!(
        sched
            .commit_intents
            .lock()
            .unwrap()
            .state(crate::runtime::commit_intent::CommitId(commit_id.0)),
        Some(crate::runtime::commit_intent::CommitState::Acknowledged)
    );
}

/// 缺陷1（G10）：带戳 NeuralResult 恒 Ignored；陈旧戳 mailbox 亦不得写入 overlay。
#[test]
fn stale_stamped_async_result_is_rejected() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "nihao", "你好", 5);

    // NeuralResult 路径已废弃：即便戳新鲜也不写 SpeculativeSlot。
    let fresh = sched.capture_result_stamp(DependencyMask::local_candidate_rerank());
    sched.inject_ai_result_stamped(vec![("您好".to_string(), 0.9)], store.get().epoch, fresh);
    assert!(
        store.get().speculative_slot().is_none(),
        "NeuralResult admits as Ignored"
    );

    // 候选集代次不匹配的旧戳 → 仍拒绝回流
    let mut stale_set = sched.capture_result_stamp(DependencyMask::local_candidate_rerank());
    stale_set.candidate_set_revision = Some(stale_set.candidate_set_revision.unwrap_or(0) + 7);
    sched.inject_ai_result_stamped(
        vec![("dirty".to_string(), 0.9)],
        store.get().epoch,
        stale_set,
    );
    assert!(
        !store
            .get()
            .refinement_overlay()
            .iter()
            .any(|e| e.text == "dirty"),
        "候选集代次不匹配的陈旧结果不得回流"
    );

    // 跨 Focus 旧戳 → 拒绝（结果侧焦点栅栏，Amendment 002）
    let mut stale_focus = sched.capture_result_stamp(DependencyMask::local_candidate_rerank());
    stale_focus.focus_generation = Some(FocusGeneration(9999));
    sched
        .async_admissions
        .push(crate::runtime::admission::QueuedNeural {
            candidates: vec![("stale".to_string(), 0.9)],
            epoch: store.get().epoch,
            stamp: Some(stale_focus),
            provenance: crate::foundation::candidate::CandidateProvenance::NeuralLocal,
        });
    let applied = sched
        .drain_one_neural_admission()
        .expect("邮箱中的结果应被消费");
    assert!(!applied, "跨 Focus 旧观察必须被依赖准入拒绝");
    assert!(
        !store
            .get()
            .refinement_overlay()
            .iter()
            .any(|e| e.text == "stale"),
        "被拒结果不得写入 Overlay"
    );
}

/// 用户关掉的模糊音、纠错和神经模式，不会被迟到的神经结果重新打开。
#[test]
fn closed_switches_stay_closed_after_neural() {
    let (sched, store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.fuzzy_enabled = false;
    cfg.correction_enabled = false;
    cfg.neural_rerank.mode = NeuralMode::Disabled;
    cfg.score_weight_neural = 1.0;
    sched.set_config(cfg);
    seed_composition(&store, "ni", "你", 2);
    sched.inject_ai_result(
        vec![("泥".into(), 0.99), ("尼".into(), 0.4)],
        store.get().epoch,
    );
    let cfg = sched.config.read().unwrap().clone();
    assert!(!cfg.fuzzy_enabled);
    assert!(!cfg.correction_enabled);
    assert_eq!(cfg.neural_rerank.mode, NeuralMode::Disabled);
    assert_eq!(sched.neural_fusion_lambda(), 0.0);
    assert_eq!(
        sched.inference_plan().neural_rerank.mode,
        NeuralMode::Disabled
    );
    assert!(!sched.inference_plan().phonetic_fuzzy);
}

/// 缺陷4（INV-21）：host-op 超时触发失败关闭重置后，旧 H 记录必须清空——
/// 不得重复触发重置，也不得重新打开对账栅栏。
#[test]
fn host_op_timeout_fail_closed_reset_fires_exactly_once() {
    use crate::runtime::compensation::{HostOpKind, HostOperationRecord};

    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    sched.dispatch_force_state(crate::protocol::dispatch::ControlState::Normal);
    let record = HostOperationRecord {
        serial: 1,
        captured_epoch: store.get().epoch,
        kind: HostOpKind::Idempotent,
        retry_attempt: 1,
        secret: false,
        mutation: None,
        issued_at_ms: Some(0),
    };
    sched.note_host_operation(record);

    // t=10_000：H 超时 → 对账栅栏打开（尚未到 200ms 硬限，不重置）
    sched.tick_reconciliation_at(10_000);
    assert!(
        sched.reconciliation_required(),
        "超时未决应打开 INV-21 对账栅栏"
    );

    // t=10_200：硬限到期 → FailClosedReset（组合 revoke，epoch++）
    sched.tick_reconciliation_at(10_200);
    let e1 = store.get().epoch;

    // 再 tick：陈旧记录若未清空 → 超时判定重开栅栏 → 同一记录重复触发重置
    sched.tick_reconciliation_at(10_400);
    sched.tick_reconciliation_at(10_600);
    assert_eq!(
        store.get().epoch,
        e1,
        "host_op 超时重置只能触发一次（旧记录必须随重置清空）"
    );
    assert!(
        !sched.reconciliation_required(),
        "重置后同一陈旧记录不得重新打开对账栅栏"
    );
}

/// 缺陷6：手动分词（'）重解码后仍须正确切分；短输入 + prefer_local
/// 不再武装端侧异步（云语句需 ≥4 音节）。
#[test]
fn split_syllable_arms_post_frame_enhancement() {
    let (sched, store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg.neural_rerank.mode = NeuralMode::Opportunistic;
    cfg.fallback.prefer_local = true;
    cfg.fallback.local_model_path = Some("/tmp/auri-test-local-model".into());
    sched.set_config(cfg);
    sched.dispatch_force_state(crate::protocol::dispatch::ControlState::Normal);

    let mut st = CompositionState::new();
    st.mode = InputMode::Native;
    st.preedit = "piao".chars().collect();
    st.epoch = store.epoch().saturating_add(1);
    store.set(Arc::new(st));

    assert!(
        sched.on_core_event(CoreEvent::Command(CommandEvent::SplitSyllable)),
        "非空 preedit 的分词请求应被消费"
    );
    assert_eq!(
        store.get().preedit_str(),
        "pi'ao",
        "分词在 caret 前插入切分符"
    );
    assert_eq!(
        sched.paint_execution_state(),
        0,
        "短输入 + prefer_local 不得武装端侧异步（端侧异步已移除）"
    );
}

/// 缺陷2+3：前缀分段提交残部继续组合时，必须同步统一观察点快照。
/// 短残部 + prefer_local 不再武装端侧异步。
#[test]
fn commit_clause_residual_syncs_snapshot_and_arms_enhancement() {
    let (sched, store, rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg.neural_rerank.mode = NeuralMode::Opportunistic;
    cfg.fallback.prefer_local = true;
    cfg.fallback.local_model_path = Some("/tmp/auri-test-local-model".into());
    sched.set_config(cfg);
    sched.dispatch_force_state(crate::protocol::dispatch::ControlState::Normal);

    // "nih" 无法整体切分（greedy 在 'h' 处失败）→ 前缀候选 consumed=2
    // 触发 CommitClause，残部 "h" 继续组合（走 reinstate_composing_remainder）。
    seed_composition(&store, "nih", "你", 2);
    let snap0 = snapshot_syncs(&rec);
    assert!(sched.select_candidate(0), "前缀候选应被消费");
    assert_eq!(store.get().preedit_str(), "h", "残部应继续组合");
    assert!(store.get().accumulated_chars.is_empty());
    assert!(
        snapshot_syncs(&rec) > snap0,
        "分段提交残部落位必须同步快照（缺陷2/3）"
    );
    // 缺陷3：reinstate 内部物化的快照早于本次 revision++，若未在落位后刷新，
    // PresentSink 持有的快照 revision 会停留在旧值（不等于最终 state.revision）。
    assert_eq!(
        last_snap_revision(&rec),
        Some(store.get().revision),
        "分段提交 revision++ 后必须刷新快照至最新代次（缺陷3）"
    );
    assert_eq!(
        sched.paint_execution_state(),
        0,
        "短残部 + prefer_local 不得武装端侧异步"
    );
}

/// 尾部残键不得把前缀选词打成宿主 CommitClause。
/// `xi'anzhenpiaol` 选「西」/「西安」都应行内冻结。
#[test]
fn incomplete_tail_select_xi_freezes_not_host_commit() {
    let (sched, store, rec) = mk_scheduler();
    let py = "xi'anzhenpiaol";
    let mut st = (*store.get()).clone();
    st.preedit = py.chars().collect();
    st.epoch = 1;
    st.sentence = "西安真漂亮".into();
    // 「西」盖住 xi'（consumed_end=3）；「西安」盖住 xi'an。
    let cands = vec![
        CandidateEntry::new("西安真漂亮", 1, 0)
            .with_consumed_end(py.len())
            .with_word_count(4)
            .with_multi_char_word(true),
        CandidateEntry::new("西", 1, 1)
            .with_consumed_end(3)
            .with_word_count(1),
    ];
    store.set(Arc::new(st.with_candidates(cands)));

    assert!(sched.select_candidate(1), "选择前缀「西」");
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "残键尾巴时前缀选词不得提前向宿主提交，got {:?}",
        rec.committed.lock().unwrap()
    );
    assert_eq!(store.get().accumulated_chars, vec!["西".to_string()]);
    assert_eq!(store.get().preedit_str(), py, "raw preedit 整段保留");
    assert_eq!(store.get().sentence, "安真漂亮", "整句尾巴应随冻结保留");
    assert!(
        store.get().display_preedit_str().starts_with('西'),
        "组合区应留下冻结「西」+ 残部拼音"
    );
}

#[test]
fn incomplete_tail_select_xian_freezes_not_host_commit() {
    let (sched, store, rec) = mk_scheduler();
    let py = "xi'anzhenpiaol";
    let mut st = (*store.get()).clone();
    st.preedit = py.chars().collect();
    st.epoch = 1;
    st.sentence = "西安真漂亮".into();
    let cands = vec![
        CandidateEntry::new("西安真漂亮", 1, 0)
            .with_consumed_end(py.len())
            .with_word_count(4)
            .with_multi_char_word(true),
        CandidateEntry::new("西安", 1, 1)
            .with_consumed_end(5)
            .with_word_count(1)
            .with_multi_char_word(true),
    ];
    store.set(Arc::new(st.with_candidates(cands)));

    assert!(sched.select_candidate(1), "选择前缀「西安」");
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "选「西安」不得宿主提交，got {:?}",
        rec.committed.lock().unwrap()
    );
    assert_eq!(store.get().accumulated_chars, vec!["西安".to_string()]);
    assert_eq!(store.get().preedit_str(), py);
    assert_eq!(store.get().sentence, "真漂亮");
    let shown = store.get().display_preedit_str();
    assert!(
        shown.starts_with("西安"),
        "组合区应保留冻结「西安」+ 残部，got {shown}"
    );
}

/// 方向键聚焦「西安」后空格：残键尾巴时也不得把前缀送宿主。
#[test]
fn incomplete_tail_space_on_xian_freezes_not_host_commit() {
    let (sched, store, rec) = mk_scheduler();
    let py = "xi'anzhenpiaol";
    let mut st = (*store.get()).clone();
    st.preedit = py.chars().collect();
    st.epoch = 1;
    st.sentence = "西安真漂亮".into();
    st.candidate.set_page_size(7);
    let st = st
        .with_candidates(vec![
            CandidateEntry::new("西安真漂亮", 1, 0)
                .with_consumed_end(py.len())
                .with_word_count(4)
                .with_multi_char_word(true),
            CandidateEntry::new("西安", 1, 1)
                .with_consumed_end(5)
                .with_word_count(1)
                .with_multi_char_word(true),
        ])
        .with_candidate_selection(Some((1, 2)));
    store.set(Arc::new(st));
    rec.committed.lock().unwrap().clear();

    assert!(sched.on_core_event(CoreEvent::Key(mk_key(' ', 0x0020))));
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "空格选「西安」在残键尾巴下应 FreezeSpan，不得宿主提交，got {:?}",
        rec.committed.lock().unwrap()
    );
    assert_eq!(store.get().accumulated_chars, vec!["西安".to_string()]);
    assert_eq!(store.get().preedit_str(), py);
    assert_eq!(store.get().sentence, "真漂亮");
}

/// 同步过滤拿到的是本帧剩余预算，整次结果记在调度器上。
#[test]
fn sync_filter_gets_the_remaining_frame_budget_and_outcome_is_recorded() {
    use crate::protocol::stage::{SyncCandidateFilter, SyncFilterOutcome, SyncFilterSkip};

    #[derive(Default)]
    struct Probe {
        budgets: Mutex<Vec<u64>>,
    }
    impl SyncCandidateFilter for Probe {
        fn filter(
            &self,
            _raw_input: &str,
            _context: &str,
            _candidates: &mut Vec<Candidate>,
            budget_us: u64,
        ) -> SyncFilterOutcome {
            self.budgets.lock().unwrap().push(budget_us);
            SyncFilterOutcome::Skipped {
                reason: SyncFilterSkip::InsufficientBudget,
                planned_positions: 7,
                budget_us,
            }
        }
    }

    let (mut sched, _store, _rec) = mk_scheduler();
    assert_eq!(sched.last_sync_filter_outcome(), None);
    let probe = Arc::new(Probe::default());
    sched.set_sync_filter(probe.clone());
    for c in "shanzhen".chars() {
        sched.process_protocol_key(mk_key(c, c as u32));
    }
    let budgets = probe.budgets.lock().unwrap().clone();
    assert!(!budgets.is_empty());
    let ceiling = 16_000 - super::inference::SYNC_FILTER_RESERVE_US;
    assert!(
        budgets.iter().all(|&b| b >= 1 && b <= ceiling),
        "{budgets:?}"
    );
    assert!(matches!(
        sched.last_sync_filter_outcome(),
        Some(SyncFilterOutcome::Skipped {
            reason: SyncFilterSkip::InsufficientBudget,
            planned_positions: 7,
            ..
        })
    ));
    sched.set_sync_filter_with_signature(probe, 42);
    assert_eq!(sched.sync_filter_signature(), Some(42));
    sched.clear_sync_filter();
    assert!(sched.sync_filter.is_none());
    assert_eq!(sched.sync_filter_signature(), None);
}

#[test]
fn truncated_sync_filter_preserves_pre_filter_candidates_in_local_pool() {
    use crate::protocol::stage::{StableProtection, SyncCandidateFilter, SyncFilterOutcome};

    struct TruncateToSlot0;
    impl SyncCandidateFilter for TruncateToSlot0 {
        fn filter(
            &self,
            _raw_input: &str,
            _context: &str,
            candidates: &mut Vec<Candidate>,
            _budget_us: u64,
        ) -> SyncFilterOutcome {
            let dropped = candidates.len().saturating_sub(1);
            candidates.truncate(1);
            SyncFilterOutcome::Applied {
                scored: 1,
                dropped,
                positions: 1,
                truncated: true,
                skipped_candidates: dropped,
                elapsed_us: 100,
                untagged_full_sentences: 0,
                local_dropped: 0,
                stable_protection: StableProtection::Truncated,
                stable_dropped: false,
                over_budget: false,
            }
        }
    }

    let (mut sched, _store, _rec) = mk_scheduler();
    sched.config.write().unwrap().neural_experimental_unfiltered = true;
    sched.set_sync_filter(Arc::new(TruncateToSlot0));
    for c in "shanzhen".chars() {
        sched.process_protocol_key(mk_key(c, c as u32));
    }
    let out = sched.execute_base_pipeline((*sched.store.get()).clone());
    assert!(
        out.local_pool.iter().any(|(t, _)| t == "山镇"),
        "同步过滤截断时 local_pool 须保留截断前同档候选，避免 margin 坍缩: {:?}",
        out.local_pool
    );
}

#[test]
fn cloud_rerank_uses_surrounding_and_redacts() {
    let (left, right) = cloud_rerank_windows(
        &["不会用到".into()],
        "今天股市大跌。妈妈今天去医院做妇产科检查，医生说我的手机号是13812345678",
        "身体恢复得很好。发给a@b.cn",
    );
    assert_eq!(
        left,
        "妈妈今天去医院做妇产科检查，医生说我的手机号是[PHONE]"
    );
    assert_eq!(right, "身体恢复得很好。发给[EMAIL]");
    assert!(!left.contains("13812345678"));
    assert!(!right.contains("a@b.cn"));
}

#[test]
fn cloud_rerank_falls_back_to_committed_clauses() {
    let (left, right) = cloud_rerank_windows(&["妈妈今天去医院".into(), "医生说".into()], "", "");
    assert_eq!(left, "妈妈今天去医院医生说");
    assert!(right.is_empty());
}

#[test]
fn cloud_rerank_keeps_subject_when_period_tail_is_short() {
    let (left, right) = cloud_rerank_windows(&[], "妈妈去了医院。医生说", "给孩子喂母乳");
    assert_eq!(left, "妈妈去了医院。医生说");
    assert_eq!(right, "给孩子喂母乳");
}

/// Tab 键纯净性：无 Ghost Text 时 Tab 键不被输入法劫持，完全透传。
/// 产品纪律：Tab = AcceptSuggestion only，从不在此路径拉取 AI。
#[test]
fn test_tab_key_passes_through_without_ghost_text() {
    let (sched, store, _rec) = mk_scheduler();
    for c in "shanzhen".chars() {
        sched.process_protocol_key(mk_key(c, c as u32));
    }

    let before = sched.enhancement_telemetry_snapshot();
    // 无 Ghost Text 态下按 Tab 键
    let consumed = sched.process_protocol_key(mk_key('\t', 0xFF09));
    assert!(!consumed, "Tab 键在无 Ghost Text 时应透传，不劫持输入法");
    assert_eq!(store.get().display_preedit_str(), "shan'zhen");
    let after = sched.enhancement_telemetry_snapshot();
    assert_eq!(
        after.ghost_accept, before.ghost_accept,
        "无 Ghost 时 Tab 不得记采纳、不得改语义为拉 AI"
    );
    assert_eq!(after.issued, before.issued, "Tab 透传不得 issue 精排");
}

/// prefer_local  alone never arms post-frame (端侧异步已移除)。
#[test]
fn post_frame_skips_arm_on_short_key_gap() {
    let (sched, _store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.neural_rerank.mode = NeuralMode::Opportunistic;
    cfg.fallback.prefer_local = true;
    cfg.fallback.local_model_path = Some("/tmp/auri-test-local-model".into());
    sched.set_config(cfg);

    assert!(sched.process_protocol_key(mk_key('n', b'n' as u32)));
    *sched.pending_enhancement.lock().unwrap() = None;
    *sched.last_key_ms.lock().unwrap() = now_ms();
    assert!(sched.process_protocol_key(mk_key('i', b'i' as u32)));

    assert!(
        sched.pending_enhancement.lock().unwrap().is_none(),
        "无云能力时 prefer_local 不得武装 pending"
    );
}

/// prefer_local  alone never arms — even on long gap / ambiguity。
#[test]
fn post_frame_arms_on_long_gap_with_ambiguity() {
    let (sched, _store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.neural_rerank.mode = NeuralMode::Opportunistic;
    cfg.fallback.prefer_local = true;
    cfg.fallback.local_model_path = Some("/tmp/auri-test-local-model".into());
    sched.set_config(cfg);

    *sched.last_key_ms.lock().unwrap() = 0;
    assert!(sched.process_protocol_key(mk_key('n', b'n' as u32)));

    assert!(
        sched.pending_enhancement.lock().unwrap().is_none(),
        "端侧异步已废弃：长停顿×歧义亦不得武装 OnDevice"
    );
}

/// ADS Phase A：CloudSentence 角色分歧 Top-1 → SpeculativeSlot；ROW3 数字 6 采纳，Space 仍绑 Stable。
#[test]
fn neural_divergent_top_speculative_digit6_adopts_space_keeps_stable() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);

    apply_cloud_role(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
    );
    let st = store.get();
    assert_eq!(st.candidates()[0].text, "你", "StableSlot 不变");
    assert_eq!(st.speculative_slot().as_ref().unwrap().text, "泥");
    assert_eq!(st.refinement_overlay()[0].text, "尼");

    // IBus 在建议落地后仍会送上一颗字母的抬起。抬起不得清掉底栏建议。
    let mut release = mk_key('i', b'i' as u32);
    release.is_key_release = true;
    let _ = sched.process_protocol_key(release);
    assert_eq!(
        sched
            .ghost_state
            .lock()
            .unwrap()
            .get(0)
            .map(|g| g.text.as_str()),
        Some("泥"),
        "字母抬起后数字 6 仍须能采纳可见建议"
    );

    // 数字 6 → GhostAdoption「泥」（ROW3 slot 0）
    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["泥".to_string()]
    );
    let st = store.get();
    assert!(st.speculative_slot().is_none());
    assert!(st.refinement_overlay().is_empty());
    assert!(st.preedit.is_empty(), "建议采纳后必须清空组合 preedit");
    assert!(st.candidates().is_empty(), "建议采纳后必须清空候选");
}

/// Arrival bank：精排占 slot0，续写可入下一空槽；数字 6 仍采纳精排。
#[test]
fn digit6_adopts_rerank_when_continuation_fills_next_slot() {
    use crate::protocol::epoch::{CompositionRevision, ContextEpoch, IntentToken};
    use crate::protocol::stage::GhostDelivery;
    use crate::protocol::stamp::{AcceptanceMode, PredictionSource};
    use crate::runtime::admission::SuggestionChannel;

    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    sched.record_prediction(crate::protocol::stamp::PredictionResult {
        intent_token: IntentToken(0),
        source: PredictionSource::CloudModel,
        context_epoch: ContextEpoch(0),
        composition_revision: CompositionRevision(store.get().revision),
        surface_text: "续写".into(),
        confidence: 0.9,
        acceptance_mode: AcceptanceMode::Phrase,
        expiry_nanos: u64::MAX,
    });
    apply_cloud_role(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
    );
    sched.ghost_mailbox.push(GhostDelivery::Text {
        text: "续写".into(),
        confidence: 0.9,
        streaming: false,
        epoch: store.get().epoch,
    });
    sched.drain_post_frame_admissions();

    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("泥"));
    assert_eq!(
        bank.get(0).map(|g| g.channel),
        Some(SuggestionChannel::Rerank)
    );
    assert_eq!(bank.get(1).map(|g| g.text.as_str()), Some("续写"));
    assert_eq!(
        bank.get(1).map(|g| g.channel),
        Some(SuggestionChannel::Continuation)
    );
    drop(bank);

    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["泥".to_string()]
    );
}

/// Tab 有建议时不得采纳（无 GhostAdoption）；银行保留。
#[test]
fn tab_with_ghost_active_does_not_adopt() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    sched.activate_ghost("泥", 0.9, false, store.get().epoch);
    let before = sched.enhancement_telemetry_snapshot();
    let consumed = sched.process_protocol_key(mk_key('\t', 0xFF09));
    assert!(!consumed, "组合中 Tab 不得因建议银行被消费");
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "Tab 不得 GhostAdoption"
    );
    assert_eq!(
        sched
            .ghost_state
            .lock()
            .unwrap()
            .get(0)
            .map(|g| g.text.as_str()),
        Some("泥"),
        "Tab 透传不得清银行"
    );
    assert_eq!(
        sched.enhancement_telemetry_snapshot().ghost_accept,
        before.ghost_accept
    );
    assert_eq!(store.get().preedit_str(), "ni");
}

/// Arrival fill：最多 5 槽；第 6 条丢弃。
#[test]
fn suggestion_bank_arrival_fill_and_drop() {
    let (sched, store, _rec) = mk_scheduler();
    let epoch = store.get().epoch;
    for i in 0..5 {
        sched.activate_ghost(&format!("s{i}"), 0.5, false, epoch);
    }
    {
        let mut bank = sched.ghost_state.lock().unwrap();
        for i in 0..5 {
            let expected = format!("s{i}");
            assert_eq!(
                bank.get(i).map(|g| g.text.as_str()),
                Some(expected.as_str())
            );
        }
        assert_eq!(bank.iter_filled().count(), 5);
        assert!(bank
            .insert_arrival(super::GhostSuggestion {
                text: "probe".into(),
                confidence: 0.1,
                streaming: false,
                epoch,
                channel: crate::runtime::admission::SuggestionChannel::Rerank,
            })
            .is_none());
    }
    sched.activate_ghost("s5_dropped", 0.5, false, epoch);
    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(bank.iter_filled().count(), 5);
    assert!(!bank.iter_filled().any(|(_, g)| g.text == "s5_dropped"));
}

/// Phase C：无击键历史（长停顿）→ G7 Quiescent → Speculative 强调；Stable 不变。
#[test]
fn neural_speculative_emphasized_on_g7_quiescent() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    // last_key_ms=0 → gap=MAX → G7
    apply_cloud_role(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
    );
    let st = store.get();
    assert_eq!(
        st.candidates()[0].text,
        "你",
        "StableSlot 永不被 Neural 改写"
    );
    assert!(st.speculative_emphasized, "G7 静默应强调 Speculative");
    assert_eq!(st.speculative_slot().as_ref().unwrap().text, "泥");
}

/// Phase C：非静默但本地歧义 + Neural 分差 → G9 强调；Stable 仍不变。
#[test]
fn neural_speculative_emphasized_on_g9_when_not_quiescent() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    let now = now_ms();
    *sched.last_key_ms.lock().unwrap() = now.saturating_sub(60); // gap≈60 <100，非 G7；≥50 非 active_tail
    *sched.last_local_margin.lock().unwrap() = (0.2, 0.5); // 本地歧义 + 中等 top1
    apply_cloud_role(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
    );
    let st = store.get();
    assert_eq!(st.candidates()[0].text, "你");
    assert!(
        st.speculative_emphasized,
        "G9：本地歧义且 Neural 分差足够 → Speculative 强调"
    );
}

/// INV-07 回归：`fuse_enhancement_tail` 只重排 local tail，从不带回 local 中不存在的
/// overlay 行；neural 融合关闭（λ=0）时若直接采用融合结果，Slot 1..N 会被整体丢弃。
#[test]
fn enhancement_projection_keeps_overlay_rows_missing_from_local_tail() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    let mut state = (*store.get()).clone();
    state.candidate.set_refinement_overlay(vec![
        CandidateEntry::new("泥", 1, 0),
        CandidateEntry::new("尼", 1, 0),
    ]);
    state.enhancement_provenance = CandidateProvenance::NeuralLocal;
    store.set(Arc::new(state));

    sched.present_enhancement_projection();
    let shown = rec
        .shown
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap_or_default();
    let texts: Vec<&str> = shown.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(
        texts,
        vec!["你", "泥", "尼"],
        "overlay 必须作为 Slot 1..N 进帧，不得因融合而丢失"
    );
}

/// Phase C：高速输入且本地已锚定 → 不强调（G7/G9 均不满足）。
#[test]
fn neural_speculative_not_emphasized_when_busy_and_local_anchored() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    let now = now_ms();
    *sched.last_key_ms.lock().unwrap() = now.saturating_sub(30); // 非 G7；active_tail
    *sched.last_local_margin.lock().unwrap() = (0.8, 0.95); // 本地已锚定
    apply_cloud_role(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
    );
    let st = store.get();
    assert!(st.speculative_slot().is_some());
    assert!(
        !st.speculative_emphasized,
        "高速+本地锚定 → Speculative 存在但不强调"
    );
    assert_eq!(st.candidates()[0].text, "你");
}

/// ADS Phase A：Top-1 与 Stable 一致时不写 Speculative；Space 路径不受影响。
#[test]
fn neural_matching_top_no_speculative_space_still_stable() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);

    apply_cloud_role(&sched, &store, None, vec![("泥", 0.9)], None);
    let st = store.get();
    assert!(st.speculative_slot().is_none());
    assert_eq!(st.refinement_overlay()[0].text, "泥");

    // 无 Ghost → Tab 透传
    assert!(!sched.process_protocol_key(mk_key('\t', 0xFF09)));
    // Space / 选 Slot 0 仍提交 Stable
    assert!(sched.select_candidate(0));
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["你".to_string()]
    );
}

/// Cloud-AI：续写仅在用户按 Tab 时触发（Space 提交后停顿不再自动触发）；
/// Tab 触发的续写请求透传 Scheduler 的 AiContinuationConfig，且 debounce=0 立即执行。
#[test]
fn continuation_ai_request_carries_config_from_scheduler() {
    let (sched, store, rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg.continuation.enabled = true;
    cfg.continuation.min_ghost_confidence = 0.81;
    cfg.continuation.stream = false;
    cfg.continuation.anonymize_context = false;
    cfg.continuation.idle_trigger_ms = 420;
    sched.set_config(cfg);
    sched.set_continuation_host_profile(true, true);
    seed_composition(&store, "ni", "你", 2);

    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    // Space 提交只上屏，不自动触发续写
    assert!(
        sched.process_protocol_key(mk_key(' ', 0x20)),
        "Space 应消费并上屏"
    );
    while let Ok(job) = rx.try_recv() {
        assert!(
            as_continuation(job).is_none(),
            "Space 上屏后停顿不得自动触发续写"
        );
    }

    // 空闲按 Tab → 立即触发续写（debounce=0）
    assert!(
        sched.process_protocol_key(mk_key('\t', 0xFF09)),
        "空闲按 Tab 应消费并触发续写"
    );

    let mut found = None;
    while let Ok(job) = rx.try_recv() {
        if let Some(req) = as_continuation(job) {
            found = Some(req);
            break;
        }
    }
    let req = found.expect("Tab 后应收到 continuation CloudJob");
    assert_eq!(
        req.continuation_config.idle_trigger_ms, 0,
        "Tab 主动触发无需防抖等待"
    );
    assert!((req.continuation_config.min_ghost_confidence - 0.81).abs() < f32::EPSILON);
    assert!(!req.continuation_config.stream);
    assert!(!req.continuation_config.anonymize_context);
    assert!(req.continuation_config.enabled);
}

/// 续写门闩：llm 未 ready 或 cloud_allowed=false 时，按 Tab 不得入队续写且按键透传。
#[test]
fn continuation_request_skipped_without_llm_ready_or_cloud() {
    let (sched, store, rec) = mk_scheduler();
    let mut st = (*store.get()).clone();
    st.context = std::sync::Arc::from(vec!["你".to_string()]);
    store.set(std::sync::Arc::new(st));
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");

    fn has_continuation(rx: &std::sync::mpsc::Receiver<EnhancementJob>) -> bool {
        let mut found = false;
        while let Ok(job) = rx.try_recv() {
            if as_continuation(job).is_some_and(|req| !req.left.is_empty()) {
                found = true;
            }
        }
        found
    }

    // continuation on，但 llm.enabled=false → Tab 透传且不发续写
    let mut cfg = CoreConfig::default();
    cfg.continuation.enabled = true;
    cfg.llm.enabled = false;
    sched.set_config(cfg);
    sched.set_continuation_host_profile(true, true);
    assert!(!sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert!(!has_continuation(&rx), "llm 未 ready 不得发 continuation");

    // llm ready 但 privacy 禁云 → Tab 透传且不发续写
    let mut cfg = CoreConfig::default();
    cfg.continuation.enabled = true;
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg.privacy.allow_cloud = false;
    sched.set_config(cfg);
    assert!(!sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert!(
        !has_continuation(&rx),
        "cloud_allowed=false 不得发 continuation"
    );
}

/// Phase B/D：角色 overlay 写入 RefinementCache；投影携带 NeuralLocal provenance。
#[test]
fn neural_inject_fills_refinement_cache_and_provenance() {
    use crate::foundation::candidate::CandidateProvenance;
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    apply_cloud_role_with(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
        CandidateProvenance::NeuralLocal,
        true,
    );
    assert_eq!(
        store.get().enhancement_provenance,
        CandidateProvenance::NeuralLocal
    );
    let freeze = crate::runtime::admission::enhancement_projection(&store.get());
    assert!(freeze
        .iter()
        .any(|c| { c.text == "尼" && c.provenance == CandidateProvenance::NeuralLocal }));
    assert!(sched.refinement_cache_len() >= 1);
}

/// Phase D：云端写入缓存后命中复用须保留 NeuralCloud（不得改标 Local）。
#[test]
fn refinement_cache_hit_preserves_cloud_provenance() {
    use crate::foundation::candidate::CandidateProvenance;
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    apply_cloud_role_with(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
        CandidateProvenance::NeuralCloud,
        true,
    );
    assert_eq!(
        store.get().enhancement_provenance,
        CandidateProvenance::NeuralCloud
    );
    let st = store.get();
    let key = RefinementKey::new(
        &st.display_preedit_str(),
        st.candidate_set_revision(),
        sched.config_epoch(),
    );
    let cached = sched
        .refinement_cache_get(&key)
        .expect("role overlay 应写入 RefinementCache");
    assert_eq!(cached.provenance, CandidateProvenance::NeuralCloud);
    assert!(!cached.pairs.is_empty());

    // 二次 apply：provenance 仍为 Cloud
    apply_cloud_role_with(
        &sched,
        &store,
        Some((&cached.pairs[0].0, cached.pairs[0].1)),
        cached.pairs[1..]
            .iter()
            .map(|(t, s)| (t.as_str(), *s))
            .collect(),
        None,
        cached.provenance,
        true,
    );
    assert_eq!(
        store.get().enhancement_provenance,
        CandidateProvenance::NeuralCloud,
        "缓存命中不得把云端改标成本地"
    );
}

/// NeuralResult mailbox 恒 Ignored；CloudSentence 角色 overlay 仍可带 NeuralCloud provenance。
#[test]
fn neural_cloud_mailbox_admits_speculative_overlay_with_cloud_provenance() {
    use crate::foundation::candidate::CandidateProvenance;
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    let epoch = store.get().epoch;

    sched.enqueue_neural_admission_prov(
        vec![("泥".into(), 0.9), ("尼".into(), 0.8)],
        epoch,
        None,
        CandidateProvenance::NeuralCloud,
    );
    let applied = sched
        .drain_one_neural_admission()
        .expect("mailbox 应有一条");
    assert!(!applied, "NeuralResult mailbox admits as Ignored");

    apply_cloud_role_with(
        &sched,
        &store,
        Some(("泥", 0.9)),
        vec![("尼", 0.8)],
        None,
        CandidateProvenance::NeuralCloud,
        false,
    );

    let st = store.get();
    assert_eq!(st.candidates()[0].text, "你", "StableSlot 不变");
    assert_eq!(
        st.speculative_slot().as_ref().map(|e| e.text.as_str()),
        Some("泥")
    );
    assert!(!st.refinement_overlay().is_empty(), "Slot1..N overlay 非空");
    assert_eq!(st.refinement_overlay()[0].text, "尼");
    assert_eq!(st.enhancement_provenance, CandidateProvenance::NeuralCloud);
    let freeze = crate::runtime::admission::enhancement_projection(&st);
    assert!(freeze
        .iter()
        .any(|c| { c.text == "尼" && c.provenance == CandidateProvenance::NeuralCloud }));
}

/// Phase C：ROW3 数字采纳 Speculative → G20 dispatch_record_outcome(true)。
#[test]
fn speculative_digit6_records_g20_accept_outcome() {
    use crate::protocol::dispatch::ControlState;
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "ni", "你", 2);
    sched.dispatch_force_state(ControlState::Normal);
    apply_cloud_role(&sched, &store, Some(("泥", 0.9)), vec![], None);
    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    // 正反馈后状态机仍可查询（不崩溃）；采纳路径已接线
    let _ = sched.dispatch_state();
}

#[test]
fn host_email_enters_temporary_direct_without_mode_memory() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_host_field_type_usable(true);
    let _ = sched.focus_in();
    assert!(store.get().is_native());
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "email".into(),
    }));
    assert!(store.get().is_direct(), "EMAIL → temporary Direct");
    assert!(sched.host_direct_overlay_active());
    // Leave field: restore stash; ModeMemory must not have learned Direct.
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "normal".into(),
    }));
    assert!(store.get().is_native());
    assert!(!sched.host_direct_overlay_active());
    let _ = sched.focus_out();
    let _ = sched.focus_in();
    assert!(
        store.get().is_native(),
        "temporary Direct must not persist via ModeMemory"
    );
}

#[test]
fn host_url_focus_out_restores_stashed_mode() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_host_field_type_usable(true);
    let _ = sched.focus_in();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "url".into(),
    }));
    assert!(store.get().is_direct());
    assert!(sched.host_direct_overlay_active());
    let _ = sched.focus_out();
    assert!(
        store.get().is_native(),
        "FocusOut restores stash before ModeMemory"
    );
    assert!(!sched.host_direct_overlay_active());
}

#[test]
fn host_direct_requires_content_type_capability() {
    let (sched, store, _rec) = mk_scheduler();
    // Default CONTENT_TYPE = Unknown → host_field_type_usable false.
    assert!(!sched.host_field_type_usable());
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "email".into(),
    }));
    assert!(
        store.get().is_native(),
        "Unknown CONTENT_TYPE must not invent temporary Direct"
    );
    assert!(!sched.host_direct_overlay_active());

    sched.set_host_field_type_usable(false);
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "url".into(),
    }));
    assert!(store.get().is_native());
    assert!(!sched.host_direct_overlay_active());
}

#[test]
fn host_capability_downgrade_clears_overlay() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_host_field_type_usable(true);
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "email".into(),
    }));
    assert!(store.get().is_direct());
    sched.set_host_field_type_usable(false);
    assert!(
        store.get().is_native(),
        "Unsupported/Unknown CONTENT_TYPE clears host Direct overlay"
    );
    assert!(!sched.host_direct_overlay_active());
}

#[test]
fn host_email_digit_does_not_select_candidate() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_host_field_type_usable(true);
    seed_composition(&store, "ni", "你", 2);
    assert!(!store.get().candidates().is_empty());
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "email".into(),
    }));
    // PurposeChanged clears composition; mode is Direct.
    assert!(store.get().is_direct());
    assert!(store.get().preedit.is_empty());
    // Digit under Direct must passthrough (not candidate select).
    assert!(
        !sched.process_protocol_key(mk_key('1', 0x31)),
        "Direct digit must PassThrough"
    );
}

#[test]
fn ordinary_text_purpose_stays_native() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_host_field_type_usable(true);
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "normal".into(),
    }));
    assert!(store.get().is_native());
    assert!(!sched.host_direct_overlay_active());
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::PurposeChanged {
        purpose: "search".into(),
    }));
    assert!(store.get().is_native());
    assert!(!sched.host_direct_overlay_active());
}

#[test]
fn cloud_stays_off_until_enabled() {
    let (sched, store, _rec) = mk_scheduler();
    assert!(matches!(
        sched.inference_plan().cloud_sentence,
        CloudSentence::Disabled
    ));
    seed_composition(&store, "ni", "你", 2);
    for level in [
        EffectLevel::L0CurrentUi,
        EffectLevel::L0DependencyScoped,
        EffectLevel::L1SpeculativeContext,
        EffectLevel::L2ObservedMemory,
    ] {
        sched.on_runtime_event(cloud_result(&store, level, vec![("泥", 0.9)], Some(30_000)));
    }
    let state = store.get();
    assert_eq!(state.candidates()[0].text, "你");
    assert!(state.speculative_slot().is_none());
    assert!(state.refinement_overlay().is_empty());
}

/// On-device NeuralResult admits as Ignored; drive CloudSentence role overlays
/// directly so role-arbitration / adoption tests stay meaningful.
fn apply_cloud_role(
    sched: &Scheduler,
    store: &StateStore,
    speculative: Option<(&str, f32)>,
    slot1n: Vec<(&str, f32)>,
    ttl_ms: Option<u64>,
) {
    apply_cloud_role_with(
        sched,
        store,
        speculative,
        slot1n,
        ttl_ms,
        crate::foundation::candidate::CandidateProvenance::NeuralCloud,
        false,
    );
}

fn apply_cloud_role_with(
    sched: &Scheduler,
    store: &StateStore,
    speculative: Option<(&str, f32)>,
    slot1n: Vec<(&str, f32)>,
    ttl_ms: Option<u64>,
    provenance: crate::foundation::candidate::CandidateProvenance,
    is_neural_event: bool,
) {
    let overlay = crate::runtime::admission::RefinementOverlay {
        model_role: crate::runtime::frame_shadow::SuggestionModelRole::CloudSentence,
        slot1n: slot1n
            .into_iter()
            .map(|(t, s)| (t.to_string(), s))
            .collect(),
        speculative: speculative.map(|(t, s)| (t.to_string(), s)),
        provenance,
        channel: crate::runtime::admission::SuggestionChannel::Rerank,
        ttl_ms,
    };
    assert!(sched.apply_role_overlay(store.get(), overlay, is_neural_event, provenance));
}

#[test]
fn disabling_cloud_sentence_rolls_back_immediately() {
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "ni", "你", 2);
    apply_cloud_role(&sched, &store, Some(("尼", 0.9)), vec![("泥", 0.4)], None);
    assert_eq!(
        store
            .get()
            .speculative_slot()
            .as_ref()
            .map(|e| e.text.as_str()),
        Some("尼")
    );

    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.neural_cloud_sentence_enabled = false;
    sched.set_config(cfg);
    assert!(store.get().refinement_overlay().is_empty());
    assert!(store.get().speculative_slot().is_none());
    assert!(sched.suggestion_roles.lock().unwrap().roles[0].is_none());
}

#[test]
fn cloud_sentence_flag_rejects_role_results() {
    let (sched, store, _rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.neural_cloud_sentence_enabled = false;
    sched.set_config(cfg);
    seed_composition(&store, "ni", "你", 2);
    let overlay = crate::runtime::admission::RefinementOverlay {
        model_role: crate::runtime::frame_shadow::SuggestionModelRole::CloudSentence,
        slot1n: vec![("泥".into(), 0.9)],
        speculative: Some(("尼".into(), 0.4)),
        provenance: crate::foundation::candidate::CandidateProvenance::NeuralCloud,
        channel: crate::runtime::admission::SuggestionChannel::Rerank,
        ttl_ms: None,
    };
    assert!(
        !sched.apply_role_overlay(
            store.get(),
            overlay,
            false,
            crate::foundation::candidate::CandidateProvenance::NeuralCloud
        ),
        "disabled CloudSentence role must not write overlay"
    );
    assert!(store.get().refinement_overlay().is_empty());

    let mut cfg = CoreConfig::default();
    cfg.neural_cloud_sentence_enabled = true;
    sched.set_config(cfg);
    apply_cloud_role(&sched, &store, Some(("尼", 0.4)), vec![("泥", 0.9)], None);
    assert!(
        !store.get().refinement_overlay().is_empty(),
        "enabled CloudSentence role should write overlay"
    );
}

#[test]
fn neural_result_inject_does_not_overwrite_cloud_role() {
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "ni", "你", 2);
    apply_cloud_role(&sched, &store, Some(("尼", 0.9)), vec![("泥", 0.4)], None);
    assert_eq!(
        store
            .get()
            .speculative_slot()
            .as_ref()
            .map(|e| e.text.as_str()),
        Some("尼"),
        "CloudSentence role should own the overlay"
    );

    let late = sched.capture_result_stamp(DependencyMask::local_candidate_rerank());
    sched.inject_ai_result_stamped(
        vec![("泥".to_string(), 0.9), ("尼".to_string(), 0.4)],
        store.get().epoch,
        late,
    );
    assert_eq!(
        store
            .get()
            .speculative_slot()
            .as_ref()
            .map(|e| e.text.as_str()),
        Some("尼"),
        "NeuralResult admits as Ignored and must not overwrite CloudSentence"
    );
    let roles = sched.suggestion_roles.lock().unwrap();
    assert!(roles.roles[0].is_some(), "CloudSentence slot retained");
    assert!(roles.roles[1].is_none(), "second role slot unused");
}

#[test]
fn expired_cloud_role_clears_overlay() {
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "ni", "你", 2);
    apply_cloud_role(&sched, &store, Some(("尼", 0.9)), vec![("泥", 0.4)], Some(1));
    assert_eq!(
        store
            .get()
            .speculative_slot()
            .as_ref()
            .map(|e| e.text.as_str()),
        Some("尼")
    );
    let now = super::now_ms().saturating_add(10);
    sched.advance(now);
    assert!(
        store.get().speculative_slot().is_none(),
        "expired CloudSentence clears; no secondary role fallback"
    );
    assert!(store.get().refinement_overlay().is_empty());
}

/// ADR-0019: cloud sentence lands in the ROW3 bank only — no speculative slot,
/// no Slot 1..N, no ROW2 provenance badge.
#[test]
fn cloud_sentence_runtime_event_fills_row3_bank_only() {
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    assert!(sched.effective_policy().cloud_allowed);
    seed_composition(&store, "nihaoma", "你", 2);
    sched.on_runtime_event(cloud_result(
        &store,
        EffectLevel::L0DependencyScoped,
        vec![("你好吗", 0.9), ("尼", 0.4)],
        None,
    ));
    let state = store.get();
    assert_eq!(state.candidates()[0].text, "你");
    assert!(state.speculative_slot().is_none());
    assert!(state.refinement_overlay().is_empty());
    assert_eq!(
        state.enhancement_provenance,
        crate::foundation::candidate::CandidateProvenance::Lexical
    );
    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("你好吗"));
    assert_eq!(
        bank.get(0).map(|g| g.channel),
        Some(crate::runtime::admission::SuggestionChannel::CloudSentence)
    );
}

/// Cloud sentence mailbox (CloudSentenceAdmit poster) → post-frame drain → bank.
/// A newer sentence replaces the previous CloudSentence slot in place.
#[test]
fn cloud_sentence_mailbox_drain_replaces_previous_slot() {
    use crate::runtime::admission::SuggestionChannel;
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "nihaoma", "你", 2);
    let epoch = store.get().epoch;
    let stamp = sched.capture_result_stamp(DependencyMask::prefix_completion());
    let post = sched.cloud_sentence_admit_poster();
    post("你好吗".into(), 0.9, epoch, Some(stamp.clone()));
    sched.drain_cloud_sentences();
    post("你好啊".into(), 0.8, epoch, Some(stamp));
    sched.drain_cloud_sentences();
    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("你好啊"));
    assert!(bank.get(1).is_none(), "同通道原位替换，不占第二槽");
    assert!(bank.has_channel(SuggestionChannel::CloudSentence));
}

/// ADR-0019 §5: within the protect window, digit keys bind the pre-change ROW3 snapshot.
#[test]
fn row3_digit_lock_binds_pre_change_snapshot() {
    use crate::runtime::admission::SuggestionChannel;
    let (sched, store, rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "nihaoma", "你", 2);
    let epoch = store.get().epoch;
    {
        let mut bank = sched.ghost_state.lock().unwrap();
        let _ = bank.insert_arrival(super::GhostSuggestion {
            text: "本地建议".into(),
            confidence: 0.5,
            streaming: false,
            epoch,
            channel: SuggestionChannel::Rerank,
        });
    }
    sched.publish_suggestion_bank(epoch);
    {
        let mut bank = sched.ghost_state.lock().unwrap();
        bank.clear();
        let _ = bank.insert_arrival(super::GhostSuggestion {
            text: "云端整句".into(),
            confidence: 0.9,
            streaming: false,
            epoch,
            channel: SuggestionChannel::CloudSentence,
        });
    }
    sched.publish_suggestion_bank(epoch);
    {
        let lock = sched.row3_digit_lock.lock().unwrap();
        let lock = lock.as_ref().expect("bank change must arm digit lock");
        assert_eq!(lock.texts[0].as_deref(), Some("本地建议"));
    }
    assert!(sched.commit_suggestion_slot(0));
    let commits = rec.committed.lock().unwrap().clone();
    assert!(
        commits.iter().any(|c| c.contains("本地建议")),
        "digit adopt must use locked snapshot, got {commits:?}"
    );
}

/// Privacy: password mode drops cloud sentences already in the mailbox.
#[test]
fn cloud_sentence_dropped_in_password_mode() {
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "nihaoma", "你", 2);
    let epoch = store.get().epoch;
    let post = sched.cloud_sentence_admit_poster();
    post("你好吗".into(), 0.9, epoch, None);
    let mut st = (*store.get()).clone();
    st.password_mode = true;
    store.set(Arc::new(st));
    sched.drain_cloud_sentences();
    assert!(sched.ghost_state.lock().unwrap().is_empty());
}

#[test]
fn expired_cloud_stamp_is_dropped() {
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "ni", "你", 2);
    let mut stale = cloud_result(&store, EffectLevel::L0CurrentUi, vec![("泥", 0.9)], None);
    if let RuntimeEvent::CloudResult { revision, .. } = &mut stale {
        *revision = CompositionRevision(store.get().revision.saturating_add(1));
    }
    sched.on_runtime_event(stale);
    assert!(store.get().speculative_slot().is_none());

    let mut wrong_intent = cloud_result(
        &store,
        EffectLevel::L1SpeculativeContext,
        vec![("泥", 0.9)],
        Some(30_000),
    );
    if let RuntimeEvent::CloudResult { intent, .. } = &mut wrong_intent {
        *intent = IntentToken(9);
    }
    sched.on_runtime_event(wrong_intent);
    sched.on_runtime_event(cloud_result(
        &store,
        EffectLevel::L1SpeculativeContext,
        vec![("泥", 0.9)],
        None,
    ));
    sched.on_runtime_event(cloud_result(
        &store,
        EffectLevel::L1SpeculativeContext,
        vec![("泥", 0.9)],
        Some(0),
    ));
}

#[test]
fn password_field_drops_cloud_effects() {
    let (sched, store, _rec) = mk_scheduler();
    enable_cloud(&sched);
    seed_composition(&store, "ni", "你", 2);
    let mut state = (*store.get()).clone();
    state.password_mode = true;
    store.set(Arc::new(state));
    sched.on_runtime_event(cloud_result(
        &store,
        EffectLevel::L0CurrentUi,
        vec![("泥", 0.9)],
        None,
    ));
    sched.on_runtime_event(cloud_result(
        &store,
        EffectLevel::L1SpeculativeContext,
        vec![("泥", 0.9)],
        Some(30_000),
    ));
    assert!(store.get().speculative_slot().is_none());
}

#[test]
fn ready_space_commits_hold_once_and_consumes() {
    let (sched, store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    assert!(sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["杭州".to_string()]
    );
    assert!(sched.continuation_hold().is_idle());
    assert_eq!(store.get().preedit_str(), "");
    assert!(user_words(&rec).is_empty(), "confirm must not learn");
    assert_eq!(hold_clears(&rec), 1, "host preedit must be cleared once");
}

#[test]
fn ready_enter_commits_hold_once_and_consumes() {
    let (sched, _store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    assert!(sched.process_protocol_key(mk_key('\n', 0xFF0D)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["杭州".to_string()]
    );
    assert!(sched.continuation_hold().is_idle());
}

#[test]
fn ready_letter_clears_and_becomes_one_new_pinyin_key() {
    let (sched, store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    assert!(sched.process_protocol_key(mk_key('b', 0x0062)));
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "letter must not commit hold"
    );
    assert_eq!(store.get().preedit_str(), "b");
    assert!(sched.continuation_hold().is_idle());
    assert_eq!(hold_clears(&rec), 1);
}

#[test]
fn ready_letter_release_does_not_replay_or_confirm() {
    let (sched, store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    let mut release = mk_key('b', 0x0062);
    release.is_key_release = true;
    let _ = sched.process_protocol_key(release);
    assert!(rec.committed.lock().unwrap().is_empty());
    assert_eq!(store.get().preedit_str(), "");
    // Release alone neither clears Ready nor confirms it.
    assert!(matches!(
        sched.continuation_hold(),
        ContinuationHold::Ready { .. }
    ));
}

#[test]
fn ready_esc_clears_consumes_and_suppresses_release() {
    let (sched, _store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    assert!(sched.process_protocol_key(mk_key('\u{1b}', 0xFF1B)));
    assert!(sched.continuation_hold().is_idle());
    assert!(rec.committed.lock().unwrap().is_empty());
    let mut release = mk_key('\u{1b}', 0xFF1B);
    release.is_key_release = true;
    assert!(
        sched.process_protocol_key(release),
        "Esc release must stay consumed"
    );
}

#[test]
fn ready_tab_commits_hold_once_and_consumes() {
    let (sched, store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    assert!(sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["杭州".to_string()]
    );
    assert!(sched.continuation_hold().is_idle());
    assert_eq!(store.get().preedit_str(), "");
    assert_eq!(hold_clears(&rec), 1, "host preedit must be cleared once");
}

#[test]
fn idle_tab_arms_continuation_with_max_surrounding_window_then_tab_commits() {
    let (sched, _store, rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg.continuation.enabled = true;
    cfg.continuation.context_window_chars = 8;
    let _ = sched.set_config(cfg);
    sched.set_continuation_host_profile(true, true);

    let full_before = "前缀会被截掉本报告主要研究";
    let caret = full_before.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: format!("{full_before}光标之后不应计入前文"),
        caret,
        anchor: caret,
    }));

    // 1) 空闲按 Tab：用光标前最大窗口（末尾 8 字）触发续写并消费 Tab
    assert!(sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert!(sched.continuation_pending());
    let mut tab_rel = mk_key('\t', 0xFF09);
    tab_rel.is_key_release = true;
    assert!(
        sched.process_protocol_key(tab_rel),
        "Tab release must stay consumed"
    );

    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    let req = as_continuation(rx.try_recv().expect("continuation job"))
        .expect("continuation payload");
    assert_eq!(req.left, "掉本报告主要研究");
    assert_eq!(
        req.right, "光标之后不应计入",
        "光标后文必须进入续写 prompt，且按窗口截断"
    );
    assert_eq!(
        req.task_context, "",
        "无宿主 field_purpose（或 normal）时 task_context 必须为空串"
    );
    let req_id = req.request_id;

    // 2) 续写结果就绪后，再按 Tab 上屏
    assert!(sched.install_continuation_ready(req_id, "输入法续写算法"));
    assert!(sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["输入法续写算法".to_string()]
    );
    assert!(sched.continuation_hold().is_idle());
}

#[test]
fn ready_backspace_deletes_scalar_then_idle_then_passes() {
    let (sched, _store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    assert!(sched.process_protocol_key(mk_key('\u{8}', 0xFF08)));
    assert_eq!(sched.continuation_hold().ready_text(), Some("杭"));
    assert!(sched.process_protocol_key(mk_key('\u{8}', 0xFF08)));
    assert!(sched.continuation_hold().is_idle());
    assert!(rec.committed.lock().unwrap().is_empty());
    assert!(!sched.process_protocol_key(mk_key('\u{8}', 0xFF08)));
}

#[test]
fn ready_punctuation_commits_hold_then_passes_punctuation() {
    let (sched, _store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    let consumed = sched.process_protocol_key(mk_key('.', 0x002E));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["杭州".to_string(), "。".to_string()],
        "hold commits first, then the punctuation follows as one ordered commit"
    );
    assert!(
        consumed,
        "punctuation is committed by the IME after the hold"
    );
    assert!(sched.continuation_hold().is_idle());
}

/// §0.5：Requesting 期间空格使票据失效，但物理空格必须透传宿主一次——
/// 早先用 `KeepAndConsume` 会静默吞掉等待窗口内的按键。
#[test]
fn requesting_space_invalidates_without_commit_and_passes() {
    let (sched, _store, rec) = mk_scheduler();
    seed_hold(&sched, "requesting", "", 1, u64::MAX);
    assert!(!sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert!(rec.committed.lock().unwrap().is_empty());
    assert!(sched.continuation_hold().is_idle());

    // press/release 成对：抬起不得重放取消或额外 Clear。
    let clears_after_press = hold_clears(&rec);
    assert!(!sched.process_protocol_key(mk_key_release(' ', 0x0020)));
    assert!(rec.committed.lock().unwrap().is_empty());
    assert_eq!(hold_clears(&rec), clears_after_press);
}

/// 同上：回车在 Requesting 时也不得被吞（否则等待窗口内按 Enter 发消息会丢键）。
#[test]
fn requesting_enter_invalidates_without_commit_and_passes() {
    let (sched, _store, rec) = mk_scheduler();
    seed_hold(&sched, "requesting", "", 1, u64::MAX);
    assert!(!sched.process_protocol_key(mk_key('\n', 0xFF0D)));
    assert!(rec.committed.lock().unwrap().is_empty());
    assert!(sched.continuation_hold().is_idle());
}

#[test]
fn requesting_letter_invalidates_and_starts_pinyin_once() {
    let (sched, store, _rec) = mk_scheduler();
    seed_hold(&sched, "requesting", "", 1, u64::MAX);
    assert!(sched.process_protocol_key(mk_key('a', 0x0061)));
    assert_eq!(store.get().preedit_str(), "a");
    assert!(sched.continuation_hold().is_idle());
}

#[test]
fn request_fails_closed_without_visible_preedit_or_frame_ready() {
    let (sched, _store, _rec) = mk_scheduler();
    enable_continuation(&sched);
    sched.set_continuation_host_profile(false, true);
    assert!(sched.begin_continuation_request().is_none());
    sched.set_continuation_host_profile(true, false);
    assert!(sched.begin_continuation_request().is_none());
    sched.set_continuation_host_profile(true, true);
    assert!(sched.begin_continuation_request().is_some());
}

#[test]
fn terminal_result_installs_ready_without_a_key() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    let id = sched.begin_continuation_request().unwrap();
    assert_ne!(
        sched.paint_execution_state() & AURI_EXEC_CONTINUATION_REQUESTING,
        0
    );

    post_terminal(
        &sched,
        ContinuationTerminal::Succeeded {
            request_id: id,
            delta: "杭州".into(),
        },
    );
    assert!(sched.pump_continuation(now_ms()));
    assert_eq!(sched.continuation_hold().ready_text(), Some("杭州"));
    assert_eq!(hold_shown(&rec), ["杭州".to_string()]);
    assert_eq!(
        sched.paint_execution_state() & AURI_EXEC_CONTINUATION_REQUESTING,
        0
    );
    assert!(!sched.continuation_pending());
}

#[test]
fn ready_preserves_latin_leading_space() {
    let (sched, _store, _rec) = mk_scheduler();
    enable_continuation(&sched);
    let id = sched.begin_continuation_request().unwrap();
    assert!(sched.install_continuation_ready(id, " jumps"));
    assert_eq!(sched.continuation_hold().ready_text(), Some(" jumps"));
}

#[test]
fn result_queued_before_key_is_interpreted_as_ready() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    let id = sched.begin_continuation_request().unwrap();
    post_terminal(
        &sched,
        ContinuationTerminal::Succeeded {
            request_id: id,
            delta: "杭州".into(),
        },
    );

    // The key entry drains the mailbox first, so space confirms Ready.
    assert!(sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["杭州".to_string()]
    );
    assert!(sched.continuation_hold().is_idle());
}

#[test]
fn key_before_result_rejects_the_stale_terminal() {
    let (sched, store, rec) = mk_scheduler();
    enable_continuation(&sched);
    let id = sched.begin_continuation_request().unwrap();
    assert!(sched.process_protocol_key(mk_key('a', 0x0061)));
    assert_eq!(store.get().preedit_str(), "a");

    post_terminal(
        &sched,
        ContinuationTerminal::Succeeded {
            request_id: id,
            delta: "杭州".into(),
        },
    );
    assert!(!sched.pump_continuation(now_ms()));
    assert!(sched.continuation_hold().is_idle());
    assert_eq!(store.get().preedit_str(), "a");
    assert!(rec.committed.lock().unwrap().is_empty());
    assert!(hold_shown(&rec).is_empty());
}

#[test]
fn only_the_first_terminal_is_consumed() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    let id = sched.begin_continuation_request().unwrap();
    post_terminal(
        &sched,
        ContinuationTerminal::Succeeded {
            request_id: id,
            delta: "杭州".into(),
        },
    );
    post_terminal(&sched, ContinuationTerminal::Empty { request_id: id });
    assert!(sched.pump_continuation(now_ms()));
    assert_eq!(sched.continuation_hold().ready_text(), Some("杭州"));
    assert_eq!(hold_shown(&rec), ["杭州".to_string()]);
}

#[test]
fn terminal_for_cancelled_a_cannot_touch_b() {
    let (sched, _store, _rec) = mk_scheduler();
    enable_continuation(&sched);
    let a = sched.begin_continuation_request().unwrap();
    sched.invalidate_continuation_request();
    let b = sched.begin_continuation_request().unwrap();
    assert_ne!(a, b);

    post_terminal(
        &sched,
        ContinuationTerminal::Succeeded {
            request_id: a,
            delta: "旧结果".into(),
        },
    );
    post_terminal(&sched, ContinuationTerminal::Empty { request_id: a });
    assert!(!sched.pump_continuation(now_ms()));
    assert!(matches!(
        sched.continuation_hold(),
        ContinuationHold::Requesting { ticket, .. } if ticket.request_id == b
    ));
}

#[test]
fn deadline_pump_ends_requesting_without_text() {
    let (sched, _store, _rec) = mk_scheduler();
    enable_continuation(&sched);
    let _id = sched.begin_continuation_request().unwrap();
    assert!(!sched.pump_continuation(u64::MAX));
    assert!(sched.continuation_hold().is_idle());
    assert_eq!(
        sched.paint_execution_state() & AURI_EXEC_CONTINUATION_REQUESTING,
        0
    );
}

/// 回归：Requesting 期间精排 cancel / post-frame 不得掐死 Tab 续写。
#[test]
fn requesting_survives_enhancement_cancel_and_post_frame() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    let id = sched.begin_continuation_request().unwrap();
    assert!(sched.continuation_hold().is_requesting());

    // 模拟「未发出的精排」挂在 pending 上；post-frame 必须丢弃而非投递。
    *sched.pending_enhancement.lock().unwrap() = Some(PendingEnhancement {
        cloud: None,
        cache_left: String::new(),
        cache_right: String::new(),
    });
    sched.issue_post_frame_enhancement();
    assert!(
        sched.pending_enhancement.lock().unwrap().is_none(),
        "Requesting 时 pending 精排应被丢弃"
    );
    assert!(sched.continuation_hold().is_requesting());

    // 空闲 cancel 路径不得向 AI 通道投递 cancel-only。
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    while rx.try_recv().is_ok() {}
    sched.cancel_in_flight_ai(1);
    assert!(
        rx.try_recv().is_err(),
        "Requesting 时 cancel_in_flight_ai 不得发 cancel-only"
    );
    assert!(matches!(
        sched.continuation_hold(),
        ContinuationHold::Requesting { ticket, .. } if ticket.request_id == id
    ));

    // 显式 invalidate 后才应发出 cancel-only。
    assert!(sched.invalidate_continuation_request());
    let cancel_job = rx.try_recv().expect("invalidate 后应发 cancel-only");
    match cancel_job {
        job => {
            assert!(matches!(job.payload, CloudPayload::CancelInFlight));
            assert!(job.cancel_flag.load(Ordering::Relaxed));
        }    }
}

/// 回归：Requesting 时再按 Tab 应吞键保活，不得 Invalidate。
#[test]
fn requesting_tab_is_consumed_without_invalidate() {
    let (sched, store, _rec) = mk_scheduler();
    enable_continuation(&sched);
    let mut st = (*store.get()).clone();
    st.context = std::sync::Arc::from(vec!["成语接龙：一切顺利".to_string()]);
    store.set(std::sync::Arc::new(st));
    let id = sched.begin_continuation_request().unwrap();
    assert!(sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert!(matches!(
        sched.continuation_hold(),
        ContinuationHold::Requesting { ticket, .. } if ticket.request_id == id
    ));
}

#[test]
fn begin_install_commit_lifecycle_is_serial() {
    let (sched, store, rec) = mk_scheduler();
    enable_continuation(&sched);
    let id = sched
        .begin_continuation_request()
        .expect("idle Native + cloud enabled must allocate a ticket");
    assert!(sched.continuation_hold().is_requesting());
    assert!(store.get().preedit.is_empty());

    assert!(sched.install_continuation_ready(id, "杭州"));
    assert_eq!(sched.continuation_hold().ready_text(), Some("杭州"));
    assert_eq!(hold_shown(&rec), ["杭州".to_string()]);

    assert!(sched.commit_continuation_hold(id));
    assert_eq!(
        rec.committed.lock().unwrap().as_slice(),
        ["杭州".to_string()]
    );
    assert!(sched.continuation_hold().is_idle());
    assert_eq!(hold_clears(&rec), 1);
    assert!(user_words(&rec).is_empty());
}

#[test]
fn stale_ticket_a_cannot_touch_request_b() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    seed_hold(&sched, "requesting", "", 1, u64::MAX);
    sched.invalidate_continuation_request();
    seed_hold(&sched, "requesting", "", 2, u64::MAX);

    assert!(!sched.install_continuation_ready(ContinuationRequestId(1), "旧结果"));
    assert!(!sched.install_continuation_ready(ContinuationRequestId(9), "陌生结果"));
    assert!(matches!(
        sched.continuation_hold(),
        ContinuationHold::Requesting { ticket, .. } if ticket.request_id.0 == 2
    ));
    assert!(rec.committed.lock().unwrap().is_empty());

    assert!(sched.install_continuation_ready(ContinuationRequestId(2), "新结果"));
    assert_eq!(hold_shown(&rec), ["新结果".to_string()]);
    assert!(matches!(
        sched.continuation_hold(),
        ContinuationHold::Ready { text, .. } if text == "新结果"
    ));
}

#[test]
fn focus_out_clears_ready_without_commit() {
    let (sched, _store, rec) = mk_scheduler();
    seed_hold(&sched, "ready", "杭州", 1, u64::MAX);
    sched.focus_out();
    assert!(sched.continuation_hold().is_idle());
    assert!(rec.committed.lock().unwrap().is_empty());
    assert!(hold_clears(&rec) >= 1);
}

/// §0.6：尾部空白裁掉；**前导空白原样保留**——英文词间空格与代码缩进由
/// C-ABI `apply_context_spacing` 单点决定（`fox` + ` jumps` 不能被粘成 `foxjumps`），
/// kernel 再裁一次会把它的判断抹掉。
#[test]
fn install_trims_trailing_whitespace_and_keeps_worker_leading_space() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    seed_hold(&sched, "requesting", "", 1, u64::MAX);
    assert!(sched.install_continuation_ready(ContinuationRequestId(1), "杭州 "));
    assert_eq!(sched.continuation_hold().ready_text(), Some("杭州"));
    assert_eq!(hold_shown(&rec), ["杭州".to_string()]);

    seed_hold(&sched, "requesting", "", 2, u64::MAX);
    assert!(sched.install_continuation_ready(ContinuationRequestId(2), " world"));
    assert_eq!(sched.continuation_hold().ready_text(), Some(" world"));
    assert_eq!(hold_shown(&rec).last(), Some(&" world".to_string()));

    // 「不是纯空白」仍由 validate_delta 兜住：只留空白的 delta 不得安装。
    seed_hold(&sched, "requesting", "", 3, u64::MAX);
    assert!(!sched.install_continuation_ready(ContinuationRequestId(3), "   "));
    assert!(sched.continuation_hold().is_idle());
}

#[test]
fn install_rejects_invalid_delta_and_ends_request() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    seed_hold(&sched, "requesting", "", 1, u64::MAX);
    assert!(!sched.install_continuation_ready(ContinuationRequestId(1), "杭\u{0007}州"));
    assert!(sched.continuation_hold().is_idle());
    assert!(hold_shown(&rec).is_empty());
}

#[test]
fn install_survives_surrounding_epoch_bump_same_core_focus() {
    let (sched, _store, rec) = mk_scheduler();
    enable_continuation(&sched);
    let text = "成语接龙：一切顺利";
    let caret = text.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: text.into(),
        caret,
        anchor: caret,
    }));
    seed_hold(&sched, "requesting", "", 1, u64::MAX);
    // Simulate host appending punctuation (real content change → epoch bump)
    // while composition/focus stay put — install must still accept.
    let bumped = format!("{text}。");
    let caret2 = bumped.len();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: bumped,
        caret: caret2,
        anchor: caret2,
    }));
    assert!(sched.install_continuation_ready(ContinuationRequestId(1), "、利欲熏心"));
    assert_eq!(sched.continuation_hold().ready_text(), Some("、利欲熏心"));
    assert_eq!(hold_shown(&rec), ["、利欲熏心".to_string()]);
}

#[test]
fn expired_request_cannot_become_ready() {
    let (sched, _store, _rec) = mk_scheduler();
    seed_hold(&sched, "requesting", "", 1, 1);
    assert!(!sched.install_continuation_ready(ContinuationRequestId(1), "杭州"));
    assert!(sched.continuation_hold().is_idle());
}

#[test]
fn prefix_completion_gate_requires_complete_multisyllable() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "gao", "高", 3);
    sync_prefix(&sched, &store, &["高"]);
    assert!(
        sched.ghost_state.lock().unwrap().is_empty(),
        "1 音节不得查库/落银行"
    );
    assert!(rec.prefix_queries.lock().unwrap().is_empty());

    // trailing incomplete residue (not a full syllable parse)
    seed_composition(&store, "gaoxingx", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert!(
        sched.ghost_state.lock().unwrap().is_empty(),
        "残音节不得查库"
    );
    assert!(rec.prefix_queries.lock().unwrap().is_empty());

    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(rec.prefix_queries.lock().unwrap().len(), 1);
}

#[test]
fn prefix_completion_keeps_apostrophe_boundary() {
    let (sched, store, rec) = mk_scheduler();
    // 用户显式给出的音节边界必须传给查库侧——撇号不能被提前删掉。
    seed_composition(&store, "gao'xing", "高兴", 8);
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(rec.prefix_queries.lock().unwrap()[0].0.as_str(), "gao'xing");
}

#[test]
fn prefix_completion_apostrophe_makes_two_syllable_gate_pass() {
    let (sched, store, rec) = mk_scheduler();
    // `xian` 是单音节 → 不补全；`xi'an` 是两个完整音节 → 补全。
    seed_composition(&store, "xian", "先", 4);
    sync_prefix(&sched, &store, &["先"]);
    assert!(
        rec.prefix_queries.lock().unwrap().is_empty(),
        "xian 是单音节，不得补全"
    );

    seed_composition(&store, "xi'an", "西安", 5);
    sync_prefix(&sched, &store, &["西安"]);
    assert_eq!(rec.prefix_queries.lock().unwrap()[0].0.as_str(), "xi'an");
}

#[test]
fn prefix_completion_sync_fills_bank_before_frame() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(rec.prefix_queries.lock().unwrap().len(), 1);
    assert_eq!(rec.prefix_queries.lock().unwrap()[0].0.as_str(), "gaoxing");
    {
        let bank = sched.ghost_state.lock().unwrap();
        assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("高兴地"));
        assert_eq!(
            bank.get(0).map(|g| g.channel),
            Some(crate::runtime::admission::SuggestionChannel::PrefixCompletion)
        );
        assert_eq!(bank.get(1).map(|g| g.text.as_str()), Some("高兴起来"));
    }
    assert!(
        !sched.take_enhancement_pending(),
        "同步路径不得再排 FrameReady（宿主单调门会丢弃）"
    );
}

#[test]
fn prefix_completion_excludes_row2_and_bank_texts() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "gaoxing", "高兴", 7);
    {
        let mut bank = sched.ghost_state.lock().unwrap();
        let _ = bank.insert_arrival(super::GhostSuggestion {
            text: "高兴起来".into(),
            confidence: 0.5,
            streaming: false,
            epoch: store.get().epoch,
            channel: crate::runtime::admission::SuggestionChannel::Rerank,
        });
    }
    sync_prefix(&sched, &store, &["高兴"]);
    let exclude = rec.prefix_queries.lock().unwrap()[0].2.clone();
    assert!(exclude.iter().any(|t| t == "高兴"));
    assert!(exclude.iter().any(|t| t == "高兴起来"));
    let bank = sched.ghost_state.lock().unwrap();
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("高兴起来"));
    assert_eq!(bank.get(1).map(|g| g.text.as_str()), Some("高兴地"));
}

#[test]
fn prefix_completion_same_prefix_reuses_cache() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(rec.prefix_queries.lock().unwrap().len(), 1);

    // 同 prefix 的重复 arm / release：不二次查库，但仍重新落银行。
    sched.ghost_state.lock().unwrap().clear();
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(
        rec.prefix_queries.lock().unwrap().len(),
        1,
        "press/release 同 prefix 不得二次查库"
    );
    assert_eq!(
        sched
            .ghost_state
            .lock()
            .unwrap()
            .get(0)
            .map(|g| g.text.as_str()),
        Some("高兴地")
    );
}

#[test]
fn prefix_completion_gate_failure_resets_cache() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(rec.prefix_queries.lock().unwrap().len(), 1);

    // 回到 1 音节：门禁失败必须清缓存，否则回头同 prefix 会漏查。
    seed_composition(&store, "gao", "高", 3);
    sync_prefix(&sched, &store, &["高"]);
    assert!(sched.ghost_state.lock().unwrap().is_empty());

    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(
        rec.prefix_queries.lock().unwrap().len(),
        2,
        "门禁失败后同 prefix 必须重查"
    );
}

#[test]
fn prefix_completion_digit_adopts_and_arrow_tab_skip() {
    let (sched, store, rec) = mk_scheduler();
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(
        sched
            .ghost_state
            .lock()
            .unwrap()
            .get(0)
            .map(|g| g.text.as_str()),
        Some("高兴地")
    );

    // → 只认 Continuation，不采纳 PrefixCompletion（可能仍被候选焦点消费）
    let _ = sched.process_protocol_key(mk_key('\0', 0xFF53));
    assert!(
        rec.committed.lock().unwrap().is_empty(),
        "→ 不得 GhostAdoption PrefixCompletion"
    );
    assert_eq!(
        sched
            .ghost_state
            .lock()
            .unwrap()
            .get(0)
            .map(|g| g.text.as_str()),
        Some("高兴地")
    );

    // Tab 跳过 PrefixCompletion（仅 Prefix 时无采纳）
    assert!(!sched.process_protocol_key(mk_key('\t', 0xFF09)));
    assert!(rec.committed.lock().unwrap().is_empty());
    assert_eq!(
        sched
            .ghost_state
            .lock()
            .unwrap()
            .get(0)
            .map(|g| g.text.as_str()),
        Some("高兴地"),
        "Tab 不得清 PrefixCompletion 银行"
    );

    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["高兴地".to_string()]
    );
    assert!(store.get().preedit.is_empty());
    assert!(store.get().sentence.is_empty());
    assert!(sched.ghost_state.lock().unwrap().is_empty());
}

#[test]
fn prefix_suggestion_commit_then_space_does_not_replay_sentence() {
    let (sched, store, rec) = mk_scheduler();
    // 对应 zhonghuarenmin：首选整句「中华人民」，数字 6 采纳更长的前缀建议。
    seed_composition(&store, "gaoxing", "高兴", 7);
    let mut st = (*store.get()).clone();
    st.sentence = "高兴".into();
    store.set(std::sync::Arc::new(st));
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(
        sched
            .ghost_state
            .lock()
            .unwrap()
            .get(0)
            .map(|g| g.text.as_str()),
        Some("高兴地")
    );

    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["高兴地".to_string()]
    );
    assert!(store.get().preedit.is_empty());
    assert!(store.get().sentence.is_empty());

    assert!(!sched.process_protocol_key(mk_key(' ', 0x0020)));
    assert_eq!(
        rec.committed.lock().unwrap().clone(),
        vec!["高兴地".to_string()],
        "建议上屏后空格不得再提交残留首选"
    );
}

#[test]
fn prefix_completion_history_queries_both_apostrophe_forms() {
    let (mut sched, store, rec) = mk_scheduler();
    let history = Arc::new(MockHistory::default());
    sched.bind_input_history(history.clone());
    seed_composition(&store, "xi'an", "西安", 5);
    sync_prefix(&sched, &store, &["西安"]);
    assert_eq!(
        history.queries.lock().unwrap().clone(),
        vec!["xi'an".to_string(), "xian".to_string()],
        "历史键可能是用户当次键入的原始串，两种写法都要查"
    );
    assert_eq!(
        rec.prefix_personal.lock().unwrap().len(),
        1,
        "个人层线索必须交给解码器（排序权威在解码器）"
    );
}

#[test]
fn prefix_completion_hint_is_passed_to_decoder() {
    let (mut sched, store, rec) = mk_scheduler();
    let history = Arc::new(MockHistory::default());
    *history.hints.lock().unwrap() = vec![PersonalSuggestion {
        key: "gaoxingdi".into(),
        surface: "高兴地".into(),
    }];
    sched.bind_input_history(history.clone());
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    // 无撇号 → 只查一次，不重复。
    assert_eq!(
        history.queries.lock().unwrap().clone(),
        vec!["gaoxing".to_string()]
    );
    let personal = rec.prefix_personal.lock().unwrap()[0].clone();
    assert_eq!(
        personal,
        vec![PersonalSuggestion {
            key: "gaoxingdi".into(),
            surface: "高兴地".into()
        }]
    );
}

#[test]
fn prefix_completion_accept_records_history_with_full_code() {
    let (mut sched, store, _rec) = mk_scheduler();
    let history = Arc::new(MockHistory::default());
    sched.bind_input_history(history.clone());
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert!(sched.process_protocol_key(mk_key('6', 0x0036)));
    assert_eq!(
        history.writes.lock().unwrap().clone(),
        vec![("gaoxingdi".to_string(), "高兴地".to_string())],
        "接受补全必须写学习事件，键 = 该词的完整拼音码"
    );
}

#[test]
fn prefix_completion_accept_command_records_history() {
    let (mut sched, store, _rec) = mk_scheduler();
    let history = Arc::new(MockHistory::default());
    sched.bind_input_history(history.clone());
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    // 宿主经 `AcceptSuggestion { text }`（面板点选）采纳，与数字键同一条学习路径。
    sched.on_core_event(CoreEvent::Command(CommandEvent::AcceptSuggestion {
        text: "高兴地".into(),
    }));
    assert_eq!(
        history.writes.lock().unwrap().clone(),
        vec![("gaoxingdi".to_string(), "高兴地".to_string())]
    );
}

#[test]
fn prefix_completion_code_miss_skips_learning() {
    let (mut sched, store, _rec) = mk_scheduler();
    let history = Arc::new(MockHistory::default());
    sched.bind_input_history(history.clone());
    seed_composition(&store, "gaoxing", "高兴", 7);
    // 不经过前缀查库（缓存为空）直接塞一条 PrefixCompletion 建议：
    // 拿不到完整码时**放弃学习**，不得用键入前缀冒充 key。
    {
        let mut bank = sched.ghost_state.lock().unwrap();
        let _ = bank.insert_arrival(super::GhostSuggestion {
            text: "高兴地".into(),
            confidence: 0.0,
            streaming: false,
            epoch: store.get().epoch,
            channel: crate::runtime::admission::SuggestionChannel::PrefixCompletion,
        });
    }
    assert!(sched.commit_suggestion_slot(0));
    assert!(
        history.writes.lock().unwrap().is_empty(),
        "没有完整码不得写历史"
    );
}

#[test]
fn prefix_completion_cleared_on_next_letter() {
    let (sched, store, _rec) = mk_scheduler();
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert!(!sched.ghost_state.lock().unwrap().is_empty());

    assert!(sched.process_protocol_key(mk_key('a', b'a' as u32)));
    assert!(
        sched.ghost_state.lock().unwrap().is_empty(),
        "再打字母须清旧建议"
    );
    // 任意清空/门禁失败都必须丢弃同前缀缓存，回到该前缀时重查。
    assert!(sched.last_issued_prefix.lock().unwrap().is_none());
}

#[test]
fn prefix_completion_passes_surrounding_context_and_rechecks_on_change() {
    let (sched, store, rec) = mk_scheduler();
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: "峰值最大".into(),
        caret: "峰值最大".len(),
        anchor: "峰值最大".len(),
    }));
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    {
        let contexts = rec.prefix_context.lock().unwrap().clone();
        assert_eq!(contexts.len(), 1);
        assert_eq!(
            contexts[0],
            vec!["峰值最大".to_string(), "最大".to_string()],
            "宿主上文尾词必须交给解码器（排序权威在解码器）"
        );
    }
    // 同前缀 + 同上文 → 复用缓存，不重复查库。
    sync_prefix(&sched, &store, &["高兴"]);
    assert_eq!(
        rec.prefix_queries.lock().unwrap().len(),
        1,
        "同上文必须命中缓存"
    );
    // 上文变化 → 静态层搭配加权会变，必须重查。
    let _ = sched.on_core_event(CoreEvent::Context(ContextEvent::SurroundingTextChanged {
        text: "妈妈最大".into(),
        caret: "妈妈最大".len(),
        anchor: "妈妈最大".len(),
    }));
    sync_prefix(&sched, &store, &["高兴"]);
    let contexts = rec.prefix_context.lock().unwrap().clone();
    assert_eq!(contexts.len(), 2, "上文变化必须重查: {contexts:?}");
    assert_eq!(contexts[1][0], "妈妈最大");
}

#[test]
fn prefix_completion_kill_switch_never_queries() {
    let (sched, store, rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.prefix_completion_enabled = false;
    sched.set_config(cfg);
    seed_composition(&store, "gaoxing", "高兴", 7);
    sync_prefix(&sched, &store, &["高兴"]);
    assert!(rec.prefix_queries.lock().unwrap().is_empty());
    assert!(sched.ghost_state.lock().unwrap().is_empty());
}

#[test]
fn suggestion_bank_replace_channel_inplace() {
    let mut bank = super::SuggestionBank::new();
    let epoch = 1;
    let ch = crate::runtime::admission::SuggestionChannel::PrefixCompletion;
    assert!(bank.replace_channel_inplace(ch, &["a".into(), "b".into()], epoch));
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("a"));
    assert_eq!(bank.get(1).map(|g| g.text.as_str()), Some("b"));
    assert!(bank.replace_channel_inplace(ch, &["a".into(), "c".into()], epoch));
    assert_eq!(bank.get(0).map(|g| g.text.as_str()), Some("a"));
    assert_eq!(bank.get(1).map(|g| g.text.as_str()), Some("c"));
    assert!(!bank.replace_channel_inplace(ch, &["a".into(), "c".into()], epoch));
    assert!(bank.replace_channel_inplace(ch, &[], epoch));
    assert!(bank.get(0).is_none());
    assert!(bank.get(1).is_none());
}

#[test]
fn habit_personalization_skips_when_already_on_page() {
    let (mut sched, store, _rec) = mk_scheduler();
    bind_habit(&mut sched, "gao", "搞");
    seed_candidate_texts(&store, "gao", &["高", "搞", "告"]);
    let current = store.get();
    sched.sync_post_frame_habit_personalization(&current);
    assert!(
        !sched
            .ghost_state
            .lock()
            .unwrap()
            .has_channel(crate::runtime::admission::SuggestionChannel::HabitPersonalization),
        "已在 1–5 的同音偏好不得占建议槽"
    );
}

// ── ADR-0019 dual-plane arming ───────────────────────────────────────────────

fn cloud_ready_config() -> CoreConfig {
    let mut cfg = CoreConfig::default();
    cfg.llm.enabled = true;
    cfg.llm.api_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    cfg.llm.model = "test-model".to_string();
    cfg
}

/// 云语句只对长整句（≥4 完整音节）武装，且只产出 CloudJob（无端侧池 / 无词精排）。
#[test]
fn cloud_sentence_arms_for_long_input_as_cloud_job_only() {
    let (sched, store, rec) = mk_scheduler();
    sched.set_config(cloud_ready_config());
    seed_composition(&store, "nihaowoshi", "你好我是", 10);
    let plan = sched.inference_plan();
    assert!(plan.cloud_sentence.is_enabled());
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    while rx.try_recv().is_ok() {}

    sched.arm_post_frame_enhancement(&plan, vec![("你好我是".into(), 1.0)], "nihaowoshi", &store.get());
    {
        let pending = sched.pending_enhancement.lock().unwrap();
        let pending = pending.as_ref().expect("长整句应武装云语句");
        let _ = pending; // 端侧异步字段已删除
        let cloud = pending.cloud.as_ref().expect("cloud job");
        match &cloud.payload {
            CloudPayload::SentenceRecommend {
                normalized_pinyin, ..
            } => assert_eq!(normalized_pinyin, "ni'hao'wo'shi"),
            other => panic!("unexpected payload {other:?}"),
        }
    }

    sched.issue_post_frame_enhancement();
    match rx.try_recv().expect("cloud job issued") {
        job => {
            assert_eq!(job.ticket, 1);
            assert!(job.sentence_post.is_some());
            assert!(matches!(
                job.payload,
                CloudPayload::SentenceRecommend { stamp: Some(_), .. }
            ));
        }    }
    assert!(rx.try_recv().is_err(), "仅一条云任务，无端侧任务");
}

/// 短组合（<4 音节）+ 仅云可用：不武装（没有云词精排兜底）。
#[test]
fn cloud_only_short_input_does_not_arm_word_rerank() {
    let (sched, store, _rec) = mk_scheduler();
    sched.set_config(cloud_ready_config());
    seed_composition(&store, "nihao", "你好", 5);
    let plan = sched.inference_plan();
    sched.arm_post_frame_enhancement(&plan, vec![("你好".into(), 1.0)], "nihao", &store.get());
    assert!(sched.pending_enhancement.lock().unwrap().is_none());
}

/// prefer_local 不再武装端侧异步；云语句在合格输入下仍武装。
#[test]
fn prefer_local_does_not_arm_on_device_cloud_still_arms() {
    let (sched, store, rec) = mk_scheduler();
    let mut cfg = cloud_ready_config();
    cfg.neural_rerank.mode = NeuralMode::Opportunistic;
    cfg.fallback.prefer_local = true;
    cfg.fallback.local_model_path = Some("/tmp/auri-test-local-model".into());
    sched.set_config(cfg);
    sched.dispatch_force_state(crate::protocol::dispatch::ControlState::Normal);
    seed_composition(&store, "nihaowoshi", "你好我是", 10);
    let plan = sched.inference_plan();
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    while rx.try_recv().is_ok() {}
    sched.arm_post_frame_enhancement(&plan, vec![("你好我是".into(), 1.0)], "nihaowoshi", &store.get());
    sched.issue_post_frame_enhancement();
    let mut cloud = 0;
    while let Ok(_job) = rx.try_recv() {
        cloud += 1;
    }
    assert_eq!(cloud, 1, "云语句仍应武装；端侧异步已移除");
}

/// prefer_local=true 时亦不武装端侧异步（该平面已移除；短输入仍无 CloudJob）。
#[test]
fn prefer_local_does_not_arm_on_device_job() {
    let (sched, store, rec) = mk_scheduler();
    let mut cfg = CoreConfig::default();
    cfg.neural_rerank.mode = NeuralMode::Opportunistic;
    cfg.fallback.prefer_local = true;
    cfg.fallback.local_model_path = Some("/tmp/auri-test-local-model".into());
    sched.set_config(cfg);
    sched.dispatch_force_state(crate::protocol::dispatch::ControlState::Normal);
    seed_composition(&store, "ni", "你", 2);
    let rx = rec._ai_rx.lock().unwrap().take().expect("ai_rx");
    let plan = sched.inference_plan();
    for _ in 0..2 {
        sched.arm_post_frame_enhancement(&plan, vec![("你".into(), 1.0)], "ni", &store.get());
        sched.issue_post_frame_enhancement();
        while let Ok(_job) = rx.try_recv() {
            panic!("短输入不得向增强通道投递任务");
        }
    }
    assert!(sched.pending_enhancement.lock().unwrap().is_none());
}
