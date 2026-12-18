//! V6 Hot Candidate Cache — L0 层 LRU 热缓存（Candidate Retrieval Layer）
//!
//! 权威依据：`docs/architecture/architecture.md` §0.2 铁律 1 / 附录 B 禁止事项 7
//! —— Static Store 是 immutable Data Source，**不负责 Top-K / Ranking / Cache**；
//! Hot Cache = 上层 Candidate Retrieval Layer 的 L0（EngineState 持有），key 绑定
//! (base_generation, delta_generation, canonical_prefix)。
//!
//! 本模块（2026-08-17 架构复核自 `auri-static-store` 迁入）：随 EngineState 归位
//! `crates/lexical`（L3 Facade / Candidate Retrieval Layer），不再污染 Static Data Source 边界。
//! 对齐 `docs/static_store/v6.5-static-store-crate-split.md` §4：hot_cache → Candidate
//! Retrieval Layer（Hot Cache）。
//!
//! 缓存 Key: (base_generation, delta_generation, canonical_prefix)
//! 缓存 Value: Arc<Vec<HotCandidate>> — Top-32 Over-Fetching (§5.2)
//!
//! 与 v3/v5 HotBuffer 不同：
//! - 缓存已应用 Delta 的最终结果，命中时无需再调 augment()
//! - Key 绑定 (base_gen, delta_gen)，Compaction 或 Delta 变更自然失效
//! - 存储 owned HotCandidate (含 String)，独立于 mmap 生命周期
//!
//! 参考: v6-page-oriented-dictionary.md §5.2, §5.4

use std::num::NonZeroUsize;
use std::sync::Arc;

use auri_protocol::Provenance;
use lru::LruCache;

/// 热缓存候选（owned，独立于 mmap 生命周期）。
///
/// **无行级类别**（v7 裁定 #4）：行的来源由查询层 `provenance` 携带，
/// 不得从行内位推断（旧 `cat_id & 0x01 → is_user` 语义已废除）。
///
/// `units` / `alt` 是 码元表的**原始字节**（字节规范 §2.4/§2.5），
/// **仅整词命中**（候选直接来自单个词典行）时非空；组合路径/多行候选与
/// delta-only 候选恒为空（§6.4 决策 A：组合路径不显示读音）。
#[derive(Debug, Clone)]
pub struct HotCandidate {
    pub text: String,
    pub pinyin: String,
    pub freq: u16,
    /// 码元表原始字节（每字节 `len:4 | tone:3 | alt:1`）；形码/组合候选为空。
    pub units: Vec<u8>,
    /// 异读扩展原始字节 `[n_readings][tone…]`；无扩展时为空。
    pub alt: Vec<u8>,
    /// **行来源**（RFC R7 §5.1）。唯一用户词判定入口是 [`Provenance::is_user`]；
    /// 不得再从行内位推断（旧 `cat_id & 0x01` 误判 56,697 行静态条目）。
    pub provenance: Provenance,
}

impl HotCandidate {
    /// 组合路径 / 非整词命中候选的构造（`units`/`alt` 恒空）。
    ///
    /// 来源默认 [`Provenance::Delta`]：本构造函数的唯一生产用途是
    /// **delta-only 候选**（`delta::augment` Pass 2 的新增用户词），属用户侧。
    /// 静态产物路径 MUST 用 [`HotCandidate::from_static_row`]，不得走本函数。
    pub fn composed(text: String, pinyin: String, freq: u16) -> Self {
        Self {
            text,
            pinyin,
            freq,
            units: Vec::new(),
            alt: Vec::new(),
            provenance: Provenance::Delta,
        }
    }

    /// 静态词库行。
    pub fn from_static_row(
        text: String,
        pinyin: String,
        freq: u16,
        units: Vec<u8>,
        alt: Vec<u8>,
    ) -> Self {
        Self {
            text,
            pinyin,
            freq,
            units,
            alt,
            provenance: Provenance::StaticCore,
        }
    }

    /// 覆写来源（合并/桥接层用；例如用户词典文件 → [`Provenance::UserDict`]）。
    #[inline]
    pub fn with_provenance(mut self, provenance: Provenance) -> Self {
        self.provenance = provenance;
        self
    }

    /// 该候选是否携带可渲染的整词读音（码元表非空且含声调表意）。
    #[inline]
    pub fn has_reading_source(&self) -> bool {
        !self.units.is_empty()
    }
}

/// HotCandidate → 契约 LexicalRow（orphan 规则：HotCandidate 本地）
impl From<HotCandidate> for auri_protocol::lexical::cursor::LexicalRow {
    fn from(c: HotCandidate) -> Self {
        auri_protocol::lexical::cursor::LexicalRow {
            text: c.text,
            pinyin: c.pinyin,
            freq: c.freq,
        }
    }
}

/// **候选选择类**：同一条 prefix 上，不同消费方要的是**不同的选择集**。
///
/// 这是本层的核心概念：把"选择集"提升为缓存键的一部分，使各类窗口互不挤占。
/// 背景（实测）：`n` 声母的 Top-32 窗口里 16 条 `freq == 65535`（饱和），
/// 且被 `你的/内容/哪个` 等多字词占满，单字窗口里没有 `您`（n 声母单字频率第 12）。
/// 简拼播种要的是**单字**，混合输入整词提升要的是**整词**——混在一个窗口里必然出错。
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub enum SelectionClass {
    /// 任意匹配（默认：既有 prefix Top-K 语义）。
    Any,
    /// 仅**单字**（简拼声母播种消费方）。
    SingleChar,
}

impl SelectionClass {
    pub const fn as_u8(self) -> u8 {
        match self {
            SelectionClass::Any => 0,
            SelectionClass::SingleChar => 1,
        }
    }
}

/// 缓存键 = (base_generation, delta_generation, canonical_prefix, selection_class)
///
/// **`k` 不进键**：窗口容量随值存储（`(stored_k, entries)`），命中条件是
/// "**存量 ≥ 索取量**"。若把 `k` 放进键，则换一个 `k` 即整体 miss，等于把
/// "要多少有多少"退化成"必须一字不差地要同一个数"，反而制造新的截断陷阱。
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    base_generation: u64,
    delta_generation: u64,
    prefix: String,
    class: SelectionClass,
}

/// Lexical window policy: default hot window, prefix result cap and filtered-walk budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LexicalWindowPolicy {
    pub hot_window: usize,
    pub max_prefix_result: usize,
    pub filtered_scan_budget: usize,
}

impl LexicalWindowPolicy {
    pub const DEFAULT: Self = Self {
        hot_window: 32,
        max_prefix_result: 2_048,
        filtered_scan_budget: 8_192,
    };
}

impl Default for LexicalWindowPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// V6 Hot Candidate Cache — L0 LRU 热缓存
///
/// - 容量：默认 1024 条
/// - 存储：prefix → Arc<Vec<HotCandidate>>（Top-32 Over-Fetching）
/// - Key 绑定 (base_gen, delta_gen)，Compaction 后旧 key 自然被 LRU 淘汰
pub struct HotCache {
    /// 值 = `(stored_k, entries)`：`stored_k` 是该窗口写入时的容量，
    /// 用于判定"存量是否够本次索取"（见 `get_class`）。
    cache: LruCache<CacheKey, (usize, Arc<Vec<HotCandidate>>)>,
}

impl HotCache {
    pub const DEFAULT_CAPACITY: usize = 1024;
    /// 默认窗口大小（**默认值，不是上限**；调用方可索取更大窗口，见 `get_class`）。
    pub const OVERFETCH_COUNT: usize = LexicalWindowPolicy::DEFAULT.hot_window;
    pub const REQUESTED_COUNT: usize = LexicalWindowPolicy::DEFAULT.hot_window;

    /// 创建指定容量的 Hot Cache。
    pub fn new(capacity: usize) -> Self {
        HotCache {
            cache: LruCache::new(NonZeroUsize::new(capacity.max(1)).unwrap()),
        }
    }

    /// 使用默认容量 (1024) 创建。
    pub fn with_default_capacity() -> Self {
        Self::new(Self::DEFAULT_CAPACITY)
    }

    /// 查询 Hot Cache（`Any` 类，默认 k）。
    pub fn get(
        &mut self,
        base_generation: u64,
        delta_generation: u64,
        prefix: &str,
    ) -> Option<Vec<HotCandidate>> {
        self.get_class(
            base_generation,
            delta_generation,
            prefix,
            SelectionClass::Any,
            Self::REQUESTED_COUNT,
        )
    }

    /// 查询 Hot Cache（指定选择类与 k）。
    ///
    /// 命中条件：同 `(prefix, class, k)` ⇒ "要多少有多少"，直接返回（clone + truncate 到 k）。
    /// 未命中或条目不足 k ⇒ None（走完整路径）。
    pub fn get_class(
        &mut self,
        base_generation: u64,
        delta_generation: u64,
        prefix: &str,
        class: SelectionClass,
        k: usize,
    ) -> Option<Vec<HotCandidate>> {
        let key = CacheKey {
            base_generation,
            delta_generation,
            prefix: prefix.to_string(),
            class,
        };
        let (stored_k, cached) = self.cache.get(&key)?;
        if *stored_k >= k {
            return Some(cached.iter().take(k).cloned().collect());
        }
        None
    }

    /// 零分配查询（指定选择类与 k）——引擎路径。
    pub fn get_ref_class(
        &mut self,
        base_generation: u64,
        delta_generation: u64,
        prefix: &str,
        class: SelectionClass,
        k: usize,
    ) -> Option<&Arc<Vec<HotCandidate>>> {
        let key = CacheKey {
            base_generation,
            delta_generation,
            prefix: prefix.to_string(),
            class,
        };
        self.cache
            .get(&key)
            .filter(|(stored_k, _)| *stored_k >= k)
            .map(|(_, cached)| cached)
    }

    /// 写入缓存（指定选择类与 k；截断到 k）。
    pub fn insert_class(
        &mut self,
        base_generation: u64,
        delta_generation: u64,
        prefix: &str,
        class: SelectionClass,
        k: usize,
        mut candidates: Vec<HotCandidate>,
    ) {
        candidates.truncate(k);
        let key = CacheKey {
            base_generation,
            delta_generation,
            prefix: prefix.to_string(),
            class,
        };
        self.cache.put(key, (k, Arc::new(candidates)));
    }

    /// 查询 Hot Cache — 引擎层零分配路径（§5.5, §10.1）。
    ///
    /// 返回 `Arc<Vec<HotCandidate>>` 引用，零 clone、零堆分配。
    /// 调用方直接使用 `Arc` 引用，无需物化。
    ///
    /// - 命中且 ≥ REQUESTED_COUNT (5) → 返回 `Some(&Arc<Vec<HotCandidate>>)`
    /// - 命中但不足 5 条 → 返回 None（视为 miss，走完整路径）
    /// - 未命中 → 返回 None
    ///
    /// 此方法与 `get()` 的区别：
    ///   - `get()`: 返回 `Vec<HotCandidate>`（clone + truncate），API 路径
    ///   - `get_ref()`: 返回 `&Arc<Vec<HotCandidate>>`（零分配），引擎路径
    pub fn get_ref(
        &mut self,
        base_generation: u64,
        delta_generation: u64,
        prefix: &str,
    ) -> Option<&Arc<Vec<HotCandidate>>> {
        self.get_ref_class(
            base_generation,
            delta_generation,
            prefix,
            SelectionClass::Any,
            Self::REQUESTED_COUNT,
        )
    }

    /// 写入缓存（Top-32 Over-Fetching）。
    ///
    /// 自动截断到 OVERFETCH_COUNT (32) 条。
    pub fn insert(
        &mut self,
        base_generation: u64,
        delta_generation: u64,
        prefix: &str,
        candidates: Vec<HotCandidate>,
    ) {
        self.insert_class(
            base_generation,
            delta_generation,
            prefix,
            SelectionClass::Any,
            Self::OVERFETCH_COUNT,
            candidates,
        );
    }

    /// 当前缓存条目数。
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// 缓存是否为空。
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// 清空缓存。
    pub fn clear(&mut self) {
        self.cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_candidate(text: &str, pinyin: &str, freq: u16) -> HotCandidate {
        HotCandidate::composed(text.to_string(), pinyin.to_string(), freq)
    }

    #[test]
    fn test_hot_cache_hit() {
        let mut cache = HotCache::new(10);
        let candidates: Vec<_> = (0..32)
            .map(|i| make_candidate(&format!("词{}", i), "abc", 1000 - i * 10))
            .collect();

        cache.insert(1, 0, "abc", candidates);

        let result = cache.get(1, 0, "abc");
        assert!(result.is_some());
        assert_eq!(result.unwrap().len(), HotCache::REQUESTED_COUNT); // Top-N
    }

    #[test]
    fn test_hot_cache_miss() {
        let mut cache = HotCache::new(10);
        assert!(cache.get(1, 0, "abc").is_none());
    }

    #[test]
    fn test_hot_cache_insufficient() {
        let mut cache = HotCache::new(10);
        let candidates: Vec<_> =
            (0..3) // Only 3 entries < 5
                .map(|i| make_candidate(&format!("词{}", i), "abc", 100 - i * 10))
                .collect();

        cache.insert(1, 0, "abc", candidates);
        // 层 1 语义修正：窗口容量随值存储（`(stored_k, entries)`），命中条件是
        // "**存量容量 ≥ 索取量**"，而不是"实际条数 ≥ 32"。
        // 因此"以 k=32 拉取却只回 3 条"＝该前缀只有 3 条匹配，**可以**缓存并命中——
        // 这与未命中时重扫一遍的结果完全相同（同 key 同预算），却省掉一次全区间扫描。
        // 旧实现把这类短窗口一律判为 miss，导致"匹配数 < 32 的前缀永远不缓存"。
        let got = cache.get(1, 0, "abc").expect("短窗口应可缓存并命中");
        assert_eq!(got.len(), 3, "命中即返回该前缀的全部匹配（3 条）");
    }

    #[test]
    fn test_hot_cache_overfetch() {
        let mut cache = HotCache::new(10);
        let candidates: Vec<_> = (0..100)
            .map(|i| make_candidate(&format!("词{}", i), "abc", 1000 - i * 10))
            .collect();

        cache.insert(1, 0, "abc", candidates);
        let result = cache.get(1, 0, "abc").unwrap();
        assert_eq!(result.len(), HotCache::REQUESTED_COUNT);
        // Verify it's the top-5 by freq
        assert_eq!(result[0].freq, 1000);
        assert_eq!(result[4].freq, 960);
    }

    #[test]
    fn test_hot_cache_generation_isolation() {
        let mut cache = HotCache::new(10);
        let n = HotCache::REQUESTED_COUNT;

        let a: Vec<_> = (0..n)
            .map(|i| make_candidate(&format!("A{}", i), "abc", 100))
            .collect();
        let b: Vec<_> = (0..n)
            .map(|i| make_candidate(&format!("B{}", i), "abc", 200))
            .collect();
        let c: Vec<_> = (0..n)
            .map(|i| make_candidate(&format!("C{}", i), "abc", 300))
            .collect();

        cache.insert(1, 0, "abc", a);
        cache.insert(1, 1, "abc", b);
        cache.insert(2, 0, "abc", c);

        let r1 = cache.get(1, 0, "abc").unwrap();
        let r2 = cache.get(1, 1, "abc").unwrap();
        let r3 = cache.get(2, 0, "abc").unwrap();

        assert_eq!(r1[0].text, "A0");
        assert_eq!(r2[0].text, "B0");
        assert_eq!(r3[0].text, "C0");
    }

    #[test]
    fn test_hot_cache_lru_eviction() {
        // Capacity 2, insert 3 entries (each with >= REQUESTED_COUNT candidates)
        let mut cache = HotCache::new(2);
        let n = HotCache::REQUESTED_COUNT;

        let make_n = |name: &str| -> Vec<HotCandidate> {
            (0..n)
                .map(|i| make_candidate(&format!("{}{}", name, i), name, 100))
                .collect()
        };

        cache.insert(1, 0, "a", make_n("A"));
        cache.insert(1, 0, "b", make_n("B"));
        cache.insert(1, 0, "c", make_n("C")); // should evict "a"

        assert!(cache.get(1, 0, "a").is_none());
        assert!(cache.get(1, 0, "b").is_some());
        assert!(cache.get(1, 0, "c").is_some());
    }

    /// 层 1 契约：**选择类与 k 都是缓存键的一部分**。
    ///
    /// - 同 prefix 不同 `SelectionClass` 互不命中（各类窗口互不挤占）；
    /// - `k` 进键 ⇒ 命中条件是"**要多少有多少**"：要 64 条时，只存了 32 条的条目
    ///   不算命中（旧实现无论调用方要多少都只回 32 条，即静默截断）。
    #[test]
    fn test_selection_class_and_k_are_part_of_key() {
        let mut cache = HotCache::new(16);
        let n = HotCache::REQUESTED_COUNT;
        let entries: Vec<_> = (0..n)
            .map(|i| make_candidate(&format!("词{}", i), "n", 100))
            .collect();

        // Any / k=32 写入 → 同键命中
        cache.insert_class(1, 0, "n", SelectionClass::Any, n, entries.clone());
        assert!(cache.get_class(1, 0, "n", SelectionClass::Any, n).is_some());

        // 不同选择类 → 不命中
        assert!(
            cache
                .get_class(1, 0, "n", SelectionClass::SingleChar, n)
                .is_none(),
            "不同选择类不得互相命中"
        );

        // 要得比存的多 → 不命中（不得静默截断）
        assert!(
            cache
                .get_class(1, 0, "n", SelectionClass::Any, n + 32)
                .is_none(),
            "索取量超过已存条目数时必须 miss，不得返回被截断的窗口"
        );

        // 小于等于已存量的索取可以命中，并按索取量截断
        let got = cache
            .get_class(1, 0, "n", SelectionClass::Any, 4)
            .expect("索取量小于存量应命中");
        assert_eq!(got.len(), 4);

        // SingleChar 类自己的窗口独立存在
        let singles: Vec<_> = (0..8)
            .map(|i| make_candidate(&format!("字{}", i), "n", 100))
            .collect();
        cache.insert_class(1, 0, "n", SelectionClass::SingleChar, 8, singles);
        let got = cache
            .get_class(1, 0, "n", SelectionClass::SingleChar, 8)
            .expect("单字类窗口独立命中");
        assert_eq!(got.len(), 8);
        assert_eq!(got[0].text, "字0");
    }

    #[test]
    fn test_hot_cache_clear() {
        let mut cache = HotCache::new(10);
        let n = HotCache::REQUESTED_COUNT;
        let entries: Vec<_> = (0..n)
            .map(|i| make_candidate(&format!("A{}", i), "abc", 100))
            .collect();
        cache.insert(1, 0, "abc", entries);
        assert!(cache.get(1, 0, "abc").is_some());

        cache.clear();
        assert!(cache.get(1, 0, "abc").is_none());
    }
}
