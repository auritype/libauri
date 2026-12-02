//! P3-D §6.5：RefinementCache（精排结果缓存）
//!
//! 按依赖敏感键 `(preedit 哈希, 候选集代次, 配置代次)` 缓存异步精排结果，命中直接复用
//! （避免重复 LLM 调用 / 抖动重排）。键含候选集/配置代次 → 任何语义/候选变更自动失效。
//! 有界 LRU（默认 32 条），protocol-preserving 纯新增。
//! 条目携带帧级 `CandidateProvenance`，避免云端命中被标成 NeuralLocal。

use std::collections::HashMap;

use crate::foundation::candidate::CandidateProvenance;
use crate::protocol::candidate::hash_surface;

/// 精排缓存键（依赖敏感：preedit + 候选集代次 + 配置代次 + 重排上下文）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RefinementKey {
    pub preedit_hash: u64,
    pub candidate_set_revision: u64,
    pub config_epoch: u64,
    /// 云端重排左右文。空上下文为 0，与 [`RefinementKey::new`] 一致。
    pub context_hash: u64,
}

impl RefinementKey {
    pub fn new(preedit: &str, candidate_set_revision: u64, config_epoch: u64) -> Self {
        Self {
            preedit_hash: hash_surface(preedit),
            candidate_set_revision,
            config_epoch,
            context_hash: 0,
        }
    }

    /// 同一拼音、不同上文或下文不得复用精排结果。
    pub fn with_context(mut self, left: &str, right: &str) -> Self {
        if left.is_empty() && right.is_empty() {
            return self;
        }
        self.context_hash = hash_surface(&format!("{left}\u{1}{right}"));
        self
    }
}

/// 缓存的精排结果（pairs + 帧级 provenance）。
#[derive(Debug, Clone, PartialEq)]
pub struct CachedRefinement {
    pub pairs: Vec<(String, f32)>,
    pub provenance: CandidateProvenance,
}

impl CachedRefinement {
    pub fn new(pairs: Vec<(String, f32)>, provenance: CandidateProvenance) -> Self {
        Self { pairs, provenance }
    }
}

/// 精排结果缓存（有界 LRU，默认 32 条）
pub struct RefinementCache {
    entries: HashMap<RefinementKey, CachedRefinement>,
    order: Vec<RefinementKey>,
    capacity: usize,
}

impl RefinementCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    /// 命中（LRU 提升）；未命中 → None
    pub fn get(&mut self, key: &RefinementKey) -> Option<&CachedRefinement> {
        if self.entries.contains_key(key) {
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                let k = self.order.remove(pos);
                self.order.push(k);
            }
        }
        self.entries.get(key)
    }

    /// 写入（存在则覆盖；超容量 LRU 淘汰最旧）
    pub fn insert(&mut self, key: RefinementKey, value: CachedRefinement) {
        if !self.entries.contains_key(&key) {
            self.order.push(key);
        }
        self.entries.insert(key, value);
        while self.order.len() > self.capacity {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(preedit: &str, rev: u64) -> RefinementKey {
        RefinementKey::new(preedit, rev, 1)
    }

    #[test]
    fn insert_get_and_dependency_sensitive() {
        let mut c = RefinementCache::new(32);
        let k = key("nihao", 3);
        c.insert(
            k,
            CachedRefinement::new(
                vec![("你好".into(), 0.9), ("泥耗".into(), 0.5)],
                CandidateProvenance::NeuralCloud,
            ),
        );
        assert_eq!(c.len(), 1);
        let got = c.get(&k).unwrap();
        assert_eq!(got.pairs[0].0, "你好");
        assert_eq!(got.provenance, CandidateProvenance::NeuralCloud);
        assert!(
            c.get(&key("nihao", 4)).is_none(),
            "候选集代次变化应失效缓存"
        );
        assert!(c.get(&key("ni", 3)).is_none(), "preedit 变化应失效缓存");
        let other = key("nihao", 3).with_context("妈妈今天去医院", "");
        assert!(c.get(&other).is_none(), "上文变化应失效缓存");
        assert_ne!(
            key("nihao", 3).with_context("妈妈", "喂母乳"),
            key("nihao", 3).with_context("小猫", "暖气片")
        );
        assert_eq!(
            key("nihao", 3).with_context("", ""),
            key("nihao", 3),
            "空上下文与缺省键相同"
        );
    }

    #[test]
    fn lru_eviction_bounded() {
        let mut c = RefinementCache::new(3);
        c.insert(
            key("a", 0),
            CachedRefinement::new(vec![("甲".into(), 0.9)], CandidateProvenance::NeuralLocal),
        );
        c.insert(
            key("b", 0),
            CachedRefinement::new(vec![("乙".into(), 0.9)], CandidateProvenance::NeuralLocal),
        );
        c.insert(
            key("c", 0),
            CachedRefinement::new(vec![("丙".into(), 0.9)], CandidateProvenance::NeuralLocal),
        );
        assert_eq!(c.len(), 3);
        let _ = c.get(&key("a", 0));
        c.insert(
            key("d", 0),
            CachedRefinement::new(vec![("丁".into(), 0.9)], CandidateProvenance::NeuralCloud),
        );
        assert_eq!(c.len(), 3, "容量有界");
        assert!(c.get(&key("b", 0)).is_none(), "LRU 淘汰最久未用 b");
        assert!(c.get(&key("a", 0)).is_some(), "近期访问 a 保留");
        assert_eq!(
            c.get(&key("d", 0)).unwrap().provenance,
            CandidateProvenance::NeuralCloud
        );
    }

    #[test]
    fn clear_and_empty() {
        let mut c = RefinementCache::new(4);
        assert!(c.is_empty());
        c.insert(
            key("nihao", 1),
            CachedRefinement::new(vec![("你好".into(), 0.9)], CandidateProvenance::NeuralLocal),
        );
        c.clear();
        assert!(c.is_empty());
        assert!(c.get(&key("nihao", 1)).is_none());
    }
}
