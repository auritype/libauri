//! Garbage Collection（lifecycle-protocol §8，LG-09）—— 保留窗口 + 被引用版本保护
//!
//! 跨迁移保留窗口内的旧版本可回收；**不回收**仍被引用的 fallback 版本（§2.1 多版本并存）
//! 与被 `LifecycleFence` / 未决异步任务引用的版本（LG-11 禁 7）。

use std::collections::HashSet;

/// 待回收候选（版本号）
#[derive(Debug, Clone, Default)]
pub struct GarbageCollector {
    /// 保留窗口：最近 N 代不回收
    pub retention_window: usize,
}

impl GarbageCollector {
    pub fn new(retention_window: usize) -> Self {
        Self { retention_window }
    }

    /// 决定可回收的版本（排除：窗口内 + 被引用 fallback + 被 fence/未决任务引用）
    pub fn collectable(
        &self,
        all_versions: &[u32],
        referenced: &HashSet<u32>,
        fallback_versions: &HashSet<u32>,
    ) -> Vec<u32> {
        let mut sorted: Vec<u32> = all_versions.to_vec();
        sorted.sort_unstable();
        // 保留窗口 = 最高的 retention_window 代（新版本保留）
        let cutoff = sorted.len().saturating_sub(self.retention_window);
        let in_window: HashSet<u32> = sorted[cutoff..].iter().copied().collect();
        sorted
            .into_iter()
            .filter(|v| {
                // 窗口外 ∧ 未被 fallback 引用 ∧ 未被 fence/未决任务引用 → 可回收
                !in_window.contains(v) && !referenced.contains(v) && !fallback_versions.contains(v)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retains_window_and_referenced() {
        let gc = GarbageCollector::new(2);
        let all = vec![1, 2, 3, 4, 5];
        let mut referenced = HashSet::new();
        referenced.insert(3); // 被 LifecycleFence 引用
        let mut fallback = HashSet::new();
        fallback.insert(4); // 被 fallback 引用
        let collectable = gc.collectable(&all, &referenced, &fallback);
        // 窗口保留 4,5；3 被引用；4 被 fallback 引用 → 仅 1,2 可回收
        assert_eq!(collectable, vec![1, 2]);
    }

    #[test]
    fn empty_references_keeps_window_only() {
        let gc = GarbageCollector::new(1);
        let all = vec![1, 2, 3];
        let collectable = gc.collectable(&all, &HashSet::new(), &HashSet::new());
        assert_eq!(collectable, vec![1, 2]); // 窗口保留 3
    }
}
