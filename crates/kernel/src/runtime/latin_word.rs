//! 词级拉丁组合与大小写混排（Native 内，不改 InputMode）。
//!
//! Shift+字母把用户敲的大小写留在预编辑里；解码层使用小写视图，IME 不替用户
//! 改写 raw。候选层按输入形态给三种解释：混排、原文、纯拼音。
//!
//! - 字面前缀 + 完整拼音尾巴：`Agu` → `A股` / `Agu` / `A故`……
//! - 完整拼音前缀 + 全大写/数字尾巴：`fenxiAI` → `分析AI` / `fenxiAI` / `分析爱`
//! - 整串 camelCase / 不完整拼音 / 混合大小写尾巴：`macOS` 原文、`niHao` → `你好` / `niHao`
//!
//! 已知搭配（`A股`、`AI分析`……）只用于候选排序，不是静态词库条目。

use crate::foundation::syllables::{shared_syllable_trie, split_syllables};

/// 大小写混排的**两段式**切分结果。
///
/// 这不是通用多段分段器；只认两种“干净”的两段结构：
/// - 开头的字面段（大写/数字）+ 完整小写拼音尾巴（`Agu`、`5Gwangluo`、`AIfenxi`）；
/// - 完整小写拼音前缀 + 全大写/数字尾巴（`fenxiAI`）。
///
/// 整串 camelCase（`macOS` / `iPhone` / `eBay`）、拼音不完整、或尾巴混合大小写
/// （`niHao`）都不切；它们走原文/纯拼音，不硬造 `马cOS`、`你Hao` 这类伪混排。
///
/// 多段混排（`AguETF`、`fenxiAIjishu`）**不在本函数里继续加规则**；产品若
/// 要支持，应把 literal 作为现有 decoder/lattice 的 edge，而不是在这里堆启发式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TwoSegmentSplit {
    LiteralPrefix { prefix: String, pinyin: String },
    PinyinPrefix { pinyin: String, suffix: String },
    NoSplit,
}

/// 在第一个大小写变化处切两段，并校验两侧的形态（两段式适配器，不是通用分段器）。
pub(crate) fn split_two_segment(raw: &str) -> TwoSegmentSplit {
    if raw.is_empty() || !raw.is_ascii() {
        return TwoSegmentSplit::NoSplit;
    }
    let bytes = raw.as_bytes();
    let first = bytes[0] as char;

    if first.is_ascii_uppercase() || first.is_ascii_digit() {
        // 字面前缀：连续的大写/数字，直到第一个小写字母。
        let mut end = 0usize;
        while end < bytes.len() {
            let c = bytes[end] as char;
            if c.is_ascii_uppercase() || c.is_ascii_digit() {
                end += 1;
            } else {
                break;
            }
        }
        if end == 0 || end == bytes.len() {
            return TwoSegmentSplit::NoSplit;
        }
        let prefix = &raw[..end];
        let suffix = &raw[end..];
        if suffix
            .bytes()
            .all(|b| (b as char).is_ascii_lowercase() || b == b'\'')
            && is_complete_pinyin(suffix)
        {
            return TwoSegmentSplit::LiteralPrefix {
                prefix: prefix.to_string(),
                pinyin: suffix.to_string(),
            };
        }
        return TwoSegmentSplit::NoSplit;
    }

    if first.is_ascii_lowercase() {
        // 拼音前缀：连续的小写字母/撇号，直到第一个大写字母。
        let mut end = 0usize;
        while end < bytes.len() {
            let c = bytes[end] as char;
            if c.is_ascii_lowercase() || c == '\'' {
                end += 1;
            } else {
                break;
            }
        }
        if end == 0 || end == bytes.len() {
            return TwoSegmentSplit::NoSplit;
        }
        let prefix = &raw[..end];
        let suffix = &raw[end..];
        if prefix
            .bytes()
            .all(|b| (b as char).is_ascii_lowercase() || b == b'\'')
            && is_complete_pinyin(prefix)
            && suffix
                .bytes()
                .all(|b| (b as char).is_ascii_uppercase() || (b as char).is_ascii_digit())
        {
            return TwoSegmentSplit::PinyinPrefix {
                pinyin: prefix.to_string(),
                suffix: suffix.to_string(),
            };
        }
        return TwoSegmentSplit::NoSplit;
    }

    TwoSegmentSplit::NoSplit
}

/// 整段能切成完整音节（撇号是硬边界，不计入音节长度）。
pub(crate) fn is_complete_pinyin(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    let syllables = split_syllables(shared_syllable_trie(), input);
    if syllables.is_empty() {
        return false;
    }
    let spelled: usize = syllables.iter().map(|s| s.chars().count()).sum();
    let typed = input.chars().filter(|c| *c != '\'').count();
    spelled == typed
}

/// 高频“拉丁字面 + 汉字”搭配。只用于候选排序，不是静态词库条目。
pub(crate) fn is_known_mixed(text: &str) -> bool {
    const MIXED: &[&str] = &[
        "A股",
        "A股市",
        "A股市场",
        "A型",
        "A面",
        "A货",
        "A计划",
        "B超",
        "B股",
        "B站",
        "C位",
        "C盘",
        "H股",
        "K线",
        "N股",
        "O型",
        "T恤",
        "T台",
        "U盘",
        "V领",
        "X光",
        "5G网络",
        "5G手机",
        "3D打印",
        "AI分析",
        "分析AI",
        "AI模型",
        "AI技术",
        "AI助手",
        "AI芯片",
    ];
    MIXED.contains(&text)
}

/// 稳定地把已知搭配提到前面，其余保持解码器顺序。
pub(crate) fn known_mixed_first(texts: &mut [String]) {
    texts.sort_by_key(|t| !is_known_mixed(t));
}

/// 是否存在连续两个及以上的大写字母（`macOS` 的 `OS`、`MacOS` 的 `OS`）。
///
/// 这类串是 camelCase/缩写 token，不是“拼音中误按了一下 Shift”；候选层
/// 不应再把它按小写解成 `马超是`，只给原文。
pub(crate) fn has_uppercase_run(raw: &str) -> bool {
    let mut run = 0usize;
    for c in raw.chars() {
        if c.is_ascii_uppercase() {
            run += 1;
            if run >= 2 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_literal_prefix_and_pinyin_suffix() {
        assert_eq!(
            split_two_segment("Agu"),
            TwoSegmentSplit::LiteralPrefix {
                prefix: "A".into(),
                pinyin: "gu".into()
            }
        );
        assert_eq!(
            split_two_segment("5Gwangluo"),
            TwoSegmentSplit::LiteralPrefix {
                prefix: "5G".into(),
                pinyin: "wangluo".into()
            }
        );
        assert_eq!(
            split_two_segment("AIfenxi"),
            TwoSegmentSplit::LiteralPrefix {
                prefix: "AI".into(),
                pinyin: "fenxi".into()
            }
        );
        assert_eq!(
            split_two_segment("Bchao"),
            TwoSegmentSplit::LiteralPrefix {
                prefix: "B".into(),
                pinyin: "chao".into()
            }
        );
    }

    #[test]
    fn splits_pinyin_prefix_and_acronym_suffix() {
        assert_eq!(
            split_two_segment("fenxiAI"),
            TwoSegmentSplit::PinyinPrefix {
                pinyin: "fenxi".into(),
                suffix: "AI".into()
            }
        );
        assert_eq!(
            split_two_segment("fenxiAI2"),
            TwoSegmentSplit::PinyinPrefix {
                pinyin: "fenxi".into(),
                suffix: "AI2".into()
            }
        );
    }

    #[test]
    fn rejects_camel_case_and_incomplete_or_mixed_suffix() {
        assert_eq!(split_two_segment("macOS"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("iPhone"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("eBay"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("niHao"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("Shift"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("Chrome"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("CPU"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("H264"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("A"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("AGu"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("AguETF"), TwoSegmentSplit::NoSplit);
        assert_eq!(split_two_segment("fenxiAIjishu"), TwoSegmentSplit::NoSplit);
    }

    #[test]
    fn known_mixed_is_stable_and_first() {
        let mut texts = vec![
            "A古".to_string(),
            "A股".to_string(),
            "A故".to_string(),
            "A股市".to_string(),
        ];
        known_mixed_first(&mut texts);
        assert_eq!(texts, vec!["A股", "A股市", "A古", "A故"]);
        assert!(is_known_mixed("5G网络"));
        assert!(is_known_mixed("AI分析"));
        assert!(!is_known_mixed("A故"));
    }

    #[test]
    fn uppercase_run_distinguishes_camel_tokens_from_one_shift() {
        assert!(has_uppercase_run("macOS"));
        assert!(has_uppercase_run("MacOS"));
        assert!(has_uppercase_run("macOSX"));
        assert!(!has_uppercase_run("niHao"));
        assert!(!has_uppercase_run("eBay"));
        assert!(!has_uppercase_run("iPhone"));
        assert!(!has_uppercase_run("Agu"));
    }
}
