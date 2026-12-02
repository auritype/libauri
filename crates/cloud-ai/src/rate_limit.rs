//! E5-C：限流 token bucket（std 自实现；无新依赖）
//!
//! - `TokenBucket::new(rps)`：容量 = rps、速率 = rps/s（平滑注入）；
//! - `try_acquire(now)`：非阻塞取 token——无 token → false（调用方跳过本次云端
//!   请求并记录；**绝不阻塞按键路径**，云端 best effort）；
//! - 确定性：注入量 = 速率 × 时间差（测试可用假时钟输入控制）。

use std::time::Instant;

/// 平滑 token bucket 限流器
#[derive(Debug, Clone)]
pub struct TokenBucket {
    /// 桶容量（token）
    capacity: f64,
    /// 当前 token 数
    tokens: f64,
    /// 注入速率（token/s）
    rate_per_sec: f64,
    /// 上次注入时刻
    last_refill: Option<Instant>,
}

impl TokenBucket {
    /// 构造（rps > 0；容量 = rps，初始满桶）
    pub fn new(rps: f32) -> Self {
        let rate = (rps.max(0.001)) as f64;
        Self {
            capacity: rate,
            tokens: rate,
            rate_per_sec: rate,
            last_refill: None,
        }
    }

    /// 非阻塞取一个 token；无 token → false
    pub fn try_acquire(&mut self, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// 当前可用 token（遥测/测试）
    pub fn available(&mut self, now: Instant) -> f64 {
        self.refill(now);
        self.tokens
    }

    fn refill(&mut self, now: Instant) {
        if let Some(last) = self.last_refill {
            let elapsed = now.duration_since(last).as_secs_f64();
            self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.capacity);
        }
        self.last_refill = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn bucket_allows_up_to_capacity_then_denies() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(2.0); // 容量 2
        assert!(b.try_acquire(t0));
        assert!(b.try_acquire(t0));
        assert!(!b.try_acquire(t0), "满桶消耗后拒绝");
    }

    #[test]
    fn bucket_refills_with_time() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1.0); // 1 token/s
        assert!(b.try_acquire(t0));
        assert!(!b.try_acquire(t0));
        // 1s 后注入 1 token
        assert!(b.try_acquire(t0 + Duration::from_millis(1000)));
        assert!(!b.try_acquire(t0 + Duration::from_millis(1000)));
        // 半秒只注入半 token → 仍拒绝
        assert!(!b.try_acquire(t0 + Duration::from_millis(1500)));
    }

    #[test]
    fn bucket_capacity_caps_tokens() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(1.0);
        // 空桶闲置 10s → 只注入到容量 1
        let avail = b.available(t0 + Duration::from_secs(10));
        assert!((avail - 1.0).abs() < 1e-9, "容量封顶：{avail}");
    }
}
