//! Lattice / Viterbi tests.

use super::*;

#[test]
fn collocation_uses_exact_pair_only() {
    let model = BigramModel::from_counts(&[("申请", "了", 8000), ("中国", "的", 4000)]);
    let (exact, seen) = collocation_ln(&model, "申请", "了");
    assert!(seen);
    let (phrase, phrase_seen) = collocation_ln(&model, "我申请", "了");
    assert!(!phrase_seen, "短语不再继承末尾词的搭配");
    assert!(
        exact > phrase,
        "见过的词对应高于未见短语，got {exact} vs {phrase}"
    );

    let (de, de_seen) = collocation_ln(&model, "北京大学", "的");
    let (dei, dei_seen) = collocation_ln(&model, "北京大学", "得");
    assert!(!de_seen && !dei_seen);
    assert!(
        de > dei,
        "词表里的「的」高于完全未登录的「得」，got 的={de} 得={dei}"
    );
}

use auri_lexical::dict_handle::DictHandle;
use auri_lexical::LexEntry;
use kernel::foundation::syllables::{build_syllable_trie, split_syllables};
use std::sync::Arc;

fn dict_of(entries: &[LexEntry]) -> Arc<DictHandle> {
    DictHandle::from_entries(entries.to_vec()).unwrap()
}

fn make_dict() -> (Arc<DictHandle>, tempfile::TempDir) {
    let rows = vec![
        ("wo", "我", 15000),
        ("ni", "你", 14000),
        ("hao", "好", 10000),
        ("shi", "是", 12000),
        ("de", "的", 15000),
        ("nihao", "你好", 9500),
        ("shijie", "世界", 5000),
        ("zhongguo", "中国", 8000),
        ("zhong", "中", 6000),
        ("guo", "国", 5000),
        ("beijing", "北京", 9000),
        ("guowuyuan", "国务院", 8800),
        ("shanghai", "上海", 8500),
        ("tianqi", "天气", 3000),
        ("men", "们", 11000),
        ("women", "我们", 9000),
        ("pi", "皮", 5000),
        ("ao", "袄", 4000),
        ("piao", "票", 8000),
        ("xian", "先", 7000),
        ("zai", "在", 8000),
        ("xianzai", "现在", 7500),
        ("jiang", "江", 7000),
        ("jiangsu", "江苏", 9000),
        ("jiangsusheng", "江苏省", 8800),
    ];
    let trie = build_syllable_trie();
    let entries: Vec<LexEntry> = rows
        .into_iter()
        .map(|(pinyin, text, freq)| {
            let lens: Vec<usize> = split_syllables(&trie, pinyin)
                .iter()
                .map(|s| s.len())
                .collect();
            LexEntry::new(pinyin, text, freq).with_syllables(&lens)
        })
        .collect();
    let handle = dict_of(&entries);
    let _tmp = tempfile::TempDir::new().unwrap();
    (handle, _tmp)
}

#[test]
fn shadow_first_char_alternatives_use_true_path_score() {
    let trie = build_syllable_trie();
    let entries = vec![
        LexEntry::new("ai", "唉", 100).with_syllables(&[2]),
        LexEntry::new("ai", "爱", 90).with_syllables(&[2]),
        LexEntry::new("huabing", "滑冰", 80).with_syllables(&[2, 4]),
    ];
    let dict = dict_of(&entries);
    let bigram = BigramModel::from_counts(&[("唉", "滑冰", 1), ("爱", "滑冰", 5)]);
    let mut config = DecodeConfig::default();
    config.capture_words = true;
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_bigram(&bigram)
        .with_config(config);
    let results = decoder.decode("aihuabing", 8);
    let top = results
        .iter()
        .find(|result| result.text == "唉滑冰")
        .or_else(|| results.first())
        .expect("fixture path");
    let alternatives = decoder.shadow_first_char_alternatives(top, "ai", 0, 8);
    let alt = alternatives
        .iter()
        .find(|alternative| alternative.text == "爱滑冰")
        .expect("爱滑冰 alternative");
    assert_eq!(alt.words, ["爱", "滑冰"]);
    assert_eq!(alt.score.seen_transitions, 1);
    assert!(alt.legacy_score <= top.score);
}

#[test]
fn true_alternative_score_without_bigram_keeps_legacy() {
    let trie = build_syllable_trie();
    let entries = vec![
        LexEntry::new("ai", "唉", 100).with_syllables(&[2]),
        LexEntry::new("ai", "爱", 90).with_syllables(&[2]),
        LexEntry::new("huabing", "滑冰", 80).with_syllables(&[2, 4]),
    ];
    let dict = dict_of(&entries);
    let mut config = DecodeConfig::default();
    config.capture_words = true;
    config.true_alternative_score = true;
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_config(config);
    let results = decoder.decode("aihuabing", 8);
    let top = results.first().expect("fixture path");
    let alt = decoder
        .synthesize_first_char_alts(top, "ai", 0, 8)
        .into_iter()
        .find(|result| result.text != top.text)
        .expect("legacy alternative");
    assert!((alt.score - (top.score - 1e-3)).abs() < 1e-12);
}

#[test]
fn true_alternative_score_activates_unified_base_score() {
    let trie = build_syllable_trie();
    let entries = vec![
        LexEntry::new("ai", "唉", 100).with_syllables(&[2]),
        LexEntry::new("ai", "爱", 90).with_syllables(&[2]),
        LexEntry::new("huabing", "滑冰", 80).with_syllables(&[2, 4]),
    ];
    let dict = dict_of(&entries);
    let bigram = BigramModel::from_counts(&[("唉", "滑冰", 1), ("爱", "滑冰", 5)]);
    let mut legacy_cfg = DecodeConfig::default();
    legacy_cfg.capture_words = true;
    let legacy = ViterbiDecoder::new(&*dict, &trie)
        .with_bigram(&bigram)
        .with_config(legacy_cfg);
    let legacy_results = legacy.decode("aihuabing", 8);
    let top = legacy_results
        .iter()
        .find(|result| result.text == "唉滑冰")
        .or_else(|| legacy_results.first())
        .expect("fixture path");
    let expected = legacy
        .shadow_first_char_alternatives(top, "ai", 0, 8)
        .into_iter()
        .find(|alternative| alternative.text == "爱滑冰")
        .expect("shadow alternative")
        .score;

    let mut true_cfg = DecodeConfig::default();
    true_cfg.capture_words = true;
    true_cfg.true_alternative_score = true;
    let production = ViterbiDecoder::new(&*dict, &trie)
        .with_bigram(&bigram)
        .with_config(true_cfg);
    let alt = production
        .synthesize_first_char_alts(top, "ai", 0, 8)
        .into_iter()
        .find(|result| result.text == "爱滑冰")
        .expect("true-scored alternative");
    assert!(
        (alt.score - expected.rank_ln).abs() < 1e-9,
        "{alt:?} vs {expected:?}"
    );
    assert_eq!(alt.words, ["爱", "滑冰"]);
}

fn raw(p: &str, t: &str, f: u16) -> LexEntry {
    LexEntry::new(p, t, f)
}

#[test]
fn test_single_syllable_decode() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("wo", 5);
    assert!(!results.is_empty());
    assert_eq!(results[0].text, "我");
}

/// 单音节必须按词频出常用字：束残片不得把生僻字抬到「有」前面。
#[test]
fn atomic_you_ranks_common_char_first() {
    let entries = vec![
        raw("you", "鄾", 17_575),
        raw("you", "有", 54_157),
        raw("you", "又", 46_672),
        raw("you", "由", 44_518),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("you", 512);
    assert_eq!(
        results[0].text,
        "有",
        "top={:?}",
        results.iter().take(5).map(|r| &r.text).collect::<Vec<_>>()
    );
    let pos_rare = results.iter().position(|r| r.text == "鄾");
    assert!(pos_rare.is_some_and(|i| i > 0), "鄾 不得居首");
}

/// 回归：上下文 + bigram 不得把原子音节同音档的词频序打翻。
///
/// 根因：注入时若保留 DP 的 `λ·backoff(prefix,字)`，束内「有」带惩罚、
/// 束外补进的「鄾」却是纯 unigram → 生僻字占满首页。
#[test]
fn atomic_you_keeps_frequency_order_under_prefix_bigram() {
    let entries = vec![
        raw("you", "鄾", 17_575),
        raw("you", "櫾", 17_000),
        raw("you", "有", 54_157),
        raw("you", "又", 46_672),
        raw("you", "由", 44_518),
        raw("you", "右", 35_033),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let bg = crate::ngram::BigramModel::from_counts(&[("最大", "耗时", 9000)]);
    let ctx = ["最大".to_string(), "耗时".to_string()];
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_bigram(&bg)
        .with_context(&ctx);
    let results = decoder.decode("you", 32);
    let top: Vec<&str> = results.iter().take(6).map(|r| r.text.as_str()).collect();
    assert_eq!(top[0], "有", "top={top:?}");
    assert!(
        top.iter().position(|t| *t == "鄾").is_none_or(|i| i > 2),
        "鄾 不得挤进前三：{top:?}"
    );
    let pos_you = results.iter().position(|r| r.text == "有").unwrap();
    let pos_you2 = results.iter().position(|r| r.text == "又").unwrap();
    let pos_you3 = results.iter().position(|r| r.text == "由").unwrap();
    assert!(
        pos_you < pos_you2 && pos_you2 < pos_you3,
        "词频序 top={top:?}"
    );
}

/// `zh` 的单字档不看束宽，也不看上文二元把哪一个字抬起来。
///
/// `per_initial = 1`，前缀补全最多 16 条。第 17 个字只能来自束后的词频档。
/// 上文把最低频字记成已见搭配时，加成必须盖不住词频差，「这」仍在「只」前面。
#[test]
fn open_initial_chars_follow_frequency_not_the_beam() {
    let mut entries = vec![
        raw("zhe", "这", 50_000),
        raw("zhe", "只", 40_000),
        raw("zhe", "中", 30_000),
        raw("zhege", "这个", 45_000),
    ];
    let mut rare = String::new();
    for i in 0..17 {
        let ch = char::from_u32(0x4E00 + i).unwrap().to_string();
        let freq = 2_000 - i * 40;
        if i + 1 == 17 {
            rare = ch.clone();
        }
        entries.push(raw("zhe", &ch, freq as u16));
    }
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let bg = crate::ngram::BigramModel::from_counts(&[("最大", rare.as_str(), 9_000)]);
    let ctx = ["最大".to_string()];
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_abbreviation(AbbrevDecodeConfig {
            per_initial: 1,
            ..AbbrevDecodeConfig::default()
        })
        .with_bigram(&bg)
        .with_context(&ctx);
    let results = decoder.decode("zh", 40);
    let singles: Vec<&str> = results
        .iter()
        .filter(|r| r.text.chars().count() == 1)
        .map(|r| r.text.as_str())
        .collect();
    assert!(
        singles.len() >= 20,
        "束后单字档应超过前缀补全的 16 条，got {}",
        singles.len()
    );
    let pos = |text: &str| singles.iter().position(|t| *t == text);
    assert!(
        pos("这") < pos("只") && pos("只") < pos("中"),
        "词频序 singles={singles:?}"
    );
    assert!(
        pos(rare.as_str()).is_some_and(|i| i > 2),
        "已见生僻字不得靠二元回退占前三：{singles:?}"
    );
    assert!(
        results.iter().any(|r| r.text == "这个"),
        "词组仍在窗口里: {:?}",
        results
            .iter()
            .map(|r| r.text.as_str())
            .take(8)
            .collect::<Vec<_>>()
    );
}

/// 单音节同音字超过束宽时仍要进候选。页窗和 beam 都曾把 static store 截在大约 48 条。
#[test]
fn single_syllable_keeps_homophones_past_beam() {
    let count: usize = 80;
    let entries: Vec<LexEntry> = (0..count)
        .map(|i| {
            let ch = char::from_u32(0x4E00 + i as u32).unwrap();
            raw("shen", &ch.to_string(), (count - i) as u16)
        })
        .collect();
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("shen", 512);
    let chars: std::collections::HashSet<&str> = results
        .iter()
        .filter(|r| r.text.chars().count() == 1)
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(chars.len(), count, "同音字应全部进候选");
    let rarest = char::from_u32(0x4E00 + count as u32 - 1)
        .unwrap()
        .to_string();
    assert!(chars.contains(rarest.as_str()), "最低频字也应在列");
}

#[test]
fn sentence_path_records_first_word_span() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("nihaoshijie", 20);
    let sentence = results
        .iter()
        .find(|r| r.text == "你好世界")
        .expect("你好|世界");
    assert!(sentence.word_count > 1, "wc {}", sentence.word_count);
    assert_eq!(sentence.head_end, "nihao".len());
    assert_eq!(sentence.head_chars, 2);
    assert_eq!(sentence.consumed_end, "nihaoshijie".len());
}

#[test]
fn tier2_incremental_matches_full() {
    // A12 差分全等：尾删增量 == 全量逐项一致（Tier2 正确性底线）
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    // 全量基线：nihao → niha（尾删）
    let (_r0, cache0) = decoder.decode_with_cache("nihao", 5);
    let (full, _c1) = decoder.decode_with_cache("niha", 5);

    // 增量：从 nihao 缓存尾删到 niha
    let inc = decoder.decode_incremental("niha", &cache0, 5);
    assert!(inc.is_some(), "尾删场景应可增量");
    let (inc_results, _ci) = inc.unwrap();

    assert_eq!(inc_results.len(), full.len(), "结果数应一致");
    for (a, b) in inc_results.iter().zip(full.iter()) {
        assert_eq!(a.text, b.text, "文本全等");
        assert_eq!(a.syllable_count, b.syllable_count);
        assert_eq!(a.source, b.source);
        assert!(
            (a.score - b.score).abs() < 1e-9,
            "得分全等：{} vs {}",
            a.score,
            b.score
        );
    }

    // 非前缀（不相关缓存）→ None（升级全量）
    let cache_a = decoder.decode_with_cache("shijie", 5).1;
    assert!(decoder.decode_incremental("nihao", &cache_a, 5).is_none());
}

#[test]
fn tier2_incremental_multi_backspace() {
    // A12：多级尾删——可增量时必须与全量全等（边界数变化时允许 None 回退）
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    let (_, cache) = decoder.decode_with_cache("zhongguo", 5);
    for shorter in ["zhonggu", "zhong", "zho"] {
        let (full, _) = decoder.decode_with_cache(shorter, 5);
        if let Some((inc_results, _)) = decoder.decode_incremental(shorter, &cache, 5) {
            assert_eq!(inc_results.len(), full.len(), "{shorter} 结果数一致");
            for (a, b) in inc_results.iter().zip(full.iter()) {
                assert_eq!(a.text, b.text, "{shorter} 文本全等");
                assert!((a.score - b.score).abs() < 1e-9, "{shorter} 得分全等");
            }
        }
    }
}

fn assert_sentence_eq(inc: &[SentenceResult], full: &[SentenceResult], label: &str) {
    assert_eq!(inc.len(), full.len(), "{label} 结果数");
    for (a, b) in inc.iter().zip(full.iter()) {
        assert_eq!(a.text, b.text, "{label} text");
        assert_eq!(a.source, b.source, "{label} source");
        assert_eq!(a.syllable_count, b.syllable_count, "{label} syl");
        assert_eq!(a.word_count, b.word_count, "{label} wc");
        assert_eq!(a.consumed_end, b.consumed_end, "{label} consumed");
        assert!(
            (a.score - b.score).abs() < 1e-9,
            "{label} score {} vs {}",
            a.score,
            b.score
        );
    }
}

#[test]
fn append_incremental_stepwise_matches_full() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    // 残键延长且旧终点常仍为边界：xian → xianz → …
    let mut cache = decoder.decode_with_cache("xian", 5).1;
    let mut reused = 0usize;
    for next in ["xianz", "xianza", "xianzai"] {
        let (full, _) = decoder.decode_with_cache(next, 5);
        let (attempt, out) = decoder.decode_append_incremental(next, &cache, 5);
        match (attempt, out) {
            (AppendAttempt::Reused { rebuild_from }, Some((inc, new_cache))) => {
                let old_final = cache.old_final_column();
                assert_eq!(
                    rebuild_from, old_final,
                    "{next}: topology-stable ⇒ rebuild_from == old_final"
                );
                let rebuilt = new_cache.column_count() - rebuild_from;
                assert!(
                    rebuilt == 1 || rebuilt == 2,
                    "{next}: rebuilt_columns={rebuilt}"
                );
                assert_sentence_eq(&inc, &full, next);
                cache = new_cache;
                reused += 1;
            }
            (AppendAttempt::Fallback(_), None) => {
                cache = decoder.decode_with_cache(next, 5).1;
            }
            other => panic!("{next}: unexpected {other:?}"),
        }
    }
    assert!(reused >= 1, "expected at least one Reused step on xian*");
}

#[test]
fn append_incremental_topology_change_falls_back() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let (_, cache) = decoder.decode_with_cache("n", 5);
    let (attempt, out) = decoder.decode_append_incremental("ni", &cache, 5);
    // n→ni 常重排边界（|P| 不再同列）；前缀列 0..old_final-1 仍可复用并重建末列
    assert!(
        matches!(
            attempt,
            AppendAttempt::Fallback(AppendFallbackReason::PrefixNotReusable)
                | AppendAttempt::Reused { .. }
        ),
        "got {attempt:?}"
    );
    if let AppendAttempt::Reused { .. } = attempt {
        let (inc, _) = out.unwrap();
        let (full, _) = decoder.decode_with_cache("ni", 5);
        assert_sentence_eq(&inc, &full, "ni");
    }
}

/// 辅音残键被后继元音吸收（…sh → …sha）时，|P| 不再占据旧末列，
/// 但 0..old_final-1 拓扑未变：必须 Reused 且与全量观测等价。
#[test]
fn append_incremental_terminal_merge_reuses_prefix_columns() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    let mut reused_merges = 0usize;
    for (prev_py, next_py) in [
        ("xianz", "xianza"),
        ("zhonggu", "zhonggua"),
        ("shangh", "shanghai"),
    ] {
        let (full, _) = decoder.decode_with_cache(next_py, 5);
        let (_, cache) = decoder.decode_with_cache(prev_py, 5);
        let old_final = cache.old_final_column();
        let (attempt, out) = decoder.decode_append_incremental(next_py, &cache, 5);
        match (attempt, out) {
            (AppendAttempt::Reused { rebuild_from }, Some((inc, _))) => {
                assert_eq!(
                    rebuild_from, old_final,
                    "{prev_py}→{next_py}: stable prefix ⇒ rebuild_from == old_final"
                );
                assert_sentence_eq(&inc, &full, next_py);
                reused_merges += 1;
            }
            (AppendAttempt::Fallback(reason), None) => {
                panic!("{prev_py}→{next_py}: expected Reused, got Fallback({reason:?})");
            }
            other => panic!("{prev_py}→{next_py}: unexpected {other:?}"),
        }
    }
    assert!(reused_merges >= 2, "expected terminal-merge reuse hits");
}

#[test]
fn append_incremental_old_final_forced_even_if_prefix_topology_stable() {
    // OldFinalColumnInvariant：certificate 拓扑可宽于 old_final，仍须 rebuild_from == old_final
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    let (_, cache) = decoder.decode_with_cache("xian", 5);
    let old_final = cache.old_final_column();
    let (attempt, out) = decoder.decode_append_incremental("xianz", &cache, 5);
    let AppendAttempt::Reused { rebuild_from } = attempt else {
        panic!("expected Reused, got {attempt:?}");
    };
    assert_eq!(rebuild_from, old_final);
    let (inc, _) = out.expect("append output");
    let (full, _) = decoder.decode_with_cache("xianz", 5);
    assert_sentence_eq(&inc, &full, "xianz");
}

#[test]
fn append_incremental_rejects_non_letter_suffix() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let (_, cache) = decoder.decode_with_cache("nihao", 5);
    let (attempt, out) = decoder.decode_append_incremental("nihao1", &cache, 5);
    assert!(matches!(
        attempt,
        AppendAttempt::Fallback(AppendFallbackReason::InvalidAppendInput)
    ));
    assert!(out.is_none());
    let (attempt2, _) = decoder.decode_append_incremental("nihao-", &cache, 5);
    assert!(matches!(
        attempt2,
        AppendAttempt::Fallback(AppendFallbackReason::InvalidAppendInput)
    ));
}

/// 质量下限是正常一句，不是半句。21 字节 / 12 音节仍增量；
/// 第 13 个音节或第 41 个字节才整段刷新。
#[test]
fn append_incremental_quality_floor_waits_for_a_sentence() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    let sentence = "xuexiqiongkurendekuai";
    let (_, cache) = decoder.decode_with_cache(&sentence[..sentence.len() - 1], 5);
    let (attempt, _) = decoder.decode_append_incremental(sentence, &cache, 5);
    assert!(
        !matches!(
            attempt,
            AppendAttempt::Fallback(AppendFallbackReason::LongInputQualityFloor)
        ),
        "21 字节、7 音节仍在一句之内: {attempt:?}"
    );

    let twelve = "ni".repeat(12);
    let (_, cache) = decoder.decode_with_cache(&twelve[..twelve.len() - 1], 5);
    let (attempt, _) = decoder.decode_append_incremental(&twelve, &cache, 5);
    assert!(
        !matches!(
            attempt,
            AppendAttempt::Fallback(AppendFallbackReason::LongInputQualityFloor)
        ),
        "12 音节仍走增量: {attempt:?}"
    );

    let thirteen = "ni".repeat(13);
    let (_, cache) = decoder.decode_with_cache(&thirteen[..thirteen.len() - 1], 5);
    let (attempt, out) = decoder.decode_append_incremental(&thirteen, &cache, 5);
    assert_eq!(
        attempt,
        AppendAttempt::Fallback(AppendFallbackReason::LongInputQualityFloor)
    );
    assert!(out.is_none());

    let long_bytes = "zhuang".repeat(7);
    let (_, cache) = decoder.decode_with_cache(&long_bytes[..long_bytes.len() - 1], 5);
    let (attempt, out) = decoder.decode_append_incremental(&long_bytes, &cache, 5);
    assert_eq!(
        attempt,
        AppendAttempt::Fallback(AppendFallbackReason::LongInputQualityFloor)
    );
    assert!(out.is_none());
}

#[test]
fn append_incremental_random_prefixes_match_full() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let corpus = [
        "nihao", "zhongguo", "xianzai", "shanghai", "tianqi", "women",
    ];
    for s in corpus {
        let mut cache = decoder.decode_with_cache(&s[..1], 5).1;
        for end in 2..=s.len() {
            let prefix = &s[..end];
            if !prefix.as_bytes().iter().all(|b| b.is_ascii_alphabetic()) {
                continue;
            }
            let (full, _) = decoder.decode_with_cache(prefix, 5);
            let (attempt, out) = decoder.decode_append_incremental(prefix, &cache, 5);
            match (attempt, out) {
                (AppendAttempt::Reused { .. }, Some((inc, new_cache))) => {
                    assert_sentence_eq(&inc, &full, prefix);
                    cache = new_cache;
                }
                (AppendAttempt::Fallback(_), None) => {
                    // 回退全量后继续链式缓存
                    cache = decoder.decode_with_cache(prefix, 5).1;
                }
                other => panic!("{prefix}: unexpected {other:?}"),
            }
        }
    }
}

#[test]
fn test_append_incremental_matches_full_with_prefix_word() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_prefix_word(Some("我们"));
    let s = "xianzainiangongzuo";
    let mut cache = decoder.decode_with_cache(&s[..1], 5).1;
    for end in 2..=s.len() {
        let prefix = &s[..end];
        let (full, _) = decoder.decode_with_cache(prefix, 5);
        let (attempt, out) = decoder.decode_append_incremental(prefix, &cache, 5);
        match (attempt, out) {
            (AppendAttempt::Reused { .. }, Some((inc, new_cache))) => {
                assert_sentence_eq(&inc, &full, prefix);
                cache = new_cache;
            }
            (AppendAttempt::Fallback(_), None) => {
                cache = decoder.decode_with_cache(prefix, 5).1;
            }
            other => panic!("{prefix}: unexpected {other:?}"),
        }
    }
}

#[test]
fn test_backspace_incremental_matches_full_with_prefix_word() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_prefix_word(Some("中国"));
    let s = "jiangsushengkunshanshiyushanzheng";
    let mut cache = decoder.decode_with_cache(s, 5).1;
    // 模拟用户连续按退格键截断拼音
    for len in (2..s.len()).rev() {
        let shorter = &s[..len];
        let (full, _) = decoder.decode_with_cache(shorter, 5);
        if let Some((inc, new_cache)) = decoder.decode_incremental(shorter, &cache, 5) {
            assert_sentence_eq(&inc, &full, shorter);
            cache = new_cache;
        } else {
            // 拓扑边界改变时允许回退全量，保证缓存更新
            cache = decoder.decode_with_cache(shorter, 5).1;
        }
    }
}

#[test]
fn test_long_sentence_whole_seeded_from_delta() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let mut delta = DeltaLayer::new();
    let long_py = "jiangsushengkunshanshiyushanzheng";
    let long_txt = "江苏省昆山市玉山镇";
    // 整句整词种子只认**已转正**的用户词；暂存词不参与候选生成（见 DeltaLayer::staged_entries）。
    delta.insert(long_py, long_txt, 2000);

    let decoder = ViterbiDecoder::new(&*dict, &trie).with_delta(&delta);
    let results = decoder.decode(long_py, 5);
    assert!(!results.is_empty(), "decode results should not be empty");
    let top = &results[0];
    assert_eq!(
        top.text, long_txt,
        "candidate 1 must be seeded long sentence"
    );
    assert_eq!(top.consumed_end, long_py.len());

    // 测试增量追加路径同样能召回该整句种子
    let cache = decoder
        .decode_with_cache(&long_py[..long_py.len() - 1], 5)
        .1;
    let (attempt, out) = decoder.decode_append_incremental(long_py, &cache, 5);
    if let (AppendAttempt::Reused { .. }, Some((inc, _))) = (attempt, out) {
        assert_eq!(inc[0].text, long_txt);
    } else {
        let (full, _) = decoder.decode_with_cache(long_py, 5);
        assert_eq!(full[0].text, long_txt);
    }
}

/// 生产词典：长串逐字母追加。
///
/// 门禁：`Reused` 路径 P95 < 50ms；命中率须过半（拓扑变化时允许 Fallback 全量）。
#[test]
#[ignore = "需词库：设置 AURI_LEXICON_ROOT，或把发布放到 data/lexicons/pinyin"]
fn append_incremental_long_string_p95_under_50ms() {
    // 走既有解析链（`AURI_LEXICON_ROOT` → 仓库 `data/lexicons` 向上探测），
    // 使本地用 /tmp 产物即可启用（不再硬编码单一仓库路径）。
    let dir = auri_lexical::dict_handle::resolve_pinyin_dict_path()
        .expect("no lexicon (set AURI_LEXICON_ROOT)");
    let dict = DictHandle::open(&dir).expect("open production dict");
    let trie = build_syllable_trie();
    let decoder =
        ViterbiDecoder::new(&dict, &trie).with_abbreviation(AbbrevDecodeConfig::default());
    let input = "xianzainiangongzuodehenkaixin";
    let _ = decoder.decode_with_cache("nihao", 9);
    let mut cache = decoder.decode_with_cache(&input[..1], 9).1;
    let mut reused_ms = Vec::new();
    let mut fallback_ms = Vec::new();
    for end in 2..=input.len() {
        let prefix = &input[..end];
        let t0 = std::time::Instant::now();
        let (attempt, out) = decoder.decode_append_incremental(prefix, &cache, 9);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        match (attempt, out) {
            (AppendAttempt::Reused { .. }, Some((_, new_cache))) => {
                reused_ms.push(ms);
                cache = new_cache;
            }
            _ => {
                let t1 = std::time::Instant::now();
                cache = decoder.decode_with_cache(prefix, 9).1;
                fallback_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
                let _ = ms; // certificate cost already sunk
            }
        }
    }
    let total = reused_ms.len() + fallback_ms.len();
    let rate = reused_ms.len() as f64 / total as f64;
    reused_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let last = reused_ms.len().saturating_sub(1);
    let p50 = reused_ms.get(reused_ms.len() / 2).copied().unwrap_or(0.0);
    let p95 = reused_ms
        .get((((reused_ms.len() as f64) * 0.95) as usize).min(last))
        .copied()
        .unwrap_or(0.0);
    let p99 = reused_ms
        .get((((reused_ms.len() as f64) * 0.99) as usize).min(last))
        .copied()
        .unwrap_or(0.0);
    eprintln!(
        "append reused={} fallback={} rate={rate:.2} P50={p50:.2}ms P95={p95:.2}ms P99={p99:.2}ms",
        reused_ms.len(),
        fallback_ms.len()
    );
    assert!(rate >= 0.5, "append reuse rate must be ≥50%, got {rate:.2}");
    assert!(
        !reused_ms.is_empty() && p95 < 50.0,
        "reused-path P95 must be <50ms, got {p95:.2}ms (P50={p50:.2} P99={p99:.2})"
    );
}

/// 生产词典：长句 20~40 字符全量与增量延迟基准压测
#[test]
#[ignore = "需词库：设置 AURI_LEXICON_ROOT，或把发布放到 data/lexicons/pinyin"]
fn benchmark_long_sentence_20_to_40_chars_latency() {
    // 走既有解析链（`AURI_LEXICON_ROOT` → 仓库 `data/lexicons` 向上探测），
    // 使本地用 /tmp 产物即可启用（不再硬编码单一仓库路径）。
    let dir = auri_lexical::dict_handle::resolve_pinyin_dict_path()
        .expect("no lexicon (set AURI_LEXICON_ROOT)");
    let dict = DictHandle::open(&dir).expect("open production dict");
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);

    let test_sentences = [
        "jiangsushengkunshanshiyushanzheng",  // 32 chars
        "xianzainiangongzuodehenkaixin",      // 28 chars
        "beijingshihaidianquzhongguancunnan", // 34 chars
    ];

    for &sentence in &test_sentences {
        // 预热词典页缓存
        let _ = decoder.decode_with_cache("nihao", 5);

        // 1. 全量解码基准
        let t0 = std::time::Instant::now();
        let (results, cache) = decoder.decode_with_cache(sentence, 5);
        let full_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(!results.is_empty());
        eprintln!(
            "Sentence: {} (len={}) Full decode: {:.2}ms",
            sentence,
            sentence.len(),
            full_ms
        );
        // 首次全量解码在发布模式下要求有界控制（长串 < 350ms，且增量 < 15ms）
        assert!(full_ms < 350.0, "长串首次全量解码超时: {:.2}ms", full_ms);

        // 2. 逐字符增量回退（退格压测）
        let mut cur_cache = cache;
        let mut inc_times = Vec::new();
        for len in (10..sentence.len()).rev() {
            let sub = &sentence[..len];
            let t_sub = std::time::Instant::now();
            if let Some((_inc, next_c)) = decoder.decode_incremental(sub, &cur_cache, 5) {
                let inc_ms = t_sub.elapsed().as_secs_f64() * 1000.0;
                inc_times.push(inc_ms);
                cur_cache = next_c;
            } else {
                cur_cache = decoder.decode_with_cache(sub, 5).1;
            }
        }
        if !inc_times.is_empty() {
            inc_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let p95 = inc_times[(inc_times.len() as f64 * 0.95) as usize];
            let p50 = inc_times[inc_times.len() / 2];
            eprintln!(
                "Sentence: {} Incremental Backspace P50: {:.2}ms, P95: {:.2}ms",
                sentence, p50, p95
            );
            assert!(p95 < 50.0, "退格增量 P95 耗时超标: {:.2}ms", p95);
        }
    }
}

#[test]
fn test_multi_syllable_decode() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("nihao", 5);
    // 长词"你好"应排在单字组合"你"+"好"前面
    assert!(!results.is_empty());
    // 由于长词优先，"你好"应得分最高
    assert!(results.iter().any(|r| r.text == "你好"));
}

#[test]
fn whole_word_keeps_first_syllable_chars_for_partial_commit() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("nihao", 20);
    assert_eq!(results[0].text, "你好");
    assert!(results.iter().all(|r| r.word_count == 1));
    let words_end = results
        .iter()
        .position(|r| r.text.chars().count() == 1)
        .expect("首字应排在同音词之后");
    assert!(results[..words_end].iter().all(|r| r.consumed_end == 5));
    let ni = results.iter().find(|r| r.text == "你").expect("你");
    assert_eq!(ni.consumed_end, 2);
}

#[test]
fn whole_word_keeps_prefix_ladder_then_first_chars() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("jiangsusheng", 20);
    let full = results
        .iter()
        .position(|r| r.text == "江苏省")
        .expect("江苏省");
    let prefix = results.iter().position(|r| r.text == "江苏").expect("江苏");
    let head = results.iter().position(|r| r.text == "江").expect("江");
    assert!(full < prefix && prefix < head);
    assert_eq!(results[prefix].consumed_end, "jiangsu".len());
    assert_eq!(results[head].consumed_end, "jiang".len());
    assert!(results[..prefix]
        .iter()
        .all(|r| r.consumed_end == "jiangsusheng".len()));
    assert!(results[prefix..head]
        .iter()
        .all(|r| r.text.chars().count() >= 2 && r.consumed_end < "jiangsusheng".len()));
}

#[test]
fn test_word_length_priority() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("zhongguo", 5);
    // "中国"(2字) 应比 "中"(1字) 得分更高
    assert!(!results.is_empty());
    let first = &results[0].text;
    // 长词应有更高得分
    println!("Top result: '{}' (score={:.2})", first, results[0].score);
    for r in &results {
        println!("  '{}' score={:.2}", r.text, r.score);
    }
}

#[test]
fn test_with_bigram_model() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let bigram = BigramModel::from_counts(&[("我", "是", 8500)]);
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_bigram(&bigram);

    let results = decoder.decode("woshi", 5);
    assert!(!results.is_empty());
    // Bigram 模型中有 "我"→"是" 的高概率
    println!(
        "Viterbi+bg: {:?}",
        results.iter().map(|r| &r.text).collect::<Vec<_>>()
    );
}

/// 束宽为 1 时，中频整词必须留在列里。高频单字拼接会少付几项负的一元分，
/// 未见词界罚把这条拼接挡在整词后面。
#[test]
fn unseen_boundary_keeps_compound_ahead_of_char_salad() {
    let entries = vec![
        raw("mo", "模", 60_000),
        raw("xing", "型", 60_000),
        raw("she", "设", 60_000),
        raw("ji", "计", 60_000),
        raw("shi", "师", 60_000),
        raw("moxing", "模型", 800),
        raw("shejishi", "设计师", 800),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let bigram = BigramModel::from_counts(&[("无关", "搭配", 10)]);
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_bigram(&bigram)
        .with_config(DecodeConfig {
            capture_words: false,
            beam_width: 1,
            ..DecodeConfig::default()
        });
    let results = decoder.decode("moxingshejishi", 8);
    let top: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("模型设计师"),
        "{top:?}"
    );
    assert_eq!(results[0].word_count, 2);
    assert!(
        results
            .iter()
            .all(|r| r.text != "模型设计师" || r.word_count == 2),
        "五字拼接不得作为另一条整句留下: {top:?}"
    );
    assert!(results
        .iter()
        .all(|r| r.word_count < 4 || r.consumed_end < "moxingshejishi".len()));
}

/// 同一起点已有更长音节时，不为 `a`/`o`/`e` 发边。`ji|a|o` 进不了束；
/// `jiao|zhun`、`ji|ao`、隔音 `a'o`、以及并不能回更长音节的句末「啊」仍在。
#[test]
fn absorbed_bare_vowel_edge_is_not_in_the_lattice() {
    let entries = vec![
        raw("jiao", "校", 40_000),
        raw("zhun", "准", 40_000),
        raw("jiaozhun", "校准", 8_000),
        raw("ji", "及", 50_000),
        raw("a", "啊", 50_000),
        raw("o", "哦", 50_000),
        raw("ao", "奥", 20_000),
        raw("wo", "我", 40_000),
        raw("fang", "方", 30_000),
        raw("an", "案", 30_000),
        raw("fan", "翻", 30_000),
        raw("gan", "干", 30_000),
        raw("fangan", "方案", 20_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("jiaozhun", 16);
    let top: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        results.iter().any(|r| r.text == "校准"),
        "整词应在: {top:?}"
    );
    assert!(
        results.iter().all(|r| r.text != "及啊哦准"),
        "极端零声母切分不得进候选: {top:?}"
    );
    assert!(
        results.iter().all(|r| !span_in(&r.syllable_ends, 2, 3)),
        "被 ao 吸收的 a 不得成为边: {top:?}"
    );
    let alt_entries: Vec<LexEntry> = entries
        .iter()
        .filter(|e| e.text != "校" && e.text != "校准")
        .cloned()
        .collect();
    let alt_dict = dict_of(&alt_entries);
    let alt = ViterbiDecoder::new(&alt_dict, &trie);
    let alt_results = alt.decode("jiaozhun", 16);
    assert!(
        alt_results.iter().any(|r| r.text == "及奥准"),
        "ji|ao|zhun 应留在图里: {:?}",
        alt_results
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        alt_results
            .iter()
            .all(|r| r.text != "及啊哦准" && !span_in(&r.syllable_ends, 2, 3)),
        "去掉整词后仍不得走出被吸收的 a: {:?}",
        alt_results
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
    let forced = decoder.decode("a'o", 8);
    assert!(
        forced.iter().any(|r| r.text == "啊哦"),
        "隔音硬切仍应切开: {:?}",
        forced.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let woa = decoder.decode("woa", 8);
    assert!(
        woa.iter().any(|r| r.text == "我啊"),
        "句末不能并进更长音节的「啊」仍应保留: {:?}",
        woa.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let fangan = decoder.decode("fangan", 8);
    assert!(
        fangan.iter().any(|r| r.text == "方案" || r.text == "翻干"),
        "普通歧义切分仍应保留: {:?}",
        fangan.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

fn span_in(ends: &[usize], start: usize, end: usize) -> bool {
    let mut prev = 0usize;
    for &bound in ends {
        if prev == start && bound == end {
            return true;
        }
        prev = bound;
    }
    false
}

/// 「中古」只依赖 `zhong|gu` 这条边。后面的 `o` 没有单字词条也不影响前缀。
#[test]
fn zhonggu_prefix_does_not_need_a_following_o_word() {
    let entries = vec![
        raw("zhong", "中", 40_000),
        raw("gu", "古", 30_000),
        raw("zhonggu", "中古", 20_000),
        raw("ren", "人", 40_000),
        raw("min", "民", 30_000),
        raw("zhongguo", "中国", 50_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("zhongguorenmin", 40);
    let hit = results.iter().find(|r| r.text == "中古");
    assert!(
        hit.is_some(),
        "中古应在阶梯上: {:?}",
        results
            .iter()
            .map(|r| (r.text.as_str(), r.consumed_end))
            .take(12)
            .collect::<Vec<_>>()
    );
    assert_eq!(hit.unwrap().consumed_end, 7);
}

/// 见过的搭配不为每个词界付罚。多词句应高于更短的未见粘合。
#[test]
fn seen_collocation_beats_shorter_unseen_glue() {
    let entries = vec![
        raw("wo", "我", 40_000),
        raw("shi", "是", 40_000),
        raw("yige", "一个", 30_000),
        raw("zhongguoren", "中国人", 35_000),
        raw("woshiyige", "我是一个", 8_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let bigram = BigramModel::from_counts(&[
        ("我", "是", 50_000),
        ("是", "一个", 40_000),
        ("一个", "中国人", 40_000),
    ]);
    let decoder = ViterbiDecoder::new(&dict, &trie).with_bigram(&bigram);
    let results = decoder.decode("woshiyigezhongguoren", 8);
    let top: Vec<String> = results
        .iter()
        .map(|r| format!("{}(wc={})", r.text, r.word_count))
        .collect();
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("我是一个中国人"),
        "{top:?}"
    );
    assert!(
        results[0].word_count >= 3,
        "见过的多词切分不得输给更短的未见粘合: {top:?}"
    );
}

#[test]
fn seen_credit_does_not_split_nihao() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("nihao", 5);
    let shown: Vec<_> = results
        .iter()
        .map(|r| format!("{}(wc={})", r.text, r.word_count))
        .collect();
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("你好"),
        "{shown:?}"
    );
    assert_eq!(results[0].word_count, 1, "{shown:?}");
}

/// 没有搭配模型时，同一切分上的同音词只差词库词频。
#[test]
fn same_word_count_homophones_follow_lexicon_frequency_without_model() {
    fn score_for(middle: &str, freq: u16) -> f64 {
        let entries = vec![
            raw("laoban", "老板", 40_000),
            raw("ai", middle, freq),
            raw("huabing", "滑冰", 30_000),
        ];
        let dict = dict_of(&entries);
        let trie = build_syllable_trie();
        let decoder = ViterbiDecoder::new(&dict, &trie);
        let results = decoder.decode("laobanaihuabing", 4);
        let hit = results
            .iter()
            .find(|r| r.consumed_end == "laobanaihuabing".len() && r.text.contains(middle))
            .unwrap_or_else(|| {
                panic!(
                    "{middle}: {:?}",
                    results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
                )
            });
        hit.score
    }
    let ai = score_for("唉", 42_000);
    let love = score_for("爱", 27_000);
    assert!(ai > love, "无模型时高频同音字应更高，唉={ai} 爱={love}");
}

#[test]
fn test_with_context_bonus() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let context = vec!["北京".to_string(), "上海".to_string()];
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_context(&context);

    // "上海" 在上下文中，应有加成
    let results = decoder.decode("shanghai", 5);
    assert!(!results.is_empty());
    println!(
        "Context test: {:?}",
        results
            .iter()
            .map(|r| (&r.text, r.score))
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_length_normalization_prefers_long_word() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);

    // 长度归一化（alpha=0.75）下，"中国"(2字) 应胜过 "中"+"国" 的分字组合
    let results = decoder.decode("zhongguo", 5);
    assert!(!results.is_empty());
    assert_eq!(
        results[0].text, "中国",
        "长度归一化应使长词优先，实际 top: {:?}",
        results[0].text
    );
    println!(
        "Length norm top: {:?}",
        results
            .iter()
            .map(|r| (&r.text, r.score))
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_syllable_limit_accepts_long_syllable() {
    // 6 字符的单音节 zhuang + 短音节 wo：旧的 18 字符限制按字符数算，
    // 此处验证按音节数限制（默认 12）不影响这种混合输入。
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("zhuangwo", 5);
    assert!(!results.is_empty());
    println!(
        "Long+syllable decode: {:?}",
        results
            .iter()
            .map(|r| (&r.text, r.score))
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_max_syllable_beam_truncates_span() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();

    // "shijie"→"世界"：词典中无单音节 "jie"（只有 "shi"→"是"），
    // 因此 "世界" 文本只能通过跨 2 音节的整词命中获得。
    // 默认配置：应能整词命中 "世界"。
    let default_results = ViterbiDecoder::new(&*dict, &trie).decode("shijie", 10);
    assert!(
        default_results.iter().any(|r| r.text == "世界"),
        "默认配置应能整词匹配 世界"
    );

    // max_syllable_beam=1：跨 2 音节的整词 "世界" 被剪掉
    let cfg = DecodeConfig {
        max_syllable_beam: 1,
        beam_width: 256,
        length_norm_alpha: 0.75,
        capture_words: false,
        ..DecodeConfig::default()
    };
    let results = ViterbiDecoder::new(&*dict, &trie)
        .with_config(cfg)
        .decode("shijie", 10);
    assert!(
        !results.iter().any(|r| r.text == "世界"),
        "max_syllable_beam=1 时不应整词命中 世界，实际: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn test_beam_width_limits_states() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    // 极窄 Beam 也不应产出空结果（回退路径保证可达）
    let cfg = DecodeConfig {
        max_syllable_beam: 12,
        beam_width: 2,
        length_norm_alpha: 0.75,
        capture_words: false,
        ..DecodeConfig::default()
    };
    let results = ViterbiDecoder::new(&*dict, &trie)
        .with_config(cfg)
        .decode("woshinihao", 5);
    assert!(!results.is_empty());
}

#[test]
fn test_length_norm_alpha_configurable() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    // alpha 可配置（供前端 A/B 调参）
    let cfg = DecodeConfig {
        max_syllable_beam: 12,
        beam_width: 256,
        length_norm_alpha: 1.0, // 线性归一化
        capture_words: false,
        ..DecodeConfig::default()
    };
    let results = ViterbiDecoder::new(&*dict, &trie)
        .with_config(cfg)
        .decode("zhongguo", 5);
    assert!(!results.is_empty());
}

#[test]
fn test_quanpin_decode() {
    // 全拼直接解码
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();

    let results = ViterbiDecoder::new(&*dict, &trie).decode("zhongguo", 5);
    assert!(!results.is_empty());
    assert!(results.iter().any(|r| r.text.contains("中国")));
}

#[test]
fn test_result_metadata_source_and_syllables() {
    use kernel::foundation::candidate::CandidateSource;

    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();

    // 纯静态词典："中国" 覆盖 2 音节，来源 = Viterbi
    let results = ViterbiDecoder::new(&*dict, &trie).decode("zhongguo", 5);
    assert!(!results.is_empty());
    assert_eq!(results[0].syllable_count, 2, "zhongguo 应覆盖 2 音节");
    assert_eq!(results[0].source, CandidateSource::Viterbi);

    // 用户词典（差分层）：插入用户词后，其首词应为 UserDict 来源
    let mut delta = crate::delta::DeltaLayer::new();
    delta.insert("wode", "我的", 9000u32);
    let results_ud = ViterbiDecoder::new(&*dict, &trie)
        .with_delta(&delta)
        .decode("wode", 5);
    assert!(!results_ud.is_empty());
    assert_eq!(results_ud[0].text, "我的");
    assert_eq!(results_ud[0].source, CandidateSource::UserDict);
}

#[test]
fn userdict_only_oov_reaches_base_candidate_pipeline() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let mut delta = crate::delta::DeltaLayer::new();
    delta.insert("ceshi", "测试", 5000u32);
    let results = ViterbiDecoder::new(&*dict, &trie)
        .with_delta(&delta)
        .decode("ceshi", 5);
    let hit = results
        .iter()
        .find(|result| result.text == "测试")
        .expect("OOV user word should be a candidate");
    assert_eq!(hit.source, CandidateSource::UserDict);
    assert!(hit.score.is_finite());
}

#[test]
fn static_and_userdict_same_surface_score_once() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let mut delta = crate::delta::DeltaLayer::new();
    delta.insert("zhongguo", "中国", 100u32);
    let results = ViterbiDecoder::new(&*dict, &trie)
        .with_delta(&delta)
        .decode("zhongguo", 8);
    assert_eq!(
        results
            .iter()
            .filter(|result| result.text == "中国")
            .count(),
        1,
        "同一 surface 不得重复计分: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn user_size_penalty_default_off_is_noop() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let mut delta = crate::delta::DeltaLayer::new();
    for i in 0..100 {
        delta.insert(format!("wode{i}"), format!("我的{i}"), 100u32);
    }
    delta.insert("wode", "我的专名", 9000u32);
    let off = ViterbiDecoder::new(&*dict, &trie)
        .with_delta(&delta)
        .decode("wode", 5);
    let on = ViterbiDecoder::new(&*dict, &trie)
        .with_config(DecodeConfig {
            user_dict_size_penalty: true,
            ..DecodeConfig::default()
        })
        .with_delta(&delta)
        .decode("wode", 5);
    let off_hit = off.iter().find(|r| r.text == "我的专名");
    let on_hit = on.iter().find(|r| r.text == "我的专名");
    assert!(off_hit.is_some() && on_hit.is_some());
    // 开启后用户词语言分更差（分数更低或并列但不应更高）
    assert!(
        on_hit.unwrap().score <= off_hit.unwrap().score + 1e-9,
        "off={} on={}",
        off_hit.unwrap().score,
        on_hit.unwrap().score
    );
    assert!(
        on_hit.unwrap().score < off_hit.unwrap().score - 1.0,
        "N≈101 时应明显惩罚，off={} on={}",
        off_hit.unwrap().score,
        on_hit.unwrap().score
    );
}

#[test]
fn user_size_penalty_n_zero_delta_is_zero() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let d = ViterbiDecoder::new(&*dict, &trie).with_config(DecodeConfig {
        user_dict_size_penalty: true,
        ..DecodeConfig::default()
    });
    assert_eq!(d.user_size_penalty_delta(), 0.0);
    assert_eq!(d.apply_user_size_penalty(true, -3.5), -3.5);
}

// ---- 模糊边（Fuzzy Edge Expansion）----

fn make_fuzzy_dict() -> (Arc<DictHandle>, tempfile::TempDir) {
    let entries = vec![
        raw("zang", "脏", 5000),
        raw("zhang", "张", 5000),
        raw("zhang", "章", 3000),
        raw("zhan", "占", 2000),
        raw("wo", "我", 15000),
        raw("ni", "你", 14000),
        raw("hao", "好", 10000),
        raw("shi", "世", 12000),
        raw("jie", "界", 11000),
    ];
    // 测试夹具：无码元表（形码形态）——`LexEntry::new` 不携带 units/alt。
    let handle = dict_of(&entries);
    (handle, tempfile::TempDir::new().unwrap())
}

#[test]
fn test_fuzzy_edge_expands_zhang() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};

    let (dict, _tmp) = make_fuzzy_dict();
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);

    // 无模糊：输入 zang 只出 脏（精确），不应出现 张
    let plain = ViterbiDecoder::new(&*dict, &trie).decode("zang", 10);
    assert!(
        plain.iter().all(|r| r.text != "张"),
        "无模糊时不应出现 张，实际: {:?}",
        plain.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );

    // 带模糊：张（模糊边 zh<->z）应出现，且精确的 脏 应排在 张 之前（惩罚分）
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5));
    let results = decoder.decode("zang", 10);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(texts.contains(&"张"), "模糊边应产出 张，实际: {:?}", texts);
    let pos_zang = results.iter().position(|r| r.text == "脏").unwrap();
    let pos_zhang = results.iter().position(|r| r.text == "张").unwrap();
    assert!(
        pos_zang < pos_zhang,
        "精确的 脏 应排在模糊的 张 之前，实际: {:?}",
        texts
    );
}

/// 单音节：再高频的模糊字也排在精确字后面；依赖匹配质量层而非额外改分。
#[test]
fn atomic_exact_char_outranks_frequent_fuzzy() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};

    let entries = vec![raw("shen", "沈", 50), raw("sheng", "生", 60_000)];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4));
    let results = decoder.decode("shen", 20);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    let pos_exact = results.iter().position(|r| r.text == "沈").expect("精确字");
    let pos_fuzzy = results
        .iter()
        .position(|r| r.text == "生")
        .expect("模糊字仍应召回");
    assert!(
        pos_exact < pos_fuzzy,
        "精确「沈」应在模糊「生」之前，实际: {texts:?}"
    );
    assert!(!results[pos_exact].has_fuzzy_edge);
    assert!(results[pos_fuzzy].has_fuzzy_edge);
}

/// 多音节整词也必须遵守匹配质量分层：高频模糊词不能越过低频精确词。
///
/// `fenxi` 的 `fen↔feng` 会召回「枫溪」；旧实现只减 δ=-0.4，
/// 约 2 倍词频差即可反转，真实词库因此把「枫溪」排到「分析」之前。
#[test]
fn fenxi_exact_word_outranks_much_more_frequent_fuzzy_word() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};

    let entries = vec![raw("fenxi", "分析", 50), raw("fengxi", "枫溪", 60_000)];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4));

    let results = decoder.decode("fenxi", 20);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    let exact = results
        .iter()
        .position(|r| r.text == "分析")
        .expect("精确词必须召回");
    let fuzzy = results
        .iter()
        .position(|r| r.text == "枫溪")
        .expect("模糊词仍须召回");
    assert!(
        exact < fuzzy,
        "精确「分析」必须在模糊「枫溪」之前: {texts:?}"
    );
    assert!(!results[exact].has_fuzzy_edge);
    assert!(results[fuzzy].has_fuzzy_edge);
    assert_eq!(results[exact].word_count, 1);
    assert_eq!(results[fuzzy].word_count, 1);
}

/// 上文回退分必须同时作用在束内精确词和束后补回的模糊整词上。
///
/// 高频模糊词不在二元组词表里时，旧实现只让精确路径付 `OOV_LN`，
/// 模糊整词仍按一元分排序，于是「开始」之后 `shishi` 的精确同音词
/// 被「死士」一类模糊词整页挤到后面。
#[test]
fn prefix_backoff_does_not_let_fuzzy_whole_word_pass_exact() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, FuzzyPair};

    let entries = vec![
        raw("shishi", "试试", 8_000),
        raw("shishi", "事实", 5_000),
        raw("sishi", "死士", 3_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "sh", b: "s" }]);
    let bigram = BigramModel::from_counts(&[("最大", "耗时", 1000)]);
    // 束宽 1：模糊整词进不了终点束，只能走束后补回。补回若漏掉上文回退，
    // 「死士」会插到「事实」前面。
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_config(DecodeConfig {
            max_syllable_beam: 12,
            beam_width: 1,
            length_norm_alpha: 0.75,
            capture_words: false,
            ..DecodeConfig::default()
        })
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4))
        .with_bigram(&bigram)
        .with_prefix_word(Some("开始"));

    let results = decoder.decode("shishi", 12);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    let exact = results
        .iter()
        .position(|r| r.text == "事实")
        .expect("精确词");
    let fuzzy = results
        .iter()
        .position(|r| r.text == "死士")
        .expect("模糊词仍须召回");
    assert!(
        results[0].text == "试试" && !results[0].has_fuzzy_edge,
        "槽 0 必须仍是最佳精确词，got {texts:?}"
    );
    assert!(
        exact < fuzzy,
        "未见搭配不得让模糊整词越过精确同音词: {texts:?}"
    );
    assert!(
        (results[0].score - results[exact].score).abs() < 4.0,
        "补回的精确词必须和束内词使用同一上文分，got {:.3} vs {:.3}",
        results[0].score,
        results[exact].score
    );
    assert!(results[fuzzy].has_fuzzy_edge);
}

/// `shuishi` → 随时：`sui*` 长词占满 prefix 窗口时，模糊边仍须召回单字再拼整词。
#[test]
fn test_fuzzy_shuishi_recalls_suishi_despite_prefix_flood() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, FuzzyPair};

    let mut entries = vec![
        raw("shui", "水", 20000),
        raw("shi", "是", 20000),
        raw("shuishi", "水师", 40000),
        raw("sui", "随", 100),
        raw("suishi", "随时", 30000),
    ];
    for i in 0..49u16 {
        let a = (b'a' + (i / 26) as u8) as char;
        let b = (b'a' + (i % 26) as u8) as char;
        entries.push(raw(&format!("sui{a}{b}"), &format!("冗{i}"), 60000));
    }
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "sh", b: "s" }]);
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5));
    let results = decoder.decode("shuishi", 20);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.contains(&"随时"),
        "sh-s 模糊应召回「随时」，实际: {texts:?}"
    );
    let pos_exact = results.iter().position(|r| r.text == "水师").unwrap();
    let pos_fuzzy = results.iter().position(|r| r.text == "随时").unwrap();
    assert!(
        pos_exact < pos_fuzzy,
        "精确「水师」应排在模糊「随时」之前，实际: {texts:?}"
    );
    let fuzzy = results.iter().find(|r| r.text == "随时").unwrap();
    assert_eq!(fuzzy.word_count, 1, "「随时」必须是精确词条，不是随+时");
    assert!(fuzzy.has_fuzzy_edge);
    assert!(
        results
            .iter()
            .all(|r| !(r.has_fuzzy_edge && r.word_count >= 2)),
        "含模糊边的组合词不得出候选: {:?}",
        results
            .iter()
            .filter(|r| r.has_fuzzy_edge && r.word_count >= 2)
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        !texts.contains(&"随是"),
        "随+是 是组合词，不得作为模糊候选: {texts:?}"
    );
}

#[test]
fn test_fuzzy_inactive_no_expansion() {
    use kernel::foundation::fuzzy::FuzzyMatcher;

    let (dict, _tmp) = make_fuzzy_dict();
    let trie = build_syllable_trie();
    // 空匹配器 = 纯精确，即使传入 also 不展开模糊边
    let matcher = FuzzyMatcher::new(&[]);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5));
    let results = decoder.decode("zang", 10);
    assert!(
        results.iter().all(|r| r.text != "张"),
        "空模糊匹配器不应产出 张，实际: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn test_fuzzy_edge_in_long_sentence() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};

    let (dict, _tmp) = make_fuzzy_dict();
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);

    // 构造 > 12 字符的长输入，如 "nihaoshijiezang" (15 字符)
    // 旧实现 pinyin.len() <= 12 会封死末尾 zang 的模糊音
    let long_input = "nihaoshijiezang";
    assert!(long_input.len() > 12);

    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -2.5));
    let results = decoder.decode(long_input, 10);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    // 末尾音节的张（zh<->z 模糊边）在长句下依然能正确召回
    assert!(
        texts.iter().any(|t| t.ends_with("张")),
        "长句末尾模糊音应能产出包含 张 的候选，实际: {:?}",
        texts
    );
}

#[test]
fn test_conditional_redecoding_with_prefix_word() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let bigram = BigramModel::from_counts(&[("我", "的", 500)]);

    // 无前置词解码 "de"
    let plain = ViterbiDecoder::new(&*dict, &trie)
        .with_bigram(&bigram)
        .decode("de", 5);

    // 前置词 "我" 条件解码 "de"
    let conditioned = ViterbiDecoder::new(&*dict, &trie)
        .with_bigram(&bigram)
        .with_prefix_word(Some("我"))
        .decode("de", 5);

    assert!(!plain.is_empty());
    assert!(!conditioned.is_empty());

    let de_cand = conditioned
        .iter()
        .find(|r| r.text == "的")
        .expect("应包含 的");
    // 关键点：在有前置词 "我" 的条件下，首词 "的" 成功触发了 Seen Bigram 转移！
    assert!(
        de_cand.all_transitions_seen,
        "首词 的 与前置 我 应形成 Seen 转移"
    );
    assert!(de_cand.min_seen_bigram_ln <= 0.0 && de_cand.min_seen_bigram_ln >= -10.0);
}

// ===== P3-A：Correction Lattice 地基（2026-08-17）=====

#[test]
fn test_correction_off_consistent_with_plain() {
    // P3-A Gate：纠错关停（默认 policy 全 false / 不启用）→ 与无纠错解码逐字段一致（P2 一致）
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let plain = ViterbiDecoder::new(&*dict, &trie);
    let off = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy::default(), // typo_correction=false = 关停
        penalty: -3.0,
    });
    for (input, budget) in [("nihao", 5usize), ("shanghai", 5), ("zhongguo", 5)] {
        let a = plain.decode(input, budget);
        let b = off.decode(input, budget);
        assert_eq!(a.len(), b.len(), "纠错关停结果数一致: {}", input);
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.text, y.text, "纠错关停文本一致: {}", input);
            assert_eq!(x.score, y.score, "纠错关停得分一致: {}", input);
            assert_eq!(x.syllable_count, y.syllable_count);
            assert_eq!(x.source, y.source);
            assert_eq!(x.word_count, y.word_count);
        }
    }
}

#[test]
fn correction_boundaries_include_alternative_syllable_paths() {
    let trie = build_syllable_trie();
    let boundaries = ViterbiDecoder::reachable_syllable_boundaries(&trie, b"angong", &[]);
    assert!(boundaries.contains(&4), "alternative cut after 'ango'");
}

#[test]
fn correction_boundaries_stop_at_hard_cuts() {
    let mut trie = SyllableTrie::new();
    for syllable in ["piao", "pi", "ao"] {
        trie.insert(syllable);
    }
    let boundaries = ViterbiDecoder::reachable_syllable_boundaries(&trie, b"piao", &[2]);
    assert!(boundaries.contains(&2));
    assert!(boundaries.contains(&4));
    assert!(!kernel::foundation::syllables::span_crosses_hard_cut(
        0,
        2,
        &[2]
    ));
    assert!(kernel::foundation::syllables::span_crosses_hard_cut(
        0,
        4,
        &[2]
    ));
}

#[test]
fn test_correction_skips_when_longer_exact_syllable_covers_insert() {
    // jiangsusheng：shen 起点可纠成 sheng，但更长精确音节 sheng 已覆盖插入的 g。
    let trie = build_syllable_trie();
    let input = b"jiangsusheng";
    let start = 7; // shen|sheng
    let end_shen = 11;
    assert!(
        correction_target_covered_by_longer_exact(&trie, input, start, end_shen, "sheng"),
        "sheng 已被更长精确边界覆盖"
    );
    // shanhai：shan→shang 的 g 并不在后续输入中，不得误杀真丢字母纠错
    let shan_hai = b"shanhai";
    assert!(
        !correction_target_covered_by_longer_exact(&trie, shan_hai, 0, 4, "shang"),
        "shanhai 的 shan→shang 仍是合法丢字母纠错"
    );
    // 韵尾 g 不得简拼
    let boundaries = vec![0, 5, 7, 10, 11, 12];
    assert!(letter_is_coda_of_earlier_syllable(
        &trie,
        input,
        &boundaries,
        11,
        12
    ));
    assert!(!letter_is_coda_of_earlier_syllable(
        &trie,
        b"zg",
        &[0, 1, 2],
        1,
        2
    ));
}

#[test]
fn qwerty_radius_allows_near_and_rejects_far() {
    assert!(qwerty_substitution_allowed(
        "da",
        "sa",
        CORRECTION_MAX_QWERTY_DISTANCE
    ));
    assert!(qwerty_substitution_allowed(
        "da",
        "fa",
        CORRECTION_MAX_QWERTY_DISTANCE
    ));
    assert!(!qwerty_substitution_allowed(
        "da",
        "ta",
        CORRECTION_MAX_QWERTY_DISTANCE
    ));
    assert!(!qwerty_substitution_allowed(
        "da",
        "ba",
        CORRECTION_MAX_QWERTY_DISTANCE
    ));
    assert!(!qwerty_substitution_allowed(
        "da",
        "ja",
        CORRECTION_MAX_QWERTY_DISTANCE
    ));
}

#[test]
fn correction_does_not_consume_legal_trailing_syllable() {
    let trie = build_syllable_trie();
    let entries = vec![
        raw("jin", "进", 9000),
        raw("ru", "入", 9000),
        raw("mu", "目", 9000),
        raw("lu", "录", 9000),
        raw("jinru", "进入", 9500),
        raw("mulu", "目录", 9500),
        raw("jintumu", "金土木", 9900),
        raw("tumu", "土木", 8000),
        raw("jinrumulu", "进入目录", 9900),
    ];
    let dict = dict_of(&entries);
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let plain = ViterbiDecoder::new(&*dict, &trie);
    let plain_results = plain.decode("jinrumulu", 64);
    let plain_texts: Vec<&str> = plain_results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        !plain_texts.contains(&"金土木"),
        "exact shorter non-prefix entry must not be attached to full input: {plain_texts:?}"
    );

    let results = decoder.decode("jinrumulu", 64);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("进入目录"),
        "full legal parse must stay top1: {texts:?}"
    );
    assert!(
        !texts.contains(&"金土木"),
        "correction must not consume only a prefix and leave legal `lu`: {texts:?}"
    );
    // The legitimate exact prefix remains available; only the correction
    // hypothesis that silently drops the trailing syllable is removed.
    assert!(
        texts.contains(&"进入") || texts.contains(&"金"),
        "normal prefix candidates must not be removed: {texts:?}"
    );

    // 真实词库中「进入目录」由「进入」+「目录」两词拼成，不存在整条 `jinrumulu` 静态词（无 whole-input 保护门）。
    // 同长前缀纠错 `jinrumu -> jintumu`（金土木）留着合法尾音节 `lu`（或中间态 `jinrumu` / `jinrumul`）时同样必须剔除。
    let two_word_entries = vec![
        raw("jin", "进", 9000),
        raw("ru", "入", 9000),
        raw("mu", "目", 9000),
        raw("lu", "录", 9000),
        raw("jinru", "进入", 30_000),
        raw("mulu", "目录", 30_000),
        raw("jintumu", "金土木", 9900),
        raw("tumu", "土木", 8000),
    ];
    let two_word_dict = dict_of(&two_word_entries);
    let two_word_decoder = ViterbiDecoder::new(&*two_word_dict, &trie)
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                max_edit_distance: 1,
                max_transpositions: 1,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        });
    for partial in ["jinrumu", "jinrumul", "jinrumulu"] {
        let partial_res = two_word_decoder.decode(partial, 64);
        let partial_texts: Vec<&str> = partial_res.iter().map(|r| r.text.as_str()).collect();
        assert!(
            !partial_texts.contains(&"金土木"),
            "{partial} 不得冒出同长纠错词「金土木」: {partial_texts:?}"
        );
    }
    let two_word_results = two_word_decoder.decode("jinrumulu", 64);
    let two_word_texts: Vec<&str> = two_word_results.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        two_word_results.first().map(|r| r.text.as_str()),
        Some("进入目录"),
        "两词拼接的完整合法解析须保持首选: {two_word_texts:?}"
    );
    assert!(
        !two_word_texts.contains(&"金土木"),
        "无整词保护门时，jinrumulu 仍不得冒出同长前缀纠错「金土木」: {two_word_texts:?}"
    );
    assert!(
        two_word_texts.contains(&"进入"),
        "合法精确前缀「进入」必须保留: {two_word_texts:?}"
    );
}

#[test]
fn phrase_recovery_recovers_one_edit_multi_char_phrases() {
    let entries = vec![
        raw("mi", "米", 8000),
        raw("hao", "好", 9000),
        raw("nihao", "你好", 9500),
        raw("shen", "神", 8000),
        raw("ne", "呢", 8500),
        raw("shenme", "什么", 9500),
        raw("tu", "土", 8000),
        raw("guo", "国", 9000),
        raw("ruguo", "如果", 9500),
        raw("bei", "北", 9000),
        raw("jin", "金", 8500),
        raw("beijing", "北京", 9500),
        raw("shan", "山", 9000),
        raw("hai", "海", 8500),
        raw("shanghai", "上海", 9500),
        raw("jintian", "今天", 9000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let cases = [
        ("mihao", "你好"),
        ("shenne", "什么"),
        ("tuguo", "如果"),
        ("beijin", "北京"),
        ("shanhai", "上海"),
    ];
    for (input, expected) in cases {
        let results = decoder.decode(input, 64);
        let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
        assert!(
            texts.contains(&expected),
            "PhraseRecovery should recover {expected} from {input}: {texts:?}"
        );
    }
}

#[test]
fn p2_qwerty_threshold_matrix_records_noise_bands() {
    // Raw ANSI distances: d/s=1.00, d/c=1.12, n/j=1.12,
    // d/r=1.25, f/t=1.25, d/t=2.02.
    for radius in [1.15_f64, 1.20, 1.25] {
        assert!(qwerty_substitution_allowed("da", "sa", radius));
        assert!(qwerty_substitution_allowed("da", "ca", radius));
        assert!(qwerty_substitution_allowed("na", "ja", radius));
        assert!(!qwerty_substitution_allowed("da", "ta", radius));
        assert!(!qwerty_substitution_allowed("da", "ba", radius));
        let dr = qwerty_substitution_allowed("da", "ra", radius);
        let ft = qwerty_substitution_allowed("fa", "ta", radius);
        match radius {
            1.15 | 1.20 => {
                assert!(!dr, "d/r must stay out at {radius}");
                assert!(!ft, "f/t must stay out at {radius}");
            }
            1.25 => {
                assert!(dr, "d/r enters at 1.25");
                assert!(ft, "f/t enters at 1.25");
            }
            _ => unreachable!(),
        }
        eprintln!("P2 qwerty radius={radius:.2}: near=yes d/r={dr} f/t={ft} d/t=no");
    }
}

#[test]
fn p2_clean_and_error_tracks_hold_at_default_radius() {
    let entries = vec![
        raw("da", "大", 9000),
        raw("danyuan", "单元", 9500),
        raw("ni", "你", 9000),
        raw("nihao", "你好", 9500),
        raw("shan", "山", 8000),
        raw("shang", "上", 9000),
        raw("hai", "海", 8500),
        raw("shanghai", "上海", 9500),
        raw("er", "儿", 7000),
        raw("nai", "奶", 6000),
        raw("chi", "吃", 8500),
        raw("fan", "饭", 8000),
        raw("peng", "朋", 8500),
        raw("you", "友", 8000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = |radius: f64| {
        ViterbiDecoder::new(&*dict, &trie)
            .with_correction(CorrectionDecodeConfig {
                policy: CorrectionPolicy {
                    typo_correction: true,
                    max_edit_distance: 1,
                    max_transpositions: 1,
                    ..CorrectionPolicy::default()
                },
                penalty: -3.0,
            })
            .with_qwerty_max_distance(radius)
    };
    let clean = [
        ("da", "大"),
        ("danyuan", "单元"),
        ("ni", "你"),
        ("nihao", "你好"),
        ("shan", "山"),
        ("shanghai", "上海"),
    ];
    let errors = [
        ("shagnhai", "上海"),
        ("vhifan", "吃饭"),
        ("penggyou", "朋友"),
    ];
    for radius in [1.15_f64, 1.20, 1.25] {
        let d = decoder(radius);
        let mut clean_hits = 0;
        let mut correction_noise = 0;
        for (input, expected) in clean {
            let results = d.decode(input, 8);
            if results.first().is_some_and(|r| r.text == expected) {
                clean_hits += 1;
            }
            correction_noise += results
                .iter()
                .take(8)
                .filter(|r| r.source == CandidateSource::Correction && r.text != expected)
                .count();
        }
        let mut error_hits = 0;
        for (input, expected) in errors {
            if d.decode(input, 8)
                .iter()
                .take(8)
                .any(|r| r.text == expected)
            {
                error_hits += 1;
            }
        }
        eprintln!(
                "P2 dual-track radius={radius:.2}: clean={clean_hits}/{} noise={correction_noise} error={error_hits}/{}",
                clean.len(),
                errors.len()
            );
        assert_eq!(clean_hits, clean.len(), "clean top1 must stay exact");
        assert_eq!(
            correction_noise, 0,
            "clean input must not surface correction noise"
        );
        assert_eq!(error_hits, errors.len(), "invalid repair recall must stay");
    }
}

#[test]
fn valid_syllable_with_exact_entry_blocks_substitution() {
    let entries = vec![raw("da", "大", 5_000), raw("ta", "他", 9_000)];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("da", 8);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(texts.contains(&"大"), "exact da should remain: {texts:?}");
    assert!(
        !texts.contains(&"他"),
        "low-frequency exact da must still protect da -> ta: {texts:?}"
    );
}

#[test]
fn far_key_substitution_is_pruned() {
    let dict = dict_of(&[raw("ta", "他", 9_000)]);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("da", 8);
    assert!(
        !results.iter().any(|r| r.text == "他"),
        "d/t must be rejected by physical QWERTY radius: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn valid_syllable_insert_delete_is_closed() {
    let dict = dict_of(&[raw("dan", "单", 9_000), raw("da", "大", 9_000)]);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("dan", 8);
    assert!(
        !results.iter().any(|r| r.text == "大"),
        "dan -> da insertion/deletion must be closed: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn legacy_whole_input_deletion_is_off() {
    // P3 phrase recovery can match a one-edit phrase, but an exact static
    // full input (`danyuan -> 单元`) must suppress the phrase lane.
    let dict = dict_of(&[raw("danyuan", "单元", 9_500), raw("dayuan", "大院", 9_000)]);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("danyuan", 8);
    assert!(
        !results.iter().any(|r| r.text == "大院"),
        "legacy blind deletion must not turn danyuan into dayuan: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn invalid_syllable_transposition_still_works() {
    let dict = dict_of(&[raw("shang", "上", 9_000)]);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("shagn", 8);
    assert!(
        results.iter().any(|r| r.text == "上"),
        "invalid shagn -> shang must remain: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn test_correction_edge_recovers_corrected_word() {
    // P3-A：TypoCorrection 边恢复校正词 —— "shan"(丢 g) → "shang"(上) + "hai"(海) = "上海"
    let entries = vec![
        raw("shan", "山", 6000),
        raw("hai", "海", 5000),
        raw("shang", "上", 7000),
        raw("hai", "孩", 3000),
    ];
    // 测试夹具：无码元表（形码形态）——`LexEntry::new` 不携带 units/alt。
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let plain = ViterbiDecoder::new(&*dict, &trie);
    let base = plain.decode("shagnhai", 5);
    assert!(
        !base.iter().any(|r| r.text == "上海"),
        "无纠错时不应产出校正词 '上海'，实际: {:?}",
        base.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let corrected = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = corrected.decode("shagnhai", 5);
    assert!(
        results.iter().any(|r| r.text == "上海"),
        "TypoCorrection 边应恢复 '上海'，实际: {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn typo_only_boundary_recovers_sentence_after_greedy_cut_failure() {
    // Intended: er + nai. The inserted a makes the old greedy boundary walk
    // skip offset 3, so `era` cannot previously be corrected to `er` before `nai`.
    let entries = vec![raw("er", "儿", 7000), raw("nai", "奶", 5000)];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let plain = ViterbiDecoder::new(&*dict, &trie);
    assert!(
        !plain
            .decode("eranai", 16)
            .iter()
            .any(|result| result.text == "儿奶"),
        "without typo-only nodes the broken-boundary path should be unavailable"
    );

    let corrected = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = corrected.decode("eranai", 16);
    assert!(
        results.iter().any(|result| result.text == "儿奶"),
        "the typo-only `era`→`er` edge should join `er` and `nai`: {:?}",
        results
            .iter()
            .map(|result| result.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn long_input_keeps_local_typo_recovery_with_bounded_column_work() {
    let entries = vec![
        raw("er", "儿", 7000),
        raw("nai", "奶", 5000),
        raw("zhong", "中", 6000),
        raw("guo", "国", 6000),
        raw("bei", "北", 6000),
        raw("jing", "京", 6000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let plain = ViterbiDecoder::new(&*dict, &trie);
    let corrected = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let input = "eranaizhongguobeijing";
    assert!(input.len() > CORRECTION_LONG_INPUT_BYTES);
    assert!(
        !plain
            .decode(input, 16)
            .iter()
            .any(|result| result.text == "儿奶中国北京"),
        "without correction the long typo path must not be surfaced"
    );
    let results = corrected.decode(&input, 16);
    assert!(
        results.iter().any(|result| result.text == "儿奶中国北京"),
        "long sentence should preserve the local `era`→`er` recovery: {:?}",
        results
            .iter()
            .map(|result| result.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn open_prefix_rejects_unrelated_typo() {
    // `c` 是未闭合声母。编辑距离 1 会把它改成 `a`，高频「啊」盖过简拼「次」。
    // 硬约束：未闭合前缀不得改写成别的音节；「次」仍可由简拼延伸出来。
    let entries = vec![
        raw("a", "啊", 30000),
        raw("o", "哦", 20000),
        raw("n", "嗯", 18000),
        raw("ci", "次", 4000),
        raw("yu", "预", 5000),
        raw("fen", "分", 5000),
        raw("pei", "配", 5000),
        raw("nei", "内", 5000),
        raw("cun", "存", 5000),
        raw("yufenpei", "预分配", 8000),
        raw("neicun", "内存", 8000),
    ];
    let dict = dict_of(&entries);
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
    let single = decoder.decode("c", 8);
    assert!(
        single.iter().all(|r| r.text != "啊"),
        "残键 c 不得纠成「啊」，实际: {:?}",
        single.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert!(
        single.iter().any(|r| r.text == "次"),
        "残键 c 仍应简拼出「次」，实际: {:?}",
        single.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let sentence = decoder.decode("yufenpeineicunc", 8);
    assert!(
        sentence.iter().all(|r| !r.text.contains('啊')),
        "yufenpeineicunc 不得把尾部 c 纠成「啊」，实际: {:?}",
        sentence.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert!(
        sentence.iter().any(|r| r.text == "预分配内存次"),
        "尾部 c 应延伸成「次」，实际: {:?}",
        sentence.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn single_syllable_hypothesis_rejects_covered_span() {
    let trie = build_syllable_trie();
    assert!(is_single_syllable_hypothesis(&trie, "da"));
    assert!(is_single_syllable_hypothesis(&trie, "shan"));
    assert!(is_single_syllable_hypothesis(&trie, "uo"));
    assert!(!is_single_syllable_hypothesis(&trie, "nyuan"));
    assert!(!is_single_syllable_hypothesis(&trie, "c"));
    assert!(!is_single_syllable_hypothesis(&trie, "ch"));
}

#[test]
fn covered_span_does_not_drop_a_syllable() {
    // `nyuan` 能切成 n|yuan。把它当成一个音节再删掉 n，会和 da→ta 拼成「它原」。
    let entries = vec![
        raw("danyuan", "单元", 9000),
        raw("dan", "单", 8000),
        raw("yuan", "原", 8000),
        raw("ta", "它", 65535),
        raw("n", "嗯", 5000),
        raw("da", "大", 5000),
        raw("ou", "欧", 5000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("danyuan", 16);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.contains(&"单元"),
        "danyuan 应保留「单元」，实际: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| *t == "它原"),
        "nyuan 不得删成 yuan 后拼出「它原」，实际: {texts:?}"
    );
    let transposed = decoder.decode("uo", 8);
    assert!(
        transposed.iter().any(|r| r.text == "欧"),
        "切不开的 uo 仍应纠成 ou「欧」，实际: {:?}",
        transposed
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn user_word_uses_the_same_syllable_cuts_as_the_lexicon() {
    // 静态切分是 dan|yuan。用户词「它」权重再高，也不能占住 da|n|yuan。
    let entries = vec![
        raw("danyuan", "单元", 9000),
        raw("dan", "单", 8000),
        raw("yuan", "原", 8000),
        raw("n", "嗯", 5000),
        raw("da", "大", 5000),
        raw("yu", "羽", 4000),
        raw("an", "按", 4000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let mut delta = DeltaLayer::new();
    delta.insert("ta", "它", 200_000);
    delta.insert("dan", "丹", 200_000);
    delta.insert("danyu", "丹羽", 200_000);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_delta(&delta)
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                max_edit_distance: 1,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        });
    let results = decoder.decode("danyuan", 16);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.contains(&"单元"),
        "静态词切分仍应给出「单元」，实际: {texts:?}"
    );
    assert!(
        texts.contains(&"丹"),
        "落在 dan 上的用户词应保留，实际: {texts:?}"
    );
    assert!(
        texts.contains(&"丹羽"),
        "落在 dan|yu 上的用户词应保留，实际: {texts:?}"
    );
    assert!(
        texts.iter().all(|t| !t.contains("它嗯")),
        "用户词不得沿 da'n'yuan 拼出「它嗯原」，实际: {texts:?}"
    );
}

#[test]
fn tail_open_syllable_completes_dictionary_word() {
    // `neicunc` 是 `neicunchi` 的前缀，多出来的 `hi` 只把残键 `c` 补成 `chi`。
    // 短输入和前面已经有词的长句走同一条句尾补全，不看整句字节数。
    let entries = vec![
        raw("a", "啊", 30000),
        raw("ci", "次", 4000),
        raw("yu", "预", 5000),
        raw("fen", "分", 5000),
        raw("pei", "配", 5000),
        raw("nei", "内", 5000),
        raw("cun", "存", 5000),
        raw("yufenpei", "预分配", 8000),
        raw("neicun", "内存", 8000),
        raw("neicunchi", "内存池", 9000),
        raw("neicunchacao", "内存查抄", 7000),
    ];
    let dict = dict_of(&entries);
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

    let short = decoder.decode("neicunc", 8);
    let short_texts: Vec<&str> = short.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        short.first().map(|r| r.text.as_str()),
        Some("内存池"),
        "neicunc 应补成「内存池」，实际: {short_texts:?}"
    );
    assert!(
        short.iter().all(|r| r.text != "内存查抄"),
        "不得把残键补成另一个音节，实际: {short_texts:?}"
    );

    let closed = decoder.decode("neicun", 8);
    assert!(
        closed.iter().all(|r| r.text != "内存池"),
        "音节已经闭合时不补未键入的「池」，实际: {:?}",
        closed.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );

    let sentence = decoder.decode("yufenpeineicunc", 8);
    let texts: Vec<&str> = sentence.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        texts.first().copied(),
        Some("预分配内存池"),
        "yufenpeineicunc 首选应为「预分配内存池」，实际: {texts:?}"
    );
    assert!(
        sentence.iter().all(|r| !r.text.contains('啊')),
        "残键不得纠成「啊」，实际: {texts:?}"
    );

    // `zhang` 的 g 是 zhang 的韵尾，不是下一个声母。
    let zhang_entries = vec![raw("zhang", "张", 8000), raw("zhange", "战歌", 9000)];
    let zhang_dict = dict_of(&zhang_entries);
    let zhang = ViterbiDecoder::new(&*zhang_dict, &trie)
        .with_abbreviation(AbbrevDecodeConfig::default())
        .decode("zhang", 8);
    assert_eq!(zhang.first().map(|r| r.text.as_str()), Some("张"));
    assert!(
        zhang.iter().all(|r| r.text != "战歌"),
        "闭合音节的韵尾不得再补成下一个音节，实际: {:?}",
        zhang.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn tail_prediction_keeps_other_full_sentence_completions() {
    // `...wans`：末尾 `s` 未闭合，唯一能产出「万岁」的车道是句尾残键补全。
    //
    // 修复前：补全边让整句 source=Jianpin，`finalize_results` 误判为简拼输入，
    // 跳过整个长句阶梯；随后安全网只留槽 0（完善），「万岁」等同一残键的
    // 其它补全被删。修复后：预测补全句不再禁用阶梯，并保留同一残键的补全备选
    // （B1d），用户才能选到「万岁」。
    let entries = vec![
        raw("shijierenmin", "世界人民", 60000),
        raw("datuanjie", "大团结", 60000),
        raw("wanshan", "完善", 60000),
        raw("wanshi", "完事", 30000),
        raw("wansui", "万岁", 20000),
        raw("wanshang", "晚上", 15000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder =
        ViterbiDecoder::new(&*dict, &trie).with_abbreviation(AbbrevDecodeConfig::default());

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

#[test]
fn deadline_rescue_keeps_tail_prediction_full_sentence() {
    // 预算耗尽时主 Beam 会被截断；但候选表里的 Exact + TailCompletion 边
    // 仍能组成全句。若救援只认 Exact，`...wans` 会因为没有 Exact 尾边而
    // 返回空集，界面退回原始拼音。这里锁住「预测补全也可救援」。
    let entries = vec![
        raw("shijierenmin", "世界人民", 60000),
        raw("datuanjie", "大团结", 60000),
        raw("wanshan", "完善", 60000),
        raw("wansui", "万岁", 20000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_latency_budget(1);

    let results = decoder.decode("shijierenmindatuanjiewans", 20);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        !results.is_empty(),
        "deadline 后不得返回空候选（RawPassThrough），实际: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| *t == "世界人民大团结完善" || *t == "世界人民大团结万岁"),
        "救援必须保住残键补全的全长句，实际: {texts:?}"
    );
    assert!(
        results
            .iter()
            .all(|r| !r.text.chars().any(|c| c.is_ascii_alphabetic())),
        "不得回退成原始拼音，实际: {texts:?}"
    );
}

#[test]
fn correction_scope_is_bounded_per_local_span() {
    assert!(correction_span_allowed(2));
    assert!(correction_span_allowed(
        kernel::foundation::syllables::MAX_SYLLABLE_LEN
    ));
    assert!(!correction_span_allowed(0));
    assert!(!correction_span_allowed(
        kernel::foundation::syllables::MAX_SYLLABLE_LEN + 1
    ));
    assert!(CORRECTION_MAX_QUERIES_PER_COLUMN > 0);
    assert!(CORRECTION_MAX_CANDIDATES_PER_COLUMN > 0);
}

#[test]
fn test_transposition_edge_generates_swap() {
    // P3-A/N3：Bounded Transposition 变体 —— "uo" 相邻交换 → "ou"（合法音节），cost=1
    let trie = build_syllable_trie();
    let policy = CorrectionPolicy {
        typo_correction: true,
        ..CorrectionPolicy::default()
    };
    let v = correction_variants(&trie, "uo", &policy);
    assert!(
        v.iter()
            .any(|(t, kind, c)| t == "ou" && *kind == CorrectionKind::Transposition && *c == 1),
        "Transposition 边应产出 'uo'→'ou'，实际: {:?}",
        v
    );
    // 关停：typo_correction=false → 无任何纠错变体
    let off = correction_variants(&trie, "uo", &CorrectionPolicy::default());
    assert!(off.is_empty(), "关停时纠错变体应为空");
}

#[test]
fn trie_correction_search_matches_legacy_inventory_enumeration() {
    let trie = build_syllable_trie();
    for input in ["shan", "shagn", "uo", "zhong", "c"] {
        for max_edit_distance in 1..=2 {
            let policy = CorrectionPolicy {
                typo_correction: true,
                max_edit_distance,
                max_transpositions: 1,
                ..CorrectionPolicy::default()
            };
            let mut expected = Vec::new();
            for &syllable in SYLLABLES {
                if syllable == input {
                    continue;
                }
                if let Some(distance) = crate::constrained_traversal::edit_distance_leq(
                    input.as_bytes(),
                    syllable.as_bytes(),
                    max_edit_distance,
                ) {
                    expected.push((
                        syllable.to_string(),
                        CorrectionKind::TypoCorrection,
                        distance,
                    ));
                }
            }
            if input.len() >= 2 {
                let mut swapped = input.as_bytes().to_vec();
                for index in 0..swapped.len() - 1 {
                    swapped.swap(index, index + 1);
                    let candidate = String::from_utf8(swapped.clone()).unwrap();
                    if candidate != input && SYLLABLES.contains(&candidate.as_str()) {
                        expected.push((candidate, CorrectionKind::Transposition, 1));
                    }
                    swapped.swap(index, index + 1);
                }
            }
            assert_eq!(
                correction_variants(&trie, input, &policy),
                expected,
                "Trie match set/order differs for {input} at distance {max_edit_distance}"
            );
        }
    }
}

// ===== P3-B：ScoreFusion λ 运行时化 + ScoreVector 生产化（2026-08-17）=====

#[test]
fn test_score_weights_default_ab_consistent() {
    // P3-B Gate：默认 ScoreWeights（= P2 硬编码 λ）→ 与无注入解码逐字段一致（A/B 基线）
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let a = ViterbiDecoder::new(&*dict, &trie);
    let b = ViterbiDecoder::new(&*dict, &trie).with_score_weights(ScoreWeights::default());
    for (input, budget) in [("nihao", 5usize), ("shanghai", 5), ("zhongguo", 5)] {
        let ra = a.decode(input, budget);
        let rb = b.decode(input, budget);
        assert_eq!(ra.len(), rb.len(), "默认 λ 结果数一致: {}", input);
        for (x, y) in ra.iter().zip(rb.iter()) {
            assert_eq!(x.text, y.text, "默认 λ 文本一致: {}", input);
            assert_eq!(x.score, y.score, "默认 λ 得分一致: {}", input);
            assert_eq!(x.syllable_count, y.syllable_count);
            assert_eq!(x.word_count, y.word_count);
        }
    }
}

#[test]
fn test_score_weights_ab_changes_scores() {
    // P3-B：λ 变更 → 得分向量改变（A/B 可调参）
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let default = ViterbiDecoder::new(&*dict, &trie).decode("zhongguo", 5);
    let tuned = ViterbiDecoder::new(&*dict, &trie)
        .with_score_weights(ScoreWeights {
            freq: 0.0,
            ..ScoreWeights::default()
        })
        .decode("zhongguo", 5);
    assert!(!default.is_empty() && !tuned.is_empty());
    let d_scores: Vec<f64> = default.iter().map(|r| r.score).collect();
    let t_scores: Vec<f64> = tuned.iter().map(|r| r.score).collect();
    assert_ne!(
        d_scores, t_scores,
        "λ 变更应改变得分向量（freq=0 时词频对数概率归零）"
    );
}

#[test]
fn test_score_vector_components() {
    // P3-B：ScoreVector 生产化 —— base_lm 为语言先验、channel_cost 为 NLL、fusion=总分
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let results = decoder.decode("zhongguo", 5);
    assert!(!results.is_empty());
    let r = &results[0];
    assert!(
        (r.score_vector.fusion as f64 - r.score).abs() < 1e-6,
        "fusion == score（{} vs {}）",
        r.score_vector.fusion,
        r.score
    );
    assert!(r.score_vector.base_lm < 0.0, "base_lm 为负对数似然");
    assert_eq!(r.score_vector.channel_cost, 0.0, "精确匹配信道税为 0");
    assert!(r.score_vector.memory == 0.0 && r.score_vector.neural == 0.0);
    assert!(
        (0.0..=1.0).contains(&r.score_vector.confidence),
        "confidence∈[0,1]，实际 {}",
        r.score_vector.confidence
    );
}

/// Hard 档（声母+韵母同变）信道税高于 Soft，且仍可被 Exact Anchor 压住。
#[test]
fn phonetic_matrix_hard_costs_more_than_soft_initial() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};

    let entries = vec![
        raw("zhang", "张", 100),
        raw("zang", "脏", 50_000),
        raw("zan", "赞", 50_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4));
    let results = decoder.decode("zhang", 20);
    let soft = results
        .iter()
        .find(|r| r.text == "脏")
        .expect("软声母模糊「脏」");
    let hard = results.iter().find(|r| r.text == "赞");
    assert!(soft.has_fuzzy_edge);
    assert!(!soft.has_exact_edge);
    assert_eq!(
        soft.provenance_rank(),
        2,
        "Fuzzy 高于 Correction、低于 Exact"
    );
    assert!((soft.score_vector.channel_cost as f64 - 0.5).abs() < 0.08);
    if let Some(hard) = hard {
        assert!(hard.has_fuzzy_edge);
        assert!(
            hard.score_vector.channel_cost > soft.score_vector.channel_cost,
            "Hard 应贵于 Soft：soft={} hard={}",
            soft.score_vector.channel_cost,
            hard.score_vector.channel_cost
        );
    }
    assert_eq!(results[0].text, "张");
    assert!(results[0].has_exact_edge);
    assert_eq!(results[0].provenance_rank(), 3);
    assert_eq!(results[0].score_vector.channel_cost, 0.0);
}

fn laoban_dict() -> Arc<DictHandle> {
    let entries = vec![
        raw("laoban", "老板", 40_000),
        raw("ai", "唉", 42_000),
        raw("ai", "哎", 41_000),
        raw("ai", "爱", 40_000),
        raw("huabing", "滑冰", 30_000),
        raw("huabing", "画饼", 27_000),
    ];
    let dict = dict_of(&entries);
    dict
}

/// 计数二元把「老板爱画饼」放到槽 0。组成词留在阶梯上。
#[test]
fn counted_bigram_promotes_laoban_ai_huabing() {
    let dict = laoban_dict();
    let trie = build_syllable_trie();
    let config = DecodeConfig {
        capture_words: false,
        beam_width: 8,
        ..DecodeConfig::default()
    };
    let input = "laobanaihuabing";
    let statistical = ViterbiDecoder::new(&dict, &trie)
        .with_config(config.clone())
        .decode(input, 8);
    assert_eq!(
        statistical.first().map(|r| r.text.as_str()),
        Some("老板唉滑冰"),
        "未加载模型时槽 0 由词频决定: {:?}",
        statistical
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
    );

    let model = BigramModel::from_counts(&[
        ("老板", "爱", 80),
        ("爱", "画饼", 80),
        ("老板", "唉", 2),
        ("唉", "滑冰", 2),
    ]);
    let promoted = ViterbiDecoder::new(&dict, &trie)
        .with_config(config)
        .with_bigram(&model)
        .decode(input, 8);
    assert_eq!(
        promoted.first().map(|r| r.text.as_str()),
        Some("老板爱画饼"),
        "计数二元应成为槽 0: {:?}",
        promoted.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let full = promoted
        .iter()
        .filter(|r| r.consumed_end == input.len() && r.word_count > 1)
        .count();
    assert!(full <= 8, "统一首字轴 × 末词轴最多 8 条全句，got {full}");
    assert!(
        promoted
            .iter()
            .any(|r| r.text == "老板" && r.consumed_end < input.len()),
        "组成词留在阶梯上: {:?}",
        promoted.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

/// 纯模糊 joins_whole 不得误加 δ_abbrev（启用简拼配置时）。
#[test]
fn pure_fuzzy_whole_word_skips_abbrev_channel_tax() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, DEFAULT_FUZZY_PAIRS};

    let entries = vec![raw("fenxi", "分析", 50), raw("fengxi", "枫溪", 60_000)];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(DEFAULT_FUZZY_PAIRS);
    // 固定小 NLL 矩阵：本测只钉「不得叠 δ_abbrev」，与校准资产量级无关。
    let costs = PhoneticCostMatrix {
        soft_initial_nll: 0.4,
        soft_final_nll: 0.5,
        hard_step_nll: 0.9,
        abbrev_nll: 3.0,
        correction_nll: 3.0,
        temperature: 1.0,
        ..PhoneticCostMatrix::default()
    };
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig {
            matcher: &matcher,
            costs,
        })
        .with_abbreviation(AbbrevDecodeConfig {
            penalty: -3.0,
            ..AbbrevDecodeConfig::default()
        });
    let results = decoder.decode("fenxi", 20);
    let fuzzy = results
        .iter()
        .find(|r| r.text == "枫溪")
        .expect("模糊词须召回");
    assert!(fuzzy.has_fuzzy_edge);
    // fen→feng 为软韵母档；不得叠加 δ_abbrev=-3.0
    assert!(
        (fuzzy.score_vector.channel_cost as f64 - 0.5).abs() < 0.12,
        "纯模糊软韵母信道税应≈0.5，got {}",
        fuzzy.score_vector.channel_cost
    );
    let exact = results
        .iter()
        .find(|r| r.text == "分析")
        .expect("精确词须召回");
    assert_eq!(exact.score_vector.channel_cost, 0.0);
    assert!(
        results.iter().position(|r| r.text == "分析").unwrap()
            < results.iter().position(|r| r.text == "枫溪").unwrap(),
        "精确「分析」须在模糊「枫溪」前"
    );
}

#[test]
fn abbreviation_initial_matches_letters_and_zh_ch_sh() {
    assert_eq!(abbreviation_initial("w"), Some("w"));
    assert_eq!(abbreviation_initial("zh"), Some("zh"));
    assert_eq!(abbreviation_initial("ni"), None);
    assert_eq!(abbreviation_initial("1"), None);
}

fn decoder_with_abbrev<'a>(dict: &'a DictHandle, trie: &'a SyllableTrie) -> ViterbiDecoder<'a> {
    ViterbiDecoder::new(dict, trie).with_abbreviation(AbbrevDecodeConfig::default())
}

#[test]
fn abbrev_wm_decodes_women() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let results = decoder_with_abbrev(&*dict, &trie).decode("wm", 8);
    assert!(
        results.iter().any(|r| r.text == "我们"),
        "简拼 wm 应解码出「我们」，got {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    // P0a：Lattice 简拼边路径必须可区分为 Jianpin（投影守卫依赖）
    assert!(
        results
            .iter()
            .any(|r| r.text == "我们" && r.source == CandidateSource::Jianpin),
        "wm→我们 应带 CandidateSource::Jianpin，got {:?}",
        results
            .iter()
            .map(|r| (r.text.as_str(), r.source))
            .collect::<Vec<_>>()
    );
    let women = results.iter().find(|r| r.text == "我们").unwrap();
    assert_eq!(women.word_count, 1, "wm→我们 应为 joined 整词");
    assert!(women.has_multi_char_word);
}

#[test]
fn abbrev_bj_decodes_beijing() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let results = decoder_with_abbrev(&*dict, &trie).decode("bj", 8);
    assert!(
        results.iter().any(|r| r.text == "北京"),
        "简拼 bj 应解码出「北京」，got {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let hit = results.iter().find(|r| r.text == "北京").unwrap();
    assert_eq!(hit.source, CandidateSource::Jianpin);
    assert_eq!(hit.word_count, 1);
    assert!(hit.has_multi_char_word);
}

#[test]
fn abbrev_fdsf_appends_leading_initial_chars_after_wholes() {
    let trie = build_syllable_trie();
    let mut rows: Vec<(String, String, u16)> = vec![
        ("fadianshifan".into(), "发电示范".into(), 9000),
        ("fudeshifa".into(), "福的始发".into(), 4000),
        ("fadashui".into(), "发大水".into(), 12_000),
        ("fanduisheng".into(), "反对声".into(), 10_000),
        ("fandui".into(), "反对".into(), 25_000),
        ("fangdong".into(), "房东".into(), 18_000),
        ("fa".into(), "发".into(), 50_000),
        ("fang".into(), "方".into(), 40_000),
        ("fen".into(), "分".into(), 30_000),
        ("fu".into(), "副".into(), 20_000),
        ("nihao".into(), "你好".into(), 9500),
        ("ni".into(), "你".into(), 55_000),
        ("n".into(), "嗯".into(), 60_000),
    ];
    // 超过旧 OPEN_INITIAL_CHAR_CAP=36，验证首声母单字完整枚举不被截在几页。
    for i in 0..60u32 {
        let ch = char::from_u32(0x4E10 + i).unwrap().to_string();
        rows.push(("fu".into(), ch, (5000 - i * 20) as u16));
    }
    let entries: Vec<LexEntry> = rows
        .into_iter()
        .map(|(pinyin, text, freq)| {
            let lens: Vec<usize> = split_syllables(&trie, &pinyin)
                .iter()
                .map(|s| s.len())
                .collect();
            LexEntry::new(pinyin, text, freq).with_syllables(&lens)
        })
        .collect();
    let dict = dict_of(&entries);
    let decoder = decoder_with_abbrev(&*dict, &trie);

    let results = decoder.decode("fdsf", 512);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    let whole_end = results
        .iter()
        .rposition(|r| r.consumed_end == 4 && r.text.chars().count() >= 2)
        .expect("须有 4 音节全长简拼整词");
    let tier3_start = results
        .iter()
        .position(|r| r.consumed_end == 3 && r.word_count == 1)
        .expect("须有 fds 3 音节阶梯词");
    let tier2_start = results
        .iter()
        .position(|r| r.consumed_end == 2 && r.word_count == 1)
        .expect("须有 fd 2 音节阶梯词");
    let char_start = results
        .iter()
        .position(|r| r.consumed_end == 1 && r.text.chars().count() == 1)
        .expect("须有首声母 f 全量单字档");
    assert!(
        whole_end < tier3_start && tier3_start < tier2_start && tier2_start < char_start,
        "简拼桶序必须严格遵循 4音节整词 → 3音节阶梯 → 2音节阶梯 → 首声母单字: {:?}",
        &texts[..texts.len().min(20)]
    );
    assert!(texts.contains(&"发大水") && texts.contains(&"反对"));
    let chars: Vec<&str> = results
        .iter()
        .filter(|r| r.consumed_end == 1 && r.text.chars().count() == 1)
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(
        chars.first().copied(),
        Some("发"),
        "f 的单字按词频: {:?}",
        &chars[..8]
    );
    assert_eq!(
        chars.len(),
        64,
        "首声母 f 必须完整枚举全部 64 个单字（不得被旧 36 上限截断）"
    );

    let nh = decoder.decode("nh", 32);
    assert!(
        nh.iter().all(|r| r.text != "嗯"),
        "边缘叹词音节 n 不得冒出「嗯」: {:?}",
        nh.iter().map(|r| &r.text).collect::<Vec<_>>()
    );
    assert!(
        nh.iter().any(|r| r.text == "你" && r.consumed_end == 1),
        "nh 整词之后应包含声母 n 的单字「你」"
    );
}

#[test]
fn abbrev_gwy_decodes_guowuyuan() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let results = decoder_with_abbrev(&*dict, &trie).decode("gwy", 8);
    assert!(
        results.iter().any(|r| r.text == "国务院"),
        "简拼 gwy 应解码出「国务院」，got {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let hit = results.iter().find(|r| r.text == "国务院").unwrap();
    assert_eq!(hit.source, CandidateSource::Jianpin);
    assert_eq!(hit.word_count, 1);
}

#[test]
fn duplicate_text_provenance_prefers_exact() {
    let entries = vec![raw("nihao", "你好", 9_000)];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let base = decoder
        .decode("nihao", 1)
        .into_iter()
        .next()
        .expect("nihao should decode");
    let mut correction = base.clone();
    correction.source = CandidateSource::Correction;
    correction.has_exact_edge = false;
    correction.has_fuzzy_edge = false;
    correction.has_correction_edge = true;
    let mut exact = base;
    exact.source = CandidateSource::Viterbi;
    exact.has_exact_edge = true;
    exact.has_fuzzy_edge = false;
    exact.has_correction_edge = false;
    let mut results = vec![correction, exact];
    ViterbiDecoder::merge_result_provenance(&mut results);
    assert_eq!(results.len(), 1, "同一文本必须合并");
    assert_eq!(results[0].provenance_rank(), 3, "Exact 必须胜过 Correction");
    assert!(results[0].has_exact_edge);
    assert!(!results[0].has_correction_edge);
}

#[test]
fn correction_edge_source_is_distinguishable() {
    // P0a：纠错边路径标记 CandidateSource::Correction，供 RawPassThrough 守卫。
    let entries = vec![
        raw("shang", "上", 9000),
        raw("hai", "海", 8000),
        raw("shanghai", "上海", 9500),
    ];
    // 测试夹具：无码元表（形码形态）——`LexEntry::new` 不携带 units/alt。
    let handle = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&handle, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    // "shagn" → TypoCorrection 到 "shang"；再接 "hai" → 上海
    let results = decoder.decode("shagnhai", 8);
    let hit = results.iter().find(|r| r.text == "上海");
    assert!(
        hit.is_some(),
        "TypoCorrection 应恢复「上海」，got {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let hit = hit.unwrap();
    assert_eq!(
        hit.source,
        CandidateSource::Correction,
        "纠错路径必须可区分"
    );
    assert!(
        hit.has_correction_edge,
        "纠错路径必须保留 correction provenance"
    );
    assert_eq!(hit.provenance_rank(), 1, "Correction 优先级最低");
}

#[test]
fn correction_recovers_transposed_syllable_in_shanghai() {
    assert!(
        kernel::foundation::decode_policy::parse_input(&build_syllable_trie(), "shagnhai")
            .correction_worthwhile,
        "service-level correction gate must accept shagnhai"
    );
    // 生产词库里「还」频次高于「海」。若纠错后不能按规范拼音拼整词，
    // 质量收束只会留下「上还」，「上海」整词进不了窗。
    let entries = vec![
        raw("shang", "上", 9000),
        raw("hai", "还", 50_000),
        raw("hai", "海", 8_000),
        raw("shanghai", "上海", 41_000),
        raw("shanghai", "伤害", 33_000),
    ];
    let handle = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&handle, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    assert!(
        !ViterbiDecoder::new(&handle, &trie)
            .decode("shagnhai", 16)
            .iter()
            .any(|result| result.text == "上海"),
        "without correction, the transposed spelling must not decode to 上海"
    );
    let results = decoder.decode("shagnhai", 16);
    let hit = results
        .iter()
        .find(|result| result.text == "上海")
        .unwrap_or_else(|| {
            panic!(
                "shagnhai should recover whole-word 上海 via shang+hai: {:?}",
                results
                    .iter()
                    .map(|result| result.text.as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(hit.source, CandidateSource::Correction);
    assert_eq!(
        hit.word_count, 1,
        "上海 must be a lexicon whole word, not 上+海"
    );
    assert!(
        results.iter().take(9).any(|result| result.text == "上海"),
        "corrected Shanghai must fit in the default candidate page: {:?}",
        results
            .iter()
            .take(9)
            .map(|result| result.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn phrase_recovery_recovers_ainin_to_aini() {
    // P3：`nin` 的单音节删键仍关闭，但区间 PhraseRecovery 可以恢复
    // 多字目标「爱你」。
    let entries = vec![
        raw("ai", "爱", 9_000),
        raw("ni", "你", 9_000),
        raw("nin", "您", 9_000),
        raw("aini", "爱你", 9_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("ainin", 12);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.contains(&"爱你"),
        "P3 PhraseRecovery should restore 爱你: {texts:?}"
    );
}

#[test]
fn protection_score_normalizes_word_length() {
    let short_dict = dict_of(&[raw("ai", "爱", 6_000)]);
    let long_dict = dict_of(&[raw("woaini", "我爱你", 6_000)]);
    let short = DictEntry::from(short_dict.query_exact("ai", 1).remove(0));
    let long = DictEntry::from(long_dict.query_exact("woaini", 1).remove(0));
    assert!(
        !ViterbiDecoder::entry_is_protective(&short),
        "2 字低频词不应仅因原始频次门槛被保护"
    );
    assert!(
        ViterbiDecoder::entry_is_protective(&long),
        "同原始频次的 4 字词应按长度归一获得保护"
    );
}

#[test]
fn fuzzy_hunan_survives_in_long_sentence() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, FuzzyPair};
    let entries = vec![
        raw("woqu", "我去", 9_000),
        raw("lvyou", "旅游", 9_000),
        raw("funan", "富南", 1_000),
        raw("hunan", "湖南", 9_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "f", b: "h" }]);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4))
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                max_edit_distance: 1,
                max_transpositions: 1,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        });
    let results = decoder.decode("woqufunanlvyou", 20);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.iter().any(|text| text.contains("湖南")),
        "长句中的 funan 仍应保留 f-h Fuzzy 湖南: {texts:?}"
    );
}

#[test]
fn fuzzy_hunan_survives_exact_protection() {
    use kernel::foundation::fuzzy::{FuzzyMatcher, FuzzyPair};
    let entries = vec![raw("funan", "富南", 1_000), raw("hunan", "湖南", 9_000)];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let matcher = FuzzyMatcher::new(&[FuzzyPair { a: "f", b: "h" }]);
    let decoder = ViterbiDecoder::new(&*dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4))
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                max_edit_distance: 1,
                max_transpositions: 1,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        });
    let results = decoder.decode("funan", 9);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(texts.contains(&"湖南"), "f-h Fuzzy 必须保留: {texts:?}");
}

#[test]
fn exact_word_is_not_replaced_by_neighbor_key_substitution() {
    // 用户正常输入 `aini` 时，`ni` 不能被 n→j 的邻键替换纠成 `aiji`。
    // 词典里同时存在「爱你」和「爱鸡」，后者频率更高以放大旧行为。
    let entries = vec![
        raw("ai", "爱", 9000),
        raw("ni", "你", 9000),
        raw("ji", "鸡", 9000),
        raw("zi", "子", 9000),
        raw("aini", "爱你", 9500),
        raw("aiji", "爱鸡", 65000),
        raw("zini", "子女", 65000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("aini", 9);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("爱你"),
        "{texts:?}"
    );
    assert!(
        !texts.contains(&"爱鸡"),
        "合法整词不得被邻键替换纠错: {texts:?}"
    );
    assert!(
        !texts.contains(&"子女"),
        "合法整词不得被字母替换纠错: {texts:?}"
    );
}

#[test]
fn typo_quality_corpus_checks_recall_exact_stability_and_latency() {
    let entries = vec![
        raw("shang", "上", 9000),
        raw("hai", "海", 8000),
        raw("shanghai", "上海", 9500),
        raw("shan", "山", 7000),
        raw("er", "儿", 7000),
        raw("nai", "奶", 6000),
        raw("ni", "你", 9000),
        raw("hao", "好", 8000),
        raw("nihao", "你好", 9500),
        raw("zhong", "中", 9000),
        raw("guo", "国", 8500),
        raw("zhongguo", "中国", 9500),
        raw("bei", "北", 9000),
        raw("jing", "京", 8500),
        raw("beijing", "北京", 9500),
        raw("ping", "苹", 8500),
        raw("pingguo", "苹果", 9500),
        raw("chi", "吃", 8500),
        raw("fan", "饭", 8000),
        raw("chifan", "吃饭", 9500),
        raw("xiao", "小", 8500),
        raw("zi", "子", 8000),
        raw("xiaozi", "小子", 9500),
        raw("xian", "现", 9000),
        raw("zai", "在", 8500),
        raw("xianzai", "现在", 9500),
        raw("da", "大", 9000),
        raw("jia", "家", 8500),
        raw("dajiahao", "大家好", 9500),
        raw("peng", "朋", 8500),
        raw("you", "友", 8000),
        raw("pengyou", "朋友", 9500),
        raw("neng", "能", 8500),
        raw("li", "力", 8000),
        raw("nengli", "能力", 9500),
        raw("guo", "过", 9000),
        raw("du", "度", 8500),
        raw("guodu", "过度", 9500),
    ];
    let handle = dict_of(&entries);
    let trie = build_syllable_trie();
    let plain = ViterbiDecoder::new(&handle, &trie);
    let corrected = ViterbiDecoder::new(&handle, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });

    let exact_cases = [("shanghai", "上海"), ("nihao", "你好")];
    let mut retained_exact = 0;
    let mut total_exact = 0;
    let mut exact_top1_stable = 0;
    let mut false_top1 = 0;
    for (input, expected) in exact_cases {
        let baseline: Vec<_> = plain
            .decode(input, 9)
            .into_iter()
            .take(9)
            .map(|result| result.text)
            .collect();
        let with_typo: Vec<_> = corrected
            .decode(input, 9)
            .into_iter()
            .take(9)
            .map(|result| result.text)
            .collect();
        assert_eq!(baseline.first().map(String::as_str), Some(expected));
        if with_typo.first() == baseline.first() {
            exact_top1_stable += 1;
        }
        if with_typo.first().is_some_and(|text| text != expected) {
            false_top1 += 1;
        }
        retained_exact += baseline
            .iter()
            .filter(|text| with_typo.contains(text))
            .count();
        total_exact += baseline.len();
    }

    // P1 只保留非法音节/切分残留的纠错用例。
    // 合法音节的插入、删除与整词盲删已关闭；这些词组召回由 P3
    // PhraseRecovery 的区间通道承接，不能在 P1 质量门里冒充通过。
    let typo_cases = [
        ("shagnhai", "上海"),
        ("oingguo", "苹果"),
        ("vhifan", "吃饭"),
        ("dhanghai", "上海"),
        ("xioazi", "小子"),
        ("penggyou", "朋友"),
    ];
    let mut recovered = 0;
    for (input, expected) in typo_cases {
        assert!(
            !plain
                .decode(input, 9)
                .iter()
                .take(9)
                .any(|result| result.text == expected),
            "without correction, {input} must not recall {expected}"
        );
        let results = corrected.decode(input, 9);
        let target = results
            .iter()
            .take(9)
            .find(|result| result.text == expected)
            .unwrap_or_else(|| {
                panic!(
                    "{input} should recall {expected} in Top-9: {:?}",
                    results
                        .iter()
                        .map(|result| result.text.as_str())
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(target.source, CandidateSource::Correction);
        recovered += 1;
    }

    let mut latency_samples = Vec::with_capacity(100);
    for _ in 0..100 {
        let start = std::time::Instant::now();
        std::hint::black_box(corrected.decode("shagnhai", 9));
        latency_samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    latency_samples.sort_by(f64::total_cmp);
    let percentile = |quantile: f64| {
        latency_samples[((latency_samples.len() - 1) as f64 * quantile).round() as usize]
    };
    let p95_ms = percentile(0.95);
    assert!(
        p95_ms.is_finite() && p95_ms < 50.0,
        "synthetic p95 latency {p95_ms:.3}ms"
    );
    eprintln!(
        "typo-quality synthetic: exact_top1_stability={}/{} exact_top9_retention={}/{} \
             false_top1={}/{} typo_top9_recall={}/{} latency_ms p50={:.3} p95={:.3} p99={:.3}",
        exact_top1_stable,
        exact_cases.len(),
        retained_exact,
        total_exact,
        false_top1,
        exact_cases.len(),
        recovered,
        typo_cases.len(),
        percentile(0.50),
        percentile(0.95),
        percentile(0.99),
    );
    assert_eq!(exact_top1_stable, exact_cases.len());
    assert_eq!(retained_exact, total_exact);
    assert_eq!(false_top1, 0);
}

#[test]
fn valid_danjiahao_insert_delete_is_closed() {
    // P1：`dan` 是合法完整音节，插入/删除关闭；`大家好` 由 P3
    // PhraseRecovery 恢复，不能在 P1 通过单音节纠错生成。
    let entries = vec![
        raw("da", "大", 9000),
        raw("dan", "单", 9500),
        raw("jia", "家", 8500),
        raw("hao", "好", 8000),
    ];
    let handle = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&handle, &trie).with_correction(CorrectionDecodeConfig {
        policy: CorrectionPolicy {
            typo_correction: true,
            max_edit_distance: 1,
            max_transpositions: 1,
            ..CorrectionPolicy::default()
        },
        penalty: -3.0,
    });
    let results = decoder.decode("danjiahao", 9);
    assert!(
        !results.iter().take(9).any(|result| result.text == "大家好"),
        "valid dan -> da insertion must be closed: {:?}",
        results
            .iter()
            .map(|result| (result.text.as_str(), result.source))
            .collect::<Vec<_>>()
    );
}

#[test]
fn legacy_whole_deletion_lane_is_off() {
    let handle = dict_of(&[raw("dajiahao", "大家好", 9000)]);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&handle, &trie)
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                max_edit_distance: 1,
                max_transpositions: 1,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        })
        .with_latency_budget(1);
    let results = decoder.decode("danjiahao", 9);
    assert!(
        !results.iter().any(|result| result.text == "大家好"),
        "legacy #4 blind whole-input deletion must stay off: {:?}",
        results
            .iter()
            .map(|result| result.text.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn p4_real_lexicon_dual_track_smoke() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: no production lexicon");
        return;
    };
    let dict = DictHandle::open(dir).expect("open production lexicon");
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                max_edit_distance: 1,
                max_transpositions: 1,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        })
        .with_qwerty_max_distance(1.15);

    let clean = ["nihao", "zhongguo", "shanghai", "danyuan", "fujian", "gege"];
    for input in clean {
        let results = decoder.decode(input, 6);
        eprintln!(
            "P4 clean {input}: {:?}",
            results
                .iter()
                .map(|r| (r.text.as_str(), r.source))
                .collect::<Vec<_>>()
        );
        assert!(
            results
                .first()
                .is_some_and(|r| r.source != CandidateSource::Correction),
            "clean input must not commit a correction-only top1: {input}"
        );
    }

    let errors = [("mihao", "你好"), ("beijin", "北京"), ("shanhai", "上海")];
    for (input, expected) in errors {
        let results = decoder.decode(input, 12);
        let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
        eprintln!("P4 error {input}: {texts:?}");
        assert!(
            texts.contains(&expected),
            "P3 phrase recovery must recall {expected} for {input}: {texts:?}"
        );
    }

    let started = std::time::Instant::now();
    for _ in 0..40 {
        std::hint::black_box(decoder.decode("jintianmihao", 12));
    }
    let per = started.elapsed().as_secs_f64() * 1000.0 / 40.0;
    eprintln!("P4 phrase latency: {per:.3} ms/decode");
    assert!(per < 50.0, "P4 phrase latency too high: {per:.3} ms");
}

#[test]
fn production_phrase_recovery_reaches_dajiahao() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: no production lexicon");
        return;
    };
    let dict = DictHandle::open(dir).expect("open production lexicon");
    let trie = build_syllable_trie();
    let policy = CorrectionPolicy {
        typo_correction: true,
        max_edit_distance: 1,
        max_transpositions: 1,
        ..CorrectionPolicy::default()
    };
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_correction(CorrectionDecodeConfig {
            policy,
            penalty: -3.0,
        })
        .with_latency_budget(16_667);
    let results = decoder.decode("danjiahao", 9);
    assert!(
        results.iter().any(|result| result.text == "大家好"),
        "P3 PhraseRecovery should recover 大家好: {:?}",
        results
            .iter()
            .map(|result| (result.text.as_str(), result.source))
            .collect::<Vec<_>>()
    );
}

#[test]
fn unexplained_tail_does_not_emit_ascii_oov() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let out = decoder.decode("nihaoxxx", 12);
    assert!(
        out.iter()
            .all(|r| !r.text.chars().any(|c| c.is_ascii_alphabetic())),
        "未解释残段不得进入候选文本: {:?}",
        out.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn apostrophe_hard_cut_pi_ao_not_piao() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    let atomic = decoder.decode("piao", 5);
    assert!(
        atomic.iter().any(|r| r.text == "票"),
        "无隔音时 piao 应保留最大原子「票」，got {:?}",
        atomic.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let cut = decoder.decode("pi'ao", 5);
    assert!(
        cut.iter().any(|r| r.text == "皮袄"),
        "隔音 pi'ao 应拼出「皮袄」，got {:?}",
        cut.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert!(
        !cut.iter().any(|r| r.text == "票"),
        "硬切后不得再出原子「票」"
    );
}

#[test]
fn apostrophe_hard_cut_blocks_fuzzy_ian_iang_on_xian_span() {
    // `xi'an` 字母跨度是合法单音节 `xian`；默认模糊 `ian↔iang` 若仍对
    // 跨硬切跨度展开，会把整段打成「想」并冲掉「西安」。
    let entries = vec![
        raw("xi", "西", 9000),
        raw("an", "安", 8000),
        raw("xian", "先", 9500),
        raw("xian", "西安", 10000),
        raw("xiang", "想", 20000),
    ];
    let handle = dict_of(&entries);
    let trie = build_syllable_trie();
    use kernel::foundation::fuzzy::{FuzzyMatcher, FuzzyPair};
    let matcher = FuzzyMatcher::new(&[
        FuzzyPair { a: "an", b: "ang" },
        FuzzyPair {
            a: "ian",
            b: "iang",
        },
    ]);
    let decoder = ViterbiDecoder::new(&handle, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4));
    let cut = decoder.decode("xi'an", 8);
    let texts: Vec<&str> = cut.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.iter().any(|t| *t == "西安"),
        "xi'an 硬切应出「西安」，got {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| *t == "想"),
        "跨硬切不得模糊成「想」，got {texts:?}"
    );
}

#[test]
fn apostrophe_partial_cut_keeps_liayi_word_and_still_blocks_piao() {
    // `lia'yi` 只隔在阿|姨。三字整词「李阿姨」的音节是 li|a|yi，
    // 这条硬切落在其中一条边界上，整词必须留下。`pi'ao` 仍不能出单字「票」。
    let entries = vec![
        raw("li", "李", 8000),
        raw("a", "阿", 5000),
        raw("yi", "一", 18000),
        raw("yi", "姨", 4000),
        raw("liayi", "李阿姨", 9000),
        raw("lia", "俩", 20000),
        raw("piao", "票", 8000),
        raw("pi", "皮", 5000),
        raw("ao", "袄", 4000),
        raw("piao", "皮袄", 7000),
    ];
    let handle = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&handle, &trie);
    let cut = decoder.decode("lia'yi", 8);
    let texts: Vec<&str> = cut.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.iter().any(|t| *t == "李阿姨"),
        "lia'yi 应保留整词「李阿姨」，got {texts:?}"
    );
    let piao = decoder.decode("pi'ao", 8);
    let piao_texts: Vec<&str> = piao.iter().map(|r| r.text.as_str()).collect();
    assert!(
        piao_texts.iter().any(|t| *t == "皮袄"),
        "pi'ao 应拼出「皮袄」，got {piao_texts:?}"
    );
    assert!(
        !piao_texts.iter().any(|t| *t == "票"),
        "硬切后不得再出原子「票」，got {piao_texts:?}"
    );
}

#[test]
fn apostrophe_hard_cut_aligns_whole_word_pi_ao() {
    // 真实词典把「皮袄」按连写 pinyin "piao" 存储（无撇号）。硬切 pi'ao
    // 应把该整词作为「每字一个合法音节（pi|ao）」对齐命中，排在 皮+袄 拼接前。
    let entries = vec![
        raw("pi", "皮", 5000),
        raw("ao", "袄", 4000),
        raw("ao", "熬", 6000),
        raw("piao", "票", 8000),
        raw("piao", "皮袄", 7000),
    ];
    // 测试夹具：无码元表（形码形态）——`LexEntry::new` 不携带 units/alt。
    let handle = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&handle, &trie);

    // 无撇号：piao 仍是原子「票」（整词优先），不得切成 pi'ao
    let atomic = decoder.decode("piao", 5);
    assert!(
        atomic.iter().any(|r| r.text == "票"),
        "piao 应含「票」，got {:?}",
        atomic.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );

    // 有撇号：连写整词「皮袄」经硬切对齐命中，且不出现「票」
    let cut = decoder.decode("pi'ao", 5);
    let texts: Vec<&str> = cut.iter().map(|r| r.text.as_str()).collect();
    assert!(
        texts.contains(&"皮袄"),
        "pi'ao 应拼出整词「皮袄」，got {texts:?}"
    );
    assert!(
        !texts.contains(&"票"),
        "硬切后不得再出原子「票」，got {texts:?}"
    );
}

#[test]
fn abbrev_nhao_mixed_incomplete_pinyin() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let without = ViterbiDecoder::new(&*dict, &trie).decode("nhao", 8);
    assert!(
        !without.iter().any(|r| r.text == "你好"),
        "无 Abbreviation 边时 nhao 不应拼出「你好」"
    );
    let with = decoder_with_abbrev(&*dict, &trie).decode("nhao", 8);
    let hit = with.iter().find(|r| r.text == "你好");
    assert!(
        hit.is_some(),
        "混输 n+hao 应作为 Lattice 假设得到「你好」，got {:?}",
        with.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let hit = hit.unwrap();
    assert_eq!(hit.source, CandidateSource::Jianpin);
    assert_eq!(
        hit.word_count, 1,
        "joined-pinyin 整词提升后应为 word_count=1，got {}",
        hit.word_count
    );
    assert!(hit.has_multi_char_word);
}

/// 混输整词召回必须独立于单字候选窗口与句子 Beam。
///
/// 「年」故意比「你」高频；`per_initial=1` 时组合路径只能看到 nian，
/// 无法靠「你 + 好」拼回 nihao。直接 whole-word lane 仍必须召回「你好」。
#[test]
fn mixed_abbrev_whole_word_survives_single_char_and_beam_pruning() {
    let entries = vec![
        raw("nian", "年", 60_000),
        raw("ni", "你", 10_000),
        raw("hao", "好", 50_000),
        raw("nihao", "你好", 55_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_config(DecodeConfig {
            capture_words: false,
            beam_width: 1,
            ..DecodeConfig::default()
        })
        .with_abbreviation(AbbrevDecodeConfig {
            per_initial: 1,
            wholes: 8,
            ..AbbrevDecodeConfig::default()
        });

    let results = decoder.decode("nhao", 8);
    let hit = results
        .iter()
        .find(|r| r.text == "你好")
        .unwrap_or_else(|| {
            panic!(
                "nhao 的 whole-word lane 不得依赖「你」进入单字 Beam: {:?}",
                results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
            )
        });
    assert_eq!(hit.source, CandidateSource::Jianpin);
    assert_eq!(hit.word_count, 1);
    assert_eq!(hit.consumed_end, 4);
}

/// Deadline 只能降级召回宽度，不能把“多词完整句”降级成前缀。
#[test]
fn deadline_rescue_keeps_multiword_full_sentence() {
    let entries = vec![
        raw("wo", "我", 60_000),
        raw("zai", "在", 60_000),
        raw("beijingdaxue", "北京大学", 60_000),
        raw("fujin", "附近", 60_000),
        raw("daqiu", "打球", 60_000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie).with_latency_budget(1);

    let results = decoder.decode("wozaibeijingdaxuefujindaqiu", 12);
    assert_eq!(
        results.first().map(|r| r.text.as_str()),
        Some("我在北京大学附近打球"),
        "deadline 后必须保留 Exact 小束的全覆盖句，got {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    assert!(results[0].word_count > 1);
    assert_eq!(results[0].consumed_end, "wozaibeijingdaxuefujindaqiu".len());
}

#[test]
fn abbrev_does_not_outrank_full_pinyin_nihao() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let results = decoder_with_abbrev(&*dict, &trie).decode("nihao", 5);
    assert!(!results.is_empty());
    assert_eq!(
        results[0].text,
        "你好",
        "全拼 nihao 仍应排在简拼假设之前，got {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn abbrev_tier2_incremental_matches_full() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = decoder_with_abbrev(&*dict, &trie);
    let (_r0, cache0) = decoder.decode_with_cache("nhao", 5);
    let (full, _c1) = decoder.decode_with_cache("nha", 5);
    let inc = decoder.decode_incremental("nha", &cache0, 5);
    assert!(inc.is_some(), "简拼开启时尾删应可增量");
    let (inc_results, _ci) = inc.unwrap();
    assert_eq!(inc_results.len(), full.len());
    for (a, b) in inc_results.iter().zip(full.iter()) {
        assert_eq!(a.text, b.text);
        assert!((a.score - b.score).abs() < 1e-9);
    }
}

/// 五.2（评审缺陷）：尾删增量重建末列后必须与全量同构地注入简拼整词种子
/// （bj→北京 类：种子不在声母 Top-K 窗口内，拼接路径碰不到）。
/// 既有 "nha" 差分测试的缩写 key 含非法声母 'a'，种子必空，测不到此路径。
#[test]
fn abbrev_seed_survives_tier2_incremental() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = decoder_with_abbrev(&*dict, &trie);
    let (_r0, cache0) = decoder.decode_with_cache("bjh", 5);
    let (full, _c1) = decoder.decode_with_cache("bj", 5);
    assert!(
        full.iter().any(|r| r.text == "北京"),
        "前提：全量 bj 应含简拼种子整词 北京，got {:?}",
        full.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let inc = decoder
        .decode_incremental("bj", &cache0, 5)
        .expect("尾删 bjh→bj 应可增量");
    let (inc_results, _ci) = inc;
    assert_eq!(inc_results.len(), full.len(), "差分全等：结果数");
    for (a, b) in inc_results.iter().zip(full.iter()) {
        assert_eq!(a.text, b.text, "差分全等：序列文本");
        assert!((a.score - b.score).abs() < 1e-9);
    }
}

/// 一.2（评审缺陷）：贪心最长匹配不完备——"xiani" 取 xian 后剩 'i' 判死，
/// 但 xia|ni 是合法完全切分。完备性以音节覆盖 DP 为准。
#[test]
fn complete_parse_dp_fallback_covers_greedy_stranding() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&*dict, &trie);
    // 贪心搁浅但 DP 可解
    assert!(decoder.is_complete_parse("xiani"), "xia|ni 合法");
    assert!(decoder.is_complete_parse("dani"), "da|ni 合法");
    assert!(decoder.is_complete_parse("fani"), "fa|ni 合法");
    // 真残键仍判 false
    assert!(!decoder.is_complete_parse("xianik"), "尾 'k' 不可起音节");
    assert!(decoder.is_complete_parse("xianin"), "xia|nin（您）合法覆盖");
    assert!(!decoder.is_complete_parse("zh"), "声母串不可完全切分");
    assert!(decoder.is_complete_parse(""), "空串约定为 true");
    assert!(decoder.is_complete_parse("xian"), "单音节仍 true");
}

/// 残键尾的 prefix 结果不得被 `pinyin_fits` 按“词条长于跨度”全部丢掉：
/// `zh` 应能补全到 `这` / `这个` / `中`，且只消费已键入的 2 字节。
#[test]
fn residual_prefix_completion_emits_longer_words() {
    let entries = vec![
        raw("zhe", "这", 52_340),
        raw("zhege", "这个", 53_972),
        raw("zhong", "中", 53_940),
        raw("zhongguo", "中国", 51_200),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("zh", 42);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(texts.contains(&"这个"), "top={texts:?}");
    assert!(texts.contains(&"中"), "top={texts:?}");
    let zhege = results.iter().find(|r| r.text == "这个").expect("这个");
    assert_eq!(zhege.consumed_end, 2, "补全只消费已键入的 zh");
    assert_eq!(
        zhege.source,
        CandidateSource::Jianpin,
        "prefix 补全是预测性来源，不得冒充 Exact"
    );
}

/// 五.1（评审缺陷）：prune_beam 多样性保底必须保留**得分最高**的多词态，
/// 而非插入序首个（注释承诺「最佳多词」）。
#[test]
fn prune_beam_keeps_best_multi_state() {
    let mk = |text: &str, raw: f64, wc: usize, nc: usize| DpState {
        words: Vec::new(),
        reading: None,
        raw,
        channel_loglik: 0.0,
        text: text.to_string(),
        last_word: text.to_string(),
        content_sig: String::new(),
        word_count: wc,
        num_chars: nc,
        head_is_user: false,
        contains_user_word: false,
        contains_recent_word: false,
        has_abbrev_edge: false,
        has_prediction_edge: false,
        has_fuzzy_edge: false,
        has_exact_edge: false,
        has_correction_edge: false,
        fuzzy_steps: 0,
        joined_pinyin: String::new(),
        syllable_count: nc,
        tail_complete: true,
        consumed_end: nc,
        syllable_ends: Vec::new(),
        head_end: 0,
        head_chars: 0,
        has_multi_char_word: wc > 1 || nc > 1,
        max_han: 1,
        all_transitions_seen: true,
        min_seen_bigram_ln: f64::INFINITY,
    };
    let (alpha, wb, bonus) = (0.75, 0.5, 2.0);
    let states = vec![
        mk("单甲", 100.0, 1, 1),
        mk("单乙", 90.0, 1, 1),
        // 劣质多词在前：旧实现 find() 取首个多词会错选它
        mk("劣多", 10.0, 2, 2),
        mk("优多", 50.0, 2, 2),
    ];
    let pruned = prune_beam(states, 2, alpha, wb, bonus, 12.0, false, false);
    assert!(
        pruned.iter().any(|s| s.text == "优多"),
        "保底位应填入归一化分最高的多词态，got {:?}",
        pruned.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()
    );
}

/// 用户词路径分数可以低于束宽。剪枝仍留最后一席，且不被「全单字时换多词」顶掉。
#[test]
fn prune_beam_reserves_one_user_path() {
    let mk = |text: &str, raw: f64, user: bool| DpState {
        words: Vec::new(),
        reading: None,
        raw,
        channel_loglik: 0.0,
        text: text.to_string(),
        last_word: text.to_string(),
        content_sig: String::new(),
        word_count: 1,
        num_chars: 2,
        head_is_user: user,
        contains_user_word: user,
        contains_recent_word: false,
        has_abbrev_edge: false,
        has_prediction_edge: false,
        has_fuzzy_edge: false,
        has_exact_edge: false,
        has_correction_edge: false,
        fuzzy_steps: 0,
        joined_pinyin: String::new(),
        syllable_count: 2,
        tail_complete: true,
        consumed_end: 2,
        syllable_ends: Vec::new(),
        head_end: 0,
        head_chars: 0,
        has_multi_char_word: true,
        max_han: 2,
        all_transitions_seen: true,
        min_seen_bigram_ln: f64::INFINITY,
    };
    let (alpha, wb, bonus) = (0.75, 0.5, 2.0);
    let states = vec![
        mk("高频甲", 100.0, false),
        mk("高频乙", 90.0, false),
        mk("研九生", 1.0, true),
    ];
    let pruned = prune_beam(states, 2, alpha, wb, bonus, 12.0, false, false);
    let texts: Vec<&str> = pruned.iter().map(|s| s.text.as_str()).collect();
    assert!(
        texts.contains(&"研九生"),
        "束宽容不下用户词时仍须留一席，got {texts:?}"
    );
    assert!(
        texts.contains(&"高频甲"),
        "最高分路径仍须留下，got {texts:?}"
    );
}

/// 刚提交的词分数可以低于束宽，且不能挤掉已经留下的用户词席位。
#[test]
fn prune_beam_reserves_one_recent_path() {
    let mk = |text: &str, raw: f64, user: bool, recent: bool| DpState {
        words: Vec::new(),
        reading: None,
        raw,
        channel_loglik: 0.0,
        text: text.to_string(),
        last_word: text.to_string(),
        content_sig: String::new(),
        word_count: 1,
        num_chars: 2,
        head_is_user: user,
        contains_user_word: user,
        contains_recent_word: recent,
        has_abbrev_edge: false,
        has_prediction_edge: false,
        has_fuzzy_edge: false,
        has_exact_edge: false,
        has_correction_edge: false,
        fuzzy_steps: 0,
        joined_pinyin: String::new(),
        syllable_count: 2,
        tail_complete: true,
        consumed_end: 2,
        syllable_ends: Vec::new(),
        head_end: 0,
        head_chars: 0,
        has_multi_char_word: true,
        max_han: 2,
        all_transitions_seen: true,
        min_seen_bigram_ln: f64::INFINITY,
    };
    let (alpha, wb, bonus) = (0.75, 0.5, 2.0);
    let states = vec![
        mk("高频甲", 100.0, false, false),
        mk("高频乙", 90.0, false, false),
        mk("研九生", 2.0, true, false),
        mk("北境", 1.0, false, true),
    ];
    let pruned = prune_beam(states, 3, alpha, wb, bonus, 12.0, false, false);
    let texts: Vec<&str> = pruned.iter().map(|s| s.text.as_str()).collect();
    assert!(
        texts.contains(&"北境"),
        "束宽容不下刚提交的词时仍须留一席，got {texts:?}"
    );
    assert!(
        texts.contains(&"研九生"),
        "用户词席位不能被刚提交的词顶掉，got {texts:?}"
    );
    assert!(
        texts.contains(&"高频甲"),
        "最高分路径仍须留下，got {texts:?}"
    );
}

/// 评审二（缺陷）：prune_beam 必须**先去重再截断**。旧实现先
/// `truncate(beam_width)` 再去重：同文多态霸占 Top 席位时，去重后
/// 有效 beam 坍缩（饥饿），排名靠后的独有文本态直接丢席位。
#[test]
fn prune_beam_dedups_before_truncate() {
    let mk = |text: &str, raw: f64| DpState {
        words: Vec::new(),
        reading: None,
        raw,
        channel_loglik: 0.0,
        text: text.to_string(),
        last_word: text.to_string(),
        content_sig: String::new(),
        word_count: 1,
        num_chars: 2,
        head_is_user: false,
        contains_user_word: false,
        contains_recent_word: false,
        has_abbrev_edge: false,
        has_prediction_edge: false,
        has_fuzzy_edge: false,
        has_exact_edge: false,
        has_correction_edge: false,
        fuzzy_steps: 0,
        joined_pinyin: String::new(),
        syllable_count: 2,
        tail_complete: true,
        consumed_end: 2,
        syllable_ends: Vec::new(),
        head_end: 0,
        head_chars: 0,
        has_multi_char_word: true,
        max_han: 2,
        all_transitions_seen: true,
        min_seen_bigram_ln: f64::INFINITY,
    };
    let states = vec![
        mk("同文", 100.0),
        mk("同文", 99.0),
        mk("同文", 98.0),
        mk("独苗", 97.0),
    ];
    let pruned = prune_beam(states, 2, 0.75, 0.5, 2.0, 12.0, false, false);
    assert_eq!(
        pruned.len(),
        2,
        "同文×3 去重后应让位给独苗，而非坍缩成 1 条，got {:?}",
        pruned.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()
    );
    assert!(pruned.iter().any(|s| s.text == "独苗"));
}

/// 性能重构语义钉（A：prune_beam 去重 position()→HashMap）：
/// 去重代表选择规则必须逐位保持 —— 同文取最优代表时**完整尾优先**、
/// 同尾再比归一化分；代表写回**首次出现槽位**（不改变去重后集合，
/// 只改变该文本的承载状态）。任何一条被放宽/写错顺序都会在此暴露。
#[test]
fn prune_beam_dedup_representative_rules_pinned() {
    let mk = |text: &str, raw: f64, tail_complete: bool| DpState {
        words: Vec::new(),
        reading: None,
        raw,
        channel_loglik: 0.0,
        text: text.to_string(),
        last_word: text.to_string(),
        content_sig: String::new(),
        word_count: 1,
        num_chars: 2,
        head_is_user: false,
        contains_user_word: false,
        contains_recent_word: false,
        has_abbrev_edge: false,
        has_prediction_edge: false,
        has_fuzzy_edge: false,
        has_exact_edge: false,
        has_correction_edge: false,
        fuzzy_steps: 0,
        joined_pinyin: String::new(),
        syllable_count: 2,
        tail_complete,
        consumed_end: 2,
        syllable_ends: Vec::new(),
        head_end: 0,
        head_chars: 0,
        has_multi_char_word: true,
        max_han: 2,
        all_transitions_seen: true,
        min_seen_bigram_ln: f64::INFINITY,
    };
    let (alpha, wb, bonus) = (0.75, 0.5, 2.0);

    // 完整尾优先：高分残尾代表被低分完整尾替换（raw 30 胜 raw 50）
    let pruned = prune_beam(
        vec![
            mk("甲", 50.0, false),
            mk("乙", 40.0, true),
            mk("甲", 30.0, true),
        ],
        8,
        alpha,
        wb,
        bonus,
        12.0,
        false,
        false,
    );
    assert_eq!(pruned.len(), 2, "同文去重后只剩 甲/乙");
    let jia = pruned.iter().find(|s| s.text == "甲").expect("甲 保留");
    assert!(jia.tail_complete, "完整尾优先：甲 代表须为后到 complete 态");
    assert!(
        (jia.raw - 30.0).abs() < 1e-12,
        "槽位写回：complete 低分态替换残尾高分态"
    );

    // 同尾再比分：complete 组内取归一化分更高者（60 胜 50）
    let pruned = prune_beam(
        vec![
            mk("丙", 50.0, true),
            mk("丙", 60.0, true),
            mk("丁", 55.0, true),
        ],
        8,
        alpha,
        wb,
        bonus,
        12.0,
        false,
        false,
    );
    let bing = pruned.iter().find(|s| s.text == "丙").expect("丙 保留");
    assert!((bing.raw - 60.0).abs() < 1e-12, "同尾去重取高分代表");

    // 反向不替换：先到完整尾不被后到残尾抢位
    let pruned = prune_beam(
        vec![mk("戊", 10.0, true), mk("戊", 90.0, false)],
        8,
        alpha,
        wb,
        bonus,
        12.0,
        false,
        false,
    );
    assert_eq!(pruned.len(), 1);
    assert!(pruned[0].tail_complete && (pruned[0].raw - 10.0).abs() < 1e-12);
}

/// 多字首词的拼音字节数和文本字节数不同（领导：7 vs 6）时，
/// 首字轴仍应落在文本字符边界上并生成 `领导爱滑冰`。
#[test]
fn first_char_axis_after_mismatched_prefix_bytes_is_generated() {
    let entries = vec![
        raw("lingdao", "领导", 20000),
        raw("ai", "唉", 19000),
        raw("ai", "爱", 18000),
        raw("huabing", "滑冰", 20000),
        raw("huabing", "画饼", 8000),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let (results, _cache) = decoder.decode_with_cache("lingdaoaihuabing", 16);
    let shown: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(shown.first().copied(), Some("领导唉滑冰"), "{shown:?}");
    assert!(shown.contains(&"领导爱滑冰"), "{shown:?}");
    assert!(
        results
            .iter()
            .any(|r| r.sentence_axis.replacement == ReplacementKind::FirstChar),
        "{shown:?}"
    );
    assert_eq!(results[0].sentence_axis.axis_char, Some(2));
}

/// fallback 的不同切分必须带 `DifferentSegmentation`、非零 Family 和锚点；
/// 否则同步 4M 过滤会把它当成「未标注独立候选」，用最小 margin 删槽 0。
#[test]
fn fallback_different_segmentation_is_typed_with_nonzero_family() {
    let trie = build_syllable_trie();
    let entry = |p: &str, t: &str, f: u16| {
        let lens: Vec<usize> = split_syllables(&trie, p).iter().map(|s| s.len()).collect();
        LexEntry::new(p, t, f).with_syllables(&lens)
    };
    let entries = vec![
        entry("sheji", "设计", 20000),
        entry("sheji", "涉及", 19000),
        entry("di", "第", 20000),
        entry("di", "地", 19000),
        entry("di", "递", 18000),
        entry("di", "低", 17000),
        entry("badai", "第八代", 20000),
        entry("cihui", "词汇", 20000),
        entry("jiansuo", "检索", 20000),
        entry("yu", "与", 20000),
        entry("cunchuxitong", "存储系统", 20000),
    ];
    let dict = dict_of(&entries);
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let (results, _) = decoder.decode_with_cache("shejidibadaicihuijiansuoyucunchuxitong", 32);
    let fallback = results
        .iter()
        .find(|r| r.sentence_axis.replacement == ReplacementKind::DifferentSegmentation)
        .unwrap_or_else(|| {
            panic!(
                "没有 DifferentSegmentation: {:?}",
                results
                    .iter()
                    .map(|r| (&r.text, r.sentence_axis))
                    .collect::<Vec<_>>()
            )
        });
    assert_ne!(fallback.sentence_axis.family_key, 0);
    assert!(fallback.sentence_axis.axis_char.is_some());
    assert!(
        results.iter().any(|r| {
            r.sentence_axis.replacement == ReplacementKind::Cross && r.sentence_axis.family_key != 0
        }),
        "fallback 的 Cross 行也需要非零 Family"
    );
}

/// 陡列收到下限；平坦列按累积质量留住几乎全部。
#[test]
fn language_mass_keeps_floor_on_a_steep_column_and_width_on_a_flat_one() {
    let mk = |text: &str, raw: f64| DpState {
        words: Vec::new(),
        reading: None,
        raw,
        channel_loglik: 0.0,
        text: text.to_string(),
        last_word: text.to_string(),
        content_sig: String::new(),
        word_count: 1,
        num_chars: 2,
        head_is_user: false,
        contains_user_word: false,
        contains_recent_word: false,
        has_abbrev_edge: false,
        has_prediction_edge: false,
        has_fuzzy_edge: false,
        has_exact_edge: false,
        has_correction_edge: false,
        fuzzy_steps: 0,
        joined_pinyin: String::new(),
        syllable_count: 2,
        tail_complete: true,
        consumed_end: 2,
        syllable_ends: Vec::new(),
        head_end: 0,
        head_chars: 0,
        has_multi_char_word: true,
        max_han: 2,
        all_transitions_seen: true,
        min_seen_bigram_ln: f64::INFINITY,
    };
    let mut steep = vec![mk("优", 0.0)];
    for i in 0..12 {
        steep.push(mk(&format!("尾{i}"), -20.0));
    }
    let pruned = prune_beam(steep, 16, 0.75, 0.5, 2.0, 12.0, true, false);
    assert_eq!(pruned.len(), MASS_PRUNE_MIN);
    assert!(pruned.iter().any(|s| s.text == "优"));

    let flat: Vec<_> = (0..10)
        .map(|i| mk(&format!("平{i}"), -0.01 * i as f64))
        .collect();
    let pruned = prune_beam(flat, 16, 0.75, 0.5, 2.0, 12.0, true, false);
    assert_eq!(pruned.len(), 10, "平坦列的质量尾部仍大于 ε");
}

/// 评审三（缺陷）：简拼边门控必须按**跨度起点**判定，而非整输入
/// offset 0。旧门控使「全拼前缀 + 尾部简拼」混输（hao+n / women+x）
/// 的尾简拼边整块封死。
#[test]
fn mixed_abbrev_after_full_pinyin_prefix_decodes() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let dec = decoder_with_abbrev(&*dict, &trie);
    let results = dec.decode("haon", 9);
    assert!(
        results.iter().any(|r| r.text == "好你"),
        "haon = hao(全拼) + n(简拼→ni 你) 应产出 好你，got {:?}",
        results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    let results2 = dec.decode("womenx", 9);
    assert!(
        results2
            .iter()
            .any(|r| r.text.starts_with("我们") && r.text.chars().count() >= 3),
        "womenx = women(全拼) + x(简拼→先) 应产出我们开头的多字组合，got {:?}",
        results2.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
}

/// 评审五（缺陷）：简拼两处 delta 查询用了整键精确匹配
/// （键=声母 "d" vs 用户词典键=全拼 "dun"），结构上恒空；
/// 且 scheduler 混输上屏以 raw 简拼锚（"nh"）入 delta 时又被
/// 音节完备性过滤拒绝——用户词在简拼路径全程失效。
#[test]
fn delta_user_words_reach_abbrev_queries() {
    let (dict, _tmp) = make_dict();
    let trie = build_syllable_trie();
    let mut delta = crate::delta::DeltaLayer::new();
    delta.insert("dun", "敦", 3000u32);
    delta.insert("pengyou", "朋友", 4000u32);
    delta.insert("nh", "你好", 4200u32);
    let dec = ViterbiDecoder::new(&*dict, &trie).with_delta(&delta);

    let initials = dec.query_abbrev_initial("d", 8);
    assert!(
        initials.iter().any(|e| e.text == "敦"),
        "用户词典 敦(dun) 应在声母 d 简拼召回，got {:?}",
        initials.iter().map(|e| e.text.as_str()).collect::<Vec<_>>()
    );
    let wholes = dec.query_abbrev_wholes("py", 8);
    assert!(
        wholes.iter().any(|e| e.text == "朋友"),
        "用户词典 朋友(pengyou) 应在简拼 py 召回"
    );
    let wholes_nh = dec.query_abbrev_wholes("nh", 8);
    assert!(
        wholes_nh.iter().any(|e| e.text == "你好"),
        "以 raw 简拼键(nh) 入库的用户词应直查召回"
    );
}

/// 用户词权重投影到 u16 后高于静态词频。合并后不得按 `limit` 把静态
/// Top-N 挤掉，否则 `js` 会丢掉「结束」这类核心静态整词。
#[test]
fn userdict_abbrev_merge_keeps_static_js_wholes() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let dict = DictHandle::open(&dir).expect("open dict");
    let trie = build_syllable_trie();
    let baseline = decoder_with_abbrev(&dict, &trie).query_abbrev_wholes("js", 16);
    assert!(
        baseline.iter().any(|e| e.text == "结束"),
        "静态简拼 js 应含结束: {:?}",
        baseline.iter().map(|e| e.text.as_str()).collect::<Vec<_>>()
    );

    let mut delta = crate::delta::DeltaLayer::new();
    // 16 条高权重用户独有 js 词，足以在旧截断逻辑下占满 Top-16。
    let fillers = [
        "jiashan", "jieshi", "jiesong", "jiusong", "jinsong", "jiashu", "jiesuan", "jiusuan",
        "jinsuan", "jiaosong", "jiaosuan", "jueshi", "jingshi", "jianshi", "jiasu", "jiesu",
    ];
    for (i, py) in fillers.iter().enumerate() {
        let ch = char::from_u32(0x4E00 + i as u32).unwrap();
        delta.insert(*py, format!("用{ch}"), 65_000u32);
    }
    // 比 filler 更高，确保用户独有词也进窗；旧逻辑仍会挤掉静态「结束」。
    delta.insert("jinshi", "仅是", 66_000u32);

    let wholes = ViterbiDecoder::new(&dict, &trie)
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_delta(&delta)
        .query_abbrev_wholes("js", 16);
    let shown: Vec<_> = wholes.iter().map(|e| e.text.as_str()).collect();
    assert!(
        wholes.iter().any(|e| e.text == "结束"),
        "用户词占满高频槽后静态「结束」仍须召回: {shown:?}"
    );
    assert!(
        wholes.iter().any(|e| e.text == "仅是"),
        "用户词「仅是」仍应召回: {shown:?}"
    );
}

/// 长全拼 + Abbreviation：交互预算（生产词典）。
#[test]
#[ignore = "需词库：设置 AURI_LEXICON_ROOT，或把发布放到 data/lexicons/pinyin"]
fn long_full_pinyin_with_abbrev_stays_interactive() {
    // 走既有解析链（`AURI_LEXICON_ROOT` → 仓库 `data/lexicons` 向上探测），
    // 使本地用 /tmp 产物即可启用（不再硬编码单一仓库路径）。
    let dir = auri_lexical::dict_handle::resolve_pinyin_dict_path()
        .expect("no lexicon (set AURI_LEXICON_ROOT)");
    let dict = DictHandle::open(&dir).expect("open production dict");
    let trie = build_syllable_trie();
    let with = decoder_with_abbrev(&dict, &trie);
    let without = ViterbiDecoder::new(&dict, &trie);
    let input = "xianzainiangongzuodehenkaixin";
    let _ = with.decode("nihao", 5);
    let _ = without.decode("nihao", 5);
    let mut best_abbrev = f64::INFINITY;
    let mut best_plain = f64::INFINITY;
    for _ in 0..3 {
        let t0 = std::time::Instant::now();
        let _ = with.decode(input, 9);
        best_abbrev = best_abbrev.min(t0.elapsed().as_secs_f64() * 1000.0);
        let t1 = std::time::Instant::now();
        let _ = without.decode(input, 9);
        best_plain = best_plain.min(t1.elapsed().as_secs_f64() * 1000.0);
    }
    let t0 = std::time::Instant::now();
    let short = with.decode("xian", 9);
    let short_ms = t0.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
            "abbrev_long={best_abbrev:.1}ms plain_long={best_plain:.1}ms xian={short_ms:.1}ms top_xian={:?}",
            short.first().map(|r| r.text.as_str())
        );
    // 全量长串仍可能 >50ms；字母追加增量见 append_incremental_long_string_p95_under_50ms。
    assert!(
        best_abbrev < 250.0 && short_ms < 20.0,
        "still too slow: abbrev_long={best_abbrev:.1}ms xian={short_ms:.1}ms"
    );
}

/// 边预算模型：候选边越多，束宽必须单调下降；空表/短输入仍用上限。
#[test]
fn edge_budget_caps_long_input_beam_monotonically() {
    // 25 音节全模糊基准的实测边数（3239）⇒ 26_000/3239 = 8。
    assert_eq!(effective_beam_width(64, 51, 76, 3239), 8);
    assert_eq!(effective_beam_width(64, 51, 76, 0), 28);
    assert_eq!(effective_beam_width(64, 51, 76, 1_000_000), DP_BEAM_FLOOR);
    assert_eq!(effective_beam_width(1, 100, 100, 1000), 1);

    let mut previous = usize::MAX;
    for edges in [0, 100, 500, 1_000, 2_000, 3_239, 5_000, 26_000, 1_000_000] {
        let beam = effective_beam_width(64, 51, 76, edges);
        assert!(
            beam <= previous,
            "边数增加时束宽不得反向增长：edges={edges} beam={beam} prev={previous}"
        );
        assert!(beam >= 1);
        previous = beam;
    }
}
/// 回归锁：`wangfang` 是词，但 `wang + fangshi` 的词频路径把
/// `王芳 + 是 + 我 + 同事` 挤出 N-best。4M 若能看到该句会明显偏好它
/// （4M: -5.143 vs 网方式我同时 -5.698），说明缺口在候选生成而不是过滤。
/// `shoujibaochanwu`：整词「手机包」先验会压掉「收集|包|产物」。
/// 三词补召必须把期望切分送进窗，否则 4M 无候选可翻盘。
#[test]
fn shoujibaochanwu_keeps_shouji_homophone_sentence() {
    let trie = build_syllable_trie();
    let entry = |p: &str, t: &str, f: u16| {
        let lens: Vec<usize> = split_syllables(&trie, p).iter().map(|s| s.len()).collect();
        LexEntry::new(p, t, f).with_syllables(&lens)
    };
    let entries = vec![
        entry("shouji", "手机", 45483),
        entry("shouji", "收集", 39531),
        entry("shoujibao", "手机包", 14319),
        entry("bao", "包", 39521),
        entry("bao", "报", 39160),
        entry("chanwu", "产物", 37494),
        entry("chanwu", "禅悟", 24904),
        entry("chan", "产", 30000),
        entry("wu", "物", 30000),
        entry("shou", "手", 40819),
        entry("shou", "收", 35564),
        entry("ji", "机", 40000),
        entry("ji", "集", 31876),
    ];
    let dict = dict_of(&entries);
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let (results, _) = decoder.decode_with_cache("shoujibaochanwu", 64);
    let shown: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        shown.iter().any(|text| *text == "收集包产物"),
        "三词补召应保留收集|包|产物，got {shown:?}"
    );
    assert!(
        shown
            .iter()
            .any(|text| *text == "手机包产物" || *text == "手机包"),
        "整词先验路径仍应可见: {shown:?}"
    );
}

///
/// 当前未修复；修复候选生成后去掉 `#[ignore]`。
#[test]
#[ignore = "known: name-path pruned before 4M rerank; enable after candidate generation fix"]
fn wangfangshiwotongshi_keeps_name_sentence() {
    let entries = vec![
        raw("wangfang", "王芳", 20564),
        raw("fangshi", "方式", 48116),
        raw("wang", "网", 38677),
        raw("fang", "方", 36172),
        raw("shi", "是", 57589),
        raw("wo", "我", 54976),
        raw("tongshi", "同事", 41776),
        raw("tongshi", "同时", 48814),
    ];
    let dict = dict_of(&entries);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let (results, _) = decoder.decode_with_cache("wangfangshiwotongshi", 64);
    let shown: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        shown.iter().any(|text| *text == "王芳是我同事"),
        "{shown:?}"
    );
}

#[test]
fn shoujibaochanwu_real_lexicon_keeps_composed() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: no lexicon");
        return;
    };
    let dict = auri_lexical::dict_handle::DictHandle::open(&dir).expect("open");
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let (results, _) = decoder.decode_with_cache("shoujibaochanwu", 64);
    let shown: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        shown.iter().any(|t| *t == "收集包产物"),
        "真实词库下收集|包|产物须进窗（含 beam 已有表面仍登记补召）: {shown:?}"
    );
}

#[test]
fn prefix_anchor_reuses_lattice_and_keeps_valid_syllable_ends() {
    let trie = build_syllable_trie();
    let entry = |p: &str, t: &str, f: u16| {
        let lens: Vec<usize> = split_syllables(&trie, p).iter().map(|s| s.len()).collect();
        LexEntry::new(p, t, f).with_syllables(&lens)
    };
    let entries = vec![
        entry("tongbuguo", "通不过", 65000),
        entry("lv", "绿", 62000),
        entry("tongbu", "同步", 18000),
        entry("guolv", "过滤", 12000),
        entry("de", "的", 60000),
        entry("lujing", "路径", 50000),
    ];
    let dict = dict_of(&entries);
    let decoder = ViterbiDecoder::new(&dict, &trie).with_config(DecodeConfig {
        beam_width: 1,
        ..DecodeConfig::default()
    });
    let raw = "tongbuguolvdelujing";
    let (results, _) = decoder.decode_with_cache(raw, 32);
    let anchor = results
        .iter()
        .find(|r| r.sentence_axis.replacement == ReplacementKind::PrefixAnchor)
        .unwrap_or_else(|| {
            panic!(
                "缺少 PrefixAnchor 候选: {:?}",
                results
                    .iter()
                    .map(|r| (&r.text, r.sentence_axis))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(anchor.text, "同步过滤的路径");
    assert_eq!(anchor.consumed_end, raw.len());
    assert_eq!(anchor.syllable_ends.last().copied(), Some(raw.len()));
    assert!(
        anchor.syllable_ends.windows(2).all(|w| w[0] < w[1]),
        "syllable_ends 须严格递增: {:?}",
        anchor.syllable_ends
    );
}

#[test]
fn rare_off_path_long_prefix_filtered_while_exemptions_and_common_words_stay() {
    let mk = |text: &str, syl: usize, raw: f64, user: bool, recent: bool| DpState {
        words: Vec::new(),
        reading: None,
        raw,
        channel_loglik: 0.0,
        text: text.to_string(),
        last_word: text.to_string(),
        content_sig: String::new(),
        word_count: 1,
        num_chars: syl,
        head_is_user: user,
        contains_user_word: user,
        contains_recent_word: recent,
        has_abbrev_edge: false,
        has_prediction_edge: false,
        has_fuzzy_edge: false,
        has_exact_edge: true,
        has_correction_edge: false,
        fuzzy_steps: 0,
        joined_pinyin: String::new(),
        syllable_count: syl,
        tail_complete: true,
        consumed_end: syl * 2,
        syllable_ends: Vec::new(),
        head_end: syl * 2,
        head_chars: syl,
        has_multi_char_word: true,
        max_han: syl,
        all_transitions_seen: true,
        min_seen_bigram_ln: f64::INFINITY,
    };

    // 1. 纯词库尺度（has_bigram = false）：
    //    相对高频 2 音节词（各个 raw=-1.70），离轨冷僻 3 音节词（各各他 raw=-2.06，差 0.36 > 0.30）剔除；
    //    常见 3 音节词（差 0.15 <= 0.30）、top_full 同前缀词、用户词、最近词、2 音节词全部保留。
    let mut lex_states = vec![
        mk("各个", 2, -1.70, false, false),
        mk("哥哥", 2, -1.76, false, false),
        mk("各各他", 3, -2.06, false, false),
        mk("常见词", 3, -1.85, false, false),
        mk("同前缀", 3, -2.50, false, false),
        mk("用户词", 3, -2.60, true, false),
        mk("最近词", 3, -2.60, false, true),
    ];
    ViterbiDecoder::filter_rare_long_prefixes(&mut lex_states, "同前缀回来了", false);
    let lex_texts: Vec<&str> = lex_states.iter().map(|s| s.text.as_str()).collect();
    assert!(
        !lex_texts.contains(&"各各他"),
        "离轨冷僻 3 字词应被剔除: {lex_texts:?}"
    );
    for keep in ["各个", "哥哥", "常见词", "同前缀", "用户词", "最近词"] {
        assert!(lex_texts.contains(&keep), "「{keep}」应保留: {lex_texts:?}");
    }

    // 2. 计数 Bigram 尺度（has_bigram = true）：
    //    language_raw 为真实 ln P(w)，阈值 4.0（~55× 频次落差）。
    let mut bg_states = vec![
        mk("各个", 2, -7.0, false, false),
        mk("各各他", 3, -12.2, false, false), // 差 5.2 > 4.0 -> 剔除
        mk("中国人", 3, -8.9, false, false),  // 差 1.9 <= 4.0 -> 保留
        mk("刘阿姨", 3, -13.0, false, false), // top_full 前缀 -> 豁免保留
    ];
    ViterbiDecoder::filter_rare_long_prefixes(&mut bg_states, "刘阿姨她们在跳舞", true);
    let bg_texts: Vec<&str> = bg_states.iter().map(|s| s.text.as_str()).collect();
    assert!(
        !bg_texts.contains(&"各各他"),
        "Bigram 尺度下离轨极低频 3 字词应剔除: {bg_texts:?}"
    );
    for keep in ["各个", "中国人", "刘阿姨"] {
        assert!(
            bg_texts.contains(&keep),
            "Bigram 尺度下「{keep}」应保留: {bg_texts:?}"
        );
    }
}

#[test]
fn lia_yihe_liu_a_yi_real_lexicon_keeps_near_tie_sentence() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: no lexicon");
        return;
    };
    let dict = auri_lexical::dict_handle::DictHandle::open(&dir).expect("open");
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let raw = "lia'yiheliua'yitamenzaitiaowu";
    let results = decoder.decode(raw, 16);
    let target = results
        .iter()
        .find(|r| r.text == "李阿姨和刘阿姨她们在跳舞")
        .unwrap_or_else(|| {
            panic!(
                "近分整句应留在窗口里: {:?}",
                results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
            )
        });
    assert_eq!(
        target.sentence_axis.replacement,
        ReplacementKind::DifferentSegmentation
    );
    assert_ne!(target.sentence_axis.family_key, 0);
    assert!(target.sentence_axis.full_sentence);
    assert_eq!(target.consumed_end, raw.len());
}

#[test]
fn yibujiagou_real_lexicon_keeps_async_architecture() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: no lexicon");
        return;
    };
    let dict = auri_lexical::dict_handle::DictHandle::open(&dir).expect("open");
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("yibujiagou", 16);
    let target = results
        .iter()
        .find(|r| r.text == "异步架构")
        .unwrap_or_else(|| {
            panic!(
                "异步架构应留在窗口里: {:?}",
                results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
            )
        });
    assert_eq!(
        target.sentence_axis.replacement,
        ReplacementKind::DifferentSegmentation
    );
    assert_ne!(target.sentence_axis.family_key, 0);
    assert!(target.sentence_axis.full_sentence);
}

#[test]
fn juxingtiyuguan_real_lexicon_keeps_giant_gym() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: no lexicon");
        return;
    };
    let dict = auri_lexical::dict_handle::DictHandle::open(&dir).expect("open");
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("juxingtiyuguan", 16);
    let target = results
        .iter()
        .find(|r| r.text == "巨型体育馆")
        .unwrap_or_else(|| {
            panic!(
                "巨型体育馆应留在窗口里: {:?}",
                results.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
            )
        });
    assert_eq!(
        target.sentence_axis.replacement,
        ReplacementKind::DifferentSegmentation
    );
    assert_ne!(target.sentence_axis.family_key, 0);
    assert!(target.sentence_axis.full_sentence);
}

#[test]
fn gegetamenhuilaile_real_lexicon_omits_rare_gegeta_from_ladder() {
    let Some(dir) = auri_lexical::dict_handle::resolve_pinyin_dict_path() else {
        eprintln!("SKIP: no lexicon");
        return;
    };
    let dict = auri_lexical::dict_handle::DictHandle::open(&dir).expect("open");
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("gegetamenhuilaile", 32);
    let texts: Vec<&str> = results.iter().map(|r| r.text.as_str()).collect();
    assert!(
        !texts.contains(&"各各他"),
        "离轨极低频 3 字专名「各各他」不应进入长句前缀阶梯: {texts:?}"
    );
    assert!(
        texts.contains(&"各个") && texts.contains(&"哥哥"),
        "高频 2 音节前缀「各个/哥哥」应保留在阶梯上: {texts:?}"
    );
}
