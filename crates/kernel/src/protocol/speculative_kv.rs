//! P4-F N1：Speculative KV 缓存（KV 增量复用）—— 前缀哈希 → 缓存续接值；有界 LRU。
//!
//! - 供 speculative 解码复用作废的 KV：`verify_draft` 接受前缀后，只重算被拒段
//!   （`DraftVerification::rejected_index` 之后）——本缓存提供前缀 → 已缓存续接值的
//!   查找（N1：Medusa 式 4–8 token 的 KV 增量复用基础）。
//! - 纪律：有界（默认 64 条，LRU 淘汰）；默认关停 additive，不影响既有行为。
//! - protocol-preserving：纯内存数据面，不入协议，无 IO / 无异步。

use std::collections::HashMap;

/// 前缀哈希（FNV-1a；token 序列稳定散列）
pub fn prefix_hash(tokens: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &t in tokens {
        h ^= t as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Speculative KV 缓存（有界 LRU）
pub struct SpeculativeKV {
    entries: HashMap<u64, Vec<f32>>,
    order: Vec<u64>,
    capacity: usize,
}

impl SpeculativeKV {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    /// 命中并提升 LRU 位次
    pub fn get(&mut self, key: u64) -> Option<&Vec<f32>> {
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            let k = self.order.remove(pos);
            self.order.push(k);
        }
        self.entries.get(&key)
    }

    /// 插入（命中则覆盖并提升位次）；超出容量淘汰最久未用
    pub fn insert(&mut self, key: u64, value: Vec<f32>) {
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            self.order.remove(pos);
        }
        self.order.push(key);
        self.entries.insert(key, value);
        while self.order.len() > self.capacity {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_hash_stable_and_distinct() {
        // 同一序列同哈希
        assert_eq!(prefix_hash(&[1, 2, 3]), prefix_hash(&[1, 2, 3]));
        // 不同序列不同哈希（基本区分度）
        assert_ne!(prefix_hash(&[1, 2, 3]), prefix_hash(&[1, 2, 4]));
        assert_ne!(prefix_hash(&[1, 2]), prefix_hash(&[1, 2, 3]));
    }

    #[test]
    fn insert_get_roundtrip() {
        let mut kv = SpeculativeKV::new(4);
        assert_eq!(kv.len(), 0);
        kv.insert(prefix_hash(&[1, 2]), vec![0.1, 0.2, 0.3]);
        assert_eq!(kv.len(), 1);
        let got = kv.get(prefix_hash(&[1, 2]));
        assert!(got.is_some(), "命中已插入前缀");
        assert_eq!(got.unwrap().as_slice(), &[0.1, 0.2, 0.3]);
        // 未命中
        assert!(kv.get(prefix_hash(&[9, 9])).is_none());
    }

    #[test]
    fn lru_eviction_oldest() {
        let mut kv = SpeculativeKV::new(3);
        kv.insert(prefix_hash(&[1]), vec![1.0]);
        kv.insert(prefix_hash(&[2]), vec![2.0]);
        kv.insert(prefix_hash(&[3]), vec![3.0]);
        // 访问 key=1 → 提升位次
        let _ = kv.get(prefix_hash(&[1]));
        // 插入第 4 条 → 淘汰最久未用的 key=2
        kv.insert(prefix_hash(&[4]), vec![4.0]);
        assert_eq!(kv.len(), 3);
        assert!(kv.get(prefix_hash(&[2])).is_none(), "key=2 应被 LRU 淘汰");
        assert!(kv.get(prefix_hash(&[1])).is_some(), "key=1 已被提升保留");
        assert!(kv.get(prefix_hash(&[3])).is_some());
        assert!(kv.get(prefix_hash(&[4])).is_some());
    }

    #[test]
    fn insert_overwrite_and_clear() {
        let mut kv = SpeculativeKV::new(2);
        let k = prefix_hash(&[7]);
        kv.insert(k, vec![1.0]);
        kv.insert(k, vec![2.0, 3.0]);
        assert_eq!(kv.len(), 1, "覆盖不增条目");
        assert_eq!(kv.get(k).unwrap().as_slice(), &[2.0, 3.0]);
        kv.clear();
        assert_eq!(kv.len(), 0);
    }
}
