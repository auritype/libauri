//! Entry Admission（J6，§4.3-15）—— 入口防抖 + 协同取消
//!
//! 第十一轮 J6：「出口准入无入口防抖」→ **leading-edge debounce 30–50ms + AtomicBool
//! early-exit**。J1–J6 为 runtime-protocol 强制约束（`docs/protocol/runtime-protocol.md`）。
//!
//! - **入口防抖（leading-edge）**：异步重查询 / AI 精排 / Generative 入口只在事件**前沿**
//!   触发（窗口内第一个事件立即触发），窗口内后续事件抑制；窗口过后首事件再次触发。
//!   防止每个按键都排队重查询（Cadence 打字流把异步工作放大成每键一次）。
//! - **协同取消（AtomicBool early-exit）**：在途异步任务（AI / 云端 / 重查询）在算子边界
//!   检查取消令牌即早退——非阻塞、无锁、无泄漏（任务不得阻塞 OS 线程，§0.3 Non-Blocking）。
//!   与 G20.4/5（让核）正交：G20 是「已在途提权任务让出大核」，J6 是「入口不再放新工作 +
//!   在途任务协作早退」。
//!
//! 设计约束：`EntryDebounce` 为纯值类型（serde）；`CooperativeCancellation` 为运行时共享
//! 令牌（AtomicBool，非 serde——跨线程经 `Arc` 共享，与 `EventStash` 同类的运行时对象）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// J6 入口防抖（leading-edge，默认窗口 40ms ∈ [30,50]）
///
/// - `should_fire(now_ms)`：窗口外（或首次）→ 触发并记录；窗口内 → 抑制。
/// - `now_ms` 须为**单调时钟**毫秒（禁止墙钟回跳语义；调用方负责时钟域）。
/// - `window_ms = 0` 表示不防抖（每次调用都触发）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntryDebounce {
    /// 防抖窗口（ms）；默认 40（J6 区间 30–50）
    pub window_ms: u64,
    /// 上次触发时刻（单调时钟 ms；None = 尚未触发）
    pub last_fired_ms: Option<u64>,
}

impl Default for EntryDebounce {
    fn default() -> Self {
        Self {
            window_ms: 40,
            last_fired_ms: None,
        }
    }
}

impl EntryDebounce {
    pub const fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            last_fired_ms: None,
        }
    }

    /// leading-edge 判定：窗口外（或首次）→ 触发并记录；窗口内 → 抑制。
    pub fn should_fire(&mut self, now_ms: u64) -> bool {
        match self.last_fired_ms {
            Some(last) if now_ms.saturating_sub(last) < self.window_ms => false,
            _ => {
                self.last_fired_ms = Some(now_ms);
                true
            }
        }
    }

    /// 复位（不触发；下次 `should_fire` 视为首次）
    pub fn reset(&mut self) {
        self.last_fired_ms = None;
    }

    /// 距上次触发已流逝毫秒（无上次触发 → None）
    pub fn elapsed_since_last(&self, now_ms: u64) -> Option<u64> {
        self.last_fired_ms.map(|last| now_ms.saturating_sub(last))
    }
}

/// J6 协同取消令牌（AtomicBool early-exit）—— 异步任务算子边界检查，非阻塞无锁
///
/// - 跨线程经 `Arc<CooperativeCancellation>` 共享（`Arc::new(CooperativeCancellation::new())`）。
/// - 任务在算子边界调用 `is_cancelled()`（Relaxed 读，取消只需最终可见）→ true 即早退，
///   不等待、不阻塞、不产生半成品结果。
/// - `reset()` 仅允许在**无在途任务**时调用（新一批工作开始前）；在途任务由 `cancel()` 中止。
#[derive(Debug, Default)]
pub struct CooperativeCancellation {
    cancelled: AtomicBool,
}

impl CooperativeCancellation {
    pub const fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
        }
    }

    /// 请求取消（幂等；多调用者安全）
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// 算子边界 early-exit 检查（Relaxed——取消标志最终可见即可）
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// 复位（禁止在途任务时调用——先 `cancel()` 并等任务退出再 reset）
    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    /// 便捷：共享令牌（Arc 包装）
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }
}

/// J6 作用域守卫：drop 时自动请求取消（RAII）—— 工作离开作用域必取消，防泄漏
///
/// ```rust,ignore
/// let token = CooperativeCancellation::shared();
/// {
///     let _guard = CancellationGuard::new(&token);
///     // 在途工作…
/// } // drop → token.cancel()，在途任务算子边界早退
/// ```
#[derive(Debug)]
pub struct CancellationGuard<'a> {
    token: &'a CooperativeCancellation,
}

impl<'a> CancellationGuard<'a> {
    pub fn new(token: &'a CooperativeCancellation) -> Self {
        Self { token }
    }
}

impl Drop for CancellationGuard<'_> {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn j6_debounce_leading_edge_fires_first_suppresses_within_window() {
        let mut d = EntryDebounce::new(40);
        // 首次 → 触发（leading edge）
        assert!(d.should_fire(0));
        // 窗口内 → 抑制
        assert!(!d.should_fire(10));
        assert!(!d.should_fire(20));
        assert!(!d.should_fire(39));
        // 窗口届满（0 + 40 = 40）→ 再触发
        assert!(d.should_fire(40));
        // 再次进入窗口 → 抑制
        assert!(!d.should_fire(50));
        assert!(!d.should_fire(79));
        assert!(d.should_fire(80));
    }

    #[test]
    fn j6_debounce_default_window_in_30_50_and_reset() {
        let mut d = EntryDebounce::default();
        assert!((30..=50).contains(&d.window_ms), "J6 默认窗口须 ∈ [30,50]");
        assert!(d.should_fire(0));
        // reset → 下次视为首次
        d.reset();
        assert_eq!(d.last_fired_ms, None);
        assert!(d.should_fire(5));
        // elapsed 计算
        assert_eq!(d.elapsed_since_last(25), Some(20));
    }

    #[test]
    fn j6_debounce_zero_window_disables() {
        let mut d = EntryDebounce::new(0);
        assert!(d.should_fire(0));
        assert!(d.should_fire(1), "window=0 不防抖");
        assert!(d.should_fire(2));
    }

    #[test]
    fn j6_debounce_clock_jump_saturates_safely() {
        // 时钟回跳（now < last）：saturating_sub → 0 < window → 抑制（不 panic、不误触发）
        let mut d = EntryDebounce::new(40);
        assert!(d.should_fire(100));
        assert!(!d.should_fire(50), "回跳应抑制");
    }

    #[test]
    fn j6_cancellation_atomic_early_exit() {
        let t = CooperativeCancellation::new();
        assert!(!t.is_cancelled());
        t.cancel();
        assert!(t.is_cancelled());
        t.cancel(); // 幂等
        assert!(t.is_cancelled());
        t.reset();
        assert!(!t.is_cancelled(), "reset 后恢复可运行");
    }

    #[test]
    fn j6_cancellation_cross_thread_shared_token() {
        // 跨线程共享令牌：worker 在算子边界检查 early-exit
        // （worker 无条件自旋等取消标志——主线程先 spawn 后 cancel，无界自旋保证确定性）
        let token = CooperativeCancellation::shared();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let t = Arc::clone(&token);
            handles.push(std::thread::spawn(move || {
                // 模拟在途任务：算子边界轮询取消标志，取消后早退
                while !t.is_cancelled() {
                    std::hint::spin_loop();
                }
                true
            }));
        }
        token.cancel();
        for h in handles {
            assert!(h.join().unwrap(), "worker 应在取消后早退");
        }
    }

    #[test]
    fn j6_cancellation_guard_auto_cancels_on_drop() {
        let token = CooperativeCancellation::new();
        {
            let _guard = CancellationGuard::new(&token);
            assert!(!token.is_cancelled());
        } // drop → 自动取消
        assert!(token.is_cancelled(), "guard drop 应请求取消");
    }

    #[test]
    fn j6_entry_admission_composition() {
        // J6 组合语义：入口准入 = 未取消 ∧ 防抖放行
        let token = CooperativeCancellation::new();
        let mut d = EntryDebounce::new(40);
        let admission = |tok: &CooperativeCancellation, db: &mut EntryDebounce, now: u64| {
            !tok.is_cancelled() && db.should_fire(now)
        };
        // 首事件放行（leading edge）
        assert!(admission(&token, &mut d, 0));
        // 窗口内抑制
        assert!(!admission(&token, &mut d, 10));
        // 取消后：即使防抖已过窗口（50−0=50 ≥ 40 会放行），准入组合仍拒绝启动
        token.cancel();
        assert!(token.is_cancelled());
        assert!(!admission(&token, &mut d, 50), "取消后不得启动新工作");
    }
}
