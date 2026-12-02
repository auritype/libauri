//! E5-B：重试 + 错误分类退避 + 熔断（纯逻辑，可单测；无 IO）
//!
//! - **错误分类**：429（限流）/ 5xx（服务端）/ 网络 / 超时 → 可重试；
//!   其余 4xx（鉴权/参数）→ 不可重试（重试无意义）；2xx → 成功；
//! - **指数退避 + 抖动**：`Backoff`（base × 2^attempt，封顶 max；抖动比例
//!   运行时策略，测试 0 抖动保证确定性）；
//! - **熔断器**：连续失败 ≥ `circuit_open_after` → 短路 `cooldown` 窗口；
//!   窗口期满 → 半开（放行一次探测，成功即闭合）。
//!
//! 纪律：所有判定纯函数化（无时钟依赖的判定与时钟输入分离）——N5 可复现。

use std::time::{Duration, Instant};

/// 请求结果分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    /// 2xx 成功
    Success,
    /// 可重试（429 / 5xx / 网络 / 超时）
    Retryable,
    /// 不可重试（其余 4xx；重试无意义）
    NonRetryable,
}

/// HTTP 状态分类（None = 网络/超时 → 可重试）
pub fn classify_status(status: Option<u16>) -> RetryClass {
    match status {
        Some(s) if (200..300).contains(&s) => RetryClass::Success,
        Some(429) | Some(500..=599) => RetryClass::Retryable,
        Some(_) => RetryClass::NonRetryable,
        None => RetryClass::Retryable,
    }
}

/// 指数退避（base × 2^attempt 封顶 max；确定性——抖动为运行时策略）
#[derive(Debug, Clone)]
pub struct Backoff {
    base_ms: u64,
    max_ms: u64,
    attempt: u32,
}

impl Backoff {
    pub fn new(base_ms: u64, max_ms: u64) -> Self {
        Self {
            base_ms: base_ms.max(1),
            max_ms: max_ms.max(1),
            attempt: 0,
        }
    }

    /// 本次退避时长（ms）；调用后 attempt 自增
    pub fn delay_ms(&mut self) -> u64 {
        let shift = self.attempt.min(16);
        let exp = self.base_ms.saturating_mul(1u64 << shift);
        let d = exp.min(self.max_ms);
        self.attempt += 1;
        d
    }

    pub fn attempts_so_far(&self) -> u32 {
        self.attempt
    }
}

/// 熔断器（连续失败 → 短路窗口 → 半开探测 → 闭合）
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    open_after: u32,
    cooldown: Duration,
    consecutive_failures: u32,
    opened_at: Option<Instant>,
    /// 半开态（窗口期满后的一次探测机会）
    half_open: bool,
}

impl CircuitBreaker {
    pub fn new(open_after: u32, cooldown: Duration) -> Self {
        Self {
            open_after: open_after.max(1),
            cooldown,
            consecutive_failures: 0,
            opened_at: None,
            half_open: false,
        }
    }

    /// 是否短路（open ∧ 窗口未满）；窗口期满 → 半开（允许一次探测）
    pub fn is_open(&mut self, now: Instant) -> bool {
        match self.opened_at {
            None => false,
            Some(t) => {
                if now.duration_since(t) >= self.cooldown {
                    self.opened_at = None;
                    self.half_open = true; // 半开：放行一次探测
                    false
                } else {
                    true
                }
            }
        }
    }

    /// 成功 → 重置失败计数（闭合）
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.opened_at = None;
        self.half_open = false;
    }

    /// 失败 → 计数；达到阈值 → 打开（记录时刻）
    pub fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.open_after && self.opened_at.is_none() {
            self.opened_at = Some(Instant::now());
            self.half_open = false;
        }
    }

    /// 连续失败计数（遥测/测试）
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// 半开态（测试观察）
    pub fn is_half_open(&self) -> bool {
        self.half_open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_status_matrix() {
        assert_eq!(classify_status(Some(200)), RetryClass::Success);
        assert_eq!(classify_status(Some(204)), RetryClass::Success);
        assert_eq!(classify_status(Some(429)), RetryClass::Retryable);
        assert_eq!(classify_status(Some(500)), RetryClass::Retryable);
        assert_eq!(classify_status(Some(503)), RetryClass::Retryable);
        assert_eq!(classify_status(Some(401)), RetryClass::NonRetryable);
        assert_eq!(classify_status(Some(400)), RetryClass::NonRetryable);
        assert_eq!(classify_status(Some(422)), RetryClass::NonRetryable);
        assert_eq!(
            classify_status(None),
            RetryClass::Retryable,
            "网络/超时可重试"
        );
    }

    #[test]
    fn backoff_exponential_capped() {
        let mut b = Backoff::new(250, 2000);
        assert_eq!(b.delay_ms(), 250); // 2^0
        assert_eq!(b.delay_ms(), 500); // 2^1
        assert_eq!(b.delay_ms(), 1000); // 2^2
        assert_eq!(b.delay_ms(), 2000); // 2^3 = 2000 封顶
        assert_eq!(b.delay_ms(), 2000); // 持续封顶
        assert_eq!(b.delay_ms(), 2000);
        assert_eq!(b.attempts_so_far(), 6);
    }

    #[test]
    fn circuit_breaker_open_cooldown_half_open_close() {
        let now = Instant::now();
        let mut cb = CircuitBreaker::new(3, Duration::from_millis(100));
        assert!(!cb.is_open(now));
        cb.record_failure();
        cb.record_failure();
        assert!(!cb.is_open(now), "未达阈值不短路");
        cb.record_failure();
        assert!(cb.is_open(now), "3 连败 → 短路");
        // 窗口未满 → 仍短路
        assert!(cb.is_open(now + Duration::from_millis(50)));
        // 窗口期满 → 半开（放行探测）
        assert!(
            !cb.is_open(now + Duration::from_millis(150)),
            "窗口满 → 半开"
        );
        assert!(cb.is_half_open());
        // 探测成功 → 闭合
        cb.record_success();
        assert_eq!(cb.consecutive_failures(), 0);
        assert!(!cb.is_half_open());
    }

    #[test]
    fn circuit_breaker_half_open_failure_reopens() {
        let now = Instant::now();
        let mut cb = CircuitBreaker::new(2, Duration::from_millis(100));
        cb.record_failure();
        cb.record_failure();
        assert!(cb.is_open(now));
        assert!(!cb.is_open(now + Duration::from_millis(200)), "半开");
        cb.record_failure();
        // 半开探测失败 → 立即重新打开（计数继续累积；opened_at = 真实 now）
        assert_eq!(cb.consecutive_failures(), 3);
        assert!(cb.is_open(Instant::now()), "半开失败 → 重新打开");
    }
}
