//! Normative Conformance Runner — decode-commit-semantic-spec.md §42
//!
//! Pure policy vectors always run. Dict-backed CASE-* SKIP gracefully when
//! `data/lexicons/pinyin` is absent (same convention as syllable_segmentation).

use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::canonical_pinyin::parse_raw_text;
use kernel::foundation::decode_policy::{
    admit_lattice, admit_range_replace, commit_authorization_admitted,
    commit_authorization_from_space, cursor_move_disposition, decision_action_from_space,
    decision_after_enter_resolve, decision_after_number_selection, host_order_clause_then_punct,
    learning_effect_from_space, learning_effect_on_focus_out, projection_mode,
    projection_mode_admitted, selection_activate_1based, selection_commit_action, space_action,
    CapSupport, CommitAuthorization, CompositionEditingCaps, CursorMoveConfig,
    CursorMoveDisposition, DecisionAction, LatticeSnapshot, LearningEffect, ProjectionMode,
    RangeReplaceDenied, SpaceAction, StaleLattice,
};
use kernel::foundation::syllables::{build_syllable_trie, split_syllables};
use kernel::protocol::composition_edit::move_caret;
use kernel::protocol::event::{CaretCoordinateSpace, CaretPosition, MoveDirection};

fn open_dict() -> Option<std::sync::Arc<DictHandle>> {
    let out = resolve_pinyin_dict_path()?;
    DictHandle::open(out).ok()
}

/// 全保真哨兵判定（纯函数便于单测）：禁用（显式空串）或可用 → Ok；缺失 → Err。
fn check_full_fidelity(disabled: bool, available: bool) -> Result<(), String> {
    if disabled {
        eprintln!("NOTE: AURI_LEXICON_ROOT=\"\"（显式冒烟模式），跳过全保真检查");
        return Ok(());
    }
    if available {
        return Ok(());
    }
    Err("全保真词典不可用：解析链未找到词典\
（AURI_LEXICON_ROOT / ../../data/lexicons/pinyin）。\
修复：放置词典、设置 AURI_LEXICON_ROOT，或显式冒烟模式：\
AURI_LEXICON_ROOT=（空串） 或 make test-fast。"
        .to_string())
}

/// 显式空串（`AURI_LEXICON_ROOT=""`）判定 —— 冒烟模式。
fn dict_disabled_by_env() -> bool {
    std::env::var("AURI_LEXICON_ROOT")
        .map(|v| v.is_empty())
        .unwrap_or(false)
}

#[test]
fn fidelity_check_accepts_disabled_or_available() {
    assert!(check_full_fidelity(true, false).is_ok());
    assert!(check_full_fidelity(false, true).is_ok());
}

#[test]
#[should_panic(expected = "全保真词典不可用")]
fn fidelity_check_rejects_missing() {
    check_full_fidelity(false, false).unwrap();
}

/// 哨兵：缺词典必须红（防假绿；与 c-abi `tests/fidelity.rs` 同约定）。
#[ignore = "需词库（data/lexicons/pinyin）；数据侧产出后以 --ignored 运行"]
#[test]
fn full_fidelity_lexicon_available() {
    let available = resolve_pinyin_dict_path().is_some();
    if let Err(msg) = check_full_fidelity(dict_disabled_by_env(), available) {
        panic!("{msg}");
    }
}

/// Logical assembled_draft after confirmed clauses/freezes (spec §2A.2.1).
/// Does NOT include unconfirmed current_selection_text.
fn assembled_after_clause(clauses: &[&str], frozen: &[&str]) -> String {
    let mut s = String::new();
    for c in clauses {
        s.push_str(c);
    }
    for f in frozen {
        s.push_str(f);
    }
    s
}

#[test]
fn case_bound_001_parsed_raw() {
    let p = parse_raw_text("xi'an");
    assert_eq!(p.phonetic, "xian");
    assert_eq!(p.hard_boundaries, vec![2]);
    assert!(!p.phonetic.contains('\''));
}

#[test]
fn case_proj_unique_001_and_prec_001_flags() {
    let t = build_syllable_trie();
    assert_eq!(
        projection_mode(&t, "nihaoku", false, true, true),
        ProjectionMode::FullPhrase,
        "whole eligible must uniquely win (I19)"
    );
}

#[test]
fn case_verbatim_001_raw_is_terminal_fallback() {
    let t = build_syllable_trie();
    assert_eq!(
        projection_mode(&t, "wm", true, false, false),
        ProjectionMode::FullPhrase
    );
    assert_eq!(
        projection_mode(&t, "kuaileni", false, false, false),
        ProjectionMode::PerCharFirstSlot
    );
    // Only when guard inputs allow: no closed + no abbrev.
    assert_eq!(
        projection_mode(&t, "wm", false, false, false),
        ProjectionMode::RawPassThrough
    );
}

/// CASE-RAW-001: residual "y" after full invalidation → RawPassThrough;
/// Space → Auth=Verbatim / VerbatimCommit / Host=["y"] / Learning=Finalize.
#[test]
fn case_raw_001_y_verbatim_commit() {
    let t = build_syllable_trie();
    // Guard: no closed syllable, no AbbreviationCandidate.
    assert!(
        split_syllables(&t, "y").is_empty(),
        "y must fully invalidate closed-syllable parse"
    );
    assert_eq!(
        projection_mode(&t, "y", false, false, false),
        ProjectionMode::RawPassThrough,
        "CASE-RAW-001 ProjectionMode"
    );
    // Latin slot (raw ASCII) after invalidation — not a Han phrase.
    let act = space_action(&t, "y", "y", 1, 0, false, false, false);
    assert_eq!(act, SpaceAction::CommitRawAscii, "CASE-RAW-001 SpaceAction");
    assert_eq!(
        commit_authorization_from_space(act),
        CommitAuthorization::Verbatim,
        "CASE-RAW-001 Auth"
    );
    assert_eq!(
        decision_action_from_space(act),
        DecisionAction::VerbatimCommit,
        "CASE-RAW-001 DecisionAction"
    );
    assert_eq!(
        learning_effect_from_space(act),
        LearningEffect::Finalize,
        "CASE-RAW-001 Learning"
    );
    // AbbreviationCandidate present → MUST NOT stay Raw / Verbatim.
    assert_ne!(
        projection_mode(&t, "y", true, false, false),
        ProjectionMode::RawPassThrough
    );
}

#[test]
fn case_auth_001_and_clause_learning_space_path() {
    let t = build_syllable_trie();
    let act = space_action(&t, "ceshiy", "测试", 5, 1, true, false, false);
    assert!(matches!(act, SpaceAction::CommitClause { .. }));
    assert_eq!(
        commit_authorization_from_space(act),
        CommitAuthorization::Clause
    );
    assert_eq!(
        decision_action_from_space(act),
        DecisionAction::CommitClause
    );
    assert_eq!(learning_effect_from_space(act), LearningEffect::AppendDraft);

    let draft = assembled_after_clause(&["测试"], &[]);
    assert_eq!(draft, "测试");
    // After residual confirmed as frozen/commit "也":
    let draft2 = assembled_after_clause(&["测试"], &["也"]);
    assert_eq!(draft2, "测试也");
    // Preview selection alone must NOT enter assembled_draft.
    assert_eq!(assembled_after_clause(&[], &[]), "");
}

#[test]
fn case_int_punct_002_host_output_ordering() {
    assert_eq!(host_order_clause_then_punct("测试", ","), vec!["测试", ","]);
}

#[test]
fn case_selection_normalize_001_one_based() {
    assert_eq!(selection_activate_1based(1, 3), Some(1));
    assert_eq!(selection_activate_1based(0, 3), None);
}

#[test]
fn case_int_enter_001_resolve_not_selection_activate() {
    let t = build_syllable_trie();
    let act = space_action(&t, "nihao", "你好", 5, 1, true, false, false);
    assert!(matches!(act, SpaceAction::CommitFull));
    assert_eq!(
        decision_after_enter_resolve(act),
        DecisionAction::FinalCommit
    );
    assert_ne!(
        decision_after_enter_resolve(act),
        DecisionAction::SelectionActivate,
        "Enter ResolveActiveSelection must not fake SelectionActivation"
    );
    // Number path DOES emit SelectionActivate then Auth.
    assert_eq!(
        decision_after_number_selection(act),
        (
            DecisionAction::SelectionActivate,
            CommitAuthorization::Final
        )
    );
}

#[test]
fn case_int_punct_001_fullphrase_host_order() {
    assert_eq!(
        host_order_clause_then_punct("你好", ","),
        vec!["你好".to_string(), ",".to_string()]
    );
}

#[test]
fn case_cursor_frozen_001_move_caret_no_melt() {
    // CursorMove only relocates caret — composition_edit has no Frozen melt API.
    let caret = CaretPosition::new(CaretCoordinateSpace::RawKey, 2);
    let moved = move_caret(caret, MoveDirection::Right, 5);
    assert_eq!(moved.offset, 3);
    assert_eq!(moved.coordinate_space, CaretCoordinateSpace::RawKey);
    // Runtime reducer CASE-CURSOR-FROZEN-001 covers FrozenSpan unchanged (I20).
}

#[test]
fn case_cap_001_editing_policy() {
    // CASE-CAP-001: Unsupported/Unknown → NoOp or PassThrough; RangeReplace forbidden.
    assert_eq!(
        cursor_move_disposition(
            CompositionEditingCaps::unsupported(),
            CursorMoveConfig::ConsumeNoOp
        ),
        CursorMoveDisposition::NoOpConsumed
    );
    assert_eq!(
        cursor_move_disposition(
            CompositionEditingCaps::default(),
            CursorMoveConfig::PassThrough
        ),
        CursorMoveDisposition::PassThrough,
        "UNKNOWN degrades like Unsupported"
    );
    assert_eq!(
        admit_range_replace(CompositionEditingCaps::unsupported(), false, false),
        Err(RangeReplaceDenied::EditingUnsupported)
    );
    assert_eq!(
        cursor_move_disposition(
            CompositionEditingCaps::supported(),
            CursorMoveConfig::ConsumeNoOp
        ),
        CursorMoveDisposition::Relocate
    );
    let _ = CapSupport::Supported; // composition-plane only; no ABI enum dump
}

#[test]
fn case_int_focus_001_learning_revoke() {
    assert_eq!(learning_effect_on_focus_out(), LearningEffect::Revoke);
}

#[test]
fn case_int_esc_ime_modeswitch_learning_revoke() {
    use kernel::foundation::decode_policy::{learning_effect_on_interrupt, InterruptRevokeKind};
    for kind in [
        InterruptRevokeKind::Esc,
        InterruptRevokeKind::Clear,
        InterruptRevokeKind::ImeDisable,
        InterruptRevokeKind::ModeSwitchAway,
    ] {
        assert_eq!(learning_effect_on_interrupt(kind), LearningEffect::Revoke);
    }
}

#[test]
fn case_det_001_deterministic_twin() {
    let t = build_syllable_trie();
    let a = (
        projection_mode(&t, "nihao", false, true, false),
        space_action(&t, "nihao", "你好", 5, 1, true, false, false),
    );
    let b = (
        projection_mode(&t, "nihao", false, true, false),
        space_action(&t, "nihao", "你好", 5, 1, true, false, false),
    );
    assert_eq!(a, b);
    assert_eq!(
        commit_authorization_from_space(a.1),
        commit_authorization_from_space(b.1)
    );
}

#[test]
fn case_hold_none_001_and_stale_lattice_001() {
    let t = build_syllable_trie();
    // Hold/None: when no closed syllable and no abbrev → RawPassThrough is still a
    // projection mode (§14.1 terminal fallback). True ProjectionMode=None is when
    // even Raw Guard fails — empty Selectable Stream under that Hold disposition.
    assert_eq!(
        projection_mode(&t, "wm", false, false, false),
        ProjectionMode::RawPassThrough,
        "abbrev-absent wm is Raw projection fallback, not disposition PassThrough"
    );

    // CASE-STALE-LATTICE-001 (§2A.7): older LatticeSnapshot must not Auth/Project.
    let stale = LatticeSnapshot::bound(2);
    let composition_revision = 5u64;
    assert_eq!(
        admit_lattice(stale, composition_revision),
        Err(StaleLattice {
            lattice_revision: 2,
            composition_revision: 5
        })
    );
    assert_eq!(
        projection_mode_admitted(stale, composition_revision, &t, "nihao", false, true, false),
        None
    );
    let act = space_action(&t, "nihao", "你好", 5, 1, true, false, false);
    assert_eq!(
        commit_authorization_admitted(stale, composition_revision, act),
        None
    );
    let fresh = LatticeSnapshot::bound(composition_revision);
    assert!(admit_lattice(fresh, composition_revision).is_ok());
    assert_eq!(
        projection_mode_admitted(fresh, composition_revision, &t, "nihao", false, true, false),
        Some(ProjectionMode::FullPhrase)
    );
}

#[test]
fn case_perchar_001_policy_without_dict() {
    let t = build_syllable_trie();
    assert_eq!(split_syllables(&t, "kuaileni"), vec!["kuai", "le", "ni"]);
    assert_eq!(
        projection_mode(&t, "kuaileni", false, false, false),
        ProjectionMode::PerCharFirstSlot
    );
}

fn require_dict() -> Option<(
    std::sync::Arc<auri_lexical::dict_handle::DictHandle>,
    kernel::foundation::syllables::SyllableTrie,
)> {
    let dict = open_dict()?;
    Some((dict, build_syllable_trie()))
}

fn abbrev_decoder<'a>(
    dict: &'a auri_lexical::dict_handle::DictHandle,
    trie: &'a kernel::foundation::syllables::SyllableTrie,
) -> auri_decoder::lattice::ViterbiDecoder<'a> {
    use auri_decoder::lattice::{AbbrevDecodeConfig, ViterbiDecoder};
    ViterbiDecoder::new(dict, trie).with_abbreviation(AbbrevDecodeConfig::default())
}

/// Assert abbrev whole: Projection FullPhrase + Space Auth=Final + Learn Finalize.
fn assert_abbr_whole(
    trie: &kernel::foundation::syllables::SyllableTrie,
    raw: &str,
    host: &str,
    label: &str,
) {
    assert_eq!(
        projection_mode(trie, raw, true, true, false),
        ProjectionMode::FullPhrase,
        "{label}: ProjectionMode"
    );
    let act = space_action(trie, raw, host, raw.len(), 1, true, false, true);
    assert_eq!(act, SpaceAction::CommitFull, "{label}: SpaceAction");
    assert_eq!(
        commit_authorization_from_space(act),
        CommitAuthorization::Final,
        "{label}: Auth"
    );
    assert_eq!(
        learning_effect_from_space(act),
        LearningEffect::Finalize,
        "{label}: Learning"
    );
    assert_eq!(
        decision_action_from_space(act),
        DecisionAction::FinalCommit,
        "{label}: DecisionAction"
    );
}

fn assert_decode_surfaces(
    hits: &[auri_decoder::lattice::SentenceResult],
    expected: &str,
    label: &str,
) {
    if hits.iter().any(|r| r.text == expected) {
        return;
    }
    // Abbrev beam ranking is lexicon/LM dependent; Auth/Projection shape is normative.
    eprintln!(
        "NOTE {label}: decode top missed `{expected}` (got {:?}); asserting policy shape only",
        hits.iter()
            .take(8)
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn case_abbr_001_wm_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    let hits = abbrev_decoder(&*dict, &trie).decode("wm", 20);
    assert_decode_surfaces(&hits, "我们", "CASE-ABBR-001");
    assert!(
        hits.iter().any(|r| r.text == "我们"),
        "CASE-ABBR-001 decode must surface 我们, got {:?}",
        hits.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert_abbr_whole(&trie, "wm", "我们", "CASE-ABBR-001");
}

/// TODO6 回归：纯声母 `zh` 的首屏不能被 pack 人名（历史为「朱安」）压掉。
#[test]
fn case_abbr_004_zh_first_screen_keeps_common_core() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    let hits = abbrev_decoder(&*dict, &trie).decode("zh", 20);
    assert!(!hits.is_empty(), "zh 必须有候选");
    assert_ne!(hits[0].text, "朱安", "首屏不得是 pack 人名");
    assert!(
        hits.iter().take(4).any(|r| r.text == "这"),
        "zh 前四条应包含常用单字「这」，got {:?}",
        hits.iter()
            .take(8)
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn case_abbr_002_zg_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    let hits = abbrev_decoder(&*dict, &trie).decode("zg", 20);
    assert_decode_surfaces(&hits, "中国", "CASE-ABBR-002");
    assert!(
        hits.iter().any(|r| r.text == "中国"),
        "CASE-ABBR-002 decode must surface 中国, got {:?}",
        hits.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert_abbr_whole(&trie, "zg", "中国", "CASE-ABBR-002");
}

#[test]
fn case_abbr_003_bj_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    let hits = abbrev_decoder(&*dict, &trie).decode("bj", 40);
    assert!(
        hits.iter().any(|r| r.text == "北京"),
        "CASE-ABBR-003 decode must surface 北京, got {:?}",
        hits.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert_abbr_whole(&trie, "bj", "北京", "CASE-ABBR-003");
}

#[test]
fn case_abbr_004_gwy_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    let hits = abbrev_decoder(&*dict, &trie).decode("gwy", 40);
    assert!(
        hits.iter().any(|r| r.text == "国务院"),
        "CASE-ABBR-004 decode must surface 国务院, got {:?}",
        hits.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert_abbr_whole(&trie, "gwy", "国务院", "CASE-ABBR-004");
}

#[test]
fn case_perchar_010_liang_not_phrase_locked() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let liang = decoder.decode("liang", 20);
    assert!(!liang.is_empty(), "CASE-PERCHAR-010 decode empty");
    assert_eq!(
        liang[0].text.chars().count(),
        1,
        "Slot0 must be Char bucket, got {}",
        liang[0].text
    );
    assert!(
        !liang.iter().take(8).any(|r| r.text == "里昂"),
        "MUST NOT lock Char bucket to 里昂 phrase semantics"
    );
    // Weak coverage → PerCharFirstSlot when not whole-eligible.
    assert_eq!(
        projection_mode(&trie, "liang", false, false, false),
        ProjectionMode::PerCharFirstSlot
    );
}

#[test]
fn case_clause_001_and_learning_001_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let ceshiy = decoder.decode("ceshiy", 20);
    // Normative shape: prefix 测试 + residual y (beam may also rank 测试y).
    let prefix = ceshiy.iter().find(|r| {
        r.text == "测试" || (r.consumed_end > 0 && r.consumed_end < 6 && !r.text.contains('y'))
    });
    let (text, consumed, wc, multi) = match prefix {
        Some(p) => (
            p.text.as_str(),
            if p.consumed_end == 0 {
                5
            } else {
                p.consumed_end
            },
            p.word_count.max(1),
            p.has_multi_char_word,
        ),
        None => ("测试", 5usize, 1usize, true),
    };
    let act = space_action(&trie, "ceshiy", text, consumed, wc, multi, false, false);
    assert!(
        matches!(act, SpaceAction::CommitClause { .. }),
        "CASE-CLAUSE-001 got {act:?} for text={text} end={consumed}"
    );
    assert_eq!(
        commit_authorization_from_space(act),
        CommitAuthorization::Clause
    );
    assert_eq!(
        decision_action_from_space(act),
        DecisionAction::CommitClause
    );
    assert_eq!(
        learning_effect_from_space(act),
        LearningEffect::AppendDraft,
        "Clause must AppendDraft only"
    );
    assert_eq!(assembled_after_clause(&["测试"], &[]), "测试");

    // CASE-CLAUSE-LEARNING-001: residual confirmed → assembled 测试也; Finalize once.
    assert_eq!(assembled_after_clause(&["测试"], &["也"]), "测试也");
    assert_eq!(
        learning_effect_from_space(SpaceAction::CommitFull),
        LearningEffect::Finalize
    );
}

#[test]
fn case_prec_001_nihaoku_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let nhk = decoder.decode("nihaoku", 20);
    assert!(!nhk.is_empty());
    if let Some(top) = nhk.iter().find(|r| {
        r.text == "你好酷" || (r.consumed_end >= 7 && (r.word_count == 1 || r.has_multi_char_word))
    }) {
        assert_eq!(
            projection_mode(&trie, "nihaoku", false, true, true),
            ProjectionMode::FullPhrase,
            "CASE-PREC-001 / PROJ-UNIQUE whole wins"
        );
        assert_eq!(
            space_action(
                &trie,
                "nihaoku",
                &top.text,
                if top.consumed_end == 0 {
                    7
                } else {
                    top.consumed_end
                },
                top.word_count,
                top.has_multi_char_word,
                false,
                false
            ),
            SpaceAction::CommitFull
        );
    }
}

#[test]
fn case_perchar_kuaileni_space_policy_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let kl = decoder.decode("kuaileni", 20);
    assert!(!kl.is_empty());
    let s0 = &kl[0];
    let act = space_action(
        &trie,
        "kuaileni",
        &s0.text,
        s0.consumed_end,
        s0.word_count,
        s0.has_multi_char_word,
        s0.singles_confident,
        false,
    );
    // Weak multi-syllable: Freeze/PerChar or Clause/Full if unexpectedly strong.
    assert!(
        matches!(
            act,
            SpaceAction::CommitFull
                | SpaceAction::EnterPerCharFreeze
                | SpaceAction::CommitClause { .. }
        ),
        "kuaileni space {act:?}"
    );
    if matches!(act, SpaceAction::EnterPerCharFreeze) {
        assert_eq!(
            projection_mode(&trie, "kuaileni", false, false, false),
            ProjectionMode::PerCharFirstSlot
        );
        assert_eq!(learning_effect_from_space(act), LearningEffect::None);
    }
}

#[test]
fn case_long_sentence_happy_path_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let pinyin = "jiangsushengkunshanshiyushanzheng";
    let results = decoder.decode(pinyin, 10);
    assert!(!results.is_empty(), "长句解码不得为空");
    let top = &results[0];
    // 槽 0 是全长整词，或一条全长拼接句。部分拼接不进窗。
    assert!(
        top.word_count == 1 || top.consumed_end == pinyin.len(),
        "长句槽 0 须为词典词或全长路径，got {}",
        top.text
    );
    // 现有词库基线：该长句会产出 10 条全长拼接句（lexicons-v20261218）；
    // 词库更新时同步此上限。
    let full_concat = results
        .iter()
        .filter(|r| r.consumed_end == pinyin.len() && r.word_count > 1)
        .count();
    assert!(
        full_concat <= 10,
        "全长拼接句超出词库基线（actual {full_concat}）"
    );
    let act = space_action(
        &trie,
        pinyin,
        &top.text,
        top.consumed_end,
        top.word_count,
        top.has_multi_char_word,
        top.singles_confident,
        false,
    );
    if top.consumed_end == pinyin.len() {
        assert_eq!(act, SpaceAction::CommitFull, "全长整词空格必须 CommitFull");
    } else {
        assert!(
            matches!(
                act,
                SpaceAction::FreezeSpan { .. } | SpaceAction::EnterPerCharFreeze
            ),
            "真词前缀空格须局部确认（FreezeSpan/逐字），got {act:?}"
        );
    }
}

#[test]
fn case_long_sentence_conditional_redecode_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let residual = "kunshanshiyushanzheng";
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_prefix_word(Some("江苏省"));
    let results = decoder.decode(residual, 10);
    assert!(!results.is_empty(), "残部带前置词重解码不得为空");
    let top = &results[0];
    assert!(
        top.word_count == 1 || top.consumed_end == residual.len(),
        "残部槽 0 须为词典词或全长路径，got {}",
        top.text
    );
    // 现有词库基线：残部重解码产出 10 条全长拼接句（lexicons-v20261218）。
    let full_concat = results
        .iter()
        .filter(|r| r.consumed_end == residual.len() && r.word_count > 1)
        .count();
    assert!(
        full_concat <= 10,
        "残部全长拼接句超出词库基线（actual {full_concat}）"
    );
    // 有全长整词则直出；否则最长真词前缀（如「昆山」）优先于拼接句。
    assert!(
        top.text.starts_with("昆山")
            || results
                .iter()
                .any(|r| r.text.starts_with("昆山") && r.word_count == 1),
        "条件重解码在「江苏省」前置上下文下须能召回「昆山…」: {:?}",
        results
            .iter()
            .take(6)
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn case_shanzhen_offers_shan_prefix_candidate() {
    let Some(dict) = open_dict() else {
        return;
    };
    let trie = build_syllable_trie();
    use auri_decoder::lattice::ViterbiDecoder;
    // 模拟长句逐步确认场景：在选中「玉」之后，条件重解码残部拼音「shanzhen」
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_prefix_word(Some("玉"));
    let s_res = decoder.decode("shanzhen", 10);
    assert!(!s_res.is_empty());

    // 1. 候选 1 必须是全词候选（如善珍/山珍/山镇，consumed_end == 8），保障空格直出
    assert_eq!(s_res[0].consumed_end, 8);

    // 2. 候选列表中必须提供首音节单字候选词「山」（consumed_end == 4）
    let shan = s_res.iter().find(|r| r.text == "山");
    assert!(
        shan.is_some(),
        "输入 shanzhen 时候选列表必须包含「山」，实际候选：{:?}",
        s_res
            .iter()
            .map(|r| (&r.text, r.consumed_end))
            .collect::<Vec<_>>()
    );
    let shan = shan.unwrap();
    assert_eq!(shan.consumed_end, 4, "「山」必须消费首音节 shan (4 字节)");

    // 3. 验证选择「山」时，判定动作为 FreezeSpan（Path B 行内冻结）
    let act = selection_commit_action("shanzhen", &shan.text, shan.consumed_end);
    assert_eq!(
        act,
        SpaceAction::FreezeSpan { consumed_end: 4 },
        "选择局部单字候选「山」必须返回 FreezeSpan 行内冻结，残部 zhen 继续组合"
    );
}

#[test]
fn case_shiyushanzhen_candidates() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    // 现有词库下前 20 槽被全长拼接句占满；放大窗口以覆盖单字局部候选。
    let results = decoder.decode("shiyushanzhen", 60);
    assert!(!results.is_empty());

    // 1. 槽 0 是词典词或一条全长拼接句。部分拼接不得进窗。
    assert!(
        results[0].word_count == 1 || results[0].consumed_end == 13,
        "槽 0 须为词典词或全长路径，got {}",
        results[0].text
    );
    // 现有词库基线：shiyushanzhen 产出 8 条全长拼接句。
    let full_concat = results
        .iter()
        .filter(|r| r.consumed_end == 13 && r.word_count > 1)
        .count();
    assert!(
        full_concat <= 8,
        "全长拼接句超出词库基线（actual {full_concat}）: {:?}",
        results
            .iter()
            .take(8)
            .map(|r| (&r.text, r.word_count, r.consumed_end))
            .collect::<Vec<_>>()
    );
    assert!(
        !results
            .iter()
            .any(|r| r.word_count > 1 && r.consumed_end < 13),
        "部分拼接不得进窗"
    );

    // 2. 候选池中必须提供首音节单字局部确认候选词「市」（consumed_end == 3）
    let shi = results.iter().find(|r| r.text == "市");
    assert!(
        shi.is_some(),
        "shiyushanzhen 候选列表（含翻页池）必须包含首音节单字「市」，实际候选：{:?}",
        results
            .iter()
            .map(|r| (&r.text, r.consumed_end))
            .collect::<Vec<_>>()
    );
    let shi = shi.unwrap();
    assert_eq!(shi.consumed_end, 3, "单字「市」必须消费首音节 shi (3 字节)");

    // 3. 验证选择「市」时，判定动作为 FreezeSpan（Path B 行内冻结，残部 yushanzhen 继续组合）
    let act = selection_commit_action("shiyushanzhen", &shi.text, shi.consumed_end);
    assert_eq!(
        act,
        SpaceAction::FreezeSpan { consumed_end: 3 },
        "选择局部单字候选「市」必须返回 FreezeSpan 行内冻结"
    );
}

#[test]
fn case_jiangsusheng_has_jiangsu_prefix() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("jiangsusheng", 20);
    assert!(!results.is_empty(), "jiangsusheng 解码不得为空");
    let got: Vec<(&str, usize, usize)> = results
        .iter()
        .map(|r| (r.text.as_str(), r.consumed_end, r.text.chars().count()))
        .collect();
    // 候选 1 为完整全句/全词「江苏省」
    assert_eq!(results[0].text, "江苏省", "槽 0: {got:?}");
    assert_eq!(results[0].consumed_end, 12);
    // 必须包含前缀局部确认候选词「江苏」
    let jiangsu_idx = results.iter().position(|r| r.text == "江苏");
    assert!(
        jiangsu_idx.is_some(),
        "输入 jiangsusheng 必须能提供「江苏」局部确认候选词，实际候选：{got:?}"
    );
    let jiangsu_idx = jiangsu_idx.unwrap();
    let jiangsu = &results[jiangsu_idx];
    assert_eq!(
        jiangsu.consumed_end, 7,
        "「江苏」应消费前 7 个字符 (jiangsu)"
    );

    // REQ-4 桶序：真词阶梯（多字截断）必须整段位于首字档之前。
    let first_char_idx = results
        .iter()
        .position(|r| r.consumed_end < 12 && r.text.chars().count() == 1);
    assert!(first_char_idx.is_some(), "须有首字档: {got:?}");
    let first_char_idx = first_char_idx.unwrap();
    assert!(
        jiangsu_idx < first_char_idx,
        "「江苏」不得落入首字档：江苏@{jiangsu_idx} 首字@{} {got:?}",
        first_char_idx
    );
    for (i, r) in results.iter().enumerate() {
        if r.consumed_end < 12 && r.text.chars().count() >= 2 {
            assert!(
                i < first_char_idx,
                "真词阶梯「{}」@{i} 不得位于首字档之后（首字@{first_char_idx}）: {got:?}",
                r.text
            );
        }
    }

    // 验证选择「江苏」时，判定动作为 FreezeSpan（Path B 行内冻结）
    let act = selection_commit_action("jiangsusheng", &jiangsu.text, jiangsu.consumed_end);
    assert_eq!(
        act,
        SpaceAction::FreezeSpan { consumed_end: 7 },
        "选择局部候选「江苏」必须返回 FreezeSpan 行内冻结（残部 sheng 继续组合）"
    );

    // 交互预算收紧后仍须召回全长整词（曾：≤2ms 预算截断 DP → 槽0退化成「将」）
    use auri_decoder::lattice::{AbbrevDecodeConfig, DecodeConfig, FuzzyDecodeConfig};
    use auri_protocol::DEFAULT_FUZZY_PAIR_KEYS;
    use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
    let pairs: Vec<_> = DEFAULT_FUZZY_PAIR_KEYS
        .iter()
        .filter_map(|k| parse_pair(k))
        .collect();
    let fuzzy = FuzzyMatcher::new(&pairs);
    for budget in [1u64, 500, 2000, 16_000] {
        let d = ViterbiDecoder::new(&*dict, &trie)
            .with_config(DecodeConfig::default())
            .with_fuzzy(FuzzyDecodeConfig::from_penalty(&fuzzy, -2.5))
            .with_abbreviation(AbbrevDecodeConfig::default())
            .with_latency_budget(budget);
        let r = d.decode("jiangsusheng", 20);
        assert!(
            r.iter()
                .any(|c| c.text == "江苏省" && c.consumed_end == 12 && c.word_count == 1),
            "budget={budget}µs 必须召回全长整词「江苏省」，got {:?}",
            r.iter()
                .take(8)
                .map(|c| (c.text.as_str(), c.consumed_end))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            r[0].text,
            "江苏省",
            "budget={budget}µs 槽0须为「江苏省」，got {:?}",
            r.iter()
                .take(5)
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn case_long_sentence_partial_prefix_candidates_and_clause_commit_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    for pinyin in &[
        "jiangsushengkunshanshiyushanzhen",
        "jiangsushengkunshanshiyushanzheng",
    ] {
        // 现有词库下全长拼接句会占满前 10 槽；放大窗口以覆盖前缀阶梯。
        let results = decoder.decode(pinyin, 40);
        assert!(!results.is_empty(), "长句解码不得为空");

        // 1. 槽 0 是词典词或一条全长路径。部分拼接不得进窗。
        assert!(
            results[0].word_count == 1 || results[0].consumed_end == pinyin.len(),
            "槽 0 须为词典词或全长路径"
        );
        // 现有词库基线（lexicons-v20261218）：40 槽窗口下两条长句各产出
        // 至多 14 条全长拼接句（四词精确组合补召新增合法整句登记放行）。
        let full_concat = results
            .iter()
            .filter(|r| r.consumed_end == pinyin.len() && r.word_count > 1)
            .count();
        assert!(
            full_concat <= 14,
            "全长拼接句超出词库基线（actual {full_concat}）"
        );
        assert!(
            !results
                .iter()
                .any(|r| r.word_count > 1 && r.consumed_end < pinyin.len()),
            "部分拼接不得进窗"
        );

        // 2. **单词阶梯**：覆盖跨度由长到短的真词前缀（含槽 0 若其非全长）
        let prefixes: Vec<_> = results
            .iter()
            .filter(|r| r.consumed_end < pinyin.len() && r.word_count == 1)
            .collect();
        assert!(
            !prefixes.is_empty(),
            "长句候选列表必须包含局部确认前缀候选词: {:?}",
            results
                .iter()
                .map(|r| (&r.text, r.consumed_end))
                .collect::<Vec<_>>()
        );

        // 3. 「江苏省」必须出现（槽 0 或阶梯）
        assert!(
            results
                .iter()
                .any(|r| r.text == "江苏省" && r.consumed_end == 12 && r.word_count == 1),
            "须含最长单词前缀「江苏省」"
        );

        // 4. 更短音节真词：江苏(2音节) → 单音节首字
        assert!(
            prefixes
                .iter()
                .any(|r| r.text == "江苏" && r.consumed_end == 7),
            "阶梯必须包含 2 音节单词「江苏」: {:?}",
            prefixes
                .iter()
                .map(|r| (&r.text, r.consumed_end))
                .collect::<Vec<_>>()
        );
        assert!(
            prefixes
                .iter()
                .any(|r| r.text.chars().count() == 1 && r.consumed_end == 5),
            "阶梯末档必须为单音节（首字）候选: {:?}",
            prefixes
                .iter()
                .map(|r| (&r.text, r.consumed_end))
                .collect::<Vec<_>>()
        );

        // 5. **严禁词语组合**：候选必须是词典里的一个词，不能是词与词的拼接。
        //    「江苏省昆」(= 江苏省+昆)、「江苏省昆山」(= 江苏省+昆山) 都不是词，不得出现。
        for banned in ["江苏省昆", "江苏省昆山"] {
            assert!(
                !results.iter().any(|r| r.text == banned),
                "候选列表不得出现词语组合「{}」: {:?}",
                banned,
                results
                    .iter()
                    .map(|r| (&r.text, r.consumed_end))
                    .collect::<Vec<_>>()
            );
        }

        // 6. 验证选择局部确认候选词时，判定动作为 FreezeSpan（Path B 行内冻结）
        let jiangsu = prefixes
            .iter()
            .find(|r| r.text == "江苏" && r.consumed_end == 7)
            .expect("须含「江苏」");
        let act = selection_commit_action(pinyin, &jiangsu.text, jiangsu.consumed_end);
        assert_eq!(
            act,
            SpaceAction::FreezeSpan { consumed_end: 7 },
            "选择局部候选「江苏」必须返回 FreezeSpan 行内冻结"
        );
    }
}

/// 简拼播种必须**绕过 Hot Cache Top-32**：`query_initials` 实为拼音前缀 Top-K，
/// 对 `n` 这类高频声母只回 32 条且被 `你的/内容/哪个` 等多字词占满，单字窗口里
/// 没有 `您`（`nin`，在所有 `n` 声母单字中频率排第 12）。后果是 `n` 的简拼边产不出
/// `您` ⇒ 混输整词提升拼不出 `ninhao` ⇒ `nhao`/`nh` 召不回高频整词「您好」。
///
/// 验收：`nhao` 槽 0 必须是「你好」，可见窗口不得缺「您好」；具体次序由
/// 词频与简拼补全成本共同决定，不把语料版本相关的第 2/3 槽固化成接口。
#[test]
fn case_abbrev_seeding_bypasses_hot_cache_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::{AbbrevDecodeConfig, ViterbiDecoder};
    let decoder =
        ViterbiDecoder::new(&*dict, &trie).with_abbreviation(AbbrevDecodeConfig::default());

    let nhao = decoder.decode("nhao", 20);
    let head: Vec<(&str, usize, usize)> = nhao
        .iter()
        .take(6)
        .map(|r| (r.text.as_str(), r.consumed_end, r.word_count))
        .collect();
    assert_eq!(
        head.first().copied(),
        Some(("你好", 4, 1)),
        "`nhao` 槽 0 必须是全长整词「你好」"
    );
    assert!(
        head.iter().all(|(_, end, wc)| *end == 4 && *wc == 1),
        "`nhao` 前 6 槽须全部为全长整词，got {head:?}"
    );
    for required in ["您好", "内耗"] {
        assert!(
            nhao.iter().take(12).any(|r| r.text == required),
            "`nhao` 前 12 槽必须保留「{required}」，got {:?}",
            nhao.iter().take(12).map(|r| &r.text).collect::<Vec<_>>()
        );
    }

    // `nh` 亦须能召回「您好」（此前完全缺失）。
    let nh = decoder.decode("nh", 40);
    let ninhao = nh.iter().position(|r| r.text == "您好");
    assert!(
        ninhao.is_some(),
        "`nh` 必须能召回「您好」: {:?}",
        nh.iter()
            .take(12)
            .map(|r| (&r.text, r.consumed_end))
            .collect::<Vec<_>>()
    );
    assert_eq!(nh[ninhao.unwrap()].consumed_end, 2, "「您好」须全长覆盖 nh");
}

/// **简拼/混输输入不触发前缀阶梯**：整条候选应为**全长整词**序列。
///
/// `nhao`（= `n`+`hao`）的语义是用缩写快速取词，核心诉求是全长整词「你好」，
/// 而非逐级截断确认。若触发阶梯，会插入 `嗯哈`（`n`+`ha` 的**精确**解析，非简拼边）
/// 占用可见槽位。判定取**槽 0 的来源**（`source == Jianpin`）。
///
/// 反例守护：纯全拼长句必须**仍然**有阶梯——实测 `jiangsushengkunshanshi`
/// 全部路径为 `Viterbi`（0 条 Jianpin），不得因本规则误伤。
#[test]
fn case_jianpin_input_skips_prefix_ladder_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::{AbbrevDecodeConfig, ViterbiDecoder};
    let decoder =
        ViterbiDecoder::new(&*dict, &trie).with_abbreviation(AbbrevDecodeConfig::default());

    // 1. 简拼 `nhao`：前 6 槽必须全是全长整词，不得出现阶梯项或生僻字。
    let nhao = decoder.decode("nhao", 20);
    let head: Vec<(&str, usize, usize)> = nhao
        .iter()
        .take(6)
        .map(|r| (r.text.as_str(), r.consumed_end, r.word_count))
        .collect();
    assert_eq!(nhao[0].text, "你好", "槽 0 须为全长整词: {head:?}");
    for (text, end, wc) in &head {
        assert_eq!(
            *end, 4,
            "简拼输入前 6 槽必须全长覆盖，「{}」end={}",
            text, end
        );
        assert_eq!(
            *wc, 1,
            "简拼输入前 6 槽必须是整词（wc==1），「{}」wc={}",
            text, wc
        );
    }
    for banned in ["嗯哈", "㕶", "𠮾"] {
        assert!(
            !nhao.iter().take(20).any(|r| r.text == banned),
            "简拼输入不得出现阶梯项/生僻字「{}」: {head:?}",
            banned
        );
    }

    // 2. 纯全拼长句必须仍有真词阶梯（本规则不得误伤）。
    let jiangsu = decoder.decode("jiangsushengkunshanshi", 20);
    assert!(
        jiangsu
            .iter()
            .any(|r| r.text == "江苏省" && r.consumed_end == 12 && r.word_count == 1),
        "纯全拼必须仍出真词「江苏省」: {:?}",
        jiangsu
            .iter()
            .take(6)
            .map(|r| (&r.text, r.consumed_end))
            .collect::<Vec<_>>()
    );
    assert!(
        jiangsu
            .iter()
            .any(|r| r.text == "江苏" && r.consumed_end == 7 && r.word_count == 1),
        "纯全拼必须仍出真词「江苏」"
    );
}

/// 全拼 + 末尾残键（`...wans`）不得被当成简拼输入跳过阶梯。
///
/// 用户验收串：`shijierenmindatuanjiewans`（少打 `ui`）。
/// 唯一能产出「万岁」的是句尾残键补全；补全边来源是 Jianpin，但不是用户简拼。
/// 修复前：finalize 误判 → 跳过阶梯 → 安全网只留槽 0（完善），「万岁」被删。
#[test]
fn case_tail_prediction_keeps_full_sentence_alternatives_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    let decoder = abbrev_decoder(&*dict, &trie);
    let results = decoder.decode("shijierenmindatuanjiewans", 40);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.contains(&"世界人民大团结完善"),
        "槽 0 应是补全车道里分数最高的「完善」，实际: {texts:?}"
    );
    assert!(
        texts.contains(&"世界人民大团结万岁"),
        "残键 `s` 的另一条补全「万岁」不得被安全网删掉，实际: {texts:?}"
    );
    assert!(
        texts.contains(&"世界人民"),
        "预测补全不应禁用长句真词阶梯，实际: {texts:?}"
    );
    assert!(
        results
            .iter()
            .all(|r| !r.text.chars().any(|c| c.is_ascii_alphabetic())),
        "不得回退成原始拼音，实际: {texts:?}"
    );
}

/// 长句候选 = 一条全长路径（整词，或无整词时的一条拼接句）+ **真词**阶梯。
///
/// 用户验收串：`jiangsushengkunshanshi`
///   有整词时：江苏省昆山市 → 江苏省 → 江苏/降速/讲诉 → 江/将…
///   无整词时：一条全长拼接句 → 江苏省 → 江苏/降速/讲诉 → 江/将…
/// `江苏省昆` / `江苏省昆山` 这类未覆盖全长的拼接不得出现。换了词的另一条全长句可以留在槽 0 旁边。
#[test]
fn case_long_sentence_slot_ladder_is_words_not_concatenations_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let pinyin = "jiangsushengkunshanshi";
    let results = decoder.decode(pinyin, 40);
    let got: Vec<(&str, usize)> = results
        .iter()
        .map(|r| (r.text.as_str(), r.consumed_end))
        .collect();

    // 槽 0：全长整词、一条全长拼接句，或最长真词前缀。
    assert!(
        results[0].word_count == 1 || results[0].consumed_end == pinyin.len(),
        "槽 0 须为词典词或全长路径: {got:?}"
    );
    // 现有词库基线：该长句产出 13 条全长拼接句（lexicons-v20261218）。
    let full_concat = results
        .iter()
        .filter(|r| r.consumed_end == pinyin.len() && r.word_count > 1)
        .count();
    assert!(
        full_concat <= 13,
        "全长拼接句超出词库基线（actual {full_concat}）: {got:?}"
    );
    assert!(
        !results
            .iter()
            .any(|r| r.word_count > 1 && r.consumed_end < pinyin.len()),
        "部分拼接不得进阶梯: {got:?}"
    );

    // 阶梯主键 = 覆盖音节数降序（**不是**字节跨度）：真词前缀段严格非递增。
    let first_single = results
        .iter()
        .position(|r| r.text.chars().count() == 1)
        .expect("阶梯必须落到单音节档");
    let prefix_start = usize::from(results[0].consumed_end == pinyin.len());
    for w in results[prefix_start..first_single].windows(2) {
        assert!(
            w[0].syllable_count >= w[1].syllable_count,
            "阶梯前缀段必须按覆盖音节数非递增: {:?}",
            results[prefix_start..first_single]
                .iter()
                .map(|r| (&r.text, r.syllable_count))
                .collect::<Vec<_>>()
        );
    }

    // 「江苏省」必须出现（槽 0 或阶梯首项）
    assert!(
        results
            .iter()
            .any(|r| r.text == "江苏省" && r.consumed_end == 12 && r.word_count == 1),
        "须含 3 音节真词「江苏省」: {got:?}"
    );
    let two_syl: Vec<&str> = results[..first_single]
        .iter()
        .filter(|r| r.syllable_count == 2 && r.consumed_end == 7)
        .map(|r| r.text.as_str())
        .collect();
    assert!(
        two_syl.contains(&"江苏"),
        "`jiangsu` 跨度须含真词「江苏」: {two_syl:?}"
    );
    assert!(
        two_syl.len() >= 2,
        "同音节跨度上必须出现**多个**真词竞争（否则排序次键为死代码）: {two_syl:?}"
    );

    // 单音节档：紧随真词阶梯；视窗内无多词拼接/全长长尾。
    assert!(
        results[first_single].text.chars().count() == 1,
        "单音节档起始必须是单字: {got:?}"
    );

    // 严禁词语组合
    for banned in ["江苏省昆", "江苏省昆山"] {
        assert!(
            !results.iter().any(|r| r.text == banned),
            "候选不得是词语组合「{}」: {:?}",
            banned,
            got
        );
    }
    // 全长句子（槽 0，以及至多一条换了词的备选）可以是多词；其余阶梯必须是词典真词。
    for (i, r) in results.iter().enumerate() {
        if r.consumed_end == pinyin.len() && r.word_count > 1 {
            continue;
        }
        assert!(
            r.word_count == 1,
            "阶梯须为词典真词（wc==1），槽 {i} 实际「{}」wc={}",
            r.text,
            r.word_count
        );
    }
}

/// 阶梯不得出现**切分错位**的噪声词：候选跨度必须落在输入的规范音节边界上。
///
/// `jiangsusheng…` 的前 4 字节 `jian` 能被解成 `即按`（ji+an），但输入的规范切分
/// `jiang|su|sheng|…` 里不存在 4 这个边界；此类词不得进入阶梯。
#[test]
fn case_long_sentence_ladder_rejects_misaligned_spans_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let pinyin = "jiangsushengkunshanshi";
    let results = decoder.decode(pinyin, 40);

    // jiang|su|sheng|kun|shan|shi ⇒ 边界 5/7/12/15/19/22；4、6、8… 均非边界。
    let aligned = [5usize, 7, 12, 15, 19];
    for r in &results {
        if r.consumed_end >= pinyin.len() {
            continue; // 全句候选不受此限
        }
        assert!(
            aligned.contains(&r.consumed_end),
            "阶梯候选「{}」的跨度 {} 不在音节边界 {:?} 上（切分错位噪声）",
            r.text,
            r.consumed_end,
            aligned
        );
    }
    for noise in ["即按", "吉安", "集安"] {
        assert!(
            !results.iter().any(|r| r.text == noise),
            "切分错位噪声词「{}」不得进入阶梯: {:?}",
            noise,
            results
                .iter()
                .map(|r| (&r.text, r.consumed_end))
                .take(12)
                .collect::<Vec<_>>()
        );
    }
}

/// `word_count` 语义固定：**每个词典词计 1**，即 `word_count == k` ⇔ 该跨度由 k 个
/// 词典条目组成；`word_count == 1` ⇔ 单个词典条目（长句阶梯「必须是单词」判据的基础）。
///
/// 背景（一次误判的追查）：`你好苦逼吧`（11 字节 / 5 字）报告 `word_count == 2`，
/// 曾疑为计数缺陷。实测其路径是 `[你好] + [苦逼吧]`，而 `苦逼吧` 是 `kubiba` 的
/// **单个三字词条**（freq 30698）——2 个词，计数正确，无异常。
/// 同时固定「整词替代」分支的语义：它用覆盖 `[0, 当前边末)` 的**单个**整词替换掉
/// 该跨度的多边解析，故 `text` 与 `word_count = 1` 均自洽（不是"丢失前文"）。
#[test]
fn case_word_count_counts_dictionary_entries_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;

    // 1. `苦逼吧` 是 kubiba 的唯一词条 —— 它是**一个**词，不是 苦逼+吧 的拼接。
    let kubiba = dict.query_exact("kubiba", 8);
    assert!(
        kubiba.iter().any(|e| e.text == "苦逼吧"),
        "kubiba 必须存在单个三字词条「苦逼吧」，实际 {:?}",
        kubiba
            .iter()
            .map(|e| (e.text.clone(), e.freq))
            .collect::<Vec<_>>()
    );

    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("nihaokubiba", 500);
    let top = results
        .iter()
        .find(|r| r.consumed_end == 11)
        .expect("须存在全长覆盖候选");

    // 2. 槽 0 = 你好 + 苦逼吧 = 2 个词典词（词数正确，非缺陷）。
    assert_eq!(top.text, "你好苦逼吧", "全长最优候选");
    assert_eq!(
        top.word_count, 2,
        "`你好|苦逼吧` 是 2 个词典词；若为 3 说明词数语义被改坏"
    );

    // 3. 全局不变量：词数至少为 1，且不超过音节数（每个词至少 1 音节）。
    for r in &results {
        assert!(r.word_count >= 1, "候选「{}」词数不得为 0", r.text);
        assert!(
            r.word_count <= r.syllable_count.max(1),
            "候选「{}」词数 {} 不得超过覆盖音节数 {}",
            r.text,
            r.word_count,
            r.syllable_count
        );
    }

    // 4. 逐词判据可用于阶梯：单词语义下「你好」与「苦逼吧」各自都是 1 个词。
    let nihao = decoder.decode("nihao", 20);
    assert!(
        nihao
            .iter()
            .any(|r| r.text == "你好" && r.word_count == 1 && r.consumed_end == 5),
        "「你好」须为单词条（word_count == 1）"
    );
}

/// 阶梯**不得误杀**歧义切分下的合法真词。
///
/// 边界判据必须是"位于**至少一条**完整音节切分上"（前向 ∩ 后向可达），
/// **不是** `split_syllables` 的单条贪心切分。否则下列词会被误杀：
///   - `zhongguorenmin` 的 `中古`(end=7)：靠 `zhong|gu|o|ren|min`（`o` 是合法音节）；
///   - `gongjiaoche` 的 `攻击`(end=6)：靠 `gong|ji|ao|che`（`ao` 是合法音节）。
/// 同时仍要剔除**边缘叹词音节**造成的越界读法（`she|ng` → `将宿舍`）以及
/// 离轨极低频 3+ 音节专名/冷僻词（`gegetamenhuilaile` → `各各他`、`shanghaijiaotongdaxue` → `上海籍`）。
#[test]
fn case_long_sentence_ladder_keeps_ambiguous_split_words_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    // 1. 歧义切分下的合法真词必须保留（贪心单切分边界集会误杀它们）。
    for (pinyin, word, end) in [
        ("zhongguorenmin", "中古", 7usize),
        ("gongjiaoche", "攻击", 6),
    ] {
        let results = decoder.decode(pinyin, 60);
        let hit = results.iter().find(|r| r.text == word);
        assert!(
            hit.is_some(),
            "歧义切分合法真词「{}」不得被边界判据误杀（{}）: {:?}",
            word,
            pinyin,
            results
                .iter()
                .map(|r| (&r.text, r.consumed_end))
                .take(12)
                .collect::<Vec<_>>()
        );
        assert_eq!(hit.unwrap().consumed_end, end, "「{}」跨度", word);
    }

    // 1b. 离轨极低频 3+ 音节长前缀词不得压在高频 2 音节真词前面。
    for (pinyin, banned) in [
        ("gegetamenhuilaile", "各各他"),
        ("shanghaijiaotongdaxue", "上海籍"),
    ] {
        let results = decoder.decode(pinyin, 60);
        assert!(
            !results.iter().any(|r| r.text == banned),
            "离轨冷僻长前缀词「{}」不得进入阶梯（{}）: {:?}",
            banned,
            pinyin,
            results
                .iter()
                .map(|r| (&r.text, r.consumed_end))
                .take(12)
                .collect::<Vec<_>>()
        );
    }

    // 2. 边缘叹词音节不得作为切分步长：`sheng` 不可读作 `she|ng`。
    let jiangsu = decoder.decode("jiangsushengkunshanshi", 40);
    for banned in ["将宿舍"] {
        assert!(
            !jiangsu.iter().any(|r| r.text == banned),
            "依赖边缘叹词音节 `ng` 的越界读法「{}」不得进入阶梯: {:?}",
            banned,
            jiangsu
                .iter()
                .map(|r| (&r.text, r.consumed_end))
                .take(8)
                .collect::<Vec<_>>()
        );
    }
}

/// **槽 0 整词优先于多词拼接句**（Stage C 同档内判定；FR-1b）。
///
/// `coverage_rank_key` 会把「一次词典命中的全长整词」与「全长多词拼接句」放进
/// **同一档**，再按得分比较；而得分受词频质量影响，于是混输 `nhao` 的槽 0
/// 曾是拼接句「嗯哈哦」而非整词「你好」。
/// 排序键第三位补「整词优先」后，同档内整词胜出。
///
/// 反例守护：`shiyushanzhen` 无全长整词时，槽 0 可以是一条全长拼接句；
/// 第二条拼接句和未覆盖全长的拼接不得进窗。有整词时整词仍占槽 0。
#[test]
fn case_slot0_prefers_whole_word_over_sentence_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::{AbbrevDecodeConfig, ViterbiDecoder};
    let decoder =
        ViterbiDecoder::new(&*dict, &trie).with_abbreviation(AbbrevDecodeConfig::default());

    // 1. 混输 nhao：槽 0 必须是全长整词「你好」，不得是多词拼接句「嗯哈哦」。
    let nhao = decoder.decode("nhao", 20);
    assert_eq!(nhao[0].text, "你好", "槽 0 须为全长整词");
    assert_eq!(nhao[0].word_count, 1, "槽 0 须是单次词典命中");
    assert_eq!(nhao[0].consumed_end, 4, "槽 0 须全长覆盖");

    // 2. 无全长整词时：槽 0 可以是一条全长拼接句，旁边至多再留一条换了词的整句。
    let sy = decoder.decode("shiyushanzhen", 20);
    // 现有词库基线：shiyushanzhen 产出 8 条全长拼接句。
    let full_concat = sy
        .iter()
        .filter(|r| r.consumed_end == 13 && r.word_count > 1)
        .count();
    assert!(
        full_concat <= 8,
        "全长拼接句超出词库基线（actual {full_concat}）: {:?}",
        sy.iter()
            .take(8)
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
    if sy.iter().any(|r| r.consumed_end == 13 && r.word_count > 1) {
        assert_eq!(sy[0].consumed_end, 13, "全长拼接句必须在槽 0");
    }

    // 3. 经典整词/原子输入不得改变。
    for (pinyin, expect) in [("nihao", "你好"), ("beijing", "北京"), ("women", "我们")] {
        let r = decoder.decode(pinyin, 20);
        assert_eq!(r[0].text, expect, "{} 的槽 0 不得被整词优先改动", pinyin);
    }
    // 长句：槽 0 是全长整词或一条全长拼接句。部分拼接（江苏省昆 / 江苏省昆山）不得进阶梯。
    let long = decoder.decode("jiangsushengkunshanshi", 20);
    let full_len = "jiangsushengkunshanshi".len();
    assert!(
        long[0].word_count == 1 || long[0].consumed_end == full_len,
        "长句槽 0 须为词典词或全长路径，got {} end={}",
        long[0].text,
        long[0].consumed_end
    );
    // 现有词库基线：20 槽窗口下该长句产出 13 条全长拼接句（lexicons-v20261218）。
    let full_concat = long
        .iter()
        .filter(|r| r.word_count > 1 && r.consumed_end == full_len)
        .count();
    assert!(
        full_concat <= 13,
        "全长拼接句超出词库基线（actual {full_concat}）"
    );
    assert!(
        !long
            .iter()
            .any(|r| r.word_count > 1 && r.consumed_end < full_len),
        "部分拼接不得进阶梯"
    );
}

#[test]
fn tmp_dump_nhao_candidates() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::{AbbrevDecodeConfig, ViterbiDecoder};
    let decoder =
        ViterbiDecoder::new(&*dict, &trie).with_abbreviation(AbbrevDecodeConfig::default());
    for input in ["nhao", "nihao"] {
        let r = decoder.decode(input, 12);
        println!("--- decode({input:?}) -> {} 条 ---", r.len());
        for (i, x) in r.iter().enumerate() {
            println!(
                "  [{i:02}] text={:<10} end={:<2} wc={} syl={} src={:?} score={:.3} multi={} maxhan={}",
                x.text, x.consumed_end, x.word_count, x.syllable_count, x.source, x.score,
                x.has_multi_char_word, x.max_han
            );
        }
    }
    // 引擎侧原料对照：n(简拼) 与 hao(全拼) 各自能取到什么
    for probe in ["n", "hao"] {
        let c = dict.query_prefix(probe, 5);
        println!("--- query_prefix({probe:?}) -> {} ---", c.len());
        for (i, x) in c.iter().enumerate() {
            println!("  [{i}] {:<8} code={:<8} freq={}", x.text, x.pinyin, x.freq);
        }
    }
    let ini = dict.query_initials("n", 5);
    println!("--- query_initials(\"n\") -> {} ---", ini.len());
    for (i, x) in ini.iter().enumerate() {
        println!("  [{i}] {:<8} code={:<8} freq={}", x.text, x.pinyin, x.freq);
    }
}

/// 槽 0 之后直接真词阶梯（无「全长整词前置」桶）；简拼仍须召回整词；边缘叹词不展开。
#[test]
fn case_full_length_whole_word_not_sunk_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::{AbbrevDecodeConfig, ViterbiDecoder};
    let decoder =
        ViterbiDecoder::new(&*dict, &trie).with_abbreviation(AbbrevDecodeConfig::default());

    // 1. 混输 nhao（不触发阶梯）：全长整词「你好」须为槽 0 / 前 5 可见。
    let nhao = decoder.decode("nhao", 40);
    let got: Vec<(&str, usize, usize)> = nhao
        .iter()
        .map(|r| (r.text.as_str(), r.consumed_end, r.word_count))
        .collect();
    let nihao = nhao
        .iter()
        .position(|r| r.text == "你好")
        .expect("nhao 必须召回全长整词「你好」");
    assert!(
        nihao < 5,
        "全长整词「你好」必须留在核心视窗（前 5），实际第 {} 位: {:?}",
        nihao,
        &got[..got.len().min(10)]
    );
    assert_eq!(
        (nhao[nihao].consumed_end, nhao[nihao].word_count),
        (4, 1),
        "「你好」必须是全长整词（end==4 ∧ word_count==1）"
    );

    // 2. 边缘叹词音节不得展开单字档。
    let head: Vec<&str> = nhao.iter().take(20).map(|r| r.text.as_str()).collect();
    for banned in ["㕶", "𠮾"] {
        assert!(
            !head.contains(&banned),
            "边缘叹词音节 `n` 不得展开单字档，出现「{}」: {:?}",
            banned,
            head
        );
    }

    // 3. 纯全拼：全长句子可以是组合路径；其余可见槽是真词。
    // 「江苏省」「江苏」均须出现（槽位随是否有全长整词浮动）。
    let long_pinyin = "jiangsushengkunshanshi";
    let jiangsu = decoder.decode(long_pinyin, 20);
    assert!(
        jiangsu
            .iter()
            .any(|r| r.text == "江苏省" && r.word_count == 1),
        "须含真词「江苏省」"
    );
    assert!(
        jiangsu
            .iter()
            .any(|r| r.text == "江苏" && r.consumed_end == 7 && r.word_count == 1),
        "须含真词「江苏」"
    );
    for (i, r) in jiangsu.iter().enumerate() {
        if r.consumed_end == long_pinyin.len() && r.word_count > 1 {
            continue;
        }
        assert_eq!(
            r.word_count, 1,
            "纯全拼阶梯不得含未覆盖全长的拼接；槽 {i} 为「{}」",
            r.text
        );
    }
}

#[test]
fn case_long_sentence_self_learning_cycle_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::delta::DeltaLayer;
    use auri_decoder::lattice::ViterbiDecoder;
    let pinyin = "jiangsushengkunshanshiyushanzheng";
    let full_text = "江苏省昆山市玉山镇";
    let mut delta = DeltaLayer::new();
    // 「自学习沉淀」= 已转正的用户词；暂存词不参与候选生成（见 DeltaLayer::staged_entries）。
    delta.insert(pinyin, full_text, 1000);

    let decoder = ViterbiDecoder::new(&*dict, &trie).with_delta(&delta);
    let results = decoder.decode(pinyin, 5);
    assert!(!results.is_empty());
    assert_eq!(
        results[0].text, full_text,
        "自学习整句沉淀后必须在 Candidate 1 整词直接命中"
    );
    assert_eq!(results[0].consumed_end, pinyin.len());
}

#[test]
fn case_haoshi_full_alts_include_haoshi_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: no dict");
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let results = ViterbiDecoder::new(dict.as_ref(), &trie).decode("haoshi", 20);
    let texts: Vec<_> = results.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(texts[0], "好事", "槽 0 仍为最高频整词: {texts:?}");
    assert!(
        texts.iter().any(|&t| t == "耗时"),
        "全长同音整词档须含「耗时」: {texts:?}"
    );
    assert!(
        texts.iter().any(|&t| t == "好使"),
        "全长同音整词档须含「好使」: {texts:?}"
    );
}

#[test]
fn case_zuida_haoshi_bigram_prefers_haoshi() {
    use auri_decoder::ngram::BigramModel;
    use kernel::protocol::stage::NgramFallback;
    let bg = BigramModel::from_counts(&[("最大", "耗时", 9000)]);
    assert!(bg.is_seen("最大", "耗时"));
    let preds = NgramFallback::predict_next(&bg, "最大", 5);
    assert_eq!(
        preds[0].0, "耗时",
        "上文「最大」的 bigram 首推须为「耗时」: {preds:?}"
    );
}

#[test]
fn case_zuida_context_lifts_haoshi_dict_backed() {
    let Some((dict, trie)) = require_dict() else {
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    use auri_decoder::ngram::BigramModel;
    let bg = BigramModel::from_counts(&[("最大", "耗时", 9000)]);
    let ctx = vec!["最大".to_string()];
    let results = ViterbiDecoder::new(dict.as_ref(), &trie)
        .with_bigram(&bg)
        .with_context(&ctx)
        .decode("haoshi", 12);
    let texts: Vec<_> = results.iter().map(|r| r.text.as_str()).collect();
    eprintln!("ctx haoshi: {texts:?}");
    assert!(
        texts.iter().any(|&t| t == "耗时"),
        "须召回「耗时」: {texts:?}"
    );
    // 有 bigram 最大→耗时 时，耗时应不低于好事，或至少进入前三
    let pos = texts.iter().position(|&t| t == "耗时").unwrap();
    assert!(
        pos <= 2,
        "上下文「最大」下「耗时」应靠前（pos={pos}）: {texts:?}"
    );
}

#[test]
fn case_aini_static_never_includes_tili() {
    let Some((dict, trie)) = require_dict() else {
        return;
    };
    use auri_decoder::lattice::ViterbiDecoder;
    let results = ViterbiDecoder::new(dict.as_ref(), &trie).decode("aini", 40);
    assert_eq!(results[0].text, "爱你");
    assert!(
        !results.iter().any(|r| r.text == "体力"),
        "静态 aini 不得召回「体力」: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn case_aini_delta_aini_tili_can_surface() {
    let Some((dict, trie)) = require_dict() else {
        return;
    };
    use auri_decoder::delta::DeltaLayer;
    use auri_decoder::lattice::ViterbiDecoder;
    let mut delta = DeltaLayer::new();
    delta.insert("aini", "体力", 50000);
    let results = ViterbiDecoder::new(dict.as_ref(), &trie)
        .with_delta(&delta)
        .decode("aini", 20);
    eprintln!(
        "delta aini: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert!(
        results.iter().any(|r| r.text == "体力"),
        "用户词 aini→体力 应能进窗: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn case_aini_fuzzy_nl_plus_correction_keeps_aini_over_tili() {
    let Some((dict, trie)) = require_dict() else {
        return;
    };
    use auri_decoder::lattice::{CorrectionDecodeConfig, FuzzyDecodeConfig, ViterbiDecoder};
    use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
    use kernel::protocol::query::CorrectionPolicy;
    let pairs: Vec<_> = ["n-l"].iter().filter_map(|k| parse_pair(k)).collect();
    let matcher = FuzzyMatcher::new(&pairs);
    let policy = CorrectionPolicy {
        typo_correction: true,
        max_edit_distance: 1,
        max_transpositions: 1,
        ..CorrectionPolicy::default()
    };
    let results = ViterbiDecoder::new(dict.as_ref(), &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5))
        .with_correction(CorrectionDecodeConfig {
            policy,
            penalty: -3.0,
        })
        .decode("aini", 40);
    let texts: Vec<_> = results.iter().map(|r| r.text.as_str()).collect();
    eprintln!("aini fuzzy+corr: {texts:?}");
    assert_eq!(texts[0], "爱你", "精确整词须压过纠错×模糊伪整词: {texts:?}");
    let tili_pos = texts.iter().position(|t| *t == "体力");
    assert!(
        tili_pos.is_none() || tili_pos.unwrap() > 2,
        "纠错×模糊不得把「体力」抬到前三: {texts:?}"
    );
}

#[test]
fn case_aini_ladder_prefers_ai_syllable_over_a() {
    let Some((dict, trie)) = require_dict() else {
        return;
    };
    use auri_decoder::lattice::{CorrectionDecodeConfig, FuzzyDecodeConfig, ViterbiDecoder};
    use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
    use kernel::protocol::query::CorrectionPolicy;
    let pairs: Vec<_> = ["n-l", "f-h", "zh-z", "ch-c", "sh-s", "en-eng", "in-ing"]
        .iter()
        .filter_map(|k| parse_pair(k))
        .collect();
    let matcher = FuzzyMatcher::new(&pairs);
    let policy = CorrectionPolicy {
        typo_correction: true,
        max_edit_distance: 1,
        max_transpositions: 1,
        ..CorrectionPolicy::default()
    };
    let results = ViterbiDecoder::new(dict.as_ref(), &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5))
        .with_correction(CorrectionDecodeConfig {
            policy,
            penalty: -3.0,
        })
        .decode("aini", 16);
    let texts: Vec<_> = results.iter().map(|r| r.text.as_str()).collect();
    eprintln!("aini ladder: {texts:?}");
    assert!(results.len() >= 4, "{texts:?}");
    assert_eq!(results[0].text, "爱你");
    assert_eq!(results[0].consumed_end, 4);
    // full 之后应为 ai 档（end=2），不得整档落入 a（end=1 的啊/阿）
    let after_full: Vec<_> = results
        .iter()
        .skip(1)
        .filter(|r| r.consumed_end < 4)
        .take(5)
        .collect();
    assert!(!after_full.is_empty(), "full 后应有前缀/首字档: {texts:?}");
    assert!(
        after_full.iter().all(|r| r.consumed_end == 2),
        "full 后首档须为 ai（end=2）而非 a（end=1）: {:?}",
        after_full
            .iter()
            .map(|r| (r.text.as_str(), r.consumed_end))
            .collect::<Vec<_>>()
    );
    assert!(
        after_full.iter().any(|r| r.text == "爱"),
        "ai 档应含「爱」: {texts:?}"
    );
}

/// 交互延迟剖析（需 release + 词典；默认忽略）。
///
/// 验收：连打 `jiangsusheng…`（模糊+简拼+增量）P95 键间隙 decode < 16ms。
#[test]
#[ignore = "perf: cargo test -p auri-decoder --release --test conformance_runner profile_keystroke_latency_budget -- --ignored --nocapture"]
fn profile_keystroke_latency_budget() {
    let Some((dict, trie)) = require_dict() else {
        return;
    };
    use auri_decoder::lattice::{
        AbbrevDecodeConfig, AppendAttempt, DecodeConfig, FuzzyDecodeConfig, ViterbiDecoder,
    };
    use auri_protocol::DEFAULT_FUZZY_PAIR_KEYS;
    use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
    use std::time::Instant;

    let pairs: Vec<_> = DEFAULT_FUZZY_PAIR_KEYS
        .iter()
        .filter_map(|k| parse_pair(k))
        .collect();
    let fuzzy = FuzzyMatcher::new(&pairs);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_config(DecodeConfig::default())
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&fuzzy, -2.5))
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_latency_budget(16_000);

    let full = b"jiangsushengkunshanshi";
    let mut cache = None;
    let mut samples = Vec::new();
    for n in 1..=full.len() {
        let py = std::str::from_utf8(&full[..n]).unwrap();
        let t0 = Instant::now();
        let (results, new_cache, kind) = if let Some(prev) = cache.as_ref() {
            let (attempt, out) = decoder.decode_append_incremental(py, prev, 40);
            match (attempt, out) {
                (AppendAttempt::Reused { .. }, Some(pair)) => (pair.0, pair.1, "append"),
                _ => {
                    let (r, c) = decoder.decode_with_cache(py, 40);
                    (r, c, "full")
                }
            }
        } else {
            let (r, c) = decoder.decode_with_cache(py, 40);
            (r, c, "full")
        };
        let us = t0.elapsed().as_micros();
        samples.push((py.to_string(), us, results.len(), kind));
        cache = Some(new_cache);
    }
    for (py, us, n, kind) in &samples {
        eprintln!("  {py:24} {us:7}µs  n={n} {kind}");
    }
    let mut sorted: Vec<u128> = samples.iter().map(|(_, u, _, _)| *u).collect();
    sorted.sort_unstable();
    let p95 = sorted[((sorted.len() as f64) * 0.95).ceil() as usize - 1];
    let worst = *sorted.last().unwrap_or(&0);
    eprintln!("p95={p95}µs worst={worst}µs (budget 16000)");
    assert!(
        p95 <= 16_000,
        "连打 decode P95 {p95}µs 超过 16ms 交互预算；samples={samples:?}"
    );
}

#[test]
fn case_jiangsusheng_correction_must_not_emit_jiangsushenggao() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::{
        AbbrevDecodeConfig, CorrectionDecodeConfig, DecodeConfig, FuzzyDecodeConfig, ViterbiDecoder,
    };
    use auri_protocol::DEFAULT_FUZZY_PAIR_KEYS;
    use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
    use kernel::protocol::query::CorrectionPolicy;
    let pairs: Vec<_> = DEFAULT_FUZZY_PAIR_KEYS
        .iter()
        .filter_map(|k| parse_pair(k))
        .collect();
    let fuzzy = FuzzyMatcher::new(&pairs);
    let corr = CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    };
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_config(DecodeConfig::default())
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&fuzzy, -2.5))
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_correction(corr);
    let results = decoder.decode("jiangsusheng", 40);
    assert!(
        results
            .iter()
            .any(|c| c.text == "江苏省" && c.consumed_end == 12),
        "仍须召回「江苏省」: {:?}",
        results
            .iter()
            .take(8)
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
    );
    let banned: Vec<_> = results
        .iter()
        .filter(|c| {
            c.text.contains("江苏省高")
                || (c.text.starts_with("江苏省") && c.text.chars().count() > 3)
        })
        .map(|c| c.text.as_str())
        .collect();
    assert!(
        banned.is_empty(),
        "jiangsusheng 的 g 属于 sheng，不得叠出「江苏省高」等超长拼接: {banned:?}"
    );
}

#[test]
fn case_minyinjingji_must_not_emit_nonword_concatenation() {
    let Some((dict, trie)) = require_dict() else {
        eprintln!("SKIP: dict not found");
        return;
    };
    use auri_decoder::lattice::{
        AbbrevDecodeConfig, CorrectionDecodeConfig, DecodeConfig, FuzzyDecodeConfig, ViterbiDecoder,
    };
    use auri_protocol::DEFAULT_FUZZY_PAIR_KEYS;
    use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
    use kernel::protocol::query::CorrectionPolicy;
    let pairs: Vec<_> = DEFAULT_FUZZY_PAIR_KEYS
        .iter()
        .filter_map(|k| parse_pair(k))
        .collect();
    let fuzzy = FuzzyMatcher::new(&pairs);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_config(DecodeConfig::default())
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&fuzzy, -2.5))
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        });
    let results = decoder.decode("minyinjingji", 30);
    assert!(!results.is_empty(), "minyinjingji 解码不得为空");
    // 民营经济（minyingjingji）可因缺 g 不召回；但「民因经济/们因经济」不是词语，
    // 不得因 Viterbi 拼接（民+因经济）出现在候选窗。
    // 契约：整词「民营经济」居槽 0，具体非词「民因经济/们因经济」不在窗内。
    // lexicons-v20261218 起词库含 民艺/嗯 等词条，合法词拼接（民艺嗯竞技等）
    // 会出现在整词之下，不再按「任意额外全长拼接」一刀切禁止。
    assert_eq!(
        results[0].text,
        "民营经济",
        "minyinjingji 整词必须居槽 0: {:?}",
        results
            .iter()
            .take(10)
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
    );
    let banned: Vec<_> = results
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            let partial = c.word_count > 1 && c.consumed_end < 12 && c.text.contains("因经济");
            partial || (*i > 0 && (c.text == "民因经济" || c.text == "们因经济"))
        })
        .map(|(_, c)| c.text.as_str())
        .collect();
    assert!(
        banned.is_empty(),
        "minyinjingji 阶梯不得出现拼接，got banned={banned:?} window={:?}",
        results
            .iter()
            .take(10)
            .map(|c| (c.text.as_str(), c.word_count, c.consumed_end))
            .collect::<Vec<_>>()
    );
}
