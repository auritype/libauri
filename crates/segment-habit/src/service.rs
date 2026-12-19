//! `SegmentHabitService` 适配：Mutex 包装 store，供 Scheduler 注入。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use auri_persist::{Flushable, Sink, Snapshot};
use auri_protocol::identity::LearningScheme;
use kernel::foundation::candidate::Candidate;
use kernel::protocol::lexical::preference::{
    PreferenceKind, PreferenceScope, PreferenceSource, UserPreferenceEvidence,
};
use kernel::protocol::mode::{InputScheme, ShuangpinScheme};
use kernel::protocol::stage::SegmentHabitService;

use crate::store::{reorder_by_text_scoped, SegmentHabitStore, DEFAULT_CAPACITY};

impl Snapshot for SegmentHabitStore {
    fn write_snapshot(&self) -> io::Result<()> {
        self.flush()
    }
}

/// 文件指纹：`mtime` 在 ext4/overlayfs 上粒度约 1–4ms，同一 tick 内的原子
/// `rename` 会更换 inode 而 `mtime` 不变；连带比较 `(mtime, len, dev, ino)`
/// 才能让只读视图立刻看到连续写入，避免同 tick 读到旧快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            mtime: meta.modified().ok(),
            len: meta.len(),
            #[cfg(unix)]
            dev_ino: (meta.dev(), meta.ino()),
        }
    }
}

/// 真实现：跨会话同码重排 + 进程级单写者快照。
pub struct SegmentHabitServiceAdapter {
    inner: Arc<Mutex<SegmentHabitStore>>,
    sink: Arc<Sink<SegmentHabitStore>>,
    path: Option<PathBuf>,
    loaded_stamp: Mutex<Option<FileStamp>>,
    read_only: AtomicBool,
    /// 当前双拼键位。`0` 是微软双拼。只在双拼读写时进入存储键。
    learning_shuangpin: AtomicU8,
}

impl SegmentHabitServiceAdapter {
    fn with_store(store: SegmentHabitStore, path: Option<PathBuf>) -> Self {
        let inner = Arc::new(Mutex::new(store));
        let sink = Sink::new(Arc::clone(&inner));
        let sink_dyn: Arc<dyn Flushable> = sink.clone();
        auri_persist::register(Arc::downgrade(&sink_dyn));
        let loaded_stamp = path
            .as_ref()
            .and_then(|p| std::fs::metadata(p.join(crate::STORE_FILENAME)).ok())
            .map(|m| FileStamp::from_meta(&m));
        Self {
            inner,
            sink,
            path,
            loaded_stamp: Mutex::new(loaded_stamp),
            read_only: AtomicBool::new(false),
            learning_shuangpin: AtomicU8::new(ShuangpinScheme::Mspy.as_u8()),
        }
    }

    pub fn learning_scope(&self, scheme: InputScheme) -> LearningScheme {
        let layout = ShuangpinScheme::from_u8(self.learning_shuangpin.load(Ordering::Acquire));
        LearningScheme::live(scheme, layout)
    }

    pub fn new() -> Self {
        Self::with_store(SegmentHabitStore::new(DEFAULT_CAPACITY), None)
    }

    pub fn open(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let dir = dir.as_ref();
        let store = SegmentHabitStore::open(dir, DEFAULT_CAPACITY)?;
        Ok(Self::with_store(store, Some(dir.to_path_buf())))
    }

    pub fn from_store(store: SegmentHabitStore) -> Self {
        Self::with_store(store, None)
    }

    /// 远端 writer 模式下，本地 adapter 只做读缓存；Drop/flush 不得回写旧快照。
    pub fn open_read_only(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let adapter = Self::open(dir)?;
        adapter.read_only.store(true, Ordering::Release);
        Ok(adapter)
    }

    /// 将现有 adapter 标记为只读（远端 writer 模式）；不改变已加载内容。
    pub fn set_read_only(&self) {
        self.read_only.store(true, Ordering::Release);
    }

    /// daemon 已把新快照落盘时，按文件指纹（mtime + len + dev/ino）重载本地只读视图。
    pub fn reload_from_disk(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let file = path.join(crate::STORE_FILENAME);
        let mut loaded = self.loaded_stamp.lock().unwrap();
        let Ok(meta) = std::fs::metadata(&file) else {
            // daemon clear 删除文件；本地读缓存也必须回到空，而不是保留旧条目。
            if loaded.is_some() {
                *self.inner.lock().unwrap() = SegmentHabitStore::new(DEFAULT_CAPACITY);
                self.sink.invalidate();
                *loaded = None;
            }
            return Ok(());
        };
        let stamp = Some(FileStamp::from_meta(&meta));
        if *loaded == stamp {
            return Ok(());
        }
        let store = SegmentHabitStore::open(path, DEFAULT_CAPACITY)?;
        *self.inner.lock().unwrap() = store;
        self.sink.invalidate();
        *loaded = stamp;
        Ok(())
    }

    fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Acquire)
    }
}

impl Drop for SegmentHabitServiceAdapter {
    fn drop(&mut self) {
        if !self.is_read_only() {
            let _ = self.sink.flush_now();
        }
    }
}

impl Default for SegmentHabitServiceAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentHabitService for SegmentHabitServiceAdapter {
    fn record(&self, key: &str, surface: &str, now_ms: u64) {
        self.record_scoped(InputScheme::FullPinyin, key, surface, now_ms);
    }

    fn set_learning_shuangpin(&self, layout: ShuangpinScheme) {
        self.learning_shuangpin
            .store(layout.as_u8(), Ordering::Release);
    }

    fn record_scoped(&self, scheme: InputScheme, key: &str, surface: &str, now_ms: u64) {
        if self.is_read_only() {
            return;
        }
        let scope = self.learning_scope(scheme);
        {
            let mut g = self.inner.lock().unwrap();
            g.record_scoped(scope, key, surface, now_ms);
        }
        self.sink.mark_dirty();
    }

    fn touch(&self, key: &str, surface: &str, now_ms: u64) {
        if self.is_read_only() {
            return;
        }
        {
            let mut g = self.inner.lock().unwrap();
            if g.lookup(key, surface).is_none() {
                return;
            }
            g.touch(key, surface, now_ms);
        }
        self.sink.mark_dirty();
    }

    fn dismiss_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        if self.is_read_only() {
            return false;
        }
        let scope = self.learning_scope(scheme);
        let changed = {
            let mut g = self.inner.lock().unwrap();
            g.dismiss_scoped(scope, key, surface)
        };
        if changed {
            self.sink.mark_dirty();
        }
        changed
    }

    fn pin_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        if self.is_read_only() {
            return false;
        }
        let scope = self.learning_scope(scheme);
        let changed = {
            let mut g = self.inner.lock().unwrap();
            g.pin_scoped(scope, key, surface)
        };
        if changed {
            self.sink.mark_dirty();
        }
        changed
    }

    fn unpin_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        if self.is_read_only() {
            return false;
        }
        let scope = self.learning_scope(scheme);
        let changed = {
            let mut g = self.inner.lock().unwrap();
            g.unpin_scoped(scope, key, surface)
        };
        if changed {
            self.sink.mark_dirty();
        }
        changed
    }

    fn is_pinned_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        let scope = self.learning_scope(scheme);
        self.inner
            .lock()
            .unwrap()
            .is_pinned_scoped(scope, key, surface)
    }

    fn forget_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        if self.is_read_only() {
            return false;
        }
        let scope = self.learning_scope(scheme);
        let changed = {
            let mut g = self.inner.lock().unwrap();
            g.forget_scoped(scope, key, surface)
        };
        if changed {
            self.sink.mark_dirty();
        }
        changed
    }

    fn reorder(&self, key: &str, candidates: &mut Vec<Candidate>) {
        self.reorder_scoped(InputScheme::FullPinyin, key, candidates);
    }

    fn reorder_scoped(&self, scheme: InputScheme, key: &str, candidates: &mut Vec<Candidate>) {
        let scope = self.learning_scope(scheme);
        let g = self.inner.lock().unwrap();
        reorder_by_text_scoped(&g, scope, key, candidates, |c| c.text.as_str());
    }

    fn top_surface_scoped(&self, scheme: InputScheme, key: &str) -> Option<String> {
        let scope = self.learning_scope(scheme);
        let g = self.inner.lock().unwrap();
        g.top_surface_scoped(scope, key).map(str::to_string)
    }
    fn preference_evidence_scoped(
        &self,
        scheme: InputScheme,
        key: &str,
        surfaces: &[&str],
    ) -> Vec<UserPreferenceEvidence> {
        let scope = self.learning_scope(scheme);
        let g = self.inner.lock().unwrap();
        surfaces
            .iter()
            .filter_map(|surface| {
                let entry = g.lookup_scoped(scope, key, surface)?;
                (!entry.dismissed).then(|| UserPreferenceEvidence {
                    lexical_identity: format!("{}#{}", key, entry.surface),
                    preference_kind: if entry.pinned {
                        PreferenceKind::Pinned
                    } else {
                        PreferenceKind::Preferred
                    },
                    scope: PreferenceScope::Key {
                        scheme,
                        canonical_key: key.to_string(),
                    },
                    surface: entry.surface.clone(),
                    score: entry.hits as f32,
                    source: if entry.pinned {
                        PreferenceSource::ExplicitPin
                    } else {
                        PreferenceSource::ExplicitPrefer
                    },
                    updated_at_ms: entry.last_access_ms,
                })
            })
            .collect()
    }

    fn reorder_prefixes(&self, raw: &str, candidates: &mut Vec<Candidate>) {
        self.reorder_prefixes_scoped(InputScheme::FullPinyin, raw, candidates);
    }

    fn reorder_prefixes_scoped(
        &self,
        scheme: InputScheme,
        raw: &str,
        candidates: &mut Vec<Candidate>,
    ) {
        let scope = self.learning_scope(scheme);
        let g = self.inner.lock().unwrap();
        reorder_prefix_candidates_scoped(&g, scope, raw, candidates);
    }

    fn drain_control_inbox(&self) -> usize {
        if self.is_read_only() {
            return 0;
        }
        let applied = {
            let mut g = self.inner.lock().unwrap();
            g.drain_inbox().unwrap_or(0)
        };
        if applied > 0 {
            let _ = self.sink.flush_now();
        }
        applied
    }

    fn clear(&self) {
        if self.is_read_only() {
            return;
        }
        self.sink.invalidate();
        self.sink.with_write_lock(|| {
            let mut g = self.inner.lock().unwrap();
            let _ = g.clear_and_persist();
        });
    }

    fn open_path(&self, dir: &str) {
        if self.is_read_only() {
            return;
        }
        if let Ok(store) = SegmentHabitStore::open(dir, DEFAULT_CAPACITY) {
            // 切换目录前尽量把旧视图落盘；这是 Focus/配置路径，不在按键热路径。
            let _ = self.sink.flush_now();
            self.sink.invalidate();
            self.sink.with_write_lock(|| self.sink.replace(store));
        }
    }

    fn flush(&self) {
        if !self.is_read_only() {
            let _ = self.sink.flush_now();
        }
    }

    fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }
}

/// 按 `consumed_end` 把候选分组，用当前段拼音前缀查习惯；只重排同 span 组。
/// 不 inject，不碰 full-span 候选。
#[allow(dead_code)]
fn reorder_prefix_candidates(
    store: &SegmentHabitStore,
    raw: &str,
    candidates: &mut Vec<Candidate>,
) {
    reorder_prefix_candidates_scoped(
        store,
        kernel::protocol::mode::InputScheme::FullPinyin,
        raw,
        candidates,
    );
}

fn reorder_prefix_candidates_scoped(
    store: &SegmentHabitStore,
    scheme: impl Into<LearningScheme>,
    raw: &str,
    candidates: &mut Vec<Candidate>,
) {
    let scheme = scheme.into();
    if raw.is_empty() || candidates.len() < 2 {
        return;
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, c) in candidates.iter().enumerate() {
        if c.consumed_end > 0 && c.consumed_end < raw.len() {
            groups.entry(c.consumed_end).or_default().push(i);
        }
    }
    if groups.is_empty() {
        return;
    }
    let mut slots: Vec<Option<Candidate>> =
        std::mem::take(candidates).into_iter().map(Some).collect();
    for (end, indices) in groups {
        if indices.len() < 2 {
            continue;
        }
        let Some(key) = raw.get(..end) else {
            continue;
        };
        let mut vals: Vec<(usize, Candidate)> = indices
            .iter()
            .map(|&i| (i, slots[i].take().expect("slot present")))
            .collect();
        let any_hit = vals
            .iter()
            .any(|(_, c)| store.lookup_scoped(scheme, key, &c.text).is_some());
        if any_hit {
            vals.sort_by(|(ia, a), (ib, b)| {
                let ra = store.lookup_scoped(scheme, key, &a.text);
                let rb = store.lookup_scoped(scheme, key, &b.text);
                match (ra, rb) {
                    (Some(x), Some(y)) => y
                        .hits
                        .cmp(&x.hits)
                        .then(y.last_access_ms.cmp(&x.last_access_ms))
                        .then(ia.cmp(ib)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => ia.cmp(ib),
                }
            });
        }
        for (slot, (_, c)) in indices.into_iter().zip(vals) {
            slots[slot] = Some(c);
        }
    }
    *candidates = slots.into_iter().map(|c| c.expect("slot filled")).collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::foundation::candidate::CandidateSource;

    #[test]
    fn preference_evidence_maps_dismissed_and_active_habit_rows() {
        let svc = SegmentHabitServiceAdapter::new();
        svc.record("nihao", "你好", 100);
        svc.record("nihao", "泥壕", 200);
        assert!(svc.dismiss_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            "泥壕"
        ));
        let evidence = svc.preference_evidence_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            &["你好", "泥壕"],
        );
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].surface, "你好");
        assert_eq!(
            evidence[0].preference_kind,
            kernel::protocol::lexical::preference::PreferenceKind::Preferred
        );
    }

    #[test]
    fn pinned_habit_maps_to_pinned_evidence() {
        let svc = SegmentHabitServiceAdapter::new();
        svc.record("nihao", "你好", 100);
        assert!(svc.pin_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            "你好"
        ));
        let evidence = svc.preference_evidence_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            &["你好"],
        );
        assert_eq!(evidence.len(), 1);
        assert_eq!(
            evidence[0].preference_kind,
            kernel::protocol::lexical::preference::PreferenceKind::Pinned
        );
        assert_eq!(
            evidence[0].source,
            kernel::protocol::lexical::preference::PreferenceSource::ExplicitPin
        );
    }

    #[test]
    fn prefix_group_reorders_within_same_span_only() {
        let mut store = SegmentHabitStore::new(10);
        store.record("jiangsusheng", "江苏生", 100);
        let mut candidates = vec![
            Candidate::new("江苏省", 3.0, CandidateSource::Viterbi, 1).with_consumed_end(12),
            Candidate::new("昆山", 2.0, CandidateSource::Viterbi, 1).with_consumed_end(21),
            Candidate::new("江苏生", 1.0, CandidateSource::Viterbi, 1).with_consumed_end(12),
        ];
        reorder_prefix_candidates(&store, "jiangsushengkunshan", &mut candidates);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["江苏生", "昆山", "江苏省"],
            "同 span 组内按习惯重排；full-span 昆山位置不动"
        );
    }

    #[test]
    fn record_survives_drop_and_clear_does_not_resurrect() {
        let dir = tempfile::tempdir().unwrap();
        let svc = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "你好", 100);
        drop(svc);
        let reopened = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        assert_eq!(reopened.len(), 1, "drop 时异步 worker 必须落盘");

        reopened.record("nihao", "泥壕", 200);
        reopened.clear();
        drop(reopened);
        let cleared = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        assert_eq!(cleared.len(), 0, "clear 后旧快照不得复活");
    }

    #[test]
    fn dismiss_and_forget_persist_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let svc = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "泥壕", 100);
        assert!(svc.dismiss_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            "泥壕"
        ));
        drop(svc);
        let reopened = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        assert!(
            reopened
                .inner
                .lock()
                .unwrap()
                .lookup("nihao", "泥壕")
                .unwrap()
                .dismissed
        );
        assert!(reopened.forget_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            "泥壕"
        ));
        drop(reopened);
        let final_state = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        assert_eq!(final_state.len(), 0);
    }

    #[test]
    fn read_only_adapter_reloads_without_flushing_stale_state() {
        let dir = tempfile::tempdir().unwrap();
        let writer = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        writer.record("nihao", "你好", 100);
        writer.flush();
        let reader = SegmentHabitServiceAdapter::open_read_only(dir.path()).unwrap();
        assert_eq!(reader.len(), 1);

        writer.record("nihao", "泥壕", 200);
        writer.flush();
        reader.reload_from_disk().unwrap();
        assert_eq!(reader.len(), 2);
        assert!(reader
            .inner
            .lock()
            .unwrap()
            .lookup("nihao", "泥壕")
            .is_some());

        writer.record("nihao", "你号", 300);
        writer.flush();
        drop(reader);
        let reopened = SegmentHabitServiceAdapter::open(dir.path()).unwrap();
        assert_eq!(reopened.len(), 3);
        assert!(reopened
            .inner
            .lock()
            .unwrap()
            .lookup("nihao", "你号")
            .is_some());
    }

    #[test]
    fn prefix_group_without_habit_is_unchanged() {
        let store = SegmentHabitStore::new(10);
        let mut candidates = vec![
            Candidate::new("江苏省", 3.0, CandidateSource::Viterbi, 1).with_consumed_end(12),
            Candidate::new("江苏生", 1.0, CandidateSource::Viterbi, 1).with_consumed_end(12),
        ];
        let before = candidates
            .iter()
            .map(|c| c.text.clone())
            .collect::<Vec<_>>();
        reorder_prefix_candidates(&store, "jiangsushengkunshan", &mut candidates);
        assert_eq!(
            candidates
                .iter()
                .map(|c| c.text.clone())
                .collect::<Vec<_>>(),
            before
        );
    }
}
