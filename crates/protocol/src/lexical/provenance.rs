//! 行来源 `Provenance`（RFC R7 §5.1 定稿）
//!
//! **为什么需要它**：v7 之前，行来源是从行内 `cat_id` 低位推断的
//! （`cat_id & 0x01 → is_user`）。该位在真实语料上把 **56,697 行静态词条**
//! 误判为"用户词"，进而错误地套用 +2.0 打分、合并优先级 0 与"用户词"标签。
//! v7 废除行内类别位（裁定 #4），改由**查询层按层显式携带**来源：
//!
//! ```text
//! StaticCore  ← 静态词库（AURILEX 段）
//! Delta       ← 差分层（用户增量：学习 / 用户词）
//! UserDict    ← 用户词典文件
//! Tombstone   ← 删除标记
//! ```
//!
//! 本类型是**纯值 leaf**（无实现依赖），lexical / decoder / kernel 共用。
//! 唯一推导入口是 [`Provenance::is_user`]：合并优先级（0）、
//! "用户词"标签、[`CandidateSource::UserDict`] 全部由它导出，不得再分散判断。

use serde::{Deserialize, Serialize};

use crate::render::CandidateSource;

/// 候选 / 词条的**层来源**（见模块文档）。
///
/// 顺序即"官方程度"：数值越小越靠近静态词库。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Provenance {
    /// 静态词库（`<lexicon_root>/<space>` 发布的 AURILEX 段）。
    StaticCore,
    /// 差分层（用户增量：学习词 / 用户词典合并后的行）。
    Delta,
    /// 用户词典文件（`UserDictStore`）。
    UserDict,
    /// 删除标记（Tombstone）。
    Tombstone,
}

impl Provenance {
    /// 用户侧来源（`Delta` / `UserDict`）。
    ///
    /// 这是**唯一**的用户词判定入口：合并优先级、`"用户词"` 标签、
    /// [`CandidateSource::UserDict`] 皆由此推导。
    /// P2-B1: user provenance does **not** add a fixed +2.0 score. It only
    /// affects lexical provenance/merge policy; scoring uses the unified
    /// BaseScorer frequency math.
    #[inline]
    pub fn is_user(self) -> bool {
        matches!(self, Self::Delta | Self::UserDict)
    }

    /// 映射到槽位来源优先级（C-ABI `source_priority`）。
    ///
    /// 用户侧 → [`CandidateSource::UserDict`]（0）；其余 → [`CandidateSource::Viterbi`]（1）。
    #[inline]
    pub fn source(self) -> CandidateSource {
        if self.is_user() {
            CandidateSource::UserDict
        } else {
            CandidateSource::Viterbi
        }
    }

    /// 是否为删除标记。
    #[inline]
    pub fn is_tombstone(self) -> bool {
        matches!(self, Self::Tombstone)
    }

    /// 是否来自静态词库。
    #[inline]
    pub fn is_static(self) -> bool {
        matches!(self, Self::StaticCore)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验收不变量 1：静态行**绝不**是用户词（56,697 行误判不得复活）。
    #[test]
    fn static_rows_are_never_user() {
        let p = Provenance::StaticCore;
        assert!(!p.is_user(), "{p:?} 不得是用户词");
        assert_eq!(p.source(), CandidateSource::Viterbi);
        assert!(p.is_static());
        assert!(!p.is_tombstone());
    }

    /// 验收不变量 2：真实用户侧行仍是用户词（Delta / UserDict）。
    #[test]
    fn user_side_rows_stay_user() {
        for p in [Provenance::Delta, Provenance::UserDict] {
            assert!(p.is_user(), "{p:?} 必须是用户词");
            assert_eq!(p.source(), CandidateSource::UserDict);
            assert_eq!(p.source().as_u8(), 0, "用户词优先级 = 0（C-ABI 冻结）");
            assert_eq!(p.source().label(), "用户词");
            assert!(!p.is_static());
        }
    }

    /// Tombstone 既非用户词也不参与展示，仅用于屏蔽。
    #[test]
    fn tombstone_is_not_user_and_not_static() {
        assert!(!Provenance::Tombstone.is_user());
        assert_eq!(Provenance::Tombstone.source(), CandidateSource::Viterbi);
        assert!(Provenance::Tombstone.is_tombstone());
        assert!(!Provenance::Tombstone.is_static());
    }

    /// 值语义：可比较、可哈希（合并/去重按来源判定时要稳）。
    #[test]
    fn value_semantics() {
        use std::collections::HashSet;
        let set: HashSet<Provenance> = [
            Provenance::StaticCore,
            Provenance::Delta,
            Provenance::UserDict,
            Provenance::Tombstone,
        ]
        .into_iter()
        .collect();
        assert_eq!(set.len(), 4);
        assert_ne!(Provenance::StaticCore, Provenance::Delta);
        assert_eq!(Provenance::Delta, Provenance::Delta);
    }
}
