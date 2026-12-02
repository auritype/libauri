//! 原子音节同音单字档：词频主键回归。
//!
//! 产品契约（`docs/architecture/input-decode-lexical.md`）：
//! 输入恰好是一个音节时，精确同音单字按词频排序；上下文 bigram 不得
//! 用 backoff 惩罚把「有」等常用字挤到生僻字后面。

use auri_decoder::decode_service::DecodeEngine;
use auri_lexical::dict_handle::resolve_pinyin_dict_path;
use kernel::protocol::config::CoreConfig;
use kernel::protocol::epoch::ConfigEpoch;
use kernel::protocol::mode::{InputMode, InputScheme};
use kernel::protocol::query::CorrectionPolicy;
use kernel::protocol::stage::{DecodeRequest, SegmentedPinyin};

fn load_engine(label: &str) -> Option<DecodeEngine> {
    let engine = DecodeEngine::new();
    let p = resolve_pinyin_dict_path()?;
    match engine.load_dict(p.to_str().unwrap()) {
        Ok(()) => Some(engine),
        Err(e) => {
            eprintln!("SKIP [{label}]: load_dict 失败: {e}");
            None
        }
    }
}

fn decode(engine: &DecodeEngine, preedit: &str, context: &[String]) -> Vec<String> {
    let seg = SegmentedPinyin {
        preedit: preedit.into(),
        quanpin: vec![preedit.into()],
        jianpin: false,
    };
    let req = DecodeRequest::new(
        InputScheme::FullPinyin,
        InputMode::Native,
        seg,
        CorrectionPolicy::default(),
        90,
        ConfigEpoch(0),
        0,
    );
    engine
        .decode(&req, &CoreConfig::default(), context)
        .into_iter()
        .map(|c| c.text)
        .collect()
}

/// you → 有 必须居首（无上下文）。
#[test]
fn you_common_char_is_slot0_without_context() {
    let Some(engine) = load_engine("you-no-ctx") else {
        return;
    };
    let texts = decode(&engine, "you", &[]);
    assert_eq!(
        texts.first().map(String::as_str),
        Some("有"),
        "you 槽 0 应为「有」，got {:?}",
        &texts[..texts.len().min(12)]
    );
}

/// 回归：周围文本 / builtin bigram 在场时，「有」仍须居首，生僻同音不得占满首页。
///
/// 复现路径：DecodeEngine 默认装载 bigram；context=["最大","耗时"] 时旧实现
/// 把「鄾/櫾/…」抬到前 20，「有」掉到 ~27。
#[test]
fn you_common_char_survives_prefix_bigram_context() {
    let Some(engine) = load_engine("you-ctx") else {
        return;
    };
    let ctx = ["最大".to_string(), "耗时".to_string()];
    let texts = decode(&engine, "you", &ctx);
    let top: Vec<&str> = texts.iter().take(12).map(String::as_str).collect();
    assert_eq!(
        top.first().copied(),
        Some("有"),
        "ctx 下 you 槽 0 仍为「有」: {top:?}"
    );

    let rare = ["鄾", "櫾", "尢", "丣", "湵", "哊"];
    for r in rare {
        if let Some(pos) = texts.iter().position(|t| t == r) {
            assert!(
                pos >= 8,
                "生僻「{r}」不得挤进首页前 8（pos={pos}）: {top:?}"
            );
        }
    }

    // 词频带：又/由 也应明显优于上述生僻字
    let pos_you = texts.iter().position(|t| t == "有").expect("有");
    let pos_you2 = texts.iter().position(|t| t == "又");
    let pos_rare = texts.iter().position(|t| t == "鄾");
    if let (Some(p2), Some(pr)) = (pos_you2, pos_rare) {
        assert!(
            pos_you < p2 && p2 < pr,
            "有 < 又 < 鄾，got pos 有={pos_you} 又={p2} 鄾={pr}"
        );
    }
}

/// 已见搭配软加成仍在：前缀「我们」时 de 的「的」保持靠前（不得被修复伤及）。
#[test]
fn de_after_women_still_prefers_的() {
    let Some(engine) = load_engine("de-women") else {
        return;
    };
    let ctx = ["我们".to_string()];
    let texts = decode(&engine, "de", &ctx);
    let top: Vec<&str> = texts.iter().take(8).map(String::as_str).collect();
    assert!(
        top.iter().any(|t| *t == "的"),
        "我们+de 前 8 应含「的」: {top:?}"
    );
    assert_eq!(
        top.first().copied(),
        Some("的"),
        "我们+de 槽 0 应为「的」: {top:?}"
    );
}
