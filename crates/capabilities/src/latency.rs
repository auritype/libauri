use std::sync::atomic::{AtomicU16, AtomicU8, Ordering};

use kernel::protocol::stage::LatencySink;

/// 滑动窗口延迟追踪器 —— 动态统计 P95 延迟
///
/// # 实现
/// - 128 深度环形缓冲区，记录最近 128 次延迟样本
/// - 每次 record() 后增量更新 P95 近似值
/// - 所有操作 lock-free
pub struct LatencyTracker {
    /// 环形缓冲区（ms，最大 65535ms）
    history: [AtomicU16; 128],
    /// 当前写入位置
    index: AtomicU8,
    /// P95 近似值（ms）
    p95_value: AtomicU16,
    /// 已记录样本数（用于判断窗口是否填满）
    count: AtomicU16,
}

impl LatencyTracker {
    pub const WINDOW_SIZE: usize = 128;

    pub fn new() -> Self {
        Self {
            history: std::array::from_fn(|_| AtomicU16::new(0)),
            index: AtomicU8::new(0),
            p95_value: AtomicU16::new(u16::MAX), // 初始化为最大值，表示未知
            count: AtomicU16::new(0),
        }
    }

    /// 记录一次延迟测量值
    pub fn record(&self, latency_ms: u16) {
        let idx = self.index.fetch_add(1, Ordering::Relaxed) as usize % Self::WINDOW_SIZE;
        self.history[idx].store(latency_ms, Ordering::Relaxed);

        // 递增计数（上限饱和）
        let cap = Self::WINDOW_SIZE as u16;
        let mut current = self.count.load(Ordering::Relaxed);
        while current < cap {
            match self.count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }

        // 增量重新计算 P95
        self.recompute_p95();
    }

    /// 获取当前 P95 延迟（ms）
    pub fn p95(&self) -> u16 {
        self.p95_value.load(Ordering::Relaxed)
    }

    /// 获取平均延迟（ms）
    pub fn avg(&self) -> u16 {
        let count = self.count.load(Ordering::Relaxed) as usize;
        if count == 0 {
            return 0;
        }
        let samples = std::cmp::min(count, Self::WINDOW_SIZE);
        let sum: u32 = self.history[..samples]
            .iter()
            .map(|v| v.load(Ordering::Relaxed) as u32)
            .sum();
        (sum / samples as u32) as u16
    }

    /// 内部：重新计算 P95
    fn recompute_p95(&self) {
        let count = self.count.load(Ordering::Relaxed) as usize;
        if count == 0 {
            return;
        }
        let samples = std::cmp::min(count, Self::WINDOW_SIZE);

        // 收集当前窗口的所有样本
        let mut values: Vec<u16> = self.history[..samples]
            .iter()
            .map(|v| v.load(Ordering::Relaxed))
            .collect();

        // 排序以计算 P95
        values.sort_unstable();

        // P95 索引 = ceil(0.95 * n) - 1
        let p95_idx = ((95 * samples).div_ceil(100)).saturating_sub(1);
        let p95 = values
            .get(p95_idx)
            .copied()
            .unwrap_or(values.last().copied().unwrap_or(0));

        self.p95_value.store(p95, Ordering::Relaxed);
    }
}

impl Default for LatencyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencySink for LatencyTracker {
    fn record(&self, latency_ms: u16) {
        LatencyTracker::record(self, latency_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_initial_p95_is_max() {
        let tracker = LatencyTracker::new();
        assert_eq!(tracker.p95(), u16::MAX);
    }

    #[test]
    fn test_p95_converges() {
        let tracker = LatencyTracker::new();
        // 记录 128 个 10ms 延迟
        for _ in 0..128 {
            tracker.record(10);
        }
        assert_eq!(tracker.p95(), 10);
    }

    #[test]
    fn test_p95_with_outliers() {
        let tracker = LatencyTracker::new();
        // 94 个 1ms + 6 个 100ms → P95 = 100 (第95百分位落在100)
        for _ in 0..94 {
            tracker.record(1);
        }
        for _ in 0..6 {
            tracker.record(100);
        }
        assert_eq!(tracker.p95(), 100);
    }

    #[test]
    fn test_sliding_window_replaces_old() {
        let tracker = LatencyTracker::new();
        // 填满 128 个 1ms
        for _ in 0..128 {
            tracker.record(1);
        }
        assert_eq!(tracker.p95(), 1);

        // 新写入 128 个 50ms → 全部替换
        for _ in 0..128 {
            tracker.record(50);
        }
        assert_eq!(tracker.p95(), 50);
    }
}
