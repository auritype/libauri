use std::collections::{BTreeMap, HashSet};

use crate::types::DictEntry;
use auri_protocol::Provenance;

/// 用户词典前缀扫描的行数上限（ROW3 补全 side-car；不阻塞按键线程）。
pub const PREFIX_SCAN_ROW_CAP: usize = 1024;

/// Delta 操作类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaOp {
    /// 用户新增/加权词条
    Upsert = 1,
    /// 用户删除的 Static 词（屏蔽对应候选）
    Tombstone = 2,
}

/// 动态差分层 —— 用户词典 (§4.1, §4.4)
///
/// # 设计
/// - 内存 BTreeMap，按键（拼音）索引；拼音键在写侧/查询侧统一 `to_lowercase`
///   归一化（文本不作归一化，大小写中文文本视为不同词条）
/// - 支持 UPSERT（加权）和 TOMBSTONE（删除 Static 词）
/// - 分数融合（§4.4 effective_score = static_freq + user_weight）在 **消费侧**
///   完成：lattice/scheduler 经 [`DeltaEntry::user_weight`]（u32）通道加权；
///   本层 [`query_exact`](Self::query_exact) 的 [`DictEntry::frequency`]（u16）
///   仅为 v6 兼容投影，超出部分饱和
/// - Tombstone 独立于 Static Compaction 持久化
pub struct DeltaLayer {
    /// 用户词条：(拼音 → [(文本, 用户权重, 操作)])
    entries: BTreeMap<String, Vec<DeltaEntry>>,
    /// Tombstone 集合：(拼音, 文本) — 被用户删除的 Static 词
    tombstones: HashSet<(String, String)>,
    /// 总词条数（仅 UPSERT）
    total_entries: usize,
    /// 任意内容变更世代（EditCache validity；含 insert/tombstone/remove/absorb）
    mutation_epoch: u64,
}

#[derive(Debug, Clone)]
pub struct DeltaEntry {
    pub text: String,
    pub user_weight: u32,
    pub op: DeltaOp,
    pub last_tick: u64,
    pub hit_count: u32,
}

impl DeltaLayer {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            tombstones: HashSet::new(),
            total_entries: 0,
            mutation_epoch: 0,
        }
    }

    #[inline]
    fn bump_mutation_epoch(&mut self) {
        self.mutation_epoch = self.mutation_epoch.saturating_add(1);
    }

    /// 插入或更新用户词条 (UPSERT)。拼音键归一化为小写（写/查契约对称）。
    ///
    /// weight 使用 u32 以支持 §4.4 的 u64 分数融合（消费侧经 user_weight 通道）。
    pub fn insert(&mut self, pinyin: impl Into<String>, text: impl Into<String>, weight: u32) {
        self.bump_mutation_epoch();
        let pinyin = pinyin.into().to_lowercase();
        let text = text.into();

        // 清除同 key 的 Tombstone（用户重新添加被删词）
        self.tombstones.remove(&(pinyin.clone(), text.clone()));

        let list = self.entries.entry(pinyin.clone()).or_default();
        if let Some(existing) = list
            .iter_mut()
            .find(|e| e.text == text && e.op == DeltaOp::Upsert)
        {
            existing.user_weight = existing.user_weight.saturating_add(weight);
        } else {
            list.push(DeltaEntry {
                text,
                user_weight: weight,
                op: DeltaOp::Upsert,
                last_tick: 0,
                hit_count: 1,
            });
            self.total_entries += 1;
        }
        list.sort_by_key(|e| std::cmp::Reverse(e.user_weight));
    }

    /// 标记为 TOMBSTONE — 删除 Static 词典中对应词 (§4.4)
    ///
    /// - Tombstone 仅屏蔽 Static 候选词（DELETE_STATIC 语义）
    /// - 若用户同时有 UPSERT 同 key 词条，UPSERT 优先
    /// - Tombstone 独立于 Static Compaction 持久化
    pub fn tombstone(&mut self, pinyin: impl Into<String>, text: impl Into<String>) {
        self.bump_mutation_epoch();
        let pinyin = pinyin.into().to_lowercase();
        let text = text.into();
        self.tombstones.insert((pinyin, text));
    }

    /// 移除 Tombstone（用户撤销删除）。拼音键大小写不敏感。
    pub fn remove_tombstone(&mut self, pinyin: &str, text: &str) -> bool {
        let removed = self
            .tombstones
            .remove(&(pinyin.to_lowercase(), text.to_string()));
        if removed {
            self.bump_mutation_epoch();
        }
        removed
    }

    /// 按精确拼音键查询（仅返回 UPSERT 条目）。
    ///
    /// 语义为整键精确匹配（用户词典键 = 完整拼音串，非前缀扫描），
    /// lattice 全部生产调用方按此契约使用。历史名称 `query_prefix` 已纠正。
    ///
    /// 注：[`DictEntry::frequency`]（u16）为 v6 兼容投影，权重超出 65535 时
    /// **饱和而非回绕**；真实排序加权在消费侧经 user_weight（u32）通道完成。
    pub fn query_exact(&self, pinyin: &str, _base_dict_entry_count: usize) -> Vec<DictEntry> {
        let key = pinyin.to_lowercase();
        if let Some(entries) = self.entries.get(&key) {
            entries
                .iter()
                .filter(|e| e.op == DeltaOp::Upsert)
                .map(|e| DictEntry {
                    text: e.text.clone(),
                    frequency: e.user_weight.min(u16::MAX as u32) as u16,
                    provenance: Provenance::Delta,
                    pinyin: key.clone(),
                    pinyin_len: key.len() as u16,
                    canonical_pinyin_len: key.len() as u16,
                    units: Vec::new(),
                    alt: Vec::new(),
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    /// 前缀扫描（BTreeMap 字节序区间）：返回键以 `prefix` 开头的所有 UPSERT 条目。
    ///
    /// 唯一合法消费方是**简拼声母匹配**（lattice `query_abbrev_*`）：用户词典
    /// 键 = 完整拼音（"wo"），用声母（"w"）做整键精确匹配结构上不可能命中。
    /// 精确匹配契约请用 [`query_exact`](Self::query_exact)，勿混用。
    ///
    /// [`DictEntry::frequency`] 投影语义与 [`query_exact`](Self::query_exact) 一致（饱和）。
    pub fn scan_prefix(&self, prefix: &str, limit: usize) -> Vec<DictEntry> {
        if prefix.is_empty() || limit == 0 {
            return Vec::new();
        }
        let key = prefix.to_lowercase();
        let mut out: Vec<DictEntry> = Vec::new();
        for (k, entries) in self.entries.range(key.clone()..) {
            if !k.starts_with(&key) {
                break; // BTreeMap 字节序：前缀块连续，越过即止
            }
            for e in entries {
                if e.op != DeltaOp::Upsert {
                    continue;
                }
                out.push(DictEntry {
                    text: e.text.clone(),
                    frequency: e.user_weight.min(u16::MAX as u32) as u16,
                    provenance: Provenance::Delta,
                    pinyin: k.clone(),
                    pinyin_len: k.len() as u16,
                    canonical_pinyin_len: k.len() as u16,
                    units: Vec::new(),
                    alt: Vec::new(),
                });
                if out.len() >= limit {
                    return out;
                }
            }
        }
        out
    }

    /// ROW3 前缀补全的个人层：键以 `prefix` 开头的 UPSERT 条目，按用户权重降序。
    ///
    /// 与 [`scan_prefix`](Self::scan_prefix) 的区别：本方法服务于**排序**而非简拼
    /// 声母匹配，因此先收齐整个前缀块再按权重排序（`scan_prefix` 按字节序截断，
    /// 会漏掉权重更高但键更靠后的词条）。
    ///
    /// 收集行数封顶 [`PREFIX_SCAN_ROW_CAP`]：超出时按已收集集合排序返回
    /// （side-car 建议，宁可少给也不阻塞按键线程）。
    pub fn query_prefix_weighted(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Vec<(String, String, u32)> {
        if prefix.is_empty() || limit == 0 {
            return Vec::new();
        }
        let key = prefix.to_lowercase();
        let mut out: Vec<(String, String, u32)> = Vec::new();
        'blocks: for (k, entries) in self.entries.range(key.clone()..) {
            if !k.starts_with(&key) {
                break;
            }
            for e in entries {
                if e.op != DeltaOp::Upsert {
                    continue;
                }
                out.push((k.clone(), e.text.clone(), e.user_weight));
                if out.len() >= PREFIX_SCAN_ROW_CAP {
                    break 'blocks;
                }
            }
        }
        out.sort_by(|a, b| b.2.cmp(&a.2).then(a.1.cmp(&b.1)).then(a.0.cmp(&b.0)));
        out.truncate(limit);
        out
    }

    /// 查询：返回 UPSERT 条目 + TOMBSTONE 集合 (§4.4 合并语义)    ///
    /// 拼音键大小写不敏感（与写侧归一化契约对称）。
    ///
    /// 返回 `(upsert_entries, tombstone_texts)`：
    /// - `upsert_entries`: 用户新增/加权词条列表
    /// - `tombstone_texts`: 被用户删除的 Static 词文本集合
    pub fn query_with_tombstones(&self, pinyin: &str) -> (Vec<DeltaEntry>, HashSet<String>) {
        let key = pinyin.to_lowercase();
        let upserts: Vec<DeltaEntry> = self
            .entries
            .get(&key)
            .map(|list| {
                list.iter()
                    .filter(|e| e.op == DeltaOp::Upsert)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let tombstone_texts: HashSet<String> = self
            .tombstones
            .iter()
            .filter(|(py, _)| py == &key)
            .map(|(_, txt)| txt.clone())
            .collect();

        (upserts, tombstone_texts)
    }

    /// 判断某个 (pinyin, text) 是否被 Tombstone。拼音键大小写不敏感。
    pub fn is_tombstoned(&self, pinyin: &str, text: &str) -> bool {
        self.tombstones
            .contains(&(pinyin.to_lowercase(), text.to_string()))
    }

    /// 按文本删除用户词条（跨所有拼音键搜索，仅删除 UPSERT）
    ///
    /// 每键列表内 (text, Upsert) 唯一（insert/stage 对同键同文本一律合并入
    /// existing），故 retain 每列表至多删 1，逐列表扣减 1 即精确。
    pub fn remove(&mut self, text: &str) -> bool {
        let mut removed = false;
        let mut empty_keys = Vec::new();
        for (pinyin, list) in self.entries.iter_mut() {
            let before = list.len();
            list.retain(|e| e.text != text || e.op != DeltaOp::Upsert);
            if list.len() < before {
                removed = true;
                self.total_entries = self.total_entries.saturating_sub(1);
            }
            if list.is_empty() {
                empty_keys.push(pinyin.clone());
            }
        }
        for key in empty_keys {
            if let Some(list) = self.entries.get(&key) {
                if list.is_empty() {
                    self.entries.remove(&key);
                }
            }
        }
        if removed {
            self.bump_mutation_epoch();
        }
        removed
    }

    /// 按拼音 + 文本精确删除
    pub fn remove_exact(&mut self, pinyin: &str, text: &str) -> bool {
        let key = pinyin.to_lowercase();
        if let Some(list) = self.entries.get_mut(&key) {
            let before = list.len();
            list.retain(|e| e.text != text || e.op != DeltaOp::Upsert);
            if list.len() < before {
                self.total_entries = self.total_entries.saturating_sub(1);
                if list.is_empty() {
                    self.entries.remove(&key);
                }
                self.bump_mutation_epoch();
                return true;
            }
        }
        false
    }

    pub fn len(&self) -> usize {
        self.total_entries
    }
    pub fn is_empty(&self) -> bool {
        self.total_entries == 0
    }
    pub fn tombstone_count(&self) -> usize {
        self.tombstones.len()
    }

    /// 用户差分层内容世代（EditCache CacheValidityIdentity 分量）
    pub fn mutation_epoch(&self) -> u64 {
        self.mutation_epoch
    }

    pub fn needs_compaction(&self, base_dict_entries: usize) -> bool {
        base_dict_entries > 0 && self.total_entries > base_dict_entries / 10
    }

    pub fn clear(&mut self) {
        self.bump_mutation_epoch();
        self.entries.clear();
        self.tombstones.clear();
        self.total_entries = 0;
    }

    /// UPSERT 词条清单（拼音, 文本, 权重，按 BTreeMap 键序）——供用户词典后台重载完成段
    /// 把交换窗口内新增、尚不在 Store 的词条补持久化（评审缺陷一.2）。不含 tombstone。
    pub fn upserts(&self) -> Vec<(String, String, u32)> {
        self.entries
            .iter()
            .flat_map(|(pinyin, list)| {
                list.iter()
                    .filter(|e| e.op == DeltaOp::Upsert)
                    .map(move |e| (pinyin.clone(), e.text.clone(), e.user_weight))
            })
            .collect()
    }

    /// 将另一层 Delta 的 UPSERT 词条与墓碑并入本层（UPSERT 优先于墓碑）。
    ///
    /// 用于用户词典**非阻塞后台交换**（P2，§2.3/§4.4）：后台打开新 Store 重建 DeltaLayer 后，
    /// 替换前先把**当前已发布的 delta**（交换窗口内用户新增词条）并入新层，避免整体替换清掉
    /// `set_user_dict_path` 调用之后、交换完成之前用户加入的词。仅后台路径调用，非热路径。
    ///
    /// 合并纪律（评审三.1）：双方同词时权重取 **max** 而非累加
    /// （快照与 live 携带同一权重，累加会虚增）。
    pub fn absorb(&mut self, other: &DeltaLayer) {
        self.bump_mutation_epoch();
        self.tombstones.extend(other.tombstones.iter().cloned());
        for (pinyin, list) in &other.entries {
            for e in list {
                if e.op != DeltaOp::Upsert {
                    continue;
                }
                // UPSERT 优先于墓碑（与 insert 同语义）
                self.tombstones.remove(&(pinyin.clone(), e.text.clone()));
                let dst = self.entries.entry(pinyin.clone()).or_default();
                if let Some(existing) = dst
                    .iter_mut()
                    .find(|x| x.text == e.text && x.op == DeltaOp::Upsert)
                {
                    existing.user_weight = existing.user_weight.max(e.user_weight);
                    existing.last_tick = existing.last_tick.max(e.last_tick);
                    existing.hit_count = existing.hit_count.max(e.hit_count);
                } else {
                    dst.push(e.clone());
                    self.total_entries += 1;
                }
            }
        }
        for list in self.entries.values_mut() {
            list.sort_by_key(|e| std::cmp::Reverse(e.user_weight));
        }
    }
}

impl Default for DeltaLayer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_delta_insert_and_query() {
        let mut delta = DeltaLayer::new();
        delta.insert("ceshi", "测试", 500u32);

        let results = delta.query_exact("ceshi", 0);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].text, "测试");
        assert_eq!(results[0].frequency, 500);
    }

    #[test]
    fn query_prefix_weighted_orders_by_user_weight() {
        let mut delta = DeltaLayer::new();
        delta.insert("zhongguo", "中国", 10);
        delta.insert("zhongguorenmin", "中国人民", 900);
        delta.insert("zhongguoyinhang", "中国银行", 400);
        // 只有 tombstone（无 UPSERT）不产生补全行（Tombstone 只屏蔽静态词）。
        delta.tombstone("zhongguoshi", "中国市");

        let rows = delta.query_prefix_weighted("zhongguo", 8);
        assert_eq!(
            rows,
            vec![
                ("zhongguorenmin".to_string(), "中国人民".to_string(), 900),
                ("zhongguoyinhang".to_string(), "中国银行".to_string(), 400),
                ("zhongguo".to_string(), "中国".to_string(), 10),
            ]
        );
        assert_eq!(delta.query_prefix_weighted("zhongguo", 2).len(), 2);
        assert!(delta.query_prefix_weighted("zhongguo", 0).is_empty());
        assert!(delta.query_prefix_weighted("", 8).is_empty());
    }

    #[test]
    fn test_delta_weight_accumulation() {
        let mut delta = DeltaLayer::new();
        delta.insert("test", "测试", 100u32);
        delta.insert("test", "测试", 200u32); // 累加

        let results = delta.query_exact("test", 0);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].frequency, 300);
    }

    #[test]
    fn test_tombstone_creation() {
        let mut delta = DeltaLayer::new();
        delta.tombstone("shanghai", "上海");
        assert!(delta.is_tombstoned("shanghai", "上海"));
        assert!(!delta.is_tombstoned("shanghai", "伤害"));
        assert_eq!(delta.tombstone_count(), 1);
    }

    #[test]
    fn test_tombstone_remove() {
        let mut delta = DeltaLayer::new();
        delta.tombstone("shanghai", "上海");
        assert!(delta.remove_tombstone("shanghai", "上海"));
        assert!(!delta.is_tombstoned("shanghai", "上海"));
    }

    #[test]
    fn test_query_with_tombstones() {
        let mut delta = DeltaLayer::new();
        delta.insert("shanghai", "上海", 5000u32);
        delta.tombstone("shanghai", "伤害");

        let (upserts, tombstones) = delta.query_with_tombstones("shanghai");
        assert_eq!(upserts.len(), 1);
        assert_eq!(upserts[0].text, "上海");
        assert!(tombstones.contains("伤害"));
    }

    #[test]
    fn test_tombstone_not_block_upsert() {
        // §4.4: UPSERT 优先于 TOMBSTONE
        let mut delta = DeltaLayer::new();
        delta.tombstone("shanghai", "上海");
        delta.insert("shanghai", "上海", 9999u32);

        let (upserts, tombstones) = delta.query_with_tombstones("shanghai");
        assert_eq!(upserts.len(), 1); // UPSERT should still be present
        assert!(!tombstones.contains("上海")); // TOMBSTONE should be cleared by UPSERT
    }

    #[test]
    fn upserts_exclude_tombstones() {
        // 重载完成段 sweep 依赖：只列 UPSERT 词条，tombstone 不是词条
        let mut d = DeltaLayer::new();
        d.insert("ni", "你", 10);
        d.insert("zhe", "这", 5);
        d.tombstone("hao", "好");
        assert_eq!(
            d.upserts(),
            vec![
                ("ni".to_string(), "你".to_string(), 10u32),
                ("zhe".to_string(), "这".to_string(), 5u32),
            ]
        );
    }

    /// 三.1 附带：absorb 是同词合并，权重取 max 而非累加
    /// （store 快照与 live delta 携带同一权重，累加会虚增）。
    #[test]
    fn absorb_merges_weight_by_max_not_sum() {
        let mut live = DeltaLayer::new();
        live.insert("ni", "你", 100);
        let mut base = DeltaLayer::new();
        base.insert("ni", "你", 100);
        base.absorb(&live);
        let hits = base.query_exact("ni", 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].frequency, 100,
            "同词吸收权重应为 max，而非 200 虚增"
        );
    }

    /// 一.1（评审缺陷）：写侧与查询侧的大小写归一化契约必须对称——
    /// 查询侧（query_exact/query_with_tombstones/remove_exact）已归一化，
    /// 写侧（insert/stage/tombstone/remove_tombstone/is_tombstoned）亦然。
    #[test]
    fn write_paths_normalize_pinyin_case() {
        let mut d = DeltaLayer::new();
        d.insert("NiHao", "你好", 100);
        assert_eq!(
            d.query_exact("nihao", 0).len(),
            1,
            "大写键写入应可被小写查询命中"
        );

        d.tombstone("SHANGHAI", "伤害");
        let (_, ts) = d.query_with_tombstones("shanghai");
        assert!(ts.contains("伤害"), "大写键墓碑应可被小写查询返回");
        assert!(d.is_tombstoned("shanghai", "伤害"));
        assert!(d.remove_tombstone("Shanghai", "伤害"));
        assert!(!d.is_tombstoned("SHANGHAI", "伤害"));

        let mut s = DeltaLayer::new();
        s.insert("CeShi", "测试", 5);
        assert_eq!(s.query_exact("ceshi", 0).len(), 1);
        assert!(s.remove_exact("CESHI", "测试"));
    }
}
