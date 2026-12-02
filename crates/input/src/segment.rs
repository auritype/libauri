//! 统一分段图（Segmented Graph）管道
//!
//! # 设计
//! 全拼 + 简拼并发模式：同一输入串同时走两条解码路径，
//! 候选结果经 `auri_scheduler::merge_candidates` 去重合并。
//!
//! # 模糊音（不在预处理层展开）
//! 模糊音**绝不能在预处理阶段做整串字符串替换**（会产生非法拼音与 $2^N$
//! 组合爆炸）。改为由 Lattice 在音节切分后按**单音节跨度**展开为模糊边，
//! 并附加惩罚分 `δ_fuzzy`（见 `fuzzy.rs` / `lattice.rs`）。
//!
//! 输出为一个 `SegmentedGraph`：
//! - `quanpin`：可直接喂给 Lattice / 词典前缀查询的全拼流（**不含模糊变体**）；
//! - `jianpin`：仅单字符时置位，供 Decode 侧 `query_initials` 兜底。
//!   多字符简拼不是 Stage A 全表扫描，由 FullPinyin 在 Lattice 启用
//!   `TraversalKind::Abbreviation` 边（与全拼跨度并发，LM 裁决）。
//!
//! # 双拼（Shuangpin）
//! `build_segmented_graph_with_scheme` 在 Stage A 将双拼键序归一为全拼流
//! （`shuangpin::normalize_with`，键位由 `ShuangpinScheme` 决定），下游 Lattice / 词典无感知。

use kernel::protocol::mode::{InputScheme, ShuangpinScheme};

use crate::shuangpin;

/// 分段图输出
#[derive(Debug, Clone)]
pub struct SegmentedGraph {
    /// 全拼流（多个候选，每个是一个完整的拼音串）
    pub quanpin: Vec<String>,
    /// Stage A 单字符 `query_initials` 兜底开关。多字符简拼由 Decode 按 scheme
    /// 在 Lattice 展开 Abbreviation 边，不在此处置位（避免全表扫描）。
    pub jianpin: bool,
}

/// 全拼管道（简拼假设在 Decode / Lattice，不在 Stage A 展开字符串）
///
/// # 行为
/// - 全拼路径：输入原样进入 Lattice Viterbi 解码
/// - Stage A `jianpin`：仅单字符时启用（辅音 b-z 无有效全拼音节，需 `query_initials` 兜底）
/// - 多字符简拼：FullPinyin 由 Lattice `TraversalKind::Abbreviation` 与全拼边并发
///
/// # 单字符输入（Danpin）
/// - 元音 a/o/e：全拼 Viterbi 找到准确候选，简拼兜底
/// - 辅音 b-z：全拼音节无效，由 `query_initials` 补齐
/// - 多字符：不置位 `jianpin`（避免 `query_initials` 全表扫描）
pub fn build_segmented_graph(input: &str) -> SegmentedGraph {
    build_segmented_graph_with_scheme(input, InputScheme::FullPinyin)
}

/// scheme 感知分段：Shuangpin 先在 Stage A 归一为全拼流，再走统一管道。
///
/// 双拼键序为 2 键定长音节：单键为残键（未完成音节），不启用简拼兜底。
pub fn build_segmented_graph_with_scheme(input: &str, scheme: InputScheme) -> SegmentedGraph {
    build_segmented_graph_with(input, scheme, ShuangpinScheme::Mspy)
}

pub fn build_segmented_graph_with(
    input: &str,
    scheme: InputScheme,
    shuangpin: ShuangpinScheme,
) -> SegmentedGraph {
    if input.is_empty() {
        return SegmentedGraph {
            quanpin: Vec::new(),
            jianpin: false,
        };
    }

    let (quanpin_stream, jianpin) = match scheme {
        InputScheme::Shuangpin => (shuangpin::normalize_with(input, shuangpin), false),
        // ★ 仅单字符时启用简拼兜底（多字符拼音走全拼 Viterbi 即可，
        //   无需全表扫描 query_initials）
        _ => (input.to_string(), input.chars().count() == 1),
    };

    SegmentedGraph {
        quanpin: vec![quanpin_stream],
        jianpin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quanpin_graph() {
        let g = build_segmented_graph("ni");
        assert_eq!(g.quanpin[0], "ni");
        assert!(!g.jianpin); // 多字符不置位 Stage A jianpin（避免全表扫描）
    }

    #[test]
    fn test_shuangpin_graph_normalizes_to_quanpin() {
        let g = build_segmented_graph_with_scheme("nihk", InputScheme::Shuangpin);
        assert_eq!(g.quanpin, vec!["nihao".to_string()]);
        assert!(!g.jianpin); // 双拼单键为残键，不启用简拼
        let xiaohe =
            build_segmented_graph_with("nihc", InputScheme::Shuangpin, ShuangpinScheme::Xiaohe);
        assert_eq!(xiaohe.quanpin, vec!["nihao".to_string()]);
    }

    #[test]
    fn test_shuangpin_single_key_no_jianpin() {
        let g = build_segmented_graph_with_scheme("n", InputScheme::Shuangpin);
        assert_eq!(g.quanpin, vec!["n".to_string()]); // 残键透传
        assert!(!g.jianpin);
    }

    #[test]
    fn test_full_pinyin_unchanged() {
        let g = build_segmented_graph_with_scheme("nihao", InputScheme::FullPinyin);
        assert_eq!(g.quanpin, vec!["nihao".to_string()]);
        assert!(!g.jianpin);
    }

    #[test]
    fn test_empty_input() {
        let g = build_segmented_graph("");
        assert!(g.quanpin.is_empty());
        assert!(!g.jianpin);
    }

    #[test]
    fn test_single_char_auto_jianpin() {
        let g = build_segmented_graph("b");
        assert_eq!(g.quanpin[0], "b");
        assert!(g.jianpin); // 单字符启用简拼兜底
    }

    #[test]
    fn test_multi_char_no_jianpin() {
        let g = build_segmented_graph("nihao");
        assert_eq!(g.quanpin[0], "nihao");
        assert!(!g.jianpin); // 多字符不置位 Stage A jianpin
    }

    #[test]
    fn test_fuzzy_not_expanded_in_graph() {
        // 模糊音不在预处理层展开
        let g = build_segmented_graph("lan");
        assert_eq!(g.quanpin, vec!["lan".to_string()]);
    }
}
