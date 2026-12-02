//! PhonotacticGuard（M2，P1）—— 音节合法性剪枝（纯语言原语，F0）
//!
//! 依据：`docs/protocol/storage-protocol.md` §3（M2）/ `docs/architecture/architecture.md` §6.7。
//! G0.11b（2026-08-17）：随 `syllables`/`fuzzy` 一并上浮 F0——本 guard 是纯语言原语
//! （SyllableTrie 上的合法性判定，无状态、无 CoreState），与 `syllables.rs` 同属 F0。
//!
//! - 语义（§6.7 M2）：Pinyin Syllable DFA/Trie 作为 Weighted Query Automaton 的
//!   accept-mask / transition guard 内嵌——大量语音学上不可能构成合法拼音音节的路径
//!   （如 x-u-a-n-g）不得在预算消费前占用 max_automaton_states / max_lexical_branches。
//! - 接入点：候选 pinyin 必须可切分为合法音节序列（`is_legal_sequence`）；Typo 输入
//!   （如 "shagn"）经编辑展开生成合法候选音节（shan/shang）后通过 guard——不误杀纠错。
//! - 边界：约束语义归 L2（音节模型是业务语义）；本 guard 是纯判定原语，供 L2/L3 求交
//!   层挂接（不破 Storage/L2/L3 边界）。

use crate::foundation::syllables::SyllableTrie;

/// 音节合法性剪枝（内嵌自动机 guard，非独立 Filter）
pub struct PhonotacticGuard {
    trie: SyllableTrie,
}

impl Default for PhonotacticGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl PhonotacticGuard {
    pub fn new() -> Self {
        Self {
            trie: crate::foundation::syllables::build_syllable_trie(),
        }
    }

    /// 输入前缀是否可扩展为合法音节（prefix 是某合法音节的前缀或本身合法）
    pub fn can_extend(&self, prefix: &str) -> bool {
        crate::foundation::syllables::SYLLABLES
            .iter()
            .any(|s| s.starts_with(prefix))
    }

    /// 候选 pinyin 是否可切分为合法音节序列（完整覆盖判定；简拼/编辑展开的产物音节均须合法）
    pub fn is_legal_sequence(&self, pinyin: &str) -> bool {
        let bytes = pinyin.as_bytes();
        if bytes.is_empty() {
            return false;
        }
        // BFS：从位置 0 出发，用 find_syllables 找所有合法音节末端，判断能否覆盖整串
        let mut frontier = vec![0usize];
        let mut seen = std::collections::HashSet::new();
        while let Some(p) = frontier.pop() {
            if p == bytes.len() {
                return true;
            }
            if !seen.insert(p) {
                continue;
            }
            for end in self.trie.find_syllables(bytes, p) {
                frontier.push(end);
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legal_sequence_valid() {
        let g = PhonotacticGuard::new();
        assert!(g.is_legal_sequence("shanghai"));
        assert!(g.is_legal_sequence("shang"));
        assert!(g.is_legal_sequence("ni"));
    }

    #[test]
    fn test_illegal_sequence_rejected() {
        let g = PhonotacticGuard::new();
        // "xyz"：无合法音节以 "xy" 起始，无法完整切分（x/y/z 非合法音节组合）
        assert!(!g.is_legal_sequence("xyz"));
        assert!(!g.is_legal_sequence(""));
        // "xuangang" 实际可切为 xuan+gang（均合法）→ 通过（不误杀）
        assert!(g.is_legal_sequence("xuangang"));
    }

    #[test]
    fn test_can_extend_prefix() {
        let g = PhonotacticGuard::new();
        assert!(g.can_extend("sh"));
        assert!(g.can_extend("shang"));
        assert!(!g.can_extend("xyz"));
    }

    #[test]
    fn test_typo_edit_still_passes() {
        let g = PhonotacticGuard::new();
        // "shagn"（typo）→ 编辑展开产物 shan/shang 均合法，不误杀纠错
        assert!(g.is_legal_sequence("shan"));
        assert!(g.is_legal_sequence("shang"));
    }
}
