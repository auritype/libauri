//! 整句槽 0 无文件装载计数二元；这里只确认解码器能对 `moxingshejishi`
//! 给出非空候选，且「模型」仍在阶梯上。

use auri_decoder::decode_service::DecodeEngine;
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

fn decode_req(preedit: &str) -> DecodeRequest {
    decode_req_limit(preedit, 40)
}

fn decode_req_limit(preedit: &str, limit: u32) -> DecodeRequest {
    let seg = SegmentedPinyin {
        preedit: preedit.into(),
        quanpin: vec![preedit.into()],
        jianpin: false,
    };
    DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        seg,
        CorrectionPolicy::default(),
        limit,
        ConfigEpoch(0),
        16_000,
    )
}

#[test]
fn moxingshejishi_keeps_model_on_the_ladder_without_a_counted_bigram() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");
    let input = "moxingshejishi";
    let cands = engine.decode(&decode_req(input), &CoreConfig::default(), &[]);
    assert!(!cands.is_empty(), "无模型时仍应有候选");
    assert!(
        cands
            .iter()
            .any(|c| c.text == "模型" && c.consumed_end < input.len()),
        "词阶梯仍保留「模型」: {:?}",
        cands
            .iter()
            .take(8)
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
    );
}

/// `jiaozhun` 不得切成 `ji|a|o|zhun`。
///
/// `a` 与同一起点上的 `ao` 重叠，词格不为这颗单字母发边。整词「校准」
/// 以及 `jiao|zhun` / `ji|ao` 可以留下；预编辑跟到的音节边界里不得出现
/// 字节区间 `[2, 3)`。
/// 三词精确组合：`wangfangshiwotongshi` 必须至少生成「王芳是我同事」，
/// 不能只留下「王方式我同事」这类另一条切分。4M 只能在已有候选上排序，
/// 所以组合召回缺失必须在 decoder 层回归。
#[test]
fn wangfangshiwotongshi_recalls_exact_three_word_composition() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");
    let input = "wangfangshiwotongshi";
    let cands = engine.decode(&decode_req_limit(input, 40), &CoreConfig::default(), &[]);
    assert!(
        cands.iter().any(|c| c.text == "王芳是我同事"),
        "三词组合应召回「王芳是我同事」: {:?}",
        cands.iter().map(|c| c.text.as_str()).collect::<Vec<_>>()
    );
}

/// 三词组合的音节边界必须是自己这条路径的：`输入法后续按次` 是
/// `shu|ru|fa|hou|xu|an|ci`，预编辑据此显示，不能退回贪心的 `xuan`。
#[test]
fn shurufahouxuanci_composed_sentence_keeps_its_own_syllable_ends() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");
    let input = "shurufahouxuanci";
    let cands = engine.decode(&decode_req_limit(input, 40), &CoreConfig::default(), &[]);
    let Some(hit) = cands.iter().find(|c| c.text == "输入法后续按次") else {
        eprintln!(
            "SKIP: 词库未召回「输入法后续按次」: {:?}",
            cands
                .iter()
                .take(12)
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
        );
        return;
    };
    assert_eq!(
        hit.syllable_ends,
        vec![3, 5, 7, 10, 12, 14, 16],
        "reading={:?}",
        hit.reading
    );
    if let Some(cand0) = cands.iter().find(|c| c.text == "输入法候选词") {
        assert_eq!(cand0.syllable_ends, vec![3, 5, 7, 10, 14, 16]);
    }

    // 全长用户词经 `inject_whole_input_exact_words` / 差分层进入且无码元表 `units` 时，仍带路径切点。
    engine.add_user_word(input, "输入法后续按次", 65_000);
    let user_cands = engine.decode(&decode_req_limit(input, 40), &CoreConfig::default(), &[]);
    let user_hit = user_cands
        .iter()
        .find(|c| c.text == "输入法后续按次")
        .expect("user word recalled");
    assert_eq!(user_hit.syllable_ends, vec![3, 5, 7, 10, 12, 14, 16]);
}

#[test]
fn lexicon_units_disambiguate_prefix_and_sentence_syllable_ends() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");

    let hunan_cands = engine.decode(
        &decode_req_limit("hunanshengchangshashi", 40),
        &CoreConfig::default(),
        &[],
    );
    if let Some(hns) = hunan_cands.iter().find(|c| c.text == "湖南省") {
        assert_eq!(
            hns.syllable_ends,
            vec![2, 5, 10],
            "湖南省应切为 hu|nan|sheng"
        );
    }
    if let Some(hn) = hunan_cands.iter().find(|c| c.text == "湖南") {
        assert_eq!(hn.syllable_ends, vec![2, 5], "湖南应切为 hu|nan");
    }
    if let Some(ha) = hunan_cands.iter().find(|c| c.text == "昏暗") {
        assert_eq!(ha.syllable_ends, vec![3, 5], "昏暗应切为 hun|an");
    }

    let nizuotian = engine.decode(
        &decode_req_limit("nizuotianqunalile", 40),
        &CoreConfig::default(),
        &[],
    );
    if let Some(top) = nizuotian.iter().find(|c| c.text == "你昨天去哪里了") {
        assert_eq!(
            top.syllable_ends,
            vec![2, 5, 9, 11, 13, 15, 17],
            "去哪里应按词库码元切为 qu|na|li，而非贪心 qun|a|li"
        );
    }
}

#[test]
fn jiaozhun_does_not_split_off_the_absorbed_bare_vowel() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");
    let input = "jiaozhun";
    let cands = engine.decode(&decode_req(input), &CoreConfig::default(), &[]);
    let shown: Vec<&str> = cands.iter().take(12).map(|c| c.text.as_str()).collect();
    assert!(
        cands
            .iter()
            .any(|c| c.text == "校准" && c.consumed_end == input.len()),
        "整词「校准」应覆盖全部输入: {shown:?}"
    );
    assert!(
        cands.iter().all(|c| !syllable_span(&c.syllable_ends, 2, 3)),
        "不得出现 ji|a|… 切分: {:?}",
        cands
            .iter()
            .filter(|c| syllable_span(&c.syllable_ends, 2, 3))
            .map(|c| (c.text.as_str(), c.syllable_ends.clone()))
            .collect::<Vec<_>>()
    );
}

/// `zh` 不是闭合音节。词组前缀补全有上限，单字档要单独够翻页。
///
/// 首页仍是高频字（这/中/只），常用词组（这个）留在同一窗里。
#[test]
fn zh_open_initial_keeps_a_pageable_single_char_list() {
    let Some(dir) = resolve_pinyin_dict_path() else {
        eprintln!("SKIP: 无词库");
        return;
    };
    let engine = DecodeEngine::new();
    engine.load_dict(dir.to_str().unwrap()).expect("load dict");
    let cands = engine.decode(&decode_req_limit("zh", 80), &CoreConfig::default(), &[]);
    let singles = cands
        .iter()
        .filter(|c| {
            c.text.chars().count() == 1 && !c.text.chars().any(|ch| ch.is_ascii_alphabetic())
        })
        .count();
    let shown: Vec<&str> = cands.iter().take(12).map(|c| c.text.as_str()).collect();
    assert!(
        singles >= 30,
        "单字档应接近 36 条上限，实际 {singles}: {shown:?}"
    );
    assert!(
        cands.iter().take(4).any(|c| c.text == "这"),
        "「这」应在前四：{shown:?}"
    );
    for text in ["这", "中", "只", "这个"] {
        assert!(
            cands.iter().any(|c| c.text == text),
            "应含「{text}」: {shown:?}"
        );
    }
    assert_ne!(cands.first().map(|c| c.text.as_str()), Some("朱安"));
}

fn syllable_span(ends: &[usize], start: usize, end: usize) -> bool {
    let mut prev = 0usize;
    for &bound in ends {
        if prev == start && bound == end {
            return true;
        }
        prev = bound;
    }
    false
}
