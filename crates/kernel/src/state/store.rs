use std::sync::{Arc, RwLock};

use crate::protocol::epoch::IntentToken;
use crate::protocol::mode::InputScheme;
use crate::protocol::state::CoreState;
use crate::state::CompositionState;

/// Single-writer CoreState store.
///
/// - only Scheduler writes via `set()`
/// - background work reads an `Arc` snapshot via `get()`
/// - no EBR / LeaseManager; old state drops when the last Arc is gone
pub struct StateStore {
    current: RwLock<Arc<CompositionState>>,
}

impl StateStore {
    /// 创建新的 StateStore
    pub fn new() -> Self {
        Self {
            current: RwLock::new(Arc::new(CompositionState::new())),
        }
    }

    /// 获取当前状态的 Arc 快照
    /// 返回的 Arc 可安全传递给后台任务，无生命周期问题
    pub fn get(&self) -> Arc<CompositionState> {
        // RwLock::read 是共享锁，多读者并发
        Arc::clone(&self.current.read().unwrap())
    }

    /// 获取当前权威不可变 CoreState 快照（五子态规范协议值）
    pub fn core_state(&self) -> CoreState {
        self.get().to_core_state()
    }

    /// 获取携带指定输入方案与意图的权威 CoreState 快照
    pub fn core_state_with(&self, scheme: InputScheme, intent: IntentToken) -> CoreState {
        self.get().to_core_state_with(scheme, intent)
    }

    /// 更新状态 —— 仅 Scheduler 调用
    /// 旧 Arc 被 drop，由引用计数自然回收
    pub fn set(&self, new: Arc<CompositionState>) {
        *self.current.write().unwrap() = new;
    }

    /// 读取当前 epoch（轻量级操作）
    pub fn epoch(&self) -> u64 {
        self.current.read().unwrap().epoch
    }
}

impl Default for StateStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_isolation() {
        let store = StateStore::new();
        let snap1 = store.get();
        assert_eq!(snap1.epoch, 0);

        let mut new_state = (*snap1).clone();
        new_state.epoch = 42;
        store.set(Arc::new(new_state));

        // snap1 仍指向旧状态
        assert_eq!(snap1.epoch, 0);

        // 新读取得到新状态
        let snap2 = store.get();
        assert_eq!(snap2.epoch, 42);
    }

    #[test]
    fn test_concurrent_readers() {
        use std::thread;
        let store = Arc::new(StateStore::new());

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let s = store.clone();
                thread::spawn(move || s.get().epoch)
            })
            .collect();

        for h in handles {
            assert_eq!(h.join().unwrap(), 0);
        }
    }

    #[test]
    fn test_store_core_state_projection() {
        use crate::protocol::epoch::{CoreEpoch, IntentToken};
        use crate::protocol::mode::InputScheme;

        let store = StateStore::new();
        let mut new_state = (*store.get()).clone();
        new_state.preedit = "test".chars().collect();
        new_state.epoch = 88;
        store.set(Arc::new(new_state));

        let core = store.core_state_with(InputScheme::FullPinyin, IntentToken(1));
        assert_eq!(core.core_epoch, CoreEpoch(88));
        assert_eq!(core.intent, IntentToken(1));
        assert_eq!(core.composition.raw_input, vec!['t', 'e', 's', 't']);
    }
}
