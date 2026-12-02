//! Composition 编辑协议补全（§4.5 / 第七论 F1 + 第十五论 L7，P2）—— Caret 漫游 · Clause Commit · K2 Topology Check
//!
//! §4.5 将 Composition 建模为「可编辑缓冲区 + 光标 + 分段结构」：Caret 不是 UI 属性，它直接影响
//! Segmentation / Correction / PinyinQuery / Lattice / CandidateAnchor / CommitRange。
//! 本模块补全协议层缺失的三块**纯函数**（`editing.rs` 已落 K2/EditDispatch，`segment.rs` 已落
//! SegmentModel 纯值语义，`event.rs` 已落 CaretPosition/CommitRange/MoveDirection）：
//!
//! - **Caret 漫游**（[`move_caret`]）：在坐标空间边界内钳制移动；编辑后重锚（[`reanchor_caret_after_edit`]，
//!   锚定语义不失效——编辑在光标前 → 左移；覆盖光标 → 钳到编辑起点）。
//! - **Clause Commit**（[`apply_commit_clause`]，§4.5 八步纯迁移）：抽取已提交语义 → 移除 committed span
//!   （调用方负责追加 SessionContext）→ 重锚 Caret → 剩余 Composition 重解码范围 → `CompositionRevision++`
//!   （旧 Cloud/神经结果对该 Composition 失效，§4.3-11）。
//! - **K2 Topology Check**（[`topology_check`]，L7：路径分派器）：音节切分拓扑比较（裂变/聚变如
//!   `xian ↔ xi'an`）→ `EditDispatch` → Tier 1/2/3（≤15 音节全量 / 拓扑稳定持证缝合 / 突变全量重切分）。
//!
//! 设计约束：全部**纯值类型/纯函数**（无 IO / 无引擎依赖），protocol-preserving——本模块不改变任何
//! 既有行为；Reducer/引擎接线属 P2 工程项（后续批次）。

use serde::{Deserialize, Serialize};

use crate::protocol::editing::{EditDispatch, EditPathTier};
use crate::protocol::event::{CaretPosition, CommitRange, MoveDirection};
use crate::protocol::segment::{SegmentModel, Span};

/// 光标移动（§4.5）：在 `[0, bound]` 内按方向钳制移动
///
/// - Left / Right：offset ∓ 1，钳制到 `[0, bound]`；
/// - Home / End：跳到 `0` / `bound`；
/// - Up / Down：IME 组合行内不移动（无多行语义），offset 不变。
pub fn move_caret(current: CaretPosition, direction: MoveDirection, bound: usize) -> CaretPosition {
    let offset = match direction {
        MoveDirection::Left => current.offset.saturating_sub(1),
        MoveDirection::Right => current.offset.saturating_add(1).min(bound),
        MoveDirection::Home => 0,
        MoveDirection::End => bound,
        MoveDirection::Up | MoveDirection::Down => current.offset,
    };
    CaretPosition::new(current.coordinate_space, offset)
}

/// 编辑后 Caret 重锚（§4.5 CaretAnchor：锚定语义不失效）
///
/// 编辑作用于 `[edit.start, edit.end)`，新缓冲区长度为 `new_len`：
/// - 编辑整体在光标前（`edit.end <= caret`）→ 光标左移 `edit.len()`；
/// - 编辑覆盖光标（`edit.start < caret < edit.end`）→ 光标钳到 `edit.start`；
/// - 编辑在光标后（`caret <= edit.start`）→ 光标不变；
/// - 结果钳制到 `[0, new_len]`。
pub fn reanchor_caret_after_edit(caret: usize, edit: Span, new_len: usize) -> usize {
    let edit_len = edit.len();
    let new_caret = if edit.end <= caret {
        caret.saturating_sub(edit_len)
    } else if caret > edit.start {
        edit.start
    } else {
        caret
    };
    new_caret.min(new_len)
}

/// Clause Commit 纯迁移结果（§4.5 八步；SessionContext 追加 / 剩余重解码由调用方负责）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClauseCommitResult {
    /// committed span 已移除后的 SegmentModel（Committed 已离开 Composition）
    pub segment_model: SegmentModel,
    /// 剩余 Composition 起始（= commit.end）
    pub remaining_start: usize,
    /// 剩余 Composition 长度（待重解码范围）
    pub remaining_len: usize,
    /// 重锚后 Caret（相对剩余 Composition）
    pub new_caret: usize,
    /// CompositionRevision+1（旧异步结果失效，§4.3-11）
    pub revision: u64,
}

/// Clause Commit 局部状态迁移（§4.5）
///
/// 校验 `commit` 半开区间在 `[0, total_len]` 内；不合法 → `None`（调用方按 Invalidated 处理）。
pub fn apply_commit_clause(
    model: &SegmentModel,
    commit: CommitRange,
    caret: usize,
    revision: u64,
    total_len: usize,
) -> Option<ClauseCommitResult> {
    if commit.end > total_len || commit.start > commit.end {
        return None;
    }
    let remaining_start = commit.end;
    let remaining_len = total_len.saturating_sub(remaining_start);
    // 移除 committed span（Committed 已离开 Composition；调用方追加 DocumentContext / SessionContext）
    let segment_model = model.commit(Span::new(commit.start, commit.end));
    // 重锚 caret（相对剩余 Composition，钳制到剩余范围）
    let new_caret = caret.saturating_sub(remaining_start).min(remaining_len);
    Some(ClauseCommitResult {
        segment_model,
        remaining_start,
        remaining_len,
        new_caret,
        revision: revision.saturating_add(1),
    })
}

/// K2 Topology Check（§4.5 / L7，路径分派器）—— 音节切分拓扑比较 → `EditDispatch`
///
/// - `old_syllable_lens` / `new_syllable_lens`：各音节长度序列（如 `"shang"` = `[4]`、
///   `"xi'an"` = `[2,3]`——裂变/聚变导致边界变化）。
/// - 拓扑稳定 = 音节数相同 ∧ 全部边界相同；否则（裂变/聚变/增删音节）→ 不稳定。
/// - 返回 `EditDispatch`（调用方 `.dispatch()` 得 Tier，或 `.resolve_tier2(cert)` 处理 G18 升级）。
pub fn topology_check(old_syllable_lens: &[usize], new_syllable_lens: &[usize]) -> EditDispatch {
    let stable = old_syllable_lens == new_syllable_lens;
    EditDispatch::new(new_syllable_lens.len(), stable)
}

/// 便捷：K2 拓扑检查直接产出编辑路径（Tier 1 / 2 / 3）
pub fn topology_dispatch(old_syllable_lens: &[usize], new_syllable_lens: &[usize]) -> EditPathTier {
    topology_check(old_syllable_lens, new_syllable_lens).dispatch()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::event::CaretCoordinateSpace;

    #[test]
    fn caret_move_clamps_at_bounds() {
        let c0 = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 0);
        // 左移钳制到 0
        assert_eq!(move_caret(c0, MoveDirection::Left, 5).offset, 0);
        // 右移到边界后钳制
        let c5 = CaretPosition::new(CaretCoordinateSpace::PinyinSyllable, 5);
        assert_eq!(move_caret(c5, MoveDirection::Right, 5).offset, 5);
        // 正常移动
        assert_eq!(move_caret(c0, MoveDirection::Right, 5).offset, 1);
        assert_eq!(move_caret(c5, MoveDirection::Left, 5).offset, 4);
        // Up/Down 组合行内不移动
        assert_eq!(move_caret(c0, MoveDirection::Up, 5).offset, 0);
        assert_eq!(move_caret(c5, MoveDirection::Down, 5).offset, 5);
    }

    #[test]
    fn caret_reanchor_after_edit() {
        // 编辑在光标前（[0,2) 删 2 个字符，光标 5 → 3）
        assert_eq!(reanchor_caret_after_edit(5, Span::new(0, 2), 6), 3);
        // 编辑覆盖光标（[3,6)，光标 5 → 钳到 3）
        assert_eq!(reanchor_caret_after_edit(5, Span::new(3, 6), 6), 3);
        // 编辑在光标后（[6,8)，光标 3 → 不变）
        assert_eq!(reanchor_caret_after_edit(3, Span::new(6, 8), 8), 3);
        // 钳制到新长度（编辑后长度收缩）
        assert_eq!(reanchor_caret_after_edit(9, Span::new(0, 3), 6), 6);
    }

    #[test]
    fn clause_commit_migrates_state() {
        let model = SegmentModel::new().freeze(
            Span::new(0, 4),
            crate::protocol::segment::SpanSource::UserSelection,
        );
        let r = apply_commit_clause(&model, CommitRange { start: 0, end: 4 }, 6, 3, 8).unwrap();
        assert_eq!(r.remaining_start, 4);
        assert_eq!(r.remaining_len, 4, "剩余 [4,8)");
        assert_eq!(r.new_caret, 2, "caret 6 重锚到剩余 [4,8) 内 = 6-4=2");
        assert_eq!(r.revision, 4, "CompositionRevision++");
        // committed span 已从模型移除
        assert_eq!(
            r.segment_model.constraints.len(),
            0,
            "committed span 已移除"
        );
    }

    #[test]
    fn clause_commit_rejects_invalid_range() {
        let model = SegmentModel::new();
        // commit 越界（end > total_len）
        assert!(apply_commit_clause(&model, CommitRange { start: 0, end: 10 }, 0, 0, 8).is_none());
        // 反向区间
        assert!(apply_commit_clause(&model, CommitRange { start: 5, end: 2 }, 0, 0, 8).is_none());
    }

    #[test]
    fn k2_topology_stable_vs_split() {
        // 完全相同 → 稳定
        let stable = topology_check(&[4, 4], &[4, 4]);
        assert!(stable.topology_stable);
        assert_eq!(
            stable.dispatch(),
            EditPathTier::Tier1FullRedecode,
            "≤15 音节全量"
        );

        // 短句（≤15 音节）+ 裂变（xian → xi'an）→ Tier 1 全量（短句全量重解码天然覆盖拓扑突变）
        let short = topology_check(&[4], &[2, 3]);
        assert!(!short.topology_stable);
        assert_eq!(short.dispatch(), EditPathTier::Tier1FullRedecode);

        // 长句（>15 音节）+ 裂变 → Tier 3 全量重切分
        let long_old: Vec<usize> = vec![4; 16];
        let long_new = vec![2, 3, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4];
        let split = topology_check(&long_old, &long_new);
        assert!(!split.topology_stable);
        assert_eq!(split.dispatch(), EditPathTier::Tier3Resegment);

        // 聚变（xi'an → xian）：边界变 → 不稳定
        let fuse = topology_check(&[2, 3], &[4]);
        assert!(!fuse.topology_stable);

        // 音节数不变但边界变 → 不稳定
        let shifted = topology_check(&[4, 4], &[3, 5]);
        assert!(!shifted.topology_stable);
    }

    #[test]
    fn k2_topology_dispatch_long_stable_tier2() {
        // >15 音节 + 拓扑稳定 → Tier 2（持证缝合）；resolve_tier2(false) → 升级 Tier 3
        let lens: Vec<usize> = vec![4; 20];
        assert_eq!(
            topology_dispatch(&lens, &lens),
            EditPathTier::Tier2MarkovHorizon
        );
        let d = topology_check(&lens, &lens);
        assert_eq!(
            d.resolve_tier2(false),
            EditPathTier::Tier3Resegment,
            "证书 Invalid → 升级 Tier 3"
        );
    }

    #[test]
    fn commit_result_serde_roundtrip() {
        let model = SegmentModel::new();
        let r = apply_commit_clause(&model, CommitRange { start: 2, end: 5 }, 3, 1, 7).unwrap();
        let json = serde_json::to_string(&r).unwrap();
        let back: ClauseCommitResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
    }
}
