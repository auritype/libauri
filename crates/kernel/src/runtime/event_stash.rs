//! 无锁环形事件暂存（G4 + G12，PG-G12 触发实现）——协议层 `EventStash`（值语义）的
//! 运行时 SPSC 无锁载体：容量 32、75% 水位、满 → Overflow + ResyncRequired。
//!
//! ## 并发契约（SPSC）
//! - 生产者 = Platform Adapter 主线程（焦点挂起期经 `stash_semantic_event` push）；
//! - 消费者 = 同一主线程（`stash_drain` 时弹出）；
//! - AI worker / 其他线程不接触本结构。
//!
//! ## 无锁保证
//! - `head`/`tail` 为原子索引：生产者 `tail.store(Release)` 发布槽位值；消费者
//!   `tail.load(Acquire)` 后才读取槽位；消费者 `head.store(Release)` 归还槽位；
//!   生产者 `head.load(Acquire)` 后复用——标准 SPSC acquire/release 顺序，无锁、无 CAS。
//! - 事件值经 `MaybeUninit` 槽位移交（`ptr::write` / `assume_init_read`），写入前槽位
//!   无活动值；`Drop` 排空残留事件（防堆泄漏）。
//! - G4 铁律：非阻塞 > 完整保留——满 → 立即返回 `Overflow`，绝不等待。

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::protocol::stash::{EventStash, PushOutcome, SemanticStashEvent};

struct Slot {
    value: UnsafeCell<MaybeUninit<SemanticStashEvent>>,
}

/// SPSC 无锁环形暂存（容量 32 = `EventStash::CAPACITY`）
pub struct LockFreeStash {
    /// 消费者索引（单调递增；模容量定位槽位）
    head: AtomicUsize,
    /// 生产者索引（单调递增；`tail - head <= CAPACITY` 恒成立）
    tail: AtomicUsize,
    slots: Box<[Slot]>,
    overflow_count: AtomicU64,
    total_pushed: AtomicU64,
    resync_required: AtomicBool,
}

// SAFETY：SPSC 纪律保证任一时刻至多一个线程可写/可读同一槽位（生产者拥有
// [tail, head+CAP) 区、消费者拥有 [head, tail) 区）；原子索引保证跨线程可见性。
unsafe impl Sync for LockFreeStash {}

impl LockFreeStash {
    pub fn new() -> Self {
        let mut slots = Vec::with_capacity(EventStash::CAPACITY);
        for _ in 0..EventStash::CAPACITY {
            slots.push(Slot {
                value: UnsafeCell::new(MaybeUninit::uninit()),
            });
        }
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            slots: slots.into_boxed_slice(),
            overflow_count: AtomicU64::new(0),
            total_pushed: AtomicU64::new(0),
            resync_required: AtomicBool::new(false),
        }
    }

    /// 语义事件入暂存（G4：满 → Overflow + ResyncRequired；非阻塞，绝不等待）
    pub fn push(&self, ev: SemanticStashEvent) -> PushOutcome {
        self.total_pushed.fetch_add(1, Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Relaxed);
        if tail.wrapping_sub(head) >= EventStash::CAPACITY {
            // 100% 满 → ResyncRequired（保持 Stashing，仅记录溢出位）
            self.overflow_count.fetch_add(1, Ordering::Relaxed);
            self.resync_required.store(true, Ordering::Release);
            return PushOutcome::Overflow;
        }
        let idx = tail % EventStash::CAPACITY;
        // SAFETY：满判据已排除消费者拥有区；写入前该槽位无活动值（已被消费或从未初始化）
        unsafe {
            (*self.slots[idx].value.get()).write(ev);
        }
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        PushOutcome::Buffered
    }

    /// Drain：按 FIFO 取走全部缓冲事件；返回 (事件序列, resync_required)
    /// ResyncRequired 由 Core 向宿主发起确定性 resync（对齐语义事件流）
    pub fn drain(&self) -> (Vec<SemanticStashEvent>, bool) {
        let mut out = Vec::new();
        loop {
            let head = self.head.load(Ordering::Relaxed);
            let tail = self.tail.load(Ordering::Acquire);
            if head == tail {
                break;
            }
            let idx = head % EventStash::CAPACITY;
            // SAFETY：tail 的 Acquire 已同步生产者的 Release 发布；head 递增后该槽位
            // 归生产者所有，此处是唯一一次读取。
            let ev = unsafe { (*self.slots[idx].value.get()).assume_init_read() };
            out.push(ev);
            self.head.store(head.wrapping_add(1), Ordering::Release);
        }
        let resync = self.resync_required.swap(false, Ordering::AcqRel);
        (out, resync)
    }

    /// 是否达 75% 水位（Platform 侧优先发起 Drain，不等待 10ms 超时）
    pub fn is_high_watermark(&self) -> bool {
        (self.len() * 100) / EventStash::CAPACITY >= 75
    }

    /// 是否 100% 满（G4/G12 表面；消费方可选观察，单测覆盖）
    #[allow(dead_code)]
    pub fn is_full(&self) -> bool {
        self.len() >= EventStash::CAPACITY
    }

    /// 当前缓冲长度（tail - head，恒 ≤ CAPACITY）
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    /// 是否为空（G4/G12 表面；单测覆盖）
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// G12：stash_overflow_rate P99 遥测指标（overflow / total_pushed）
    pub fn overflow_rate(&self) -> f64 {
        let total = self.total_pushed.load(Ordering::Relaxed);
        if total == 0 {
            0.0
        } else {
            self.overflow_count.load(Ordering::Relaxed) as f64 / total as f64
        }
    }

    /// ResyncRequired 观察位（G4 表面；Drain 后自动清除；单测覆盖）
    #[allow(dead_code)]
    pub fn resync_required(&self) -> bool {
        self.resync_required.load(Ordering::Acquire)
    }
}

impl Default for LockFreeStash {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LockFreeStash {
    fn drop(&mut self) {
        // 排空残留事件（含堆数据如 InsertText 文本），防泄漏
        let mut head = *self.head.get_mut();
        let tail = *self.tail.get_mut();
        while head != tail {
            let idx = head % EventStash::CAPACITY;
            // SAFETY：单线程 drop 路径（&mut self），槽位 [head, tail) 持有活动值
            unsafe {
                (*self.slots[idx].value.get()).assume_init_drop();
            }
            head = head.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::event::{CoreEvent, InputEvent};

    fn sem_event(text: &str) -> SemanticStashEvent {
        CoreEvent::Input(InputEvent::InsertText {
            text: text.to_string(),
        })
    }

    #[test]
    fn spsc_ring_push_drain_fifo() {
        let stash = LockFreeStash::new();
        for t in ["a", "b", "c"] {
            assert_eq!(stash.push(sem_event(t)), PushOutcome::Buffered);
        }
        assert_eq!(stash.len(), 3);
        assert!(!stash.is_high_watermark());
        let (evs, resync) = stash.drain();
        assert!(!resync);
        assert_eq!(evs.len(), 3);
        for (i, ev) in evs.into_iter().enumerate() {
            match ev {
                CoreEvent::Input(InputEvent::InsertText { text }) => {
                    assert_eq!(text.as_str(), ["a", "b", "c"][i], "FIFO 顺序");
                }
                _ => panic!("意外事件类型"),
            }
        }
        assert!(stash.is_empty());
    }

    #[test]
    fn g4_overflow_sets_resync_required() {
        let stash = LockFreeStash::new();
        for _ in 0..EventStash::CAPACITY {
            assert_eq!(stash.push(sem_event("x")), PushOutcome::Buffered);
        }
        assert!(stash.is_full());
        // 第 33 个 → 溢出（100% 满 → ResyncRequired；非阻塞 > 完整保留）
        assert_eq!(stash.push(sem_event("x")), PushOutcome::Overflow);
        assert!(stash.resync_required());
        assert_eq!(stash.overflow_rate(), 1.0 / 33.0);

        let (evs, resync) = stash.drain();
        assert_eq!(evs.len(), EventStash::CAPACITY, "溢出事件不占槽位");
        assert!(resync, "确定性 resync（对齐语义事件流）");
        assert!(!stash.resync_required(), "已消费");
        assert!(stash.is_empty());
    }

    #[test]
    fn g12_watermark_75pct() {
        let stash = LockFreeStash::new();
        for _ in 0..EventStash::HIGH_WATERMARK {
            stash.push(sem_event("x"));
        }
        assert!(stash.is_high_watermark(), "75% 水位（24/32）→ 优先 Drain");
        assert!(!stash.is_full());
        let (evs, _) = stash.drain();
        assert_eq!(evs.len(), EventStash::HIGH_WATERMARK);
    }

    #[test]
    fn concurrent_spsc_stress_no_loss() {
        // 真实并发验证 acquire/release 顺序：生产者满则让步重试（G4 禁阻塞，
        // 平台侧实际行为 = 溢出记账；此处仅验证无锁交接的无丢失/无重复路径）
        let stash = std::sync::Arc::new(LockFreeStash::new());
        let producer = {
            let stash = std::sync::Arc::clone(&stash);
            std::thread::spawn(move || {
                for i in 0..1_000 {
                    let ev = sem_event(&format!("e{i}"));
                    loop {
                        if stash.push(ev.clone()) == PushOutcome::Buffered {
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
            })
        };
        let consumer = {
            let stash = std::sync::Arc::clone(&stash);
            std::thread::spawn(move || {
                let mut got = 0usize;
                while got < 1_000 {
                    let (evs, _) = stash.drain();
                    got += evs.len();
                }
                got
            })
        };
        producer.join().unwrap();
        let got = consumer.join().unwrap();
        assert_eq!(got, 1_000, "SPSC 交接无丢失");
        assert!(stash.is_empty());
        // 注：溢出计数按「被拒 push 次数」记账（遥测语义）——生产者满则让步重试，
        // 重试前的被拒尝试计入 overflow_count/total_pushed（预期 > 0，非错误）。
    }
}
