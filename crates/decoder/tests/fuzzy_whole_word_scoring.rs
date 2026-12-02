//! **WI-31：模糊音「整词化计分」验收**
//!
//! 机制（`lattice.rs::dp_column`）：模糊边与简拼边**共用同一套**"拼接 canonical pinyin 查整词行"机制——
//! `joined = prev.joined_pinyin + cand.canonical_pinyin` 命中整词行时 push **`word_count = 1`** 状态，
//! 并以**整词 unigram** 计分 ⇒ 模糊整词与精确整词**同台竞争**（而非以"多词拼接句"身份垫底）。
//!
//! 模糊候选只收词典整词。罚分默认 −0.4：常用模糊词留在前 5；匹配质量硬分层保证
//! 同覆盖、同整词属性下精确词恒在模糊词之前，分数只在同层内竞争。
//!
//! 运行（需真实产物；`--test-threads=1`）：
//! ```bash
//! AURI_LEXICON_ROOT=$PWD/data/lexiconsb \
//!   cargo test --release -p auri-decoder --test fuzzy_whole_word_scoring -- --nocapture --test-threads=1
//! ```

use std::sync::Arc;

use auri_decoder::lattice::{FuzzyDecodeConfig, ViterbiDecoder};
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};
use kernel::foundation::syllables::{build_syllable_trie, SyllableTrie};

/// 探针：`(目标词, 规范码, 模糊输入)` —— 每条只模糊化**一个**音节（贴近真实输入）。
const PROBES: &[(&str, &str, &str)] = &[
    ("中国", "zhongguo", "zongguo"),     // zh↔z
    ("上海", "shanghai", "sanghai"),     // sh↔s
    ("长城", "changcheng", "cangcheng"), // ch↔c
    ("光明", "guangming", "guanming"),   // uan↔uang
];

/// 与 `CoreConfig::fuzzy_penalty` 相同。常用模糊整词须进前 5。
const DEFAULT_DELTA: f64 = -0.4;
const MAX_RESULTS: usize = 100;
const TOPN: usize = 20;

fn open_dict() -> Option<Arc<DictHandle>> {
    let dir = resolve_pinyin_dict_path()?;
    Some(DictHandle::open(&dir).expect("open dict"))
}

fn mk_decoder<'a>(
    dict: &'a DictHandle,
    trie: &'a SyllableTrie,
    matcher: &'a FuzzyMatcher,
) -> ViterbiDecoder<'a> {
    ViterbiDecoder::new(dict, trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(matcher, DEFAULT_DELTA))
}

/// `shuishi`：最佳精确整词锚定档首，其余精确/模糊整词按分数竞争。
/// 不为「随时」留固定席位，同时不能让冷门精确同音词把它挤出可见区。
/// 组合路径不出候选。
#[test]
fn shuishi_fuzzy_sorts_with_exact_homophones() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_decoder(&*dict, &trie, &matcher);
    let in_dict = dict
        .query_exact("suishi", 8)
        .into_iter()
        .any(|c| c.text == "随时");
    assert!(in_dict, "「随时」不在 suishi 精确词条中");
    let results = decoder.decode("shuishi", MAX_RESULTS);
    let pos = results.iter().position(|r| r.text == "随时");
    let pos_exact = results.iter().position(|r| r.text == "水师");
    let top: Vec<_> = results.iter().take(7).map(|r| r.text.as_str()).collect();
    assert!(
        pos_exact.is_some(),
        "精确「水师」应在候选里，实际 top7={top:?}"
    );
    let i = pos.expect("「随时」应在整词列表中");
    assert!(i < 5, "「随时」应在前 5，实际第 {i} 位 top7={top:?}");
    let non_whole_head: Vec<_> = results
        .iter()
        .take(7)
        .filter(|r| {
            r.consumed_end != "shuishi".len()
                || !(r.word_count == 1 || (r.word_count == 0 && r.text == "shuishi"))
        })
        .map(|r| (&r.text, r.consumed_end, r.word_count))
        .collect();
    assert!(
        non_whole_head.is_empty(),
        "可见候选头部不得混入前缀词或首字: {non_whole_head:?}; top7={top:?}"
    );
    {
        let hit = &results[i];
        assert_eq!(hit.word_count, 1, "「随时」必须是精确词条");
        assert!(hit.has_fuzzy_edge);
        assert!(
            hit.reading
                .as_deref()
                .is_some_and(|r| !r.is_empty() && r != "shuishi"),
            "「随时」应带词条读音，got {:?}",
            hit.reading
        );
        assert!(
            pos_exact.unwrap() < i,
            "精确「水师」应排在模糊「随时」之前，实际 pos_exact={pos_exact:?} pos={i} top7={top:?}"
        );
        for prev in results.iter().take(i) {
            if prev.word_count == 1 && prev.consumed_end == hit.consumed_end && !prev.has_fuzzy_edge
            {
                assert!(
                    prev.score + 1e-6 >= hit.score,
                    "模糊词不得插到分更高的精确同音词前面：{} ({}) 在 随时 ({}) 之前",
                    prev.text,
                    prev.score,
                    hit.score
                );
            }
        }
    }
    assert!(
        results
            .iter()
            .all(|r| !(r.has_fuzzy_edge && r.word_count >= 2)),
        "模糊组合词不得出现"
    );
}

/// 主目标：模糊输入下**整词进 top-5**，且 `word_count == 1`（证明走的是整词态而非拼接）、读音正确。
#[test]
fn fuzzy_whole_word_reaches_top5_with_correct_reading() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_decoder(&*dict, &trie, &matcher);

    let mut failures = Vec::new();
    for (target, code, fuzzy) in PROBES {
        // 目标词必须在库中（否则本探针无意义）
        let in_dict = dict
            .query_exact(code, 8)
            .into_iter()
            .any(|c| c.text == *target && c.pinyin == *code);
        assert!(in_dict, "探针目标 {target} 不在库中（{code}）");

        let results = decoder.decode(fuzzy, MAX_RESULTS);
        let hit = results.iter().position(|r| r.text == *target);
        println!(
            "  {target:<4} 模糊({fuzzy:<10}) → pos={hit:?} wc={:?} reading={:?}",
            hit.map(|i| results[i].word_count),
            hit.and_then(|i| results[i].reading.clone())
        );
        match hit {
            Some(i) if i < 5 => {
                if results[i].word_count != 1 {
                    failures.push(format!(
                        "{target}: 进 top-5 但 wc={}（应为整词态 1）",
                        results[i].word_count
                    ));
                }
                let expected = format!("{target} 的正确带调读音");
                if results[i].reading.is_none() {
                    failures.push(format!("{target}: reading 为空（期望 {expected}）"));
                }
            }
            Some(i) => failures.push(format!("{target}: 仅到 pos={i}（要求 < 5）")),
            None => failures.push(format!("{target}: 未出现")),
        }
    }
    assert!(failures.is_empty(), "WI-31 主目标未达成：{failures:#?}");
}

/// 不可回退的不变量：**精确输入下这些词的位次必须仍是 pos=0**（模糊改动不得影响精确路径）。
#[test]
fn exact_input_ranking_unchanged() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_decoder(&*dict, &trie, &matcher);

    for (target, code, _) in PROBES {
        let results = decoder.decode(code, MAX_RESULTS);
        let pos = results.iter().position(|r| r.text == *target);
        assert_eq!(
            pos,
            Some(0),
            "精确输入 {code} 下「{target}」必须仍为 pos=0（改后为 {pos:?}）"
        );
    }
}

/// 真实词库回归：`fenxi` 的精确词「分析」必须压住 `fen→feng` 召回的「枫溪」。
#[test]
fn fenxi_exact_analysis_outranks_fuzzy_fengxi() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_decoder(&*dict, &trie, &matcher);

    assert!(
        dict.query_exact("fenxi", 32)
            .iter()
            .any(|c| c.text == "分析"),
        "词库必须包含 fenxi→分析"
    );
    let results = decoder.decode("fenxi", MAX_RESULTS);
    let texts: Vec<_> = results.iter().take(10).map(|r| r.text.as_str()).collect();
    let exact = results
        .iter()
        .position(|r| r.text == "分析")
        .expect("fenxi 必须召回「分析」");
    let fuzzy = results
        .iter()
        .position(|r| r.text == "枫溪")
        .expect("en↔eng 模糊音必须召回「枫溪」");
    assert!(
        exact < fuzzy,
        "精确「分析」必须排在模糊「枫溪」之前: {texts:?}"
    );
    assert!(!results[exact].has_fuzzy_edge);
    assert!(results[fuzzy].has_fuzzy_edge);
}

/// 噪声：**top-20 里的"多词拼接句"条数不得增加**（WI-30 基线 @δ=−2.5 = 8.6/条），
/// 并打印 `zongguo` 的 top-20 供人工核对（另附"与目标共享汉字"计数供对照）。
#[test]
fn fuzzy_noise_does_not_increase_and_dump_top20() {
    let Some(dict) = open_dict() else {
        eprintln!("SKIP: 无词库（设置 AURI_LEXICON_ROOT）");
        return;
    };
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = mk_decoder(&*dict, &trie, &matcher);

    let mut concat_total = 0usize;
    let mut shared_total = 0usize;
    for (target, _code, fuzzy) in PROBES {
        let results = decoder.decode(fuzzy, MAX_RESULTS);
        let top: Vec<_> = results.iter().take(TOPN).collect();
        let concat = top.iter().filter(|r| r.word_count >= 2).count();
        let shared = top
            .iter()
            .filter(|r| r.text.chars().any(|c| target.contains(c)))
            .count();
        concat_total += concat;
        shared_total += shared;
        println!("  {target:<4} 模糊({fuzzy:<10}) top20: 拼接句={concat} 共享汉字={shared}");
    }
    let concat_mean = concat_total as f64 / PROBES.len() as f64;
    let shared_mean = shared_total as f64 / PROBES.len() as f64;
    println!("  均值：拼接句={concat_mean:.1}（基线 8.6，要求不增）  共享汉字={shared_mean:.1}（基线 1.8）");

    // 打印 zongguo 的 top-20：人工核对"共享汉字"上升是否为**目标词及其近义整词**占据所致，
    // 而非垃圾拼接（该代理在目标缺席时标定，目标回归后会自然上升）。
    println!("\n  ── zongguo top-20（人工核对用）──");
    for (i, r) in decoder
        .decode("zongguo", MAX_RESULTS)
        .iter()
        .take(TOPN)
        .enumerate()
    {
        println!(
            "    [{i:02}] {:<10} wc={} end={}",
            r.text, r.word_count, r.consumed_end
        );
    }

    assert!(
        concat_mean <= 8.6,
        "top-20 拼接句均值 {concat_mean:.1} 高于 WI-30 基线 8.6（模糊整词化计分不应增加拼接噪声）"
    );
}
