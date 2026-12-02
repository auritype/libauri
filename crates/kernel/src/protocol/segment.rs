//! SegmentModel 协议（§4.5，第七论）—— Composition 分段结构
//!
//! ```text
//! CompositionState
//!   ├── raw_input: RawInputBuffer（事实源）
//!   ├── caret: CaretPosition · selection: TextSelection
//!   ├── revision
//!   └── segment_model: SegmentModel   ← 本模块
//! ```
//!
//! 关键语义：
//! - **FrozenSpan ≠ CommittedSpan**：Frozen 仍在 Composition 内、禁止重切分修改；
//!   Committed 已离开 Composition（归 `DocumentContext.committed_history`）。
//! - **用户锁定 ≠ 模型自然分段**（SegmentConstraint，非布尔 lock）：
//!   `SegmentConstraint { span, mode, source, mutable }`——source 区分
//!   UserSelection / AutoSegmentation / Prediction。
//! - 跨节点归并禁令（P5）：Lattice 物理拓扑严禁跨节点归并；SegmentModel 的 split / freeze /
//!   CommitClause 前序剥离依赖完整声韵母切分节点——本模型仅操作 span 集合，不触碰图拓扑。

use serde::{Deserialize, Serialize};

/// 跨度 [start, end)（半开区间）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    /// 是否包含 offset
    pub const fn contains(&self, offset: usize) -> bool {
        offset >= self.start && offset < self.end
    }
}

/// 跨度模式（§4.5）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpanMode {
    /// 可编辑（可重切分）
    Mutable,
    /// 冻结（仍在 Composition 内，禁止重切分修改）
    Frozen,
    /// 已提交（已离开 Composition，归 DocumentContext）
    Committed,
}

/// 跨度来源（§4.5：用户锁定与模型自然分段不是同一种约束，不能都叫 lock）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpanSource {
    /// 用户显式选择锁定
    UserSelection,
    /// 自动切分（模型自然分段）
    AutoSegmentation,
    /// 预测/生成
    Prediction,
}

/// SegmentConstraint（§4.5，非布尔 lock）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SegmentConstraint {
    pub span: Span,
    pub mode: SpanMode,
    pub source: SpanSource,
    pub mutable: bool,
}

impl SegmentConstraint {
    pub const fn new(span: Span, mode: SpanMode, source: SpanSource, mutable: bool) -> Self {
        Self {
            span,
            mode,
            source,
            mutable,
        }
    }
}

/// SegmentModel（§4.5）—— 排序 span 约束集；纯值语义，每操作返回新模型
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentModel {
    /// 按 start 升序的约束列表
    pub constraints: Vec<SegmentConstraint>,
}

impl Default for SegmentModel {
    fn default() -> Self {
        Self {
            constraints: Vec::new(),
        }
    }
}

impl SegmentModel {
    pub fn new() -> Self {
        Self::default()
    }

    /// 冻结 span（Frozen：仍在 Composition 内、禁止重切分）
    pub fn freeze(&self, span: Span, source: SpanSource) -> Self {
        let mut c = self.constraints.clone();
        c.push(SegmentConstraint::new(
            span,
            SpanMode::Frozen,
            source,
            false,
        ));
        c.sort_by_key(|x| x.span.start);
        Self { constraints: c }
    }

    /// 解冻 span（回 Mutable）
    pub fn unfreeze(&self, span: Span) -> Self {
        Self {
            constraints: self
                .constraints
                .iter()
                .filter(|c| !(c.mode == SpanMode::Frozen && c.span == span))
                .cloned()
                .collect(),
        }
    }

    /// 提交 span（Committed：已离开 Composition，调用方负责追加 DocumentContext）
    pub fn commit(&self, span: Span) -> Self {
        Self {
            constraints: self
                .constraints
                .iter()
                .filter(|c| c.span != span)
                .cloned()
                .collect(),
        }
    }

    /// 切分：将 span 从 at 处一分为二（split，§4.5 / 第七论）
    pub fn split(&self, span: Span, at: usize) -> Self {
        if at <= span.start || at >= span.end {
            return self.clone(); // 非法切分点 → 原样
        }
        let mut c = self.constraints.clone();
        if let Some(cn) = c.iter_mut().find(|c| c.span == span) {
            cn.span = Span::new(span.start, at);
        }
        c.push(SegmentConstraint::new(
            Span::new(at, span.end),
            SpanMode::Mutable,
            SpanSource::AutoSegmentation,
            true,
        ));
        c.sort_by_key(|x| x.span.start);
        Self { constraints: c }
    }

    /// span 当前模式（Frozen / Committed / Mutable）
    pub fn mode_at(&self, offset: usize) -> Option<SpanMode> {
        self.constraints
            .iter()
            .find(|c| c.span.contains(offset))
            .map(|c| c.mode)
    }

    /// 是否包含已提交 span（供 Clause Commit 流程检查）
    pub fn has_committed(&self) -> bool {
        self.constraints
            .iter()
            .any(|c| c.mode == SpanMode::Committed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_basic_semantics() {
        let s = Span::new(2, 5);
        assert_eq!(s.len(), 3);
        assert!(s.contains(2));
        assert!(s.contains(4));
        assert!(!s.contains(5));
        assert!(Span::new(3, 3).is_empty());
    }

    #[test]
    fn frozen_is_not_committed() {
        // FrozenSpan ≠ CommittedSpan：Frozen 仍在 Composition 内（mode_at 可见），
        // Committed 已离开（commit 后不再可见）
        let m = SegmentModel::new().freeze(Span::new(0, 3), SpanSource::UserSelection);
        assert_eq!(m.mode_at(1), Some(SpanMode::Frozen));
        assert!(!m.has_committed());

        let m2 = m.commit(Span::new(0, 3));
        assert_eq!(m2.mode_at(1), None); // 已离开 Composition
        assert_eq!(m2.constraints.len(), 0);
    }

    #[test]
    fn unfreeze_returns_to_mutable() {
        let m = SegmentModel::new().freeze(Span::new(0, 3), SpanSource::UserSelection);
        let m2 = m.unfreeze(Span::new(0, 3));
        assert_eq!(m2.mode_at(1), None);
    }

    #[test]
    fn split_preserves_boundaries() {
        // split / freeze 依赖完整声韵母切分节点（P5 跨节点归并禁令的对应面）
        let m = SegmentModel::new().freeze(Span::new(0, 6), SpanSource::UserSelection);
        let m2 = m.split(Span::new(0, 6), 4);
        assert_eq!(m2.mode_at(2), Some(SpanMode::Frozen));
        assert_eq!(m2.mode_at(5), Some(SpanMode::Mutable));
    }

    #[test]
    fn segment_model_serde_roundtrip() {
        let m = SegmentModel::new().freeze(Span::new(1, 4), SpanSource::AutoSegmentation);
        let json = serde_json::to_string(&m).unwrap();
        let back: SegmentModel = serde_json::from_str(&json).unwrap();
        assert_eq!(m, back);
    }
}
