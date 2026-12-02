//! E4-B AsyncQoS —— 异步 Worker 优先级 / 让核（N6 / §4.3-15）
//!
//! - **IDLE 优先级降级**（`set_idle_priority`）：Linux `SCHED_IDLE`（无权限失败静默；
//!   非 Linux no-op）——异步推理不与前台争抢大核；
//! - **G20.4 InstantHardwareYield**（`yield_to_critical`）：算子边界检测
//!   `CriticalPathFlag`（按键广播）→ 瞬时 `yield_now` 让核（<50µs 语义），
//!   返回是否让核（被打断计为已消耗配额，G20.4）；
//! - **G20.5 Lock-Free State-Isolated Yield**：让核前**不持任何互斥锁**（worker 侧
//!   数据全部为本地克隆，无跨线程锁）——本模块不提供锁获取原语，以「无锁结构」保证合规。
//!
//! 纪律：best effort——任何优先级/让核操作失败均静默降级（不 panic 不阻塞）。

use kernel::protocol::dispatch::CriticalPathFlag;

/// 把当前线程降为 IDLE 优先级（Linux SCHED_IDLE；无权限/非 Linux → 静默 no-op）
pub fn set_idle_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        // sched_setscheduler(pid=0 = 本线程, SCHED_IDLE, NULL)
        // 失败（EPERM 等）静默：best effort，不阻塞不 panic
        let _ret = libc::sched_setscheduler(0, libc::SCHED_IDLE, std::ptr::null());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = ();
}

/// G20.4 InstantHardwareYield：算子边界让核
///
/// 检测到按键 Critical Path 活跃 → `yield_now`（瞬时让出大核）并返回 true；
/// 让核被计为已消耗该次提权配额（防让核-重启振荡，G20.4 纪律）。
pub fn yield_to_critical(flag: &CriticalPathFlag) -> bool {
    if flag.is_active() {
        std::thread::yield_now();
        true
    } else {
        false
    }
}

/// 一次按键切片在三种邻居下的耗时（纳秒，中位数）。
///
/// `baseline` 没有增强线程。`normal_peer` 是普通优先级的计算线程。
/// `idle_peer` 是同一份计算，但线程已降为 IDLE，并在按键标志亮着时让出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentionSample {
    pub baseline_ns: u64,
    pub normal_peer_ns: u64,
    pub idle_peer_ns: u64,
}

/// 测量之后允许的调度动作。没有绑核，也没有 NPU 队列。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulingAdjustment {
    /// 没测到增强线程拖慢按键，或者降优先级收不回这段时间。保持现状。
    Keep,
    /// 普通优先级会拖慢按键，降为 IDLE 并在按键时让出可以收回。
    IdleAndYield,
}

/// 热状态和电量已经由策略硬门闩关掉增强。这里不再加第二道锁。
pub fn adjustment_for(sample: ContentionSample) -> SchedulingAdjustment {
    if sample.baseline_ns == 0 {
        return SchedulingAdjustment::Keep;
    }
    let delta = sample.normal_peer_ns.saturating_sub(sample.baseline_ns);
    let slows = delta > sample.baseline_ns / 4 && delta > 200_000;
    let idle_delta = sample.idle_peer_ns.saturating_sub(sample.baseline_ns);
    let recovers = idle_delta.saturating_mul(2) < delta;
    if slows && recovers {
        SchedulingAdjustment::IdleAndYield
    } else {
        SchedulingAdjustment::Keep
    }
}

/// 增强线程和按键同核时的争用。亲和性不可用时返回 None。
///
/// 探针只在测量期间把当前线程放到 CPU 0，结束时恢复原来的亲和性。
/// 产品路径不绑核。
pub fn measure_same_core_contention() -> Option<ContentionSample> {
    let flag = std::sync::Arc::new(CriticalPathFlag::new());
    let _affinity = pin_current_to(0)?;
    let baseline_ns = median_key_batches(&flag);
    let normal_peer_ns = median_with_peer(&flag, false)?;
    let idle_peer_ns = median_with_peer(&flag, true)?;
    Some(ContentionSample {
        baseline_ns,
        normal_peer_ns,
        idle_peer_ns,
    })
}

fn median_key_batches(flag: &std::sync::Arc<CriticalPathFlag>) -> u64 {
    let mut samples = Vec::with_capacity(11);
    for _ in 0..3 {
        run_key_batch(flag);
    }
    for _ in 0..11 {
        samples.push(run_key_batch(flag));
    }
    samples.sort_unstable();
    samples[5]
}

fn median_with_peer(flag: &std::sync::Arc<CriticalPathFlag>, idle: bool) -> Option<u64> {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let peer_flag = std::sync::Arc::clone(flag);
    let peer_stop = std::sync::Arc::clone(&stop);
    let peer_started = std::sync::Arc::clone(&started);
    let peer = std::thread::Builder::new()
        .name("auri-contention-probe".into())
        .spawn(move || {
            let _pin = match pin_current_to(0) {
                Some(guard) => guard,
                None => return,
            };
            if idle {
                set_idle_priority();
            }
            peer_started.store(true, std::sync::atomic::Ordering::Release);
            let mut acc = 0u64;
            while !peer_stop.load(std::sync::atomic::Ordering::Relaxed) {
                if idle {
                    let _ = yield_to_critical(&peer_flag);
                }
                for i in 0..512u64 {
                    acc = acc.wrapping_add(i);
                }
                std::hint::black_box(acc);
            }
        })
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    while !started.load(std::sync::atomic::Ordering::Acquire) {
        if std::time::Instant::now() > deadline {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = peer.join();
            return None;
        }
        std::thread::yield_now();
    }
    let sample = median_key_batches(flag);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = peer.join();
    Some(sample)
}

fn run_key_batch(flag: &std::sync::Arc<CriticalPathFlag>) -> u64 {
    let started = std::time::Instant::now();
    for _ in 0..32 {
        let _guard = flag.guard();
        let mut acc = 0u64;
        for i in 0..4_000u64 {
            acc = acc.wrapping_mul(1664525).wrapping_add(1013904223 ^ i);
        }
        std::hint::black_box(acc);
    }
    started.elapsed().as_nanos() as u64
}

struct AffinityRestore {
    #[cfg(target_os = "linux")]
    previous: libc::cpu_set_t,
}

impl Drop for AffinityRestore {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        unsafe {
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &self.previous);
        }
    }
}

fn pin_current_to(cpu: usize) -> Option<AffinityRestore> {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            let mut previous = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut previous)
                != 0
            {
                return None;
            }
            let mut set = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
                return None;
            }
            Some(AffinityRestore { previous })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cpu;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn yield_when_critical_active() {
        let flag = Arc::new(CriticalPathFlag::new());
        assert!(!yield_to_critical(&flag), "非活跃 → 不让核");
        let _guard = flag.guard();
        assert!(flag.is_active(), "guard 置位");
        assert!(yield_to_critical(&flag), "Critical Path 活跃 → 让核");
        drop(_guard);
        assert!(!flag.is_active(), "drop 复位");
        assert!(!yield_to_critical(&flag));
    }

    #[test]
    fn set_idle_priority_is_silent() {
        // best effort：任意环境调用不 panic（含无权限 / 非 Linux）
        set_idle_priority();
    }

    #[test]
    fn noise_does_not_add_scheduling() {
        let sample = ContentionSample {
            baseline_ns: 1_000_000,
            normal_peer_ns: 1_050_000,
            idle_peer_ns: 1_020_000,
        };
        assert_eq!(adjustment_for(sample), SchedulingAdjustment::Keep);
    }

    #[test]
    fn same_core_slowdown_that_idle_recovers_uses_idle_and_yield() {
        let sample = ContentionSample {
            baseline_ns: 1_000_000,
            normal_peer_ns: 2_000_000,
            idle_peer_ns: 1_100_000,
        };
        assert_eq!(adjustment_for(sample), SchedulingAdjustment::IdleAndYield);
    }

    #[test]
    fn slowdown_that_idle_does_not_recover_stays_unpinned() {
        let sample = ContentionSample {
            baseline_ns: 1_000_000,
            normal_peer_ns: 2_000_000,
            idle_peer_ns: 1_900_000,
        };
        assert_eq!(adjustment_for(sample), SchedulingAdjustment::Keep);
    }

    #[test]
    fn live_same_core_probe_prints_adjustment() {
        let Some(sample) = measure_same_core_contention() else {
            eprintln!("contention probe skipped: affinity unavailable");
            return;
        };
        let action = adjustment_for(sample);
        eprintln!("contention sample={sample:?} action={action:?}");
        assert!(sample.baseline_ns > 0);
        assert!(matches!(
            action,
            SchedulingAdjustment::Keep | SchedulingAdjustment::IdleAndYield
        ));
    }
}
