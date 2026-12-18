//! 明文 LRU 存储：`(key, surface) → { hits, last_access_ms }`，容量默认 20 000。
//!
//! 落盘：`habit.bin` = 魔数 + bincode（原子写）。运行时仍是 HashMap；
//! 20k 条全量加载足够，不必上用户词典那套 mmap。

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use auri_protocol::identity::{
    legacy_storage_key, parse_learning_scheme, scoped_storage_key, split_storage_key,
    LearningScheme,
};
use auri_protocol::InputScheme;
use serde::{Deserialize, Serialize};

/// Mozc `segment.db` 同量级默认上限。
pub const DEFAULT_CAPACITY: usize = 20_000;

/// 目录内落盘文件名（bincode）。
pub const STORE_FILENAME: &str = "habit.bin";
/// 设置页只读镜像（TSV）。
const INBOX_DIR_NAME: &str = "inbox";

/// 早期 MVP JSON 文件名；打开时若存在则迁入后删除。
pub const LEGACY_JSON_FILENAME: &str = "habit.json";

/// 文件头魔数（8 字节）+ 其后为 bincode(`HabitDisk`)。
const MAGIC: &[u8; 8] = b"AURISEG1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HabitEntry {
    pub key: String,
    pub surface: String,
    pub hits: u32,
    pub last_access_ms: u64,
    /// P6 Dismiss：用户明确拒绝该改选偏好；保留记录但不再参与重排。
    #[serde(default)]
    pub dismissed: bool,
    /// P2-B3b：显式 Pin；key-scoped 可用性/排序保护。
    pub pinned: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HabitDisk {
    version: u32,
    #[serde(default)]
    entries: Vec<HabitEntry>,
    #[serde(default)]
    forgotten: Vec<ForgottenEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ForgottenEntry {
    key: String,
    surface: String,
}

const DISK_VERSION: u32 = 5;
const MAX_FORGOTTEN: usize = 4_096;

/// 内存索引 + 原子 bincode 落盘。
#[derive(Debug, Default, Clone)]
pub struct SegmentHabitStore {
    /// `(key, surface)` → 条目下标（与 `entries` 同步）
    index: HashMap<(String, String), usize>,
    entries: Vec<HabitEntry>,
    forgotten: Vec<ForgottenEntry>,
    forgotten_index: std::collections::HashSet<(String, String)>,
    capacity: usize,
    path: Option<PathBuf>,
}

impl SegmentHabitStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            index: HashMap::new(),
            entries: Vec::new(),
            forgotten: Vec::new(),
            forgotten_index: std::collections::HashSet::new(),
            capacity: capacity.max(1),
            path: None,
        }
    }

    /// 打开目录下的 `habit.bin`；缺失则空库。若仅有遗留 `habit.json` 则迁入一次。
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
                match decode_disk(&raw) {
                    Ok(disk) => store.load_entries(disk.entries, disk.forgotten, false),
                    Err(_) => {
                        // P2-B3b: habit.bin is intentionally format-breaking.
                        // Old files are discarded and replaced with an empty v5 store.
                        store.entries.clear();
                        store.index.clear();
                        store.forgotten.clear();
                        store.forgotten_index.clear();
                        let _ = store.flush();
                    }
                }
            }
        } else {
            let legacy = dir.join(LEGACY_JSON_FILENAME);
            if legacy.is_file() {
                crate::privacy_fs::tighten_file(&legacy);
                if let Ok(entries) = load_legacy_json(&legacy) {
                    store.load_entries(entries, Vec::new(), true);
                    let _ = store.flush();
                    let _ = fs::remove_file(&legacy);
                }
            } else {
                // 认领空库文件，避免长期裸目录 / umask 宽权限。
                let _ = store.flush();
            }
        }
        // Retired derived mirror; no persistent TSV is written anymore.
        let _ = fs::remove_file(dir.join("habit.tsv"));
        crate::privacy_fs::tighten_dir_contents(dir);
        Ok(store)
    }

    fn load_entries(
        &mut self,
        entries: Vec<HabitEntry>,
        forgotten: Vec<ForgottenEntry>,
        legacy: bool,
    ) {
        self.entries.clear();
        self.index.clear();
        self.forgotten.clear();
        self.forgotten_index.clear();
        for f in forgotten {
            if f.key.is_empty() || f.surface.is_empty() {
                continue;
            }
            if self
                .forgotten_index
                .insert((f.key.clone(), f.surface.clone()))
            {
                self.forgotten.push(f);
            }
        }
        for mut e in entries {
            if e.key.is_empty() || e.surface.is_empty() {
                continue;
            }
            if legacy && split_storage_key(&e.key).is_none() {
                e.key = legacy_storage_key(&e.key);
            }
            if self
                .forgotten_index
                .contains(&(e.key.clone(), e.surface.clone()))
            {
                continue;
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

    /// Read-only snapshot for the settings daemon. Callers must not treat this
    /// as a second store; it exists only to avoid a persistent TSV mirror.
    pub fn snapshot_entries(&self) -> Vec<HabitEntry> {
        self.entries.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 强化或新建；超限淘汰最旧 `last_access_ms`。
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
        if key.is_empty() || surface.is_empty() {
            return;
        }
        let map_key = (key.clone(), surface.to_string());
        self.clear_forgotten(&map_key);
        if let Some(&i) = self.index.get(&map_key) {
            let e = &mut self.entries[i];
            e.hits = e.hits.saturating_add(1);
            e.last_access_ms = now_ms;
            e.dismissed = false;
            return;
        }
        self.evict_if_needed();
        let i = self.entries.len();
        self.entries.push(HabitEntry {
            key,
            surface: surface.to_string(),
            hits: 1,
            last_access_ms: now_ms,
            dismissed: false,
            pinned: false,
        });
        self.index.insert(map_key, i);
    }

    /// 已存在则只刷新时间戳；不存在则不写入（对齐「槽 0 原样上屏不抬新键」）。
    pub fn touch(&mut self, key: &str, surface: &str, now_ms: u64) {
        self.touch_scoped(InputScheme::FullPinyin, key, surface, now_ms);
    }

    pub fn touch_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
        now_ms: u64,
    ) {
        let key = scoped_storage_key(scheme, key);
        if key.is_empty() || surface.is_empty() {
            return;
        }
        let map_key = (key, surface.to_string());
        if let Some(&i) = self.index.get(&map_key) {
            if !self.entries[i].dismissed {
                self.entries[i].last_access_ms = now_ms;
            }
        }
    }

    /// P6 Dismiss：停止该条改选偏好参与重排，但保留记录；
    /// 用户之后再次显式改选同一 `(key, surface)` 时解除。
    pub fn dismiss_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> bool {
        let key = scoped_storage_key(scheme, key);
        let Some(&i) = self.index.get(&(key, surface.to_string())) else {
            return false;
        };
        if self.entries[i].dismissed {
            return false;
        }
        self.entries[i].dismissed = true;
        self.entries[i].pinned = false;
        true
    }

    /// P2-B3b：显式 Pin 该 key 下的 surface；pin 同时解除 dismiss。
    pub fn pin_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> bool {
        let key = scoped_storage_key(scheme, key);
        let Some(&i) = self.index.get(&(key, surface.to_string())) else {
            return false;
        };
        let entry = &mut self.entries[i];
        let changed = !entry.pinned || entry.dismissed;
        entry.pinned = true;
        entry.dismissed = false;
        changed
    }

    pub fn unpin_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> bool {
        let key = scoped_storage_key(scheme, key);
        let Some(&i) = self.index.get(&(key, surface.to_string())) else {
            return false;
        };
        let entry = &mut self.entries[i];
        let changed = entry.pinned;
        entry.pinned = false;
        changed
    }

    pub fn is_pinned_scoped(
        &self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> bool {
        let key = scoped_storage_key(scheme, key);
        self.lookup_storage(&key, surface)
            .is_some_and(|entry| entry.pinned)
    }

    /// P6 Forget：删除该条改选偏好并写入 tombstone。
    pub fn forget_scoped(
        &mut self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> bool {
        let key = scoped_storage_key(scheme, key);
        let map_key = (key, surface.to_string());
        let Some(&i) = self.index.get(&map_key) else {
            return false;
        };
        self.remove_at(i);
        self.add_forgotten(map_key.0, map_key.1);
        true
    }

    fn clear_forgotten(&mut self, key: &(String, String)) {
        if self.forgotten_index.remove(key) {
            self.forgotten
                .retain(|f| f.key != key.0 || f.surface != key.1);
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
        while self.entries.len() >= self.capacity {
            let victim = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| (e.last_access_ms, e.hits))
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

    pub fn lookup(&self, key: &str, surface: &str) -> Option<&HabitEntry> {
        self.lookup_scoped(InputScheme::FullPinyin, key, surface)
    }

    pub fn lookup_scoped(
        &self,
        scheme: impl Into<LearningScheme>,
        key: &str,
        surface: &str,
    ) -> Option<&HabitEntry> {
        let key = scoped_storage_key(scheme, key);
        let map_key = (key, surface.to_string());
        self.index.get(&map_key).map(|&i| &self.entries[i])
    }

    pub fn lookup_storage(&self, storage_key: &str, surface: &str) -> Option<&HabitEntry> {
        self.index
            .get(&(storage_key.to_string(), surface.to_string()))
            .map(|&i| &self.entries[i])
    }

    /// 同键未 dismiss 条目中权重最高的 surface：`(hits desc, last_access_ms desc)`。
    /// 供单音节建议区「同音 TOP-1」快捷访问；不 inject 进候选行。
    pub fn top_surface_scoped(&self, scheme: impl Into<LearningScheme>, key: &str) -> Option<&str> {
        let storage = scoped_storage_key(scheme, key);
        if storage.is_empty() {
            return None;
        }
        self.entries
            .iter()
            .filter(|e| !e.dismissed && e.key == storage)
            .max_by(|a, b| {
                a.pinned
                    .cmp(&b.pinned)
                    .then(a.hits.cmp(&b.hits))
                    .then(a.last_access_ms.cmp(&b.last_access_ms))
                    .then(a.surface.cmp(&b.surface))
            })
            .map(|e| e.surface.as_str())
    }

    /// Persist atomically (`*.tmp` + rename). No-op if no path.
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
        let disk = HabitDisk {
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

    /// 消费设置页控制队列；返回成功应用数。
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
                    "pin" => self.pin_scoped(scheme, &key, &surface),
                    "unpin" => self.unpin_scoped(scheme, &key, &surface),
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

    /// Clear memory and remove on-disk files（含遗留 JSON）。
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
            if let Some(parent) = path.parent() {
                let legacy = parent.join(LEGACY_JSON_FILENAME);
                if legacy.is_file() {
                    let _ = fs::remove_file(&legacy);
                }
                let inbox = parent.join(INBOX_DIR_NAME);
                if let Ok(entries) = fs::read_dir(&inbox) {
                    for entry in entries.flatten() {
                        let _ = fs::remove_file(entry.path());
                    }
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

fn decode_disk(raw: &[u8]) -> io::Result<HabitDisk> {
    if raw.len() < MAGIC.len() || &raw[..MAGIC.len()] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "segment habit: bad magic (expected AURISEG1)",
        ));
    }
    let body = &raw[MAGIC.len()..];
    if peek_version(body) != Some(DISK_VERSION) {
        return Err(unsupported_version(peek_version(body).unwrap_or(0)));
    }
    let disk: HabitDisk =
        bincode::deserialize(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if disk.version != DISK_VERSION {
        return Err(unsupported_version(disk.version));
    }
    Ok(disk)
}

fn peek_version(body: &[u8]) -> Option<u32> {
    let head = body.get(..4)?;
    Some(u32::from_le_bytes([head[0], head[1], head[2], head[3]]))
}

fn unsupported_version(version: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("segment habit: unsupported version {version}"),
    )
}

fn load_legacy_json(path: &Path) -> io::Result<Vec<HabitEntry>> {
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    // 一次性迁移旧 MVP pretty-JSON；手解析避免常驻 serde_json。
    legacy_json_entries(&raw)
}

fn legacy_json_entries(raw: &str) -> io::Result<Vec<HabitEntry>> {
    // 极简：找 "entries" 数组里的对象。MVP 文件由本 crate 写出，字段固定。
    // 若解析失败则当作空（丢弃脏遗留），不阻塞启动。
    match minimal_parse_entries(raw) {
        Some(v) => Ok(v),
        None => Ok(Vec::new()),
    }
}

fn minimal_parse_entries(raw: &str) -> Option<Vec<HabitEntry>> {
    // 期望形如 {"entries":[{"key":"..","surface":"..","hits":N,"last_access_ms":N},...]}
    let start = raw.find("\"entries\"")?;
    let bracket = raw[start..].find('[')? + start;
    let end = raw[bracket..].rfind(']')? + bracket;
    let arr = &raw[bracket + 1..end];
    let mut out = Vec::new();
    for obj in arr.split('{').skip(1) {
        let body = obj.split('}').next()?;
        let key = json_str_field(body, "key")?;
        let surface = json_str_field(body, "surface")?;
        let hits = json_u32_field(body, "hits").unwrap_or(1);
        let last_access_ms = json_u64_field(body, "last_access_ms").unwrap_or(0);
        if !key.is_empty() && !surface.is_empty() {
            out.push(HabitEntry {
                key,
                surface,
                hits,
                last_access_ms,
                dismissed: false,
                pinned: false,
            });
        }
    }
    Some(out)
}

fn json_str_field(body: &str, name: &str) -> Option<String> {
    let needle = format!("\"{name}\"");
    let i = body.find(&needle)?;
    let after = &body[i + needle.len()..];
    let colon = after.find(':')?;
    let rest = after[colon + 1..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = rest[1..].chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.push(chars.next()?);
        } else if c == '"' {
            break;
        } else {
            out.push(c);
        }
    }
    Some(out)
}

fn json_u32_field(body: &str, name: &str) -> Option<u32> {
    json_u64_field(body, name)?.try_into().ok()
}

fn json_u64_field(body: &str, name: &str) -> Option<u64> {
    let needle = format!("\"{name}\"");
    let i = body.find(&needle)?;
    let after = &body[i + needle.len()..];
    let colon = after.find(':')?;
    let rest = after[colon + 1..].trim_start();
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse().ok()
}

/// 入库前归一：ASCII 小写；去首尾空白。
pub fn normalize_key(key: &str) -> String {
    auri_protocol::identity::canonicalize_input_text(key)
}

/// 稳定重排：有习惯命中的按 `(last_access_ms desc, hits desc)` 前置；无命中保持相对序。
#[allow(dead_code)]
pub fn reorder_by_text<T>(
    store: &SegmentHabitStore,
    key: &str,
    items: &mut Vec<T>,
    text: impl Fn(&T) -> &str,
) {
    reorder_by_text_scoped(store, InputScheme::FullPinyin, key, items, text);
}

pub fn reorder_by_text_scoped<T>(
    store: &SegmentHabitStore,
    scheme: impl Into<LearningScheme>,
    key: &str,
    items: &mut Vec<T>,
    text: impl Fn(&T) -> &str,
) {
    let key = scoped_storage_key(scheme, key);
    if key.is_empty() || items.len() < 2 {
        return;
    }
    let mut indexed: Vec<(usize, T)> = std::mem::take(items).into_iter().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        let ra = store
            .lookup_storage(&key, text(a))
            .filter(|e| !e.dismissed)
            .map(|e| (e.pinned, e.hits, e.last_access_ms));
        let rb = store
            .lookup_storage(&key, text(b))
            .filter(|e| !e.dismissed)
            .map(|e| (e.pinned, e.hits, e.last_access_ms));
        match (ra, rb) {
            // Pinned first；随后次数优先、最近访问次之，避免一次近期误选
            // 挤掉反复确认的偏好。
            (Some(x), Some(y)) => {
                y.0.cmp(&x.0)
                    .then(y.1.cmp(&x.1))
                    .then(y.2.cmp(&x.2))
                    .then(ia.cmp(ib))
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => ia.cmp(ib),
        }
    });
    *items = indexed.into_iter().map(|(_, t)| t).collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use auri_protocol::TableId;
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
        assert_ne!(scheme_from_tag("sp"), scheme_from_tag("sp.xiaohe"));
    }

    #[test]
    fn old_habit_format_is_discarded_without_blocking() {
        let dir = tempdir().unwrap();
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&4u32.to_le_bytes());
        raw.extend_from_slice(b"old");
        fs::write(dir.path().join(STORE_FILENAME), raw).unwrap();
        let store = SegmentHabitStore::open(dir.path(), 10).unwrap();
        assert!(store.is_empty());
        let raw = fs::read(dir.path().join(STORE_FILENAME)).unwrap();
        assert_eq!(decode_disk(&raw).unwrap().version, DISK_VERSION);
    }
    use tempfile::tempdir;

    #[test]
    fn record_reorder_and_reopen() {
        let dir = tempdir().unwrap();
        let mut store = SegmentHabitStore::open(dir.path(), 100).unwrap();
        store.record("NiHao", "你好", 100);
        store.record("nihao", "泥壕", 200);
        let mut cands = vec!["你好".to_string(), "泥壕".to_string()];
        reorder_by_text(&store, "nihao", &mut cands, |s| s.as_str());
        assert_eq!(cands[0], "泥壕");
        store.flush().unwrap();
        assert!(dir.path().join(STORE_FILENAME).is_file());

        let store2 = SegmentHabitStore::open(dir.path(), 100).unwrap();
        let mut cands2 = vec!["你好".to_string(), "泥壕".to_string()];
        reorder_by_text(&store2, "NIHAO", &mut cands2, |s| s.as_str());
        assert_eq!(cands2[0], "泥壕");
    }

    #[test]
    fn scheme_namespaced_rows_do_not_cross() {
        let mut store = SegmentHabitStore::new(10);
        store.record_scoped(InputScheme::FullPinyin, "nihao", "你好", 1);
        store.record_scoped(InputScheme::Abbreviation, "nihao", "你号", 2);
        assert_eq!(
            store
                .lookup_scoped(InputScheme::FullPinyin, "nihao", "你好")
                .map(|e| e.hits),
            Some(1)
        );
        assert_eq!(
            store
                .lookup_scoped(InputScheme::Abbreviation, "nihao", "你号")
                .map(|e| e.hits),
            Some(1)
        );
        assert!(store
            .lookup_scoped(InputScheme::Abbreviation, "nihao", "你好")
            .is_none());
        assert_eq!(store.lookup("nihao", "你好").map(|e| e.hits), Some(1));
    }

    #[test]
    fn top_surface_scoped_picks_highest_hits() {
        let mut store = SegmentHabitStore::new(64);
        store.record("gao", "高", 1);
        store.record("gao", "搞", 2);
        store.record("gao", "搞", 3);
        store.record("gao", "告", 4);
        assert_eq!(
            store.top_surface_scoped(InputScheme::FullPinyin, "gao"),
            Some("搞")
        );
        assert!(store.dismiss_scoped(InputScheme::FullPinyin, "gao", "搞"));
        assert_eq!(
            store.top_surface_scoped(InputScheme::FullPinyin, "gao"),
            Some("告")
        );
    }

    #[test]
    fn pinned_ranks_before_hits_and_unpin_restores_order() {
        let mut store = SegmentHabitStore::new(10);
        store.record("nihao", "你好", 100);
        store.record("nihao", "泥壕", 200);
        assert!(store.pin_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        assert!(store.is_pinned_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        let mut cands = vec!["泥壕".to_string(), "你好".to_string()];
        reorder_by_text(&store, "nihao", &mut cands, |s| s.as_str());
        assert_eq!(cands[0], "你好", "pinned 必须排在同 key 首位");
        assert!(store.unpin_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        assert!(!store.is_pinned_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        let mut cands = vec!["你好".to_string(), "泥壕".to_string()];
        reorder_by_text(&store, "nihao", &mut cands, |s| s.as_str());
        assert_eq!(cands[0], "泥壕", "unpin 后恢复 hits 序");
    }

    #[test]
    fn pin_survives_reopen_and_dismiss_clears_it() {
        let dir = tempdir().unwrap();
        let mut store = SegmentHabitStore::open(dir.path(), 10).unwrap();
        store.record("nihao", "你好", 100);
        assert!(store.pin_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        store.flush().unwrap();
        let reopened = SegmentHabitStore::open(dir.path(), 10).unwrap();
        assert!(reopened.is_pinned_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        let mut reopened = reopened;
        assert!(reopened.dismiss_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        assert!(!reopened.is_pinned_scoped(InputScheme::FullPinyin, "nihao", "你好"));
    }

    #[test]
    fn repeated_choice_outranks_recent_single_choice() {
        let mut store = SegmentHabitStore::new(10);
        store.record("nihao", "你好", 100);
        store.record("nihao", "你好", 110);
        store.record("nihao", "你好", 120);
        store.record("nihao", "泥壕", 200); // 最近一次改选，但只出现 1 次
        let mut cands = vec!["泥壕".to_string(), "你好".to_string()];
        reorder_by_text(&store, "nihao", &mut cands, |s| s.as_str());
        assert_eq!(
            cands[0], "你好",
            "次数优先：一次近期误选不得挤掉反复确认的偏好"
        );
    }

    #[test]
    fn migrates_legacy_json_once() {
        let dir = tempdir().unwrap();
        let legacy = dir.path().join(LEGACY_JSON_FILENAME);
        fs::write(
            &legacy,
            r#"{"entries":[{"key":"nihao","surface":"泥壕","hits":3,"last_access_ms":99}]}"#,
        )
        .unwrap();
        let store = SegmentHabitStore::open(dir.path(), 100).unwrap();
        assert_eq!(store.lookup("nihao", "泥壕").unwrap().hits, 3);
        assert!(dir.path().join(STORE_FILENAME).is_file());
        assert!(!legacy.is_file(), "迁入后应删除 JSON");
    }

    #[test]
    fn inbox_applies_ops_without_mirror() {
        let dir = tempdir().unwrap();
        let mut store = SegmentHabitStore::open(dir.path(), 100).unwrap();
        store.record("nihao", "泥壕", 1_000);
        store.flush().unwrap();
        let inbox = dir.path().join("inbox");
        fs::create_dir_all(&inbox).unwrap();
        fs::write(inbox.join("1.tsv"), "dismiss\tfull\tnihao\t泥壕\n").unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert!(store.lookup("nihao", "泥壕").unwrap().dismissed);
        assert!(!inbox.join("1.tsv").is_file());

        fs::write(inbox.join("2.tsv"), "forget\tfull\tnihao\t泥壕\n").unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert!(store.lookup("nihao", "泥壕").is_none());

        store.record("nihao", "你好", 2_000);
        fs::write(inbox.join("3.tsv"), "clear\n").unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert!(store.is_empty());
        assert!(store.forgotten.is_empty());
    }

    #[test]
    fn forget_tombstone_filters_stale_entry() {
        let dir = tempdir().unwrap();
        let mut store = SegmentHabitStore::open(dir.path(), 100).unwrap();
        store.record("nihao", "泥壕", 1_000);
        store.flush().unwrap();
        assert!(store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        store.flush().unwrap();
        let raw = fs::read(dir.path().join(STORE_FILENAME)).unwrap();
        let disk = decode_disk(&raw).unwrap();
        assert_eq!(disk.version, DISK_VERSION);
        assert_eq!(disk.forgotten.len(), 1);
        drop(store);

        // 旧快照/合并把已遗忘条目带回来：tombstone 必须过滤。
        let stale = HabitDisk {
            version: DISK_VERSION,
            entries: vec![HabitEntry {
                key: scoped_storage_key(InputScheme::FullPinyin, "nihao"),
                surface: "泥壕".into(),
                hits: 2,
                last_access_ms: 1_000,
                dismissed: false,
                pinned: false,
            }],
            forgotten: vec![ForgottenEntry {
                key: scoped_storage_key(InputScheme::FullPinyin, "nihao"),
                surface: "泥壕".into(),
            }],
        };
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&bincode::serialize(&stale).unwrap());
        fs::write(dir.path().join(STORE_FILENAME), raw).unwrap();
        let reopened = SegmentHabitStore::open(dir.path(), 100).unwrap();
        assert!(reopened.is_empty(), "tombstone 条目不得复活");
        assert!(reopened.lookup("nihao", "泥壕").is_none());
    }

    #[test]
    fn record_after_forget_clears_tombstone() {
        let mut store = SegmentHabitStore::new(10);
        store.record("nihao", "泥壕", 1_000);
        assert!(store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert!(store.is_empty());
        store.record("nihao", "泥壕", 2_000);
        assert_eq!(store.len(), 1);
        assert!(store.forgotten.is_empty());
    }

    #[test]
    fn dismiss_stops_reorder_and_forget_removes() {
        let mut store = SegmentHabitStore::new(10);
        store.record("nihao", "泥壕", 100);
        store.record("nihao", "泥壕", 200);
        let mut cands = vec!["你好".to_string(), "泥壕".to_string()];
        reorder_by_text(&store, "nihao", &mut cands, |s| s.as_str());
        assert_eq!(cands[0], "泥壕");

        assert!(store.dismiss_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert!(!store.dismiss_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        let entry = store.lookup("nihao", "泥壕").unwrap();
        assert!(entry.dismissed);
        let mut cands = vec!["你好".to_string(), "泥壕".to_string()];
        reorder_by_text(&store, "nihao", &mut cands, |s| s.as_str());
        assert_eq!(cands[0], "你好", "Dismiss 后不得再重排");

        assert!(store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert!(store.lookup("nihao", "泥壕").is_none());
        assert!(!store.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
    }

    #[test]
    fn re_record_after_dismiss_restores_reorder() {
        let mut store = SegmentHabitStore::new(10);
        store.record("nihao", "泥壕", 100);
        assert!(store.dismiss_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        store.record("nihao", "泥壕", 200);
        assert!(!store.lookup("nihao", "泥壕").unwrap().dismissed);
        let mut cands = vec!["你好".to_string(), "泥壕".to_string()];
        reorder_by_text(&store, "nihao", &mut cands, |s| s.as_str());
        assert_eq!(cands[0], "泥壕");
    }

    #[test]
    fn touch_does_not_create() {
        let mut store = SegmentHabitStore::new(10);
        store.touch("nihao", "你好", 1);
        assert!(store.is_empty());
        store.record("nihao", "你好", 1);
        store.touch("nihao", "你好", 9);
        assert_eq!(store.lookup("nihao", "你好").unwrap().last_access_ms, 9);
        assert_eq!(store.lookup("nihao", "你好").unwrap().hits, 1);
    }

    #[test]
    fn capacity_evicts_oldest() {
        let mut store = SegmentHabitStore::new(2);
        store.record("a", "甲", 1);
        store.record("b", "乙", 2);
        store.record("c", "丙", 3);
        assert_eq!(store.len(), 2);
        assert!(store.lookup("a", "甲").is_none());
        assert!(store.lookup("c", "丙").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn open_and_flush_use_private_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let wide = dir.path().join("wide");
        fs::create_dir_all(&wide).unwrap();
        fs::set_permissions(&wide, fs::Permissions::from_mode(0o777)).unwrap();
        // 合法空盘 + 故意宽权限，open 必须收窄。
        let empty = HabitDisk {
            version: DISK_VERSION,
            entries: Vec::new(),
            forgotten: Vec::new(),
        };
        let mut raw = MAGIC.to_vec();
        raw.extend_from_slice(&bincode::serialize(&empty).unwrap());
        let stub = wide.join(STORE_FILENAME);
        fs::write(&stub, &raw).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o666)).unwrap();

        let mut store = SegmentHabitStore::open(&wide, 10).unwrap();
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
}
