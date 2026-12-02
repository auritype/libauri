//! 明文 LRU：`(key, surface) → { commit_count, last_committed_at, shown_count, removed,
//! recent_usage }`，容量默认 10 000。
//! `shown_count` 是建议展示次数；`commit_count/shown_count` 过低时软删（不注入），
//! 用户再次提交时解除。
//!
//! P2（ADR-0012 §7.2/§5.4）：`last_committed_at` 只在真实用户提交时更新，
//! 展示/召回不得冒充提交；`recent_usage` 是时间衰减的近期提交聚合
//! `u_eff(t) = u_eff(t0)·exp(−(t−t0)/τ)`，惰性衰减，不单独存储按日桶。

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use auri_protocol::identity::{
    legacy_storage_key, parse_learning_scheme, scoped_storage_key, split_storage_key,
    LearningScheme,
};
use auri_protocol::InputScheme;
use serde::{Deserialize, Serialize};

/// 对齐 Mozc HistoryPredictor 量级。
pub const DEFAULT_CAPACITY: usize = 10_000;

pub const STORE_FILENAME: &str = "history.bin";
/// 设置页只读镜像（TSV）：引擎 flush 后原子写，Python UI 直接读取。
/// 设置页控制队列：`<dir>/inbox/*.tsv`，引擎配置重载时消费。
const INBOX_DIR_NAME: &str = "inbox";

/// 近期使用聚合的时间常数 τ_U：7 天。
///
/// τ_U 是**聚合定义的一部分**（和磁盘版本一样），写入与读取必须使用同一值；
/// 改 τ_U 会让已持久化的 `recent_usage` 与新定义不一致，需要磁盘版本迁移，
/// 不能只在查询侧换参数。ADR-0012 §15.2 仍把 τ_U 列为待评测参数；
/// 在统计基线出来前，这里固定为 7 天，不散布魔数。
pub const DEFAULT_RECENT_USAGE_TAU_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

const MAGIC: &[u8; 8] = b"AURIHIS1";
/// v5：新增 `forgotten` tombstone；v1/v2/v3/v4 打开时自动迁移。
const DISK_VERSION: u32 = 5;
/// Forget tombstone 上限；超过时丢最旧。当前没有跨进程合并，但快照重载仍必须先过滤。
const MAX_FORGOTTEN: usize = 4_096;

/// 单次建议上限（RFC R1）。
pub const SUGGEST_LIMIT: usize = 8;

/// 前缀建议最短查询长度。
pub const PREFIX_MIN_LEN: usize = 2;

/// 对齐 Mozc `AddHistoryEntry` 的 `kMaxStringLength`。
const MAX_STRING_BYTES: usize = 256;
/// 至少展示这么多次，才用 CTR 判“展示多、选中少”。
/// 1 次展示就判死会把用户只是没看见的条目误删。
const MIN_SHOWN_FOR_PRUNE: u32 = 3;
/// Mozc `kMinSelectedRatio = 0.05`。
const MIN_SELECTED_RATIO: f32 = 0.05;
/// 一次没选中的长句默认不注入；短词/专名不受影响。
const LONG_SURFACE_CHARS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub key: String,
    pub surface: String,
    /// 有效提交次数（原 `hits`；Mozc `suggestion_freq` 的对应物）。
    /// 只统计用户确认提交，展示不会增加。
    pub commit_count: u32,
    /// 最近一次真实提交时间（epoch ms）。展示/召回/内部访问不得更新。
    pub last_committed_at: u64,
    /// 真实曝光次数（原 `shown`；Mozc `shown_freq`）。
    pub shown_count: u32,
    /// 软删：CTR 过低后不再注入；再次被提交时清除。
    pub removed: bool,
    /// 时间衰减聚合 `u_eff(t0)`（ADR-0012 §5.4）；读取时按 `now` 惰性衰减。
    /// 软删时清零，防止已遗忘数据经近期特征复活。
    pub recent_usage: f32,
    /// `recent_usage` 的聚合时刻（epoch ms）。
    pub recent_usage_at: u64,
}

impl HistoryEntry {
    /// `u_eff(t) = u_eff(t0)·exp(−(t−t0)/τ_U)`；软删或无证据时为 0。
    ///
    /// 时钟回拨（`now < recent_usage_at`）按 0 间隔处理。
    pub fn decayed_recent_usage(&self, now_ms: u64) -> f32 {
        if self.removed || self.recent_usage <= 0.0 {
            return 0.0;
        }
        let elapsed_ms = now_ms.saturating_sub(self.recent_usage_at);
        let tau_ms = DEFAULT_RECENT_USAGE_TAU_MS.max(1) as f64;
        let decayed = self.recent_usage as f64 * (-(elapsed_ms as f64) / tau_ms).exp();
        if decayed.is_finite() && decayed > 0.0 {
            decayed as f32
        } else {
            0.0
        }
    }

    /// 记一次有效提交：聚合先衰减到当前时刻再加 1。
    fn note_commit(&mut self, now_ms: u64) {
        let decayed = self.decayed_recent_usage(now_ms);
        self.commit_count = self.commit_count.saturating_add(1);
        self.last_committed_at = now_ms;
        self.removed = false;
        self.recent_usage = decayed + 1.0;
        self.recent_usage_at = now_ms;
    }

    /// 软删同时清理派生近期证据；`last_committed_at` 作为历史事实保留。
    fn mark_removed(&mut self) {
        self.removed = true;
        self.commit_count = 0;
        self.shown_count = 0;
        self.recent_usage = 0.0;
        self.recent_usage_at = 0;
    }
}

/// 近期使用查询结果：`(key, surface)` 在给定时刻的衰减聚合值。
#[derive(Debug, Clone, PartialEq)]
pub struct RecentUsage {
    pub key: String,
    pub surface: String,
    pub last_committed_at: u64,
    pub commit_count: u32,
    /// 已衰减的 `u_eff(now)`。
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryEntryV1 {
    key: String,
    surface: String,
    hits: u32,
    last_access_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryDiskV1 {
    version: u32,
    #[serde(default)]
    entries: Vec<HistoryEntryV1>,
}

/// 磁盘 v3 及更早的条目形态：`hits/last_access_ms/shown/removed`。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryEntryV3 {
    key: String,
    surface: String,
    hits: u32,
    last_access_ms: u64,
    #[serde(default)]
    shown: u32,
    #[serde(default)]
    removed: bool,
}

/// 磁盘 v3（也是 v2 的条目形态；v2/v3 只差 `version` 与 key 命名空间）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryDiskV3 {
    version: u32,
    #[serde(default)]
    entries: Vec<HistoryEntryV3>,
}

/// Forget tombstone：`(scheme, key, surface)` 之后即使旧快照含该条也不得复活。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ForgottenEntry {
    key: String,
    surface: String,
}

/// v4 条目形态（无 forgotten）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HistoryDiskV4 {
    version: u32,
    #[serde(default)]
    entries: Vec<HistoryEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HistoryDisk {
    version: u32,
    #[serde(default)]
    entries: Vec<HistoryEntry>,
    #[serde(default)]
    forgotten: Vec<ForgottenEntry>,
}

#[derive(Debug, Default, Clone)]
pub struct InputHistoryStore {
    index: HashMap<(String, String), usize>,
    entries: Vec<HistoryEntry>,
    forgotten: Vec<ForgottenEntry>,
    forgotten_index: HashSet<(String, String)>,
    capacity: usize,
    path: Option<PathBuf>,
}

impl InputHistoryStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            index: HashMap::new(),
            entries: Vec::new(),
            forgotten: Vec::new(),
            forgotten_index: HashSet::new(),
            capacity: capacity.max(1),
            path: None,
        }
    }

    /// 目录 `0700`、文件 `0600`；打开时纠正旧宽权限。
    pub fn open(dir: impl AsRef<Path>, capacity: usize) -> io::Result<Self> {
        let dir = dir.as_ref();
        crate::privacy_fs::create_private_dir(dir)?;
        let path = dir.join(STORE_FILENAME);
        let mut store = Self::new(capacity);
        store.path = Some(path.clone());
        if path.is_file() {
            crate::privacy_fs::tighten_file(&path);
            let raw = fs::read(&path)?;
            if !raw.is_empty() {
                let disk = decode_disk(&raw)?;
                store.load_entries(disk.entries, disk.forgotten);
            }
        } else {
            let _ = store.flush();
        }
        // Retired derived mirror; no persistent TSV is written anymore.
        let _ = fs::remove_file(dir.join("history.tsv"));
        crate::privacy_fs::tighten_dir_contents(dir);
        Ok(store)
    }

    fn load_entries(&mut self, entries: Vec<HistoryEntry>, forgotten: Vec<ForgottenEntry>) {
        self.entries.clear();
        self.index.clear();
        self.forgotten.clear();
        self.forgotten_index.clear();
        for mut f in forgotten {
            if f.key.is_empty() || f.surface.is_empty() {
                continue;
            }
            if split_storage_key(&f.key).is_none() {
                f.key = legacy_storage_key(&f.key);
            }
            let key = (f.key.clone(), f.surface.clone());
            if self.forgotten_index.insert(key) {
                self.forgotten.push(f);
            }
        }
        for mut e in entries {
            if e.key.is_empty() || e.surface.is_empty() {
                continue;
            }
            if split_storage_key(&e.key).is_none() {
                e.key = legacy_storage_key(&e.key);
            }
            if self
                .forgotten_index
                .contains(&(e.key.clone(), e.surface.clone()))
            {
                continue;
            }
            // 损坏/手工编辑的盘面可能带 NaN/负值；派生状态必须可安全参与排序。
            if !e.recent_usage.is_finite() || e.recent_usage < 0.0 {
                e.recent_usage = 0.0;
                e.recent_usage_at = 0;
            }
            if e.removed {
                e.recent_usage = 0.0;
                e.recent_usage_at = 0;
            }
            let k = (e.key.clone(), e.surface.clone());
            if self.index.contains_key(&k) {
                continue;
            }
            let i = self.entries.len();
            self.index.insert(k, i);
            self.entries.push(e);
            if self.entries.len() >= self.capacity {
                break;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 测试观察用：按 `(scheme, key, surface)` 读取原始条目（含软删）。
    #[cfg(test)]
    fn entry(
        &self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> Option<&HistoryEntry> {
        let map_key = (scoped_storage_key(scheme, key), surface.to_string());
        self.index.get(&map_key).map(|&i| &self.entries[i])
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Read-only snapshot for the settings daemon. Callers must not treat this
    /// as a second store; it exists only to avoid a persistent TSV mirror.
    pub fn snapshot_entries(&self) -> Vec<HistoryEntry> {
        self.entries.clone()
    }

    pub fn record(&mut self, key: &str, surface: &str, now_ms: u64) {
        self.record_scoped(InputScheme::FullPinyin, key, surface, now_ms);
    }

    pub fn record_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
        now_ms: u64,
    ) {
        let key = scoped_storage_key(scheme, key);
        if key.is_empty()
            || surface.is_empty()
            || key.len() > MAX_STRING_BYTES
            || surface.len() > MAX_STRING_BYTES
        {
            return;
        }
        // 须含非 ASCII 字母/汉字。纯 ASCII（密码类）与纯全角标点（组合+逗号二次 Commit）都不记。
        if !surface
            .chars()
            .any(|c| !c.is_ascii() && (c.is_alphabetic() || ('\u{4E00}'..='\u{9FFF}').contains(&c)))
        {
            return;
        }
        let map_key = (key.clone(), surface.to_string());
        self.clear_forgotten(&map_key);
        if let Some(&i) = self.index.get(&map_key) {
            self.entries[i].note_commit(now_ms);
        } else {
            self.evict_if_needed();
            let i = self.entries.len();
            self.entries.push(HistoryEntry {
                key: key.clone(),
                surface: surface.to_string(),
                commit_count: 1,
                last_committed_at: now_ms,
                shown_count: 0,
                removed: false,
                recent_usage: 1.0,
                recent_usage_at: now_ms,
            });
            self.index.insert(map_key, i);
        }
        self.prune_unselected(&key, surface);
    }

    /// 该历史条目被作为 History 建议展示了一次（Mozc `shown_freq++`）。
    /// 不立即落盘；由后续 `record` 或显式 flush 一起持久化。
    /// **不更新** `last_committed_at`/`recent_usage`：曝光不是提交。
    pub fn note_shown(&mut self, key: &str, surface: &str) {
        self.note_shown_scoped(InputScheme::FullPinyin, key, surface);
    }

    pub fn note_shown_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) {
        let key = scoped_storage_key(scheme, key);
        if key.is_empty() || surface.is_empty() {
            return;
        }
        if let Some(&i) = self.index.get(&(key.clone(), surface.to_string())) {
            let e = &mut self.entries[i];
            if e.removed {
                return;
            }
            e.shown_count = e.shown_count.saturating_add(1);
        }
    }

    /// 同键条目展示多、选中少 → 软删。只处理未选中的条目；当前刚选中的
    /// 条目不参与，避免“用户刚点了一次却被清掉”。
    fn prune_unselected(&mut self, key: &str, selected_surface: &str) {
        for e in &mut self.entries {
            if e.key != key || e.surface == selected_surface || e.removed {
                continue;
            }
            if e.shown_count >= MIN_SHOWN_FOR_PRUNE {
                let ratio = e.commit_count as f32 / e.shown_count as f32;
                if ratio < MIN_SELECTED_RATIO {
                    e.mark_removed();
                }
            }
        }
    }

    /// Dismiss：用户明确不喜欢当前候选。保留条目本身（后续再次提交可解除），
    /// 但立即停止注入并清除派生近期证据。返回是否发生状态变化。
    pub fn dismiss_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> bool {
        let storage = scoped_storage_key(scheme, key);
        let Some(&i) = self.index.get(&(storage, surface.to_string())) else {
            return false;
        };
        let entry = &mut self.entries[i];
        if entry.removed {
            return false;
        }
        entry.mark_removed();
        true
    }

    /// Forget：移除条目并写入 tombstone，后续快照/合并不得复活该条。
    pub fn forget_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> bool {
        let storage = scoped_storage_key(scheme, key);
        let map_key = (storage, surface.to_string());
        let Some(&i) = self.index.get(&map_key) else {
            return false;
        };
        self.remove_at(i);
        self.add_forgotten(map_key.0, map_key.1);
        true
    }

    /// 移除 `commit_count == 0` 的软删条目；容量/维护路径可调用。
    pub fn clear_unused(&mut self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.commit_count > 0 || !e.removed);
        self.rebuild_index();
        before - self.entries.len()
    }

    fn rebuild_index(&mut self) {
        self.index.clear();
        for (i, e) in self.entries.iter().enumerate() {
            self.index.insert((e.key.clone(), e.surface.clone()), i);
        }
    }

    fn clear_forgotten(&mut self, key: &(String, String)) {
        if self.forgotten_index.remove(key) {
            self.forgotten
                .retain(|f| &(f.key.clone(), f.surface.clone()) != key);
        }
    }

    fn add_forgotten(&mut self, key: String, surface: String) {
        let map_key = (key.clone(), surface.clone());
        if !self.forgotten_index.insert(map_key) {
            return;
        }
        self.forgotten.push(ForgottenEntry { key, surface });
        while self.forgotten.len() > MAX_FORGOTTEN {
            let oldest = self.forgotten.remove(0);
            self.forgotten_index.remove(&(oldest.key, oldest.surface));
        }
    }

    fn evict_if_needed(&mut self) {
        if self.entries.len() >= self.capacity {
            // 软删条目不再注入，先释放它们，避免占着 10k 容量。
            self.clear_unused();
        }
        while self.entries.len() >= self.capacity {
            let victim = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| (e.last_committed_at, e.commit_count))
                .map(|(i, _)| i);
            let Some(i) = victim else {
                break;
            };
            self.remove_at(i);
        }
    }

    fn remove_at(&mut self, i: usize) {
        let removed = self.entries.swap_remove(i);
        self.index
            .remove(&(removed.key.clone(), removed.surface.clone()));
        if i < self.entries.len() {
            let moved = &self.entries[i];
            self.index
                .insert((moved.key.clone(), moved.surface.clone()), i);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
        self.forgotten.clear();
        self.forgotten_index.clear();
    }

    /// 仅精确同键（Base 插队用）。
    pub fn suggest_exact(&self, query: &str, limit: usize) -> Vec<HistoryEntry> {
        self.suggest_exact_scoped(InputScheme::FullPinyin, query, limit)
    }

    pub fn suggest_exact_scoped(
        &self,
        scheme: impl Into<LearningScheme>,
        query: &str,
        limit: usize,
    ) -> Vec<HistoryEntry> {
        let query = scoped_storage_key(scheme, query);
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut exact: Vec<HistoryEntry> = self
            .entries
            .iter()
            .filter(|e| {
                e.key == query
                    && !e.removed
                    && !(e.commit_count <= 1 && e.surface.chars().count() > LONG_SURFACE_CHARS)
            })
            .cloned()
            .collect();
        exact.sort_by(|a, b| {
            b.last_committed_at
                .cmp(&a.last_committed_at)
                .then(b.commit_count.cmp(&a.commit_count))
                .then(a.surface.chars().count().cmp(&b.surface.chars().count()))
                .then(a.surface.cmp(&b.surface))
        });
        exact.truncate(limit);
        exact
    }

    /// 精确键优先，其次前缀（二期 / 建议通道；Base inject 勿直接用）。
    pub fn suggest(&self, query: &str, limit: usize) -> Vec<HistoryEntry> {
        self.suggest_scoped(InputScheme::FullPinyin, query, limit)
    }

    pub fn suggest_scoped(
        &self,
        scheme: impl Into<LearningScheme>,
        query: &str,
        limit: usize,
    ) -> Vec<HistoryEntry> {
        let scheme = scheme.into();
        let raw_query = query;
        let query = scoped_storage_key(scheme, raw_query);
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut exact = self.suggest_exact_scoped(scheme, raw_query, limit);
        if exact.len() >= limit {
            return exact;
        }
        let mut prefix: Vec<HistoryEntry> = self
            .entries
            .iter()
            .filter(|e| {
                query.len() >= PREFIX_MIN_LEN
                    && e.key != query
                    && e.key.starts_with(&query)
                    && !e.removed
                    && !(e.commit_count <= 1 && e.surface.chars().count() > LONG_SURFACE_CHARS)
            })
            .cloned()
            .collect();
        prefix.sort_by(|a, b| {
            b.last_committed_at
                .cmp(&a.last_committed_at)
                .then(b.commit_count.cmp(&a.commit_count))
                .then(a.surface.chars().count().cmp(&b.surface.chars().count()))
                .then(a.surface.cmp(&b.surface))
        });
        exact.extend(prefix);
        exact.truncate(limit);
        exact
    }

    /// 近期使用聚合查询（ADR-0012 §5.4）：按 scheme 隔离，返回按 `u_eff(now)`
    /// 降序的 `(key, surface)` 样本；软删条目分数为 0 并被过滤。
    ///
    /// τ_U 固定为 [`DEFAULT_RECENT_USAGE_TAU_MS`]（聚合定义的一部分，见常量说明）。
    /// `key` 返回 canonical input key（不含 scheme 前缀，scheme 由入参决定）。
    /// `limit` 仅限制返回条数，不改变聚合值。
    pub fn recent_usage_scoped(
        &self,
        scheme: impl Into<LearningScheme>,
        now_ms: u64,
        limit: usize,
    ) -> Vec<RecentUsage> {
        let scheme = scheme.into();
        if limit == 0 {
            return Vec::new();
        }
        let mut rows: Vec<RecentUsage> = self
            .entries
            .iter()
            .filter_map(|e| {
                let (entry_scheme, canonical_key) = split_storage_key(&e.key)?;
                if entry_scheme != scheme {
                    return None;
                }
                let score = e.decayed_recent_usage(now_ms);
                (score > 0.0).then(|| RecentUsage {
                    key: canonical_key.to_string(),
                    surface: e.surface.clone(),
                    last_committed_at: e.last_committed_at,
                    commit_count: e.commit_count,
                    score,
                })
            })
            .collect();
        rows.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(Ordering::Equal)
                .then(b.last_committed_at.cmp(&a.last_committed_at))
                .then(a.key.cmp(&b.key))
                .then(a.surface.cmp(&b.surface))
        });
        rows.truncate(limit);
        rows
    }

    /// 只查询给定 surface 的近期使用（排序前的 base 候选专用）。
    ///
    /// 与 `recent_usage_scoped` 的区别：不克隆/排序全表，只扫描一遍并返回命中项，
    /// 避免每次按键对 10k 历史做全量克隆+排序。
    pub fn recent_usage_for_surfaces(
        &self,
        scheme: impl Into<LearningScheme>,
        now_ms: u64,
        surfaces: &[&str],
    ) -> Vec<RecentUsage> {
        let scheme = scheme.into();
        if surfaces.is_empty() {
            return Vec::new();
        }
        let wanted: HashSet<&str> = surfaces.iter().copied().collect();
        let mut rows: Vec<RecentUsage> = self
            .entries
            .iter()
            .filter_map(|e| {
                let (entry_scheme, canonical_key) = split_storage_key(&e.key)?;
                if entry_scheme != scheme || !wanted.contains(e.surface.as_str()) {
                    return None;
                }
                let score = e.decayed_recent_usage(now_ms);
                (score > 0.0).then(|| RecentUsage {
                    key: canonical_key.to_string(),
                    surface: e.surface.clone(),
                    last_committed_at: e.last_committed_at,
                    commit_count: e.commit_count,
                    score,
                })
            })
            .collect();
        rows.sort_by(|a, b| a.key.cmp(&b.key).then(a.surface.cmp(&b.surface)));
        rows
    }

    /// 临时文件与最终文件均 `0600`；父目录 `0700`。
    pub fn flush(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            crate::privacy_fs::create_private_dir(parent)?;
        }
        // 多进程：串行化同一快照写入，避免撕裂；不做跨进程合并。
        let _lock = auri_persist::WriteLock::acquire(path)?;
        let disk = HistoryDisk {
            version: DISK_VERSION,
            entries: self.entries.clone(),
            forgotten: self.forgotten.clone(),
        };
        let body =
            bincode::serialize(&disk).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut raw = Vec::with_capacity(MAGIC.len() + body.len());
        raw.extend_from_slice(MAGIC);
        raw.extend_from_slice(&body);
        let tmp = path.with_extension("bin.tmp");
        crate::privacy_fs::write_private(&tmp, &raw)?;
        fs::rename(&tmp, path)?;
        crate::privacy_fs::tighten_file(path);
        Ok(())
    }

    /// 消费设置页控制队列；返回成功应用的请求数。旧文件按文件名排序处理。
    pub fn drain_inbox(&mut self) -> io::Result<usize> {
        let Some(path) = &self.path else {
            return Ok(0);
        };
        let inbox = path.parent().unwrap_or(Path::new(".")).join(INBOX_DIR_NAME);
        let Ok(entries) = fs::read_dir(&inbox) else {
            return Ok(0);
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("tsv"))
            .collect();
        files.sort();
        let mut applied = 0usize;
        for file in files {
            let Ok(raw) = fs::read_to_string(&file) else {
                continue;
            };
            for line in raw.lines() {
                if line.starts_with('#') || line.trim().is_empty() {
                    continue;
                }
                let mut parts = line.split('\t');
                let Some(action) = parts.next() else {
                    continue;
                };
                if action == "clear" {
                    self.clear();
                    applied += 1;
                    continue;
                }
                let (Some(tag), Some(key), Some(surface)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                let Some(scheme) = scheme_from_tag(tag) else {
                    continue;
                };
                let key = unescape_tsv(key);
                let surface = unescape_tsv(surface);
                let ok = match action {
                    "dismiss" => self.dismiss_scoped(scheme, &key, &surface),
                    "forget" => self.forget_scoped(scheme, &key, &surface),
                    _ => false,
                };
                if ok {
                    applied += 1;
                }
            }
            let _ = fs::remove_file(file);
        }
        Ok(applied)
    }

    pub fn clear_and_persist(&mut self) -> io::Result<()> {
        self.clear();
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                let _ = crate::privacy_fs::create_private_dir(parent);
            }
            let _lock = auri_persist::WriteLock::acquire(path)?;
            if path.is_file() {
                fs::remove_file(path)?;
            }
            let tmp = path.with_extension("bin.tmp");
            if tmp.is_file() {
                let _ = fs::remove_file(&tmp);
            }
            let mirror = path.with_extension("tsv");
            if mirror.is_file() {
                let _ = fs::remove_file(&mirror);
            }
            let inbox = path.parent().unwrap_or(Path::new(".")).join(INBOX_DIR_NAME);
            if let Ok(entries) = fs::read_dir(&inbox) {
                for entry in entries.flatten() {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }
}

fn scheme_from_tag(tag: &str) -> Option<LearningScheme> {
    parse_learning_scheme(tag)
}

fn unescape_tsv(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

pub fn normalize_key(key: &str) -> String {
    auri_protocol::identity::canonicalize_input_text(key)
}

fn decode_disk(raw: &[u8]) -> io::Result<HistoryDisk> {
    if raw.len() < MAGIC.len() || &raw[..MAGIC.len()] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input history: bad magic (expected AURIHIS1)",
        ));
    }
    let body = &raw[MAGIC.len()..];
    // bincode v1 fixint：结构体首字段 `version: u32` = 前 4 字节 LE。
    // 先按版本分派，避免用新结构误读旧盘（bincode 不校验结构体边界）。
    match peek_version(body) {
        Some(DISK_VERSION) => {
            let disk: HistoryDisk = decode_body(body)?;
            if disk.version != DISK_VERSION {
                return Err(unsupported_version(disk.version));
            }
            Ok(disk)
        }
        // v4：无 forgotten tombstone。
        Some(4) => {
            let old: HistoryDiskV4 = decode_body(body)?;
            if old.version != 4 {
                return Err(unsupported_version(old.version));
            }
            Ok(HistoryDisk {
                version: DISK_VERSION,
                entries: old.entries,
                forgotten: Vec::new(),
            })
        }
        // v3：scheme-namespaced key + shown/removed。
        Some(3) => Ok(migrate_v3(decode_body::<HistoryDiskV3>(body)?)),
        // v2：条目形态同 v3，key 还是未分 scheme 的 canonical text。
        Some(2) => Ok(migrate_v3(decode_body::<HistoryDiskV3>(body)?)),
        // v1：无 shown/removed，key 未分 scheme。
        Some(1) => Ok(migrate_v1(decode_body::<HistoryDiskV1>(body)?)),
        Some(other) => Err(unsupported_version(other)),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input history: truncated version header",
        )),
    }
}

fn peek_version(body: &[u8]) -> Option<u32> {
    let head = body.get(..4)?;
    Some(u32::from_le_bytes([head[0], head[1], head[2], head[3]]))
}

fn decode_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    bincode::deserialize(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn unsupported_version(version: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("input history: unsupported disk version {version}"),
    )
}

/// v1/v2/v3 → v4。旧 `last_access_ms` 只由提交路径写入（展示走 `shown`），
/// 因此可安全迁移为 `last_committed_at`。旧盘没有逐次提交时间：`recent_usage`
/// 只播种“可精确归因的最后一次提交”（1.0）；宁可不加，也不用 `hits` 伪造近期性。
fn migrate_v3_entry(mut e: HistoryEntryV3) -> HistoryEntry {
    if split_storage_key(&e.key).is_none() {
        e.key = legacy_storage_key(&e.key);
    }
    let has_commit = !e.removed && e.hits > 0;
    HistoryEntry {
        key: e.key,
        surface: e.surface,
        commit_count: e.hits,
        last_committed_at: e.last_access_ms,
        shown_count: e.shown,
        removed: e.removed,
        recent_usage: if has_commit { 1.0 } else { 0.0 },
        recent_usage_at: if has_commit { e.last_access_ms } else { 0 },
    }
}

fn migrate_v3(old: HistoryDiskV3) -> HistoryDisk {
    HistoryDisk {
        version: DISK_VERSION,
        entries: old.entries.into_iter().map(migrate_v3_entry).collect(),
        forgotten: Vec::new(),
    }
}

fn migrate_v1(old: HistoryDiskV1) -> HistoryDisk {
    HistoryDisk {
        version: DISK_VERSION,
        entries: old
            .entries
            .into_iter()
            .map(|e| {
                let has_commit = e.hits > 0;
                HistoryEntry {
                    key: legacy_storage_key(&e.key),
                    surface: e.surface,
                    commit_count: e.hits,
                    last_committed_at: e.last_access_ms,
                    shown_count: 0,
                    removed: false,
                    recent_usage: if has_commit { 1.0 } else { 0.0 },
                    recent_usage_at: if has_commit { e.last_access_ms } else { 0 },
                }
            })
            .collect(),
        forgotten: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auri_protocol::TableId;
    use tempfile::tempdir;
    #[test]
    fn scheme_tags_use_code_spaces() {
        assert_eq!(
            scheme_from_tag("wubi86"),
            Some(LearningScheme::plain(InputScheme::Table(TableId::Wubi86)))
        );
        assert_eq!(
            scheme_from_tag("wubi98"),
            Some(LearningScheme::plain(InputScheme::Table(TableId::Wubi98)))
        );
        assert_eq!(scheme_from_tag("wubi"), None);
        assert_eq!(
            scheme_from_tag("sp.xiaohe"),
            Some(LearningScheme::live(
                InputScheme::Shuangpin,
                auri_protocol::ShuangpinScheme::Xiaohe
            ))
        );
        assert_ne!(scheme_from_tag("sp"), scheme_from_tag("sp.mspy"));
    }


    const TAU: u64 = DEFAULT_RECENT_USAGE_TAU_MS;
    const E: f32 = std::f32::consts::E;

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1e-5,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn record_suggest_reopen() {
        let dir = tempdir().unwrap();
        let mut store = InputHistoryStore::open(dir.path(), 100).unwrap();
        store.record("nihao", "泥壕", 100);
        store.record("nihaoma", "你好吗", 200);
        let s = store.suggest("nihao", 8);
        assert_eq!(s[0].surface, "泥壕");
        assert!(s.iter().any(|e| e.surface == "你好吗"));
        store.flush().unwrap();
        let store2 = InputHistoryStore::open(dir.path(), 100).unwrap();
        assert_eq!(store2.suggest("nihao", 1)[0].surface, "泥壕");
    }

    #[test]
    fn scheme_namespaced_rows_do_not_cross() {
        let mut store = InputHistoryStore::new(10);
        store.record_scoped(InputScheme::FullPinyin, "nihao", "你好", 1);
        store.record_scoped(InputScheme::Abbreviation, "nihao", "你号", 2);
        assert_eq!(
            store.suggest_exact_scoped(InputScheme::FullPinyin, "nihao", 8)[0].surface,
            "你好"
        );
        assert_eq!(
            store.suggest_exact_scoped(InputScheme::Abbreviation, "nihao", 8)[0].surface,
            "你号"
        );
        assert_eq!(store.suggest_exact("nihao", 8)[0].surface, "你好");
    }

    #[test]
    fn migrates_v2_key_to_scheme_namespace() {
        let dir = tempdir().unwrap();
        let old = HistoryDiskV3 {
            version: 2,
            entries: vec![HistoryEntryV3 {
                key: "nihao".into(),
                surface: "泥壕".into(),
                hits: 2,
                last_access_ms: 42,
                shown: 3,
                removed: false,
            }],
        };
        write_raw_disk(&dir, &old);
        let store = InputHistoryStore::open(dir.path(), 100).unwrap();
        let entry = &store.suggest_exact("nihao", 1)[0];
        assert_eq!(entry.surface, "泥壕");
        // v3 的 last_access 只由提交写入，直接迁移为 last_committed_at。
        assert_eq!(entry.commit_count, 2);
        assert_eq!(entry.last_committed_at, 42);
        assert_eq!(entry.shown_count, 3);
        store.flush().unwrap();
        let raw = fs::read(dir.path().join(STORE_FILENAME)).unwrap();
        assert_eq!(decode_disk(&raw).unwrap().version, DISK_VERSION);
        assert_eq!(peek_version(&raw[MAGIC.len()..]), Some(DISK_VERSION));
    }

    #[test]
    fn migrates_v3_recent_usage_scope() {
        let dir = tempdir().unwrap();
        let old = HistoryDiskV3 {
            version: 3,
            entries: vec![
                HistoryEntryV3 {
                    key: scoped_storage_key(InputScheme::FullPinyin, "nihao"),
                    surface: "泥壕".into(),
                    hits: 5,
                    last_access_ms: 90,
                    shown: 1,
                    removed: false,
                },
                HistoryEntryV3 {
                    key: scoped_storage_key(InputScheme::FullPinyin, "ba"),
                    surface: "吧".into(),
                    hits: 0,
                    last_access_ms: 7,
                    shown: 0,
                    removed: true,
                },
            ],
        };
        write_raw_disk(&dir, &old);
        let store = InputHistoryStore::open(dir.path(), 100).unwrap();
        let live = store
            .entry(InputScheme::FullPinyin, "nihao", "泥壕")
            .expect("live entry");
        assert_eq!(live.commit_count, 5);
        assert_eq!(live.last_committed_at, 90);
        assert_eq!(live.shown_count, 1);
        // 旧盘没有逐次提交时间：只播种最后一次可归因提交。
        assert_eq!(live.recent_usage, 1.0);
        assert_eq!(live.recent_usage_at, 90);
        let deleted = store
            .entry(InputScheme::FullPinyin, "ba", "吧")
            .expect("soft-deleted entry");
        assert!(deleted.removed);
        assert_eq!(deleted.recent_usage, 0.0, "软删条目不得保留近期证据");
    }

    #[test]
    fn record_aggregates_recent_usage_with_decay() {
        let mut store = InputHistoryStore::new(10);
        store.record("nihao", "你好", 1_000);
        let first = store
            .entry(InputScheme::FullPinyin, "nihao", "你好")
            .unwrap();
        assert_eq!(first.commit_count, 1);
        assert_eq!(first.last_committed_at, 1_000);
        assert_eq!(first.recent_usage, 1.0);
        assert_close(first.decayed_recent_usage(1_000), 1.0);
        assert_close(first.decayed_recent_usage(1_000 + TAU), 1.0 / E);

        store.record("nihao", "你好", 1_000 + TAU);
        let second = store
            .entry(InputScheme::FullPinyin, "nihao", "你好")
            .unwrap();
        assert_eq!(second.commit_count, 2);
        assert_eq!(second.last_committed_at, 1_000 + TAU);
        // u_eff = 1·e^-1 + 1
        assert_close(second.recent_usage, 1.0 + 1.0 / E);
        assert_close(second.decayed_recent_usage(1_000 + TAU), 1.0 + 1.0 / E);
        assert_close(
            second.decayed_recent_usage(1_000 + 2 * TAU),
            (1.0 + 1.0 / E) / E,
        );
    }

    #[test]
    fn note_shown_is_not_a_commit() {
        let mut store = InputHistoryStore::new(10);
        store.record("nihao", "你好", 1_000);
        store.note_shown("nihao", "你好");
        store.note_shown("nihao", "你好");
        let e = store
            .entry(InputScheme::FullPinyin, "nihao", "你好")
            .unwrap();
        assert_eq!(e.shown_count, 2);
        assert_eq!(e.commit_count, 1, "曝光不得增加提交计数");
        assert_eq!(e.last_committed_at, 1_000, "曝光不得冒充提交时间");
        assert_eq!(e.recent_usage, 1.0, "曝光不得推进近期使用聚合");
        assert_eq!(e.recent_usage_at, 1_000);
    }

    #[test]
    fn recent_usage_is_scheme_scoped_and_sorted() {
        let mut store = InputHistoryStore::new(10);
        store.record_scoped(InputScheme::FullPinyin, "nihao", "你好", 1_000);
        store.record_scoped(InputScheme::FullPinyin, "nihao", "泥壕", 1_000 + TAU);
        store.record_scoped(InputScheme::Abbreviation, "nihao", "你号", 1_000 + TAU);

        let full = store.recent_usage_scoped(InputScheme::FullPinyin, 1_000 + TAU, 8);
        assert_eq!(full.len(), 2, "abbr 条目不进入 full 的近期使用");
        assert_eq!(full[0].surface, "泥壕", "最近提交者分数更高");
        assert_eq!(
            full[0].key, "nihao",
            "key 返回不含 scheme 前缀的 canonical key"
        );
        assert_close(full[0].score, 1.0);
        assert_close(full[1].score, 1.0 / E);

        let top = store.recent_usage_scoped(InputScheme::FullPinyin, 1_000 + TAU, 1);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].surface, "泥壕");
        assert!(store
            .recent_usage_scoped(InputScheme::FullPinyin, 1_000 + TAU, 0)
            .is_empty());
    }

    #[test]
    fn ctr_prune_clears_recent_usage_and_recommit_restores_it() {
        let mut store = InputHistoryStore::new(10);
        store.record("nihao", "泥壕", 1_000);
        for _ in 0..100 {
            store.note_shown("nihao", "泥壕");
        }
        // 用户改选另一个表面：泥壕展示多、选中 0 → 软删。
        store.record("nihao", "你好", 2_000);
        let pruned = store
            .entry(InputScheme::FullPinyin, "nihao", "泥壕")
            .expect("soft-deleted entry kept");
        assert!(pruned.removed);
        assert_eq!(pruned.commit_count, 0);
        assert_eq!(pruned.recent_usage, 0.0, "软删必须清理派生近期证据");
        assert!(
            store
                .recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8)
                .iter()
                .all(|e| e.surface != "泥壕"),
            "软删条目不得进入近期使用"
        );
        assert!(
            !store
                .suggest_exact("nihao", 8)
                .iter()
                .any(|e| e.surface == "泥壕"),
            "低 CTR 条目不得继续注入"
        );
        // 用户从静态候选再次选中它：解除软删并恢复，近期证据从 0 重新开始。
        store.record("nihao", "泥壕", 3_000);
        let restored = store
            .entry(InputScheme::FullPinyin, "nihao", "泥壕")
            .unwrap();
        assert!(!restored.removed);
        assert_eq!(restored.commit_count, 1);
        assert_eq!(restored.last_committed_at, 3_000);
        assert_close(restored.recent_usage, 1.0);
        assert!(store
            .suggest_exact("nihao", 8)
            .iter()
            .any(|e| e.surface == "泥壕"));
    }

    #[test]
    fn one_hit_long_sentence_is_not_suggested_until_selected_twice() {
        let mut store = InputHistoryStore::new(10);
        let long = "这是一个超过二十个字符的一次性长句测试文本啊";
        assert!(long.chars().count() > LONG_SURFACE_CHARS);
        store.record("changju", long, 100);
        assert!(store.suggest_exact("changju", 8).is_empty());
        store.record("changju", long, 200);
        assert_eq!(store.suggest_exact("changju", 8)[0].surface, long);
    }

    #[test]
    fn migrates_v1_disk_and_persists_shown_removed() {
        let dir = tempdir().unwrap();
        let old = HistoryDiskV1 {
            version: 1,
            entries: vec![HistoryEntryV1 {
                key: "nihao".into(),
                surface: "泥壕".into(),
                hits: 2,
                last_access_ms: 42,
            }],
        };
        write_raw_disk(&dir, &old);

        let mut store = InputHistoryStore::open(dir.path(), 100).unwrap();
        let entry = &store.suggest_exact("nihao", 1)[0];
        assert_eq!(entry.commit_count, 2);
        assert_eq!(entry.shown_count, 0);
        assert!(!entry.removed);
        assert_eq!(entry.last_committed_at, 42);
        assert_eq!(entry.recent_usage, 1.0);
        store.note_shown("nihao", "泥壕");
        store.flush().unwrap();

        let reopened = InputHistoryStore::open(dir.path(), 100).unwrap();
        let entry = &reopened.suggest_exact("nihao", 1)[0];
        assert_eq!(entry.shown_count, 1);
    }

    #[test]
    fn recent_usage_persists_across_reopen() {
        let dir = tempdir().unwrap();
        let mut store = InputHistoryStore::open(dir.path(), 100).unwrap();
        store.record("nihao", "你好", 1_000);
        store.record("nihao", "你好", 1_000 + TAU);
        store.flush().unwrap();
        drop(store);

        let reopened = InputHistoryStore::open(dir.path(), 100).unwrap();
        let e = reopened
            .entry(InputScheme::FullPinyin, "nihao", "你好")
            .expect("entry persisted");
        assert_eq!(e.commit_count, 2);
        assert_eq!(e.last_committed_at, 1_000 + TAU);
        assert_eq!(e.recent_usage_at, 1_000 + TAU);
        assert_close(e.recent_usage, 1.0 + 1.0 / E);
        assert_close(e.decayed_recent_usage(1_000 + 2 * TAU), (1.0 + 1.0 / E) / E);
    }

    #[test]
    fn clear_unused_removes_soft_deleted_entries() {
        let mut store = InputHistoryStore::new(10);
        store.record("nihao", "泥壕", 100);
        for _ in 0..100 {
            store.note_shown("nihao", "泥壕");
        }
        store.record("nihao", "你好", 200);
        assert_eq!(store.len(), 2);
        assert_eq!(store.clear_unused(), 1);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn skips_ascii_only_surface() {
        let mut store = InputHistoryStore::new(10);
        store.record("password", "secret123", 1);
        assert!(store.is_empty());
    }

    #[test]
    fn skips_fullwidth_punct_only() {
        let mut store = InputHistoryStore::new(10);
        store.record("ni", "，", 1);
        store.record("ni", "。", 2);
        assert!(store.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn open_and_flush_use_private_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let wide = dir.path().join("wide");
        fs::create_dir_all(&wide).unwrap();
        fs::set_permissions(&wide, fs::Permissions::from_mode(0o777)).unwrap();
        let empty = HistoryDisk {
            version: DISK_VERSION,
            entries: Vec::new(),
            forgotten: Vec::new(),
        };
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&bincode::serialize(&empty).unwrap());
        let stub = wide.join(STORE_FILENAME);
        fs::write(&stub, &raw).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o666)).unwrap();

        let mut store = InputHistoryStore::open(&wide, 10).unwrap();
        store.record("nihao", "你好", 1);
        store.flush().unwrap();

        assert_eq!(
            fs::metadata(&wide).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let bin = wide.join(STORE_FILENAME);
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn inbox_applies_ops_without_mirror() {
        let dir = tempdir().unwrap();
        let mut store = InputHistoryStore::open(dir.path(), 100).unwrap();
        store.record("nihao", "泥壕", 1_000);
        store.flush().unwrap();
        let inbox = dir.path().join("inbox");
        fs::create_dir_all(&inbox).unwrap();
        fs::write(inbox.join("1.tsv"), "forget\tfull\tnihao\t泥壕\n").unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert!(store.is_empty());
        assert!(!inbox.join("1.tsv").is_file());

        store.record("nihao", "泥壕", 2_000);
        fs::write(inbox.join("2.tsv"), "dismiss\tfull\tnihao\t泥壕\n").unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert!(store.suggest_exact("nihao", 8).is_empty());

        fs::write(inbox.join("3.tsv"), "clear\n").unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert!(store.is_empty());
        assert!(store.forgotten.is_empty());
    }

    #[test]
    fn forget_writes_tombstone_and_filters_stale_entry() {
        let dir = tempdir().unwrap();
        let mut store = InputHistoryStore::open(dir.path(), 100).unwrap();
        store.record("nihao", "泥壕", 1_000);
        store.flush().unwrap();
        assert!(store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        store.flush().unwrap();
        let raw = fs::read(dir.path().join(STORE_FILENAME)).unwrap();
        let disk = decode_disk(&raw).unwrap();
        assert_eq!(disk.version, DISK_VERSION);
        assert_eq!(disk.forgotten.len(), 1);
        drop(store);

        // 模拟旧快照/合并把已遗忘条目重新带回来：tombstone 必须过滤。
        let stale = HistoryDisk {
            version: DISK_VERSION,
            entries: vec![HistoryEntry {
                key: scoped_storage_key(InputScheme::FullPinyin, "nihao"),
                surface: "泥壕".into(),
                commit_count: 1,
                last_committed_at: 1_000,
                shown_count: 0,
                removed: false,
                recent_usage: 1.0,
                recent_usage_at: 1_000,
            }],
            forgotten: vec![ForgottenEntry {
                key: scoped_storage_key(InputScheme::FullPinyin, "nihao"),
                surface: "泥壕".into(),
            }],
        };
        write_raw_disk(&dir, &stale);
        let reopened = InputHistoryStore::open(dir.path(), 100).unwrap();
        assert!(
            reopened.is_empty(),
            "tombstone 条目不得复活: {:?}",
            reopened.entries
        );
        assert!(reopened.suggest_exact("nihao", 8).is_empty());
    }

    #[test]
    fn record_after_forget_clears_tombstone() {
        let mut store = InputHistoryStore::new(10);
        store.record("nihao", "泥壕", 1_000);
        assert!(store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert!(store.is_empty());
        store.record("nihao", "泥壕", 2_000);
        assert_eq!(store.len(), 1);
        assert_eq!(store.suggest_exact("nihao", 8)[0].commit_count, 1);
    }

    #[test]
    fn migrates_v4_disk_to_v5_with_empty_tombstones() {
        let dir = tempdir().unwrap();
        let old = HistoryDiskV4 {
            version: 4,
            entries: vec![HistoryEntry {
                key: scoped_storage_key(InputScheme::FullPinyin, "nihao"),
                surface: "泥壕".into(),
                commit_count: 2,
                last_committed_at: 9,
                shown_count: 0,
                removed: false,
                recent_usage: 1.0,
                recent_usage_at: 9,
            }],
        };
        write_raw_disk(&dir, &old);
        let store = InputHistoryStore::open(dir.path(), 100).unwrap();
        assert_eq!(store.len(), 1);
        assert!(store.forgotten.is_empty());
    }

    #[test]
    fn v4_disk_sanitizes_invalid_recent_usage() {
        let dir = tempdir().unwrap();
        let disk = HistoryDisk {
            version: DISK_VERSION,
            entries: vec![
                HistoryEntry {
                    key: scoped_storage_key(InputScheme::FullPinyin, "nihao"),
                    surface: "你好".into(),
                    commit_count: 1,
                    last_committed_at: 10,
                    shown_count: 0,
                    removed: false,
                    recent_usage: f32::NAN,
                    recent_usage_at: 10,
                },
                HistoryEntry {
                    key: scoped_storage_key(InputScheme::FullPinyin, "ba"),
                    surface: "吧".into(),
                    commit_count: 0,
                    last_committed_at: 5,
                    shown_count: 0,
                    removed: true,
                    recent_usage: 9.0,
                    recent_usage_at: 5,
                },
            ],
            forgotten: Vec::new(),
        };
        write_raw_disk(&dir, &disk);
        let store = InputHistoryStore::open(dir.path(), 100).unwrap();
        let live = store
            .entry(InputScheme::FullPinyin, "nihao", "你好")
            .unwrap();
        assert_eq!(live.recent_usage, 0.0, "NaN 聚合值必须被清零");
        assert_eq!(live.recent_usage_at, 0);
        let deleted = store.entry(InputScheme::FullPinyin, "ba", "吧").unwrap();
        assert_eq!(deleted.recent_usage, 0.0, "软删条目不得保留近期证据");
        assert!(
            store
                .recent_usage_scoped(InputScheme::FullPinyin, 10, 8)
                .is_empty(),
            "无有效聚合值时不返回近期使用"
        );
    }

    #[test]
    fn dismiss_stops_recall_clears_recent_and_commit_restores() {
        let mut store = InputHistoryStore::new(10);
        store.record("nihao", "泥壕", 1_000);
        assert!(store.dismiss_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        let entry = store
            .entry(InputScheme::FullPinyin, "nihao", "泥壕")
            .expect("dismiss keeps the record");
        assert!(entry.removed);
        assert_eq!(entry.commit_count, 0);
        assert_eq!(entry.recent_usage, 0.0);
        assert!(store.suggest_exact("nihao", 8).is_empty());
        assert!(store
            .recent_usage_scoped(InputScheme::FullPinyin, 1_000, 8)
            .is_empty());
        assert!(!store.dismiss_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));

        // 再次真实提交是新的正向证据，解除 Dismiss。
        store.record("nihao", "泥壕", 2_000);
        let entry = store
            .entry(InputScheme::FullPinyin, "nihao", "泥壕")
            .unwrap();
        assert!(!entry.removed);
        assert_eq!(entry.commit_count, 1);
        assert_eq!(entry.recent_usage, 1.0);
        assert_eq!(store.suggest_exact("nihao", 8)[0].surface, "泥壕");
    }

    #[test]
    fn forget_removes_entry_and_survives_reopen() {
        let dir = tempdir().unwrap();
        let mut store = InputHistoryStore::open(dir.path(), 100).unwrap();
        store.record("nihao", "泥壕", 1_000);
        store.flush().unwrap();
        assert!(store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert!(!store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert_eq!(store.len(), 0);
        store.flush().unwrap();
        drop(store);

        let reopened = InputHistoryStore::open(dir.path(), 100).unwrap();
        assert!(reopened.is_empty());
        assert!(reopened.suggest_exact("nihao", 8).is_empty());
    }

    fn write_raw_disk<T: Serialize>(dir: &tempfile::TempDir, disk: &T) {
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&bincode::serialize(disk).unwrap());
        fs::write(dir.path().join(STORE_FILENAME), raw).unwrap();
    }
}
