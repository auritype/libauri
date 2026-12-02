//! Cursor 契约（SG-03，J4/K4/L5）—— L3 受约束遍历的纯契约
//!
//! 依据：`docs/protocol/storage-protocol.md` §3（Constrained Traversal）。
//!
//! 本模块为 **纯契约 leaf**（不依赖 kernel / auri-storage）：
//! - `LexicalRow`：词法行（cursor 产出的最小候选视图）；
//! - `LexicalPrefixQuery`：词典前缀访问契约（生产侧 `DictHandle` 在 `crates/lexical`
//!   适配，测试侧用伪实现）；
//! - `LexicalBatch`：块级批提供接口（统一单源 `TraversalCursor` 与三源 `CompositeCursor`
//!   的步进面，供求交消费）。
//!
//! 说明：`LexicalSnapshot` 为 kernel/protocol 类型（A11），故 `LexicalBatch` **不**
//! 暴露 `snapshot()`（避免契约依赖 kernel）；各游标以**固有方法**暴露 snapshot（G3 同代 pin）。

/// 词法行（求交层内部候选视图；类似 `HotCandidate` 的最小化）
///
/// v7 无行级类别（裁定 #4）：该类型**不含**类别/来源字段；行的来源
/// （static core / pack / delta / user）由查询层以 `provenance` 携带，
/// 绝不从行内位推断（旧 `cat_id & 0x01 → is_user` 语义已废除）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexicalRow {
    pub text: String,
    pub pinyin: String,
    pub freq: u16,
}

/// 词典前缀访问契约（核心求交纯函数化，便于用小数据单测）
///
/// 生产适配：`crates/lexical` 为 `DictHandle` 实现本契约（RwLock 读锁 + Hot Cache，
/// B1 已就绪）。本契约纯数据返回，不承载 Ranking/纠错语义（铁律 1）。
pub trait LexicalPrefixQuery {
    /// 前缀查询，返回 Top-N（freq DESC）
    fn query_prefix(&self, prefix: &str, n: usize) -> Vec<LexicalRow>;
}

/// 块级批提供接口（P1-B，CompositeCursor 生产化）—— 统一 `TraversalCursor`（单源）与
/// `CompositeCursor`（三源）的步进面，供求交消费。返回的批借自游标内部缓冲。
pub trait LexicalBatch {
    /// 块级步进：查询一批（≤ max_branches）；页预算触顶 → 空批（停止展开并降级）
    fn next_batch(&mut self, prefix: &str, max_branches: u32) -> &[LexicalRow];
    /// 已触达页数（遥测 / 降级判定）
    fn pages_touched(&self) -> u32;
}
