//! 长句首字档的同音单字必须共用一套词频分。
//!
//! 束外补回若写成裸 `ln(freq)`（「㴰」≈ 7.85），而束内「能」是
//! `λ·ln(freq/corpus) + unigram_bonus`（≈ 0.20），Stage C 同档按 weight
//! 重排时生僻字会整组排到常用字前面。计数模型打开时，两边都必须是模型的
//! 一元对数概率，不能一边模型、一边词库。
//!
//! 锁的是 [`auri_decoder::lattice`] 里首字补回的分，以及
//! [`kernel::foundation::decode_policy::rerank_preserving_coverage`] 用这个分
//! 排出的顺序。调度器把 `SentenceResult::score` 抄成候选 weight 后再走这步重排。

use std::collections::HashMap;
use std::sync::Arc;

use auri_decoder::lattice::{
    AbbrevDecodeConfig, CorrectionDecodeConfig, DecodeConfig, FuzzyDecodeConfig, ScoreWeights,
    SentenceResult, ViterbiDecoder,
};
use auri_decoder::ngram::{BigramModel, OOV_LN};
use auri_lexical::dict_handle::{resolve_pinyin_dict_path, DictHandle};
use kernel::foundation::candidate::{Candidate, CandidateSource};
use kernel::foundation::decode_policy::rerank_preserving_coverage;
use kernel::foundation::fuzzy::{parse_pair, FuzzyMatcher};
use kernel::foundation::syllables::build_syllable_trie;
use kernel::protocol::query::CorrectionPolicy;

const PINYIN: &str = "nenggeirenlequ";
const SCORE_EPS: f64 = 1e-4;
/// 句子、前缀词和整组首字都要留下。窗口太小会把补回的生僻字截掉，测试就测不到补回。
const MAX_RESULTS: usize = 96;

fn open_dict() -> Option<Arc<DictHandle>> {
    let dir = resolve_pinyin_dict_path()?;
    match DictHandle::open(&dir) {
        Ok(dict) => Some(dict),
        Err(err) => {
            eprintln!("SKIP: 打开词典失败: {err}");
            None
        }
    }
}

fn neng_freqs(dict: &DictHandle) -> HashMap<String, u16> {
    dict.query_exact("neng", 64)
        .into_iter()
        .filter(|row| row.text.chars().count() == 1)
        .map(|row| (row.text, row.freq))
        .collect()
}

/// 没有计数模型时，精确单字档的分。和 `ScoreWeights::default` 绑在一起，
/// 默认 λ 或语料规模改了，束内和补回必须一起改。
fn lexicon_char_score(freq: u16) -> f64 {
    let weights = ScoreWeights::default();
    weights.unigram_log_prob(freq) + weights.unigram_bonus
}

fn narrow_beam() -> DecodeConfig {
    DecodeConfig {
        beam_width: 4,
        ..DecodeConfig::default()
    }
}

fn exact_neng_chars(results: &[SentenceResult]) -> Vec<&SentenceResult> {
    results
        .iter()
        .filter(|r| {
            r.consumed_end == 4
                && r.text.chars().count() == 1
                && !r.has_fuzzy_edge
                && r.source == CandidateSource::Viterbi
        })
        .collect()
}

fn rank(results: &[SentenceResult]) -> Vec<Candidate> {
    rerank_preserving_coverage(
        results
            .iter()
            .map(|s| {
                Candidate::new(s.text.clone(), s.score as f32, s.source, s.syllable_count)
                    .with_word_count(s.word_count)
                    .with_consumed_end(s.consumed_end)
                    .with_multi_char_word(s.has_multi_char_word)
                    .with_singles_confident(s.singles_confident)
            })
            .collect(),
        PINYIN.len(),
    )
}

fn pos<'a>(ranked: &'a [Candidate], text: &str) -> usize {
    ranked
        .iter()
        .position(|c| c.text == text)
        .unwrap_or_else(|| panic!("重排结果没有「{text}」: {:?}", preview(ranked)))
}

fn preview(ranked: &[Candidate]) -> Vec<&str> {
    ranked.iter().map(|c| c.text.as_str()).collect()
}

fn assert_exact_chars_match_lexicon(results: &[SentenceResult], freqs: &HashMap<String, u16>) {
    let exact = exact_neng_chars(results);
    assert!(
        exact.iter().any(|r| r.text == "能") && exact.iter().any(|r| r.text == "㴰"),
        "首字档必须同时有束内的「能」和补回的「㴰」: {:?}",
        exact.iter().map(|r| r.text.as_str()).collect::<Vec<_>>()
    );
    for r in &exact {
        let freq = freqs[r.text.as_str()];
        let expect = lexicon_char_score(freq);
        let bare_ln = (freq as f64).ln();
        assert!(
            (r.score - expect).abs() < SCORE_EPS,
            "「{}」freq={freq} score={} 应等于词频分 {expect}，而不是裸 ln={bare_ln}",
            r.text,
            r.score
        );
        assert!(
            (f64::from(r.score_vector.fusion) - r.score).abs() < 1e-3,
            "「{}」fusion {} 与 score {} 必须同一量纲",
            r.text,
            r.score_vector.fusion,
            r.score
        );
        assert!(
            (r.score - bare_ln).abs() > 1.0,
            "「{}」仍停在裸 ln(freq)={bare_ln}",
            r.text
        );
    }
}

fn assert_exact_freq_order(ranked: &[Candidate], freqs: &HashMap<String, u16>) {
    let mut prev_freq = u32::MAX;
    for cand in ranked.iter().filter(|c| {
        c.consumed_end == 4 && c.text.chars().count() == 1 && freqs.contains_key(c.text.as_str())
    }) {
        let freq = u32::from(freqs[cand.text.as_str()]);
        assert!(
            freq <= prev_freq,
            "精确同音字必须按词频降序，{} freq={freq} 排到了更高词频 {prev_freq} 的前面: {:?}",
            cand.text,
            preview(ranked)
        );
        prev_freq = freq;
    }
}

fn assert_ladder_before_first_char(ranked: &[Candidate]) {
    let head = pos(ranked, "能");
    let full = ranked
        .iter()
        .position(|c| c.consumed_end == PINYIN.len() && c.text.chars().count() > 1)
        .unwrap_or_else(|| panic!("缺少全长候选: {:?}", preview(ranked)));
    assert!(
        full < head,
        "全长句不得被首字抬到前面: {:?}",
        preview(ranked)
    );
    if let Some(prefix) = ranked.iter().position(|c| c.text == "能给") {
        assert!(
            prefix < head,
            "前缀词「能给」不得落到首字「能」后面: {:?}",
            preview(ranked)
        );
    }
}

/// 束宽收成 4 时，「㴰」进不了束，只能走词典补回。补回分必须等于词频分。
#[test]
fn backfilled_rare_homophone_uses_lexicon_unigram_scale() {
    let Some(dict) = open_dict() else {
        return;
    };
    let freqs = neng_freqs(&dict);
    let trie = build_syllable_trie();
    let decoder = ViterbiDecoder::new(&dict, &trie).with_config(narrow_beam());
    let results = decoder.decode(PINYIN, MAX_RESULTS);
    assert_exact_chars_match_lexicon(&results, &freqs);

    let ranked = rank(&results);
    assert_exact_freq_order(&ranked, &freqs);
    assert_ladder_before_first_char(&ranked);
    assert!(
        pos(&ranked, "能") < pos(&ranked, "㴰"),
        "「能」不得排在「㴰」后面: {:?}",
        preview(&ranked)
    );
}

/// 模糊音把 `neng` 这一列占满时，掉出束的同词频生僻字仍按词频分，不按裸 ln。
#[test]
fn fuzzy_flood_keeps_neng_ahead_of_rare_homophones() {
    let Some(dict) = open_dict() else {
        return;
    };
    let freqs = neng_freqs(&dict);
    let trie = build_syllable_trie();
    let keys = ["zh-z", "ch-c", "sh-s", "n-l", "f-h", "en-eng", "in-ing"];
    let pairs: Vec<_> = keys.iter().filter_map(|key| parse_pair(key)).collect();
    let matcher = FuzzyMatcher::new(&pairs);
    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_fuzzy(FuzzyDecodeConfig::from_penalty(&matcher, -0.4))
        .with_abbreviation(AbbrevDecodeConfig::default())
        .with_correction(CorrectionDecodeConfig {
            policy: CorrectionPolicy {
                typo_correction: true,
                ..CorrectionPolicy::default()
            },
            penalty: -3.0,
        });
    let results = decoder.decode(PINYIN, MAX_RESULTS);
    assert_exact_chars_match_lexicon(&results, &freqs);

    let ranked = rank(&results);
    assert_exact_freq_order(&ranked, &freqs);
    assert_ladder_before_first_char(&ranked);
    let neng = pos(&ranked, "能");
    for rare in ["㴰", "䏻", "䘅", "螚", "𢆂", "𨃳", "𨶙", "㲌", "𠹌", "竜"] {
        if freqs.contains_key(rare) {
            assert!(
                neng < pos(&ranked, rare),
                "「能」不得排在「{rare}」后面: {:?}",
                preview(&ranked)
            );
        }
    }
    let leng = pos(&ranked, "冷");
    assert!(
        neng < leng,
        "模糊音「冷」不得排到精确字「能」前面: {:?}",
        preview(&ranked)
    );
}

/// 计数模型在场时，补回字用模型一元，不用词库 `ln(freq)`。
///
/// 束宽 4。模型里放三个比「能」更高的同音字占住束，「能」自己也在模型里但极少，
/// 「㴰」未登录。补回若仍用词库分（大约 -1.6），会高于模型里的「能」。
///
/// `fusion` 用来确认两条路径没有换位：束内字的 fusion 比 score 多一个
/// `unigram_bonus`，补回字的 fusion 等于 score。
#[test]
fn bigram_backfill_stays_on_model_unigram_scale() {
    let Some(dict) = open_dict() else {
        return;
    };
    let freqs = neng_freqs(&dict);
    let trie = build_syllable_trie();
    let mut others: Vec<&str> = freqs
        .keys()
        .map(String::as_str)
        .filter(|text| *text != "能" && *text != "㴰")
        .collect();
    others.sort();
    assert!(
        others.len() >= 3,
        "neng 至少还要三个别的单字来占满束，实际 {:?}",
        others
    );
    let (high_a, high_b, low) = (others[0], others[1], others[2]);
    let counts = [
        (high_a, high_a, 20u32),
        (high_b, high_b, 20u32),
        ("能", "能", 5u32),
        (low, low, 1u32),
        ("了", "了", 100_000u32),
    ];
    let model = BigramModel::from_counts(&counts);
    let expect_neng = model.ln_unigram("能");
    let expect_rare = model.ln_unigram("㴰");
    let lexicon_rare = lexicon_char_score(freqs["㴰"]);
    assert!(
        (expect_rare - OOV_LN).abs() < 1e-9,
        "「㴰」不在模型里，一元应为 OOV {OOV_LN}，实际 {expect_rare}"
    );
    assert!(
        expect_neng > expect_rare,
        "模型里的「能」应高于未登录的「㴰」: {expect_neng} vs {expect_rare}"
    );
    assert!(
        lexicon_rare > expect_neng,
        "这个夹具要求词库分 {lexicon_rare} 高于模型里的「能」{expect_neng}，否则补回用错尺度也不会被看出来"
    );

    let decoder = ViterbiDecoder::new(&dict, &trie)
        .with_config(narrow_beam())
        .with_bigram(&model);
    let results = decoder.decode(PINYIN, MAX_RESULTS);
    let neng = exact_neng_chars(&results)
        .into_iter()
        .find(|r| r.text == "能")
        .expect("缺少「能」");
    let rare = exact_neng_chars(&results)
        .into_iter()
        .find(|r| r.text == "㴰")
        .expect("缺少「㴰」");
    assert!(
        (neng.score - expect_neng).abs() < SCORE_EPS,
        "束内「能」应是模型一元 {expect_neng}，实际 {}",
        neng.score
    );
    assert!(
        (rare.score - expect_rare).abs() < SCORE_EPS,
        "补回「㴰」应是模型一元 {expect_rare}，实际 {}（词库分 {lexicon_rare}）",
        rare.score
    );
    let bonus = ScoreWeights::default().unigram_bonus;
    assert!(
        (f64::from(neng.score_vector.fusion) - (neng.score + bonus)).abs() < 1e-2,
        "「能」应留在束里：fusion {} 应比模型分 {} 多 unigram_bonus {bonus}",
        neng.score_vector.fusion,
        neng.score
    );
    assert!(
        (f64::from(rare.score_vector.fusion) - rare.score).abs() < 1e-3,
        "「㴰」应走补回：fusion {} 应等于模型分 {}，不能再加 bonus",
        rare.score_vector.fusion,
        rare.score
    );

    let ranked = rank(&results);
    assert!(
        pos(&ranked, "能") < pos(&ranked, "㴰"),
        "模型一元下「能」不得排在未登录的「㴰」后面: {:?}",
        preview(&ranked)
    );
    assert_ladder_before_first_char(&ranked);
}

/// P5-0：leading 完整块也必须包含用户词典单字（导入路径允许单字）。
#[test]
fn leading_long_input_includes_user_single_char() {
    let Some(dict) = open_dict() else {
        return;
    };
    let trie = build_syllable_trie();
    let mut delta = auri_decoder::delta::DeltaLayer::new();
    delta.insert("yi", "𠮷", 50_000u32);
    let decoder = ViterbiDecoder::new(&dict, &trie).with_delta(&delta);
    let results = decoder.decode("yixinyiyi", 2048);
    let found = results
        .iter()
        .find(|r| r.text == "𠮷" && r.consumed_end == 2)
        .unwrap_or_else(|| {
            panic!(
                "leading 完整块缺少用户单字，实际单字数 {}",
                results
                    .iter()
                    .filter(|r| r.consumed_end == 2 && r.text.chars().count() == 1)
                    .count()
            )
        });
    assert!(found.contains_user_word, "用户单字必须标记 user 来源");
}

/// P5-0：歧义左端（fangan = fa / fan / fang）各自的静态完整块都必须在结果里。
#[test]
fn ambiguous_leading_split_includes_all_static_blocks() {
    let Some(dict) = open_dict() else {
        return;
    };
    let trie = build_syllable_trie();
    let mut expected = std::collections::HashSet::new();
    for lead in ["fa", "fan", "fang"] {
        for hot in dict.enumerate_exact_block(lead).candidates {
            if hot.text.chars().count() == 1 {
                expected.insert(hot.text);
            }
        }
    }
    let decoder = ViterbiDecoder::new(&dict, &trie);
    let results = decoder.decode("fangan", 2048);
    let got: std::collections::HashSet<&str> = results
        .iter()
        .filter(|r| r.text.chars().count() == 1 && matches!(r.consumed_end, 2..=4))
        .map(|r| r.text.as_str())
        .collect();
    let missing: Vec<&str> = expected
        .iter()
        .map(String::as_str)
        .filter(|t| !got.contains(t))
        .collect();
    assert!(
        missing.is_empty(),
        "fangan 缺少歧义切分的静态单字：{missing:?}"
    );
}
