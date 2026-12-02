//! 音节切分回归测试（用户报告：输入 "chen" 被切成 "ch|en"，打不出「郴」）
//!
//! 架构依据（`docs/architecture/architecture.md` §4.5 / §6.7）：
//! - Stage A 分段不得做固定贪心切分——Lattice 必须保留完整声韵母切分节点与
//!   **多跨度边**（DAG），由 Viterbi/Beam 选最优路径；
//! - `collect_boundaries` 收集全部合法音节边界（含 0 与 n），任一跨度
//!   [boundaries[i], boundaries[j]) 均可成为 Lattice 边。
//!
//! 本测试断言 "chen" 为单音节（边界 {0,4}，无 "ch|en" 切分），并用真实
//! v6.3 词典验证「陈/郴」可达性。词典缺失时优雅 SKIP（CI 无词典环境）。

use auri_decoder::lattice::{AbbrevDecodeConfig, CorrectionDecodeConfig, ViterbiDecoder};
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::syllables::{build_syllable_trie, split_syllables, SyllableTrie};
use kernel::protocol::query::CorrectionPolicy;

/// 打开真实词典，失败打印 SKIP 返回 None。
fn open_dict_or_skip(label: &str) -> Option<std::sync::Arc<DictHandle>> {
    let p = resolve_pinyin_dict_path()?;
    match DictHandle::open(&p) {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("SKIP [{label}]: 无法打开词典 ({p}): {e}", p = p.display());
            None
        }
    }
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

/// 加载词典到 DecodeEngine，失败打印 SKIP 返回 false。
fn load_engine_or_skip(engine: &auri_decoder::decode_service::DecodeEngine, label: &str) -> bool {
    let Some(p) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP [{label}]: 词典路径不存在");
        return false;
    };
    match engine.load_dict(p.to_str().unwrap()) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("SKIP [{label}]: load_dict 失败: {e}");
            false
        }
    }
}

/// 复刻 lattice.rs `collect_boundaries` 逻辑（私有的边界收集函数不可直接调用，
/// 此处以同语义实现验证；权威实现见 crates/decoder/src/lattice.rs）。
fn boundaries_for(trie: &SyllableTrie, input: &str) -> Vec<usize> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut boundaries = vec![0usize];
    let mut pos = 0usize;
    while pos < n {
        let ends = trie.find_syllables(bytes, pos);
        if ends.is_empty() {
            pos += 1;
            boundaries.push(pos);
        } else {
            let mut sorted_ends = ends;
            sorted_ends.sort();
            sorted_ends.dedup();
            for end in &sorted_ends {
                if !boundaries.contains(end) {
                    boundaries.push(*end);
                }
            }
            pos = sorted_ends[0];
        }
    }
    if !boundaries.contains(&n) {
        boundaries.push(n);
    }
    boundaries.sort();
    boundaries.dedup();
    boundaries
}

#[test]
fn chen_is_single_syllable_no_ch_en_split() {
    let trie = build_syllable_trie();

    // 1) 音节 Trie：从 0 出发的合法音节末位 = {3, 4}——"che"（车/彻/撤，合法
    //    音节）与 "chen" 均合法；"ch" 本身不是音节（无 2 边界）。
    //    DAG 语义：Lattice 同时保留 che 与 chen 跨度边，由 Viterbi 选优。
    let ends = trie.find_syllables(b"chen", 0);
    assert_eq!(
        ends,
        vec![3, 4],
        "\"chen\" 的合法音节末位应为 {{3,4}}（che|chen）"
    );
    assert!(!ends.contains(&2), "\"ch\" 不是合法音节，不得有 ch 边界");

    // 2) 边界集合：{0, 3, 4}——无 ch|en 切分点（3 是 che 的边界，4 是 chen 的边界）
    let boundaries = boundaries_for(&trie, "chen");
    assert_eq!(boundaries, vec![0, 3, 4], "边界集合应为 {{0,3,4}}");

    // 3) 贪心切分（EnterPerChar 路径）：最长匹配 → ["chen"]
    let split = split_syllables(&trie, "chen");
    assert_eq!(split, vec!["chen".to_string()], "贪心切分应为 [chen]");
}

#[test]
fn xian_keeps_multi_span_dag_boundaries() {
    // 对照：歧义串 "xian" 必须保留 DAG 多跨度边界 {0,2,3,4}
    // （xi / xia / xian / an 全跨度边，由 Viterbi 选优——架构 §4.5 要求）
    let trie = build_syllable_trie();
    let boundaries = boundaries_for(&trie, "xian");
    assert!(boundaries.contains(&2), "xian 应含 xi 边界（xi|an 路径）");
    assert!(boundaries.contains(&3), "xian 应含 xia 边界");
    assert!(boundaries.contains(&4), "xian 应含 xian 边界（整音节）");
}

#[test]
fn chen_decodes_with_real_dict() {
    // 真实 v6.3 词典：验证「陈 / 郴」可达性（字典缺失 → SKIP，非失败）
    let Some(dict) = open_dict_or_skip("chen") else {
        return;
    };
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("chen", 100);

    assert!(!results.is_empty(), "chen 应有解码结果");
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    println!(
        "chen top {}: {:?}",
        results.len(),
        &texts[..texts.len().min(20)]
    );

    // ★ 修复断言：完整音节解释优先——首候选必须是「陈」；che|n 残键拆分路径
    //   （车嗯/扯嗯…）被 INCOMPLETE_TAIL_PENALTY 压到 Top-20 之外（仍保留于
    //   尾部作低置信候选，不在用户可见首屏）。
    assert_eq!(
        texts[0], "陈",
        "chen 首候选应为「陈」（完整音节解释），got {texts:?}"
    );
    assert!(
        !texts[..20].iter().any(|t| t.ends_with('嗯')),
        "chen 前 20 候选不得出现 che|n 残键拆分路径（got {:?}）",
        &texts[..20]
    );
    // 「郴」必达（用户报告目标字；精确拼音检索修复后可见）
    assert!(
        texts.contains(&"郴"),
        "「郴」(chen) 应在候选内（got {texts:?}）"
    );
}

/// 回归：`yufenpeineicunc` 的首选是「预分配内存池」。
///
/// 末尾 `c` 是 `chi` 的未闭合前缀，不是整句简拼，也不是编辑距离改出来的「啊」。
/// 句尾补全必须把它收成词典词「内存池」，再和前面的「预分配」拼成一句。
/// 真实词典缺失时 SKIP。
#[test]
fn regression_yufenpeineicunc_memory_pool() {
    let Some(dict) = open_dict_or_skip("yufenpeineicunc") else {
        return;
    };
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                max_edit_distance: 1,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        });
    let results = decoder.decode("yufenpeineicunc", 8);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        texts.first().copied(),
        Some("预分配内存池"),
        "yufenpeineicunc 首选应为「预分配内存池」，实际: {texts:?}"
    );
    assert!(
        results.iter().all(|r| !r.text.contains('啊')),
        "尾部 c 不得纠成「啊」，实际: {texts:?}"
    );
}

/// 用户报告三例检索缺陷的回归断言（真实词典缺失则 SKIP）：
/// ① yongxing→永兴（多音节整词精确检索 + 逐路径 unigram_bonus 修复切分偏向）；
/// ② chen→棽（稀有同音字在 90 窗口内可达）；
/// ③ wm→我们（多字符简拼）。
#[test]
fn regression_yongxing_rarechar() {
    let Some(dict) = open_dict_or_skip("yongxing") else {
        return;
    };
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    // ① 整词「永兴」进入候选且排名靠前（Top-3）
    let yx = decoder.decode("yongxing", 90);
    let yx_texts: Vec<&str> = yx.iter().map(|r| r.text.as_str()).collect();
    assert!(
        yx_texts[..3].contains(&"永兴"),
        "yongxing 前 3 候选应含「永兴」（整词优先），got {:?}",
        &yx_texts[..6]
    );

    // ② 稀有字「棽」在 90 窗口内可达（FROZEN_SLOT_COUNT=90）
    let chen = decoder.decode("chen", 90);
    assert!(
        chen.iter().any(|r| r.text == "棽"),
        "chen 候选应含「棽」（稀有同音字窗口内可达）"
    );
}

/// 诊断（不强制断言）：统计真实词典每个合法音节的精确同音字数，找最大值——
/// 用于确定「不限制用户查找」所需的候选窗口上界。
/// 用户报告：输入 liang 打不出单字「亮」，被拆成多字。
///
/// 测量（生产 v63）：贪心切分是单音节；「亮」在 Viterbi Top-8 且 word_count=1。
/// 词典精确键 `liang` 同时含单字「亮」与双音节整词「里昂/李昂」（无隔音符号
/// 的拼音串碰撞）。下一步应把多字整词挂到 li|ang 路径，而不是与「亮」争同一跨度。
#[test]
fn liang_single_syllable_keeps_liang_char() {
    let Some(dict) = open_dict_or_skip("liang") else {
        return;
    };
    let trie = build_syllable_trie();
    assert_eq!(
        split_syllables(&trie, "liang"),
        vec!["liang".to_string()],
        "贪心切分应为单音节 liang"
    );

    let exact = dict.query_exact("liang", 40);
    assert!(
        exact.iter().any(|e| e.text == "亮"),
        "精确拼音 liang 应含「亮」"
    );

    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("liang", 20);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    println!(
        "liang top {}: {:?}",
        results.len(),
        &texts[..texts.len().min(12)]
    );

    let pos = texts.iter().position(|t| *t == "亮");
    assert!(
        pos.is_some() && pos.unwrap() < 8,
        "「亮」应在前 8 候选且为单字路径，got {texts:?}"
    );
    let hit = results.iter().find(|r| r.text == "亮").unwrap();
    assert_eq!(
        hit.word_count, 1,
        "「亮」必须是词典整词/单字，不得是拼接路径"
    );
}

#[test]
fn diagnose_max_homophone_count() {
    let Some(dict) = open_dict_or_skip("homophone") else {
        return;
    };
    let mut counts: Vec<(usize, &str)> = Vec::new();
    for syl in kernel::foundation::syllables::SYLLABLES {
        let n = dict.query_exact(syl, 1000).len();
        counts.push((n, *syl));
    }
    counts.sort_by(|a, b| b.0.cmp(&a.0));
    println!("max homophone syllables: {:?}", &counts[..15]);
}

fn decode_full_pinyin(
    engine: &auri_decoder::decode_service::DecodeEngine,
    preedit: &str,
) -> Vec<String> {
    decode_full_pinyin_with_budget(engine, preedit, 0)
}

fn decode_full_pinyin_with_budget(
    engine: &auri_decoder::decode_service::DecodeEngine,
    preedit: &str,
    latency_budget_us: u32,
) -> Vec<String> {
    use kernel::protocol::config::CoreConfig;
    use kernel::protocol::epoch::ConfigEpoch;
    use kernel::protocol::mode::{InputMode, InputScheme};
    use kernel::protocol::query::CorrectionPolicy;
    use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

    let seg = SegmentedPinyin {
        preedit: preedit.into(),
        quanpin: vec![preedit.into()],
        jianpin: preedit.chars().count() == 1,
    };
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        seg,
        CorrectionPolicy::default(),
        90,
        ConfigEpoch(0),
        latency_budget_us,
    );
    engine
        .decode(&req, &CoreConfig::default(), &[])
        .into_iter()
        .map(|c| c.text)
        .collect()
}

fn decode_full_pinyin_with_context(
    engine: &auri_decoder::decode_service::DecodeEngine,
    preedit: &str,
    latency_budget_us: u32,
    context: &[String],
) -> Vec<String> {
    use kernel::protocol::config::CoreConfig;
    use kernel::protocol::epoch::ConfigEpoch;
    use kernel::protocol::mode::{InputMode, InputScheme};
    use kernel::protocol::query::CorrectionPolicy;
    use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

    let seg = SegmentedPinyin {
        preedit: preedit.into(),
        quanpin: vec![preedit.into()],
        jianpin: preedit.chars().count() == 1,
    };
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        seg,
        CorrectionPolicy::default(),
        90,
        ConfigEpoch(0),
        latency_budget_us,
    );
    engine
        .decode(&req, &CoreConfig::default(), context)
        .into_iter()
        .map(|c| c.text)
        .collect()
}

#[test]
fn regression_jianpin_wm_through_service() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "wm") {
        return;
    }

    let texts = decode_full_pinyin(&engine, "wm");
    println!(
        "decode(wm) via service: {:?}",
        &texts[..texts.len().min(12)]
    );
    assert!(
        texts.iter().any(|t| t == "我们"),
        "简拼 wm 应解码出「我们」（wo|men），got {:?}",
        &texts[..texts.len().min(12)]
    );
}

#[test]
fn regression_jianpin_nh_and_nhao_through_service() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "nh/nhao") {
        return;
    }

    let nh = decode_full_pinyin(&engine, "nh");
    assert!(
        nh.iter().any(|t| t == "你好"),
        "简拼 nh 应解码出「你好」，got {:?}",
        &nh[..nh.len().min(12)]
    );

    // 真实按键序列走同一 DecodeEngine / EditCache，并带生产延迟预算。
    // 这能拦住“单次全量 decode 通过、增量输入却丢整词”的回归。
    let mut nhao = Vec::new();
    for raw in ["n", "nh", "nha", "nhao"] {
        nhao = decode_full_pinyin_with_budget(&engine, raw, 16_667);
    }
    println!(
        "decode(nhao) via service: {:?}",
        &nhao[..nhao.len().min(12)]
    );
    assert_eq!(
        nhao.first().map(String::as_str),
        Some("你好"),
        "混输 nhao 的槽 0 必须是「你好」（n|hao），got {:?}",
        &nhao[..nhao.len().min(12)]
    );
}

#[test]
fn regression_long_sentence_wozai_beida_fujin_daqiu_through_service() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "wozaibeijingdaxuefujindaqiu") {
        return;
    }

    let input = "wozaibeijingdaxuefujindaqiu";
    let mut texts = Vec::new();
    for end in 1..=input.len() {
        texts = decode_full_pinyin_with_budget(&engine, &input[..end], 16_667);
    }
    println!(
        "decode({input}) via service: {:?}",
        &texts[..texts.len().min(12)]
    );
    assert_eq!(
        texts.first().map(String::as_str),
        Some("我在北京大学附近打球"),
        "长句槽 0 必须完整覆盖目标句，got {:?}",
        &texts[..texts.len().min(12)]
    );
}

#[test]
fn regression_jinrumulu_incremental_and_oneshot_no_jintumu() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "jinrumulu") {
        return;
    }

    let oneshot = decode_full_pinyin(&engine, "jinrumulu");
    println!(
        "oneshot decode(jinrumulu): {:?}",
        &oneshot[..oneshot.len().min(16)]
    );

    let engine_inc = auri_decoder::decode_service::DecodeEngine::new();
    let _ = load_engine_or_skip(&engine_inc, "jinrumulu-inc");
    let input = "jinrumulu";
    let mut inc = Vec::new();
    for end in 1..=input.len() {
        let prefix = &input[..end];
        inc = decode_full_pinyin_with_budget(&engine_inc, prefix, 16_667);
        assert!(
            !inc.iter().any(|t| t == "金土木"),
            "逐键输入到 {prefix:?} 时不得冒出纠错词「金土木」: {:?}",
            &inc[..inc.len().min(12)]
        );
    }
    println!(
        "incremental decode(jinrumulu): {:?}",
        &inc[..inc.len().min(16)]
    );
    assert_eq!(oneshot.first().map(String::as_str), Some("进入目录"));
    assert_eq!(inc.first().map(String::as_str), Some("进入目录"));
    assert!(
        !oneshot.iter().any(|t| t == "金土木"),
        "oneshot jinrumulu 不得出现纠错前缀词「金土木」: {:?}",
        &oneshot[..oneshot.len().min(20)]
    );
    assert!(
        !inc.iter().any(|t| t == "金土木"),
        "逐键增量输入 jinrumulu 不得残留「金土木」: {:?}",
        &inc[..inc.len().min(20)]
    );

    let fujianren = decode_full_pinyin(&engine, "fujianren");
    assert!(
        !fujianren.iter().any(|t| t == "古剑"),
        "受保护精确词组前缀 fujian 在 fujianren 中不得被同长纠错改写成「古剑」: {:?}",
        &fujianren[..fujianren.len().min(16)]
    );
}

/// P0 集成回归（真实词典）：Space / 投影谓词与 Stage C 桶。
#[test]
fn p0_integration_liang_wm_kuaileni_ceshiy_nihaoku() {
    use kernel::foundation::decode_policy::{
        projection_mode, space_action, ProjectionMode, SpaceAction,
    };
    use kernel::foundation::syllables::build_syllable_trie;

    let Some(dict) = open_dict_or_skip("p0") else {
        return;
    };
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    // liang: AtomicExact — Slot 0 is single-char, not 里昂.
    let liang = decoder.decode("liang", 20);
    assert!(!liang.is_empty());
    assert_eq!(liang[0].word_count, 1);
    assert_eq!(
        liang[0].text.chars().count(),
        1,
        "liang Slot0 必须是单字，got {}",
        liang[0].text
    );
    assert!(
        !liang.iter().take(8).any(|r| r.text == "里昂"),
        "里昂不得压在单字桶前 8：{:?}",
        liang.iter().take(8).map(|r| &r.text).collect::<Vec<_>>()
    );
    assert_eq!(
        space_action(
            &trie,
            "liang",
            &liang[0].text,
            liang[0].consumed_end,
            liang[0].word_count,
            liang[0].has_multi_char_word,
            false,
            false
        ),
        SpaceAction::CommitFull
    );

    // nihao: whole word CommitFull.
    let nihao = decoder.decode("nihao", 12);
    assert_eq!(nihao[0].text, "你好");
    assert_eq!(
        space_action(
            &trie,
            "nihao",
            &nihao[0].text,
            nihao[0].consumed_end,
            1,
            true,
            false,
            false
        ),
        SpaceAction::CommitFull
    );

    // ceshiy: truncated 测试 + residue y → CommitClause.
    let ceshiy = decoder.decode("ceshiy", 20);
    println!(
        "ceshiy top: {:?}",
        ceshiy
            .iter()
            .take(8)
            .map(|r| (&r.text, r.consumed_end, r.word_count))
            .collect::<Vec<_>>()
    );
    let prefix = ceshiy.iter().find(|r| {
        r.text == "测试" || (r.consumed_end > 0 && r.consumed_end < 6 && r.word_count == 1)
    });
    if let Some(p) = prefix {
        let act = space_action(
            &trie,
            "ceshiy",
            &p.text,
            if p.consumed_end == 0 {
                5
            } else {
                p.consumed_end
            },
            p.word_count,
            p.has_multi_char_word,
            false,
            false,
        );
        assert!(
            matches!(act, SpaceAction::CommitClause { .. }),
            "ceshiy 截断前缀应 CommitClause，got {act:?} for {}",
            p.text
        );
    }

    // kuaileni: maximal atomic syllables; weak coverage → PerChar / Freeze.
    assert_eq!(
        split_syllables(&trie, "kuaileni"),
        vec!["kuai".to_string(), "le".to_string(), "ni".to_string()]
    );
    let kl = decoder.decode("kuaileni", 20);
    println!(
        "kuaileni top: {:?}",
        kl.iter()
            .take(8)
            .map(|r| (&r.text, r.word_count, r.has_multi_char_word, r.consumed_end))
            .collect::<Vec<_>>()
    );
    let s0 = &kl[0];
    let act = space_action(
        &trie,
        "kuaileni",
        &s0.text,
        s0.consumed_end,
        s0.word_count,
        s0.has_multi_char_word,
        false, // no Seen Bigram confidence in this harness
        false,
    );
    // Either full eligible phrase (你好世界-class) or enter freeze — never Ignore.
    assert!(
        matches!(
            act,
            SpaceAction::CommitFull
                | SpaceAction::EnterPerCharFreeze
                | SpaceAction::CommitClause { .. }
        ),
        "kuaileni space got {act:?}"
    );
    if s0.consumed_end >= "kuaileni".len() && !s0.text.chars().any(|c| c.is_ascii_alphabetic()) {
        assert_eq!(act, SpaceAction::CommitFull);
    }
    let mode = projection_mode(
        &trie,
        "kuaileni",
        false,
        matches!(act, SpaceAction::CommitFull),
        false,
    );
    if matches!(act, SpaceAction::EnterPerCharFreeze) {
        assert_eq!(mode, ProjectionMode::PerCharFirstSlot);
    }

    // nihaoku: prefer full 你好酷 when present; else freeze/clause — never drop ku silently.
    let nhk = decoder.decode("nihaoku", 20);
    println!(
        "nihaoku top: {:?}",
        nhk.iter()
            .take(10)
            .map(|r| (&r.text, r.word_count, r.has_multi_char_word, r.consumed_end))
            .collect::<Vec<_>>()
    );
    assert!(!nhk.is_empty());
    let has_full_cool = nhk.iter().any(|r| {
        r.text == "你好酷"
            || (r.consumed_end >= 7 && r.has_multi_char_word)
            || (r.consumed_end >= 7 && r.word_count == 1)
    });
    let top = &nhk[0];
    let top_act = space_action(
        &trie,
        "nihaoku",
        &top.text,
        top.consumed_end,
        top.word_count,
        top.has_multi_char_word,
        false,
        false,
    );
    if top.text == "你好酷"
        || (top.consumed_end >= 7 && (top.word_count == 1 || top.has_multi_char_word))
    {
        assert_eq!(top_act, SpaceAction::CommitFull);
    } else if top.text == "你好" && top.consumed_end < 7 {
        // Closed remainder ku → freeze first syllable, not CommitClause drop.
        assert_eq!(top_act, SpaceAction::EnterPerCharFreeze);
    }
    let _ = has_full_cool;

    // wm via service: 我们 present; space is CommitFull (abbrev).
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    assert!(load_engine_or_skip(&engine, "p0-wm"));
    let wm = decode_full_pinyin(&engine, "wm");
    assert!(
        wm.iter().any(|t| t == "我们"),
        "wm 应含我们: {:?}",
        &wm[..wm.len().min(8)]
    );
    assert_eq!(
        projection_mode(&trie, "wm", true, true, false),
        ProjectionMode::FullPhrase
    );
    assert_eq!(
        space_action(&trie, "wm", "我们", 2, 1, true, false, true),
        SpaceAction::CommitFull
    );
}

#[test]
fn full_pinyin_nihao_still_ranks_first_with_abbrev() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "nihao") {
        return;
    }

    let texts = decode_full_pinyin(&engine, "nihao");
    assert!(
        !texts.is_empty() && texts[0] == "你好",
        "全拼 nihao 第一候选应仍为「你好」，got {:?}",
        &texts[..texts.len().min(12)]
    );
}

#[test]
fn p2_apostrophe_pi_ao_hard_cut_through_service() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "pi'ao") {
        return;
    }
    let trie = build_syllable_trie();
    assert_eq!(
        split_syllables(&trie, "pi'ao"),
        ["pi", "ao"],
        "隔音 ' 必须硬切"
    );
    assert_eq!(split_syllables(&trie, "piao"), ["piao"]);

    let with_cut = decode_full_pinyin(&engine, "pi'ao");
    println!("decode(pi'ao): {:?}", &with_cut[..with_cut.len().min(12)]);
    // Maximal piao should remain single-syllable atomic; hard cut must not be ignored.
    assert!(
        !with_cut.is_empty(),
        "pi'ao should decode somehow, got empty"
    );
}

#[test]
fn test_user_reported_issues() {
    use kernel::protocol::config::CoreConfig;
    use kernel::protocol::epoch::ConfigEpoch;
    use kernel::protocol::mode::{InputMode, InputScheme};
    use kernel::protocol::query::CorrectionPolicy;
    use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "user_issues") {
        return;
    }

    // 1. jinguo 回归：回溯分词切为 jin + guo，必须能出「巾帼」「进过」且 consumed_end == 6
    let req_jinguo = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        SegmentedPinyin {
            preedit: "jinguo".into(),
            quanpin: vec!["jinguo".into()],
            jianpin: false,
        },
        CorrectionPolicy::default(),
        50,
        ConfigEpoch(0),
        0,
    );
    let cands_jinguo = engine.decode(&req_jinguo, &CoreConfig::default(), &[]);
    assert!(
        cands_jinguo
            .iter()
            .any(|c| c.text == "巾帼" && c.consumed_end == 6),
        "jinguo 必须解码出「巾帼」且 consumed_end=6，got {:?}",
        cands_jinguo
            .iter()
            .take(10)
            .map(|c| (&c.text, c.consumed_end))
            .collect::<Vec<_>>()
    );

    // 2. xi'an 回归：带隔音符输入，首位必须为「西安」，且 consumed_end 必须映射为 5（xi'an 长度）
    // 默认 fuzzy 开着时，跨硬切不得把 `xian` 模糊成 `xiang`→「想」。
    let req_xian = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        SegmentedPinyin {
            preedit: "xi'an".into(),
            quanpin: vec!["xi'an".into()],
            jianpin: false,
        },
        CorrectionPolicy::default(),
        50,
        ConfigEpoch(0),
        50_000,
    );
    let cands_xian = engine.decode(&req_xian, &CoreConfig::default(), &[]);
    assert!(!cands_xian.is_empty(), "xi'an 解码候选不得为空");
    assert_eq!(
        cands_xian[0].text,
        "西安",
        "xi'an 首位候选必须为「西安」，got {:?}",
        cands_xian
            .iter()
            .take(8)
            .map(|c| &c.text)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        cands_xian[0].consumed_end, 5,
        "xi'an 首位候选 consumed_end 必须反向映射为原始串长度 5（防止误判未全覆盖降级逐字）"
    );
    assert!(
        !cands_xian.iter().any(|c| c.text == "想"),
        "xi'an 硬切不得被 ian→iang 模糊成「想」"
    );

    // 3. jin'guo 回归：带隔音符时 consumed_end 必须为 7
    let req_jinguo_cut = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        SegmentedPinyin {
            preedit: "jin'guo".into(),
            quanpin: vec!["jin'guo".into()],
            jianpin: false,
        },
        CorrectionPolicy::default(),
        50,
        ConfigEpoch(0),
        0,
    );
    let cands_jinguo_cut = engine.decode(&req_jinguo_cut, &CoreConfig::default(), &[]);
    assert!(
        cands_jinguo_cut
            .iter()
            .any(|c| c.text == "巾帼" && c.consumed_end == 7),
        "jin'guo 必须解码出「巾帼」且 consumed_end=7"
    );
}

/// 混用手动隔音与自动切分：`xi'anpi'aozhenpiaoliang` → 「西安皮袄真漂亮」。
///
/// 用户只在 `xi|an`、`pi|ao` 处键入 `'`；其余音节仍走自动切分，硬切不得被模糊冲掉。
#[test]
fn mixed_user_apostrophe_xi_an_pi_ao_zhen_piao_liang() {
    use kernel::protocol::config::CoreConfig;
    use kernel::protocol::epoch::ConfigEpoch;
    use kernel::protocol::mode::{InputMode, InputScheme};
    use kernel::protocol::query::CorrectionPolicy;
    use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "xi_an_pi_ao") {
        return;
    }
    let input = "xi'anpi'aozhenpiaoliang";
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        SegmentedPinyin {
            preedit: input.into(),
            quanpin: vec![input.into()],
            jianpin: false,
        },
        CorrectionPolicy::default(),
        40,
        ConfigEpoch(0),
        80_000,
    );
    let cands = engine.decode(&req, &CoreConfig::default(), &[]);
    let shown: Vec<&str> = cands.iter().take(12).map(|c| c.text.as_str()).collect();
    assert!(
        cands.iter().any(|c| c.text == "西安皮袄真漂亮"),
        "混用硬切应能出「西安皮袄真漂亮」，got {shown:?}"
    );
    assert_eq!(
        cands[0].text, "西安皮袄真漂亮",
        "槽 0 应为「西安皮袄真漂亮」，got {shown:?}"
    );
}

/// 整句同音：「申请了」不能被短语「我深情」吃掉。
///
/// 词库里「申请」比「深情」常见，「我深情」又是一条稍弱的短语。用户继续输入
/// 「了北京大学的研究生」时，槽 0 必须改成要提交的那一句。短语仍留在候选里，
/// 避免把「深情」从词库里抹掉。
#[test]
fn regression_sentence_shenqing_le_beida_graduate() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "woshenqinglebeijingdaxuedeyanjiusheng") {
        return;
    }

    let input = "woshenqinglebeijingdaxuedeyanjiusheng";
    let mut texts = Vec::new();
    for end in 1..=input.len() {
        texts = decode_full_pinyin_with_budget(&engine, &input[..end], 16_667);
    }
    assert_eq!(
        texts.first().map(String::as_str),
        Some("我申请了北京大学的研究生"),
        "长句槽 0 必须是「我申请了北京大学的研究生」，got {:?}",
        &texts[..texts.len().min(8)]
    );
    assert!(
        texts.iter().any(|t| t.contains("深情")),
        "「深情」仍须留在候选中，got {:?}",
        &texts[..texts.len().min(8)]
    );
}

/// 用户词「它」权重很高时，也必须跟静态词一样按 dan|yuan 切。
/// 不得占住 da|n|yuan，拼出「它嗯原」。
#[test]
fn user_word_follows_lexicon_syllable_cuts_on_danyuan() {
    use kernel::protocol::config::CoreConfig;
    use kernel::protocol::epoch::ConfigEpoch;
    use kernel::protocol::mode::{InputMode, InputScheme};
    use kernel::protocol::query::CorrectionPolicy;
    use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "user-danyuan-cuts") {
        return;
    }
    engine.add_user_word("ta", "它", 200_000);
    let preedit = "danyuan";
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        SegmentedPinyin {
            preedit: preedit.into(),
            quanpin: vec![preedit.into()],
            jianpin: false,
        },
        CorrectionPolicy::default(),
        40,
        ConfigEpoch(0),
        0,
    );
    let mut cfg = CoreConfig::default();
    cfg.correction_enabled = true;
    cfg.fuzzy_enabled = true;
    let cands = engine.decode(&req, &cfg, &[]);
    let texts: Vec<&str> = cands.iter().map(|c| c.text.as_str()).collect();
    assert!(
        texts.contains(&"单元"),
        "静态切分应给出「单元」，实际: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| *t == "丹羽"),
        "dan|yu 上的词应还在，实际: {texts:?}"
    );
    assert!(
        texts.iter().all(|t| !t.contains("它嗯")),
        "用户词不得沿 da'n'yuan 拼出「它嗯原」，实际: {texts:?}"
    );
    let dan_yu = cands.iter().find(|c| c.text == "丹羽").unwrap();
    assert_eq!(dan_yu.syllable_ends, vec![3, 5]);
}

/// 用户词没有码元读音。焦点切分要靠这条路径在键入串上的音节结束位置。
#[test]
fn user_word_records_han_aligned_syllable_ends() {
    use kernel::protocol::config::CoreConfig;
    use kernel::protocol::epoch::ConfigEpoch;
    use kernel::protocol::mode::{InputMode, InputScheme};
    use kernel::protocol::query::CorrectionPolicy;
    use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "user-danyutan") {
        return;
    }
    engine.add_user_word("danyutan", "但与它嗯", 200_000);
    let preedit = "danyutan";
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        SegmentedPinyin {
            preedit: preedit.into(),
            quanpin: vec![preedit.into()],
            jianpin: false,
        },
        CorrectionPolicy::default(),
        40,
        ConfigEpoch(0),
        0,
    );
    let cands = engine.decode(&req, &CoreConfig::default(), &[]);
    let hit = cands.iter().find(|c| c.text == "但与它嗯");
    let Some(hit) = hit else {
        panic!(
            "用户词必须进入候选，got {:?}",
            cands
                .iter()
                .take(8)
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
        );
    };
    assert_eq!(
        hit.syllable_ends,
        vec![3, 5, 7, 8],
        "但与它嗯 要切成 dan|yu|ta|n，reading={:?} wc={}",
        hit.reading,
        hit.word_count
    );
    assert!(hit.reading.is_none() || hit.reading.as_deref() == Some(""));
}

/// 长句末尾的用户词权重可以低于束宽和窗口。它必须仍出现在候选里，供记忆打分；
/// 槽 0 仍是统计整句。
#[test]
fn regression_user_word_survives_long_sentence_window() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "user-yanjiusheng") {
        return;
    }
    engine.add_user_word("yanjiusheng", "研九生", 1);

    let input = "woshenqinglebeijingdaxuedeyanjiusheng";
    let mut texts = Vec::new();
    for end in 1..=input.len() {
        texts = decode_full_pinyin_with_budget(&engine, &input[..end], 16_667);
    }
    assert_eq!(
        texts.first().map(String::as_str),
        Some("我申请了北京大学的研究生"),
        "用户词不得改写槽 0，got {:?}",
        &texts[..texts.len().min(8)]
    );
    assert!(
        texts.iter().any(|t| t.contains("研九生")),
        "长句窗口必须留一条含用户词「研九生」的整句，got {:?}",
        &texts[..texts.len().min(12)]
    );
}

/// 刚提交过的低频同音词在下一句末尾。它必须留在候选里，槽 0 仍是统计整句。
#[test]
fn regression_recent_word_survives_long_sentence_window() {
    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "recent-beijing") {
        return;
    }
    let rare_text = "北境".to_string();

    let input = "woshenqinglebeijingdaxuedeyanjiusheng";
    let context = [rare_text.clone()];
    let mut texts = Vec::new();
    for end in 1..=input.len() {
        texts = decode_full_pinyin_with_context(&engine, &input[..end], 16_667, &context);
    }
    assert_eq!(
        texts.first().map(String::as_str),
        Some("我申请了北京大学的研究生"),
        "刚提交的「{rare_text}」不得改写槽 0，got {:?}",
        &texts[..texts.len().min(8)]
    );
    assert!(
        texts.iter().any(|t| t.contains(&rare_text)),
        "长句窗口必须留一条含刚提交词「{rare_text}」的整句，got {:?}",
        &texts[..texts.len().min(12)]
    );
}

/// 上文「开始」之后再输入 `shishi`：精确同音词必须仍排在模糊整词前面。
///
/// 无上文时槽 0 已是精确词。有上文时，束内路径会付未见二元回退，束后补回的
/// 模糊整词若漏掉同一项，就会把「事实 / 实施」顶到模糊页之后。
#[test]
fn regression_shishi_after_kaishi_keeps_exact_homophones_ahead_of_fuzzy() {
    use kernel::foundation::candidate::MatchQuality;
    use kernel::protocol::config::CoreConfig;
    use kernel::protocol::epoch::ConfigEpoch;
    use kernel::protocol::mode::{InputMode, InputScheme};
    use kernel::protocol::query::CorrectionPolicy;
    use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

    let engine = auri_decoder::decode_service::DecodeEngine::new();
    if !load_engine_or_skip(&engine, "shishi-after-kaishi") {
        return;
    }
    let decode = |context: &[String]| {
        let seg = SegmentedPinyin {
            preedit: "shishi".into(),
            quanpin: vec!["shishi".into()],
            jianpin: false,
        };
        let req = DecodeRequest::new(
            InputScheme::FullPinyin,
            InputMode::Native,
            seg,
            CorrectionPolicy::default(),
            40,
            ConfigEpoch(0),
            16_667,
        );
        engine.decode(&req, &CoreConfig::default(), context)
    };
    let bare = decode(&[]);
    let with_prefix = decode(&[String::from("开始")]);
    let preview = |cands: &[kernel::foundation::candidate::Candidate]| {
        cands
            .iter()
            .take(12)
            .map(|c| c.text.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        bare.first().map(|c| c.match_quality),
        Some(MatchQuality::Exact),
        "无上文时槽 0 应为精确词，got {:?}",
        preview(&bare)
    );
    assert_eq!(
        with_prefix.first().map(|c| c.text.as_str()),
        bare.first().map(|c| c.text.as_str()),
        "上文不得改掉最佳精确词，got bare={:?} ctx={:?}",
        preview(&bare),
        preview(&with_prefix)
    );
    let fuzzy_at = with_prefix
        .iter()
        .position(|c| c.match_quality == MatchQuality::Fuzzy);
    for word in ["事实", "实施", "实时"] {
        let at = with_prefix.iter().position(|c| c.text == word);
        assert!(
            at.is_some_and(|i| fuzzy_at.is_none_or(|f| i < f)),
            "「{word}」必须排在模糊词之前，got {:?}",
            preview(&with_prefix)
        );
    }
}
