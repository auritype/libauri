//! `InputHistoryService` 适配。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use auri_persist::{Flushable, Sink, Snapshot};
use auri_protocol::identity::LearningScheme;
use kernel::foundation::candidate::{Candidate, CandidateSource};
use kernel::protocol::mode::{InputScheme, ShuangpinScheme};
use kernel::protocol::stage::{InputHistoryService, RecentUsageSample};

use crate::store::{InputHistoryStore, DEFAULT_CAPACITY, SUGGEST_LIMIT};

impl Snapshot for InputHistoryStore {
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

pub struct InputHistoryServiceAdapter {
    inner: Arc<Mutex<InputHistoryStore>>,
    sink: Arc<Sink<InputHistoryStore>>,
    path: Option<PathBuf>,
    loaded_stamp: Mutex<Option<FileStamp>>,
    read_only: AtomicBool,
    /// 当前双拼键位。`0` 是微软双拼。只在双拼读写时进入存储键。
    learning_shuangpin: AtomicU8,
}

impl InputHistoryServiceAdapter {
    fn with_store(store: InputHistoryStore, path: Option<PathBuf>) -> Self {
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
        Self::with_store(InputHistoryStore::new(DEFAULT_CAPACITY), None)
    }

    pub fn open(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let dir = dir.as_ref();
        let store = InputHistoryStore::open(dir, DEFAULT_CAPACITY)?;
        Ok(Self::with_store(store, Some(dir.to_path_buf())))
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
                *self.inner.lock().unwrap() = InputHistoryStore::new(DEFAULT_CAPACITY);
                self.sink.invalidate();
                *loaded = None;
            }
            return Ok(());
        };
        let stamp = Some(FileStamp::from_meta(&meta));
        if *loaded == stamp {
            return Ok(());
        }
        let store = InputHistoryStore::open(path, DEFAULT_CAPACITY)?;
        *self.inner.lock().unwrap() = store;
        self.sink.invalidate();
        *loaded = stamp;
        Ok(())
    }

    fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Acquire)
    }
}

impl Drop for InputHistoryServiceAdapter {
    fn drop(&mut self) {
        if !self.is_read_only() {
            let _ = self.sink.flush_now();
        }
    }
}

impl Default for InputHistoryServiceAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputHistoryService for InputHistoryServiceAdapter {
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

    fn recent_usage_scoped(
        &self,
        scheme: InputScheme,
        now_ms: u64,
        limit: usize,
    ) -> Vec<RecentUsageSample> {
        let scope = self.learning_scope(scheme);
        self.inner
            .lock()
            .unwrap()
            .recent_usage_scoped(scope, now_ms, limit)
            .into_iter()
            .map(|row| RecentUsageSample {
                key: row.key,
                surface: row.surface,
                score: row.score,
            })
            .collect()
    }

    fn recent_usage_for_scoped(
        &self,
        scheme: InputScheme,
        now_ms: u64,
        surfaces: &[&str],
    ) -> Vec<RecentUsageSample> {
        let scope = self.learning_scope(scheme);
        self.inner
            .lock()
            .unwrap()
            .recent_usage_for_surfaces(scope, now_ms, surfaces)
            .into_iter()
            .map(|row| RecentUsageSample {
                key: row.key,
                surface: row.surface,
                score: row.score,
            })
            .collect()
    }

    fn dismiss_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        if self.is_read_only() {
            return false;
        }
        let scope = self.learning_scope(scheme);
        let changed = self
            .inner
            .lock()
            .unwrap()
            .dismiss_scoped(scope, key, surface);
        if changed {
            self.sink.mark_dirty();
        }
        changed
    }

    fn forget_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        if self.is_read_only() {
            return false;
        }
        let scope = self.learning_scope(scheme);
        let changed = self
            .inner
            .lock()
            .unwrap()
            .forget_scoped(scope, key, surface);
        if changed {
            self.sink.mark_dirty();
        }
        changed
    }

    fn inject(&self, query: &str, candidates: &mut Vec<Candidate>) {
        self.inject_scoped(InputScheme::FullPinyin, query, candidates);
    }

    fn inject_scoped(&self, scheme: InputScheme, query: &str, candidates: &mut Vec<Candidate>) {
        let block = self.retrieve_scoped(scheme, query);
        if block.is_empty() {
            return;
        }
        let mut filtered: Vec<Candidate> = block
            .into_iter()
            .filter(|c| !candidates.iter().any(|x| x.text == c.text))
            .collect();
        if filtered.is_empty() {
            return;
        }
        filtered.append(candidates);
        *candidates = filtered;
    }

    fn retrieve_scoped(&self, scheme: InputScheme, query: &str) -> Vec<Candidate> {
        let scope = self.learning_scope(scheme);
        let mut g = self.inner.lock().unwrap();
        let suggestions = g.suggest_exact_scoped(scope, query, SUGGEST_LIMIT);
        if suggestions.is_empty() {
            return Vec::new();
        }
        let query_len = query.len();
        let mut block: Vec<Candidate> = Vec::new();
        for e in suggestions {
            let ends = if scheme == InputScheme::FullPinyin {
                kernel::foundation::syllables::han_aligned_syllable_ends(query, &e.surface)
            } else {
                Vec::new()
            };
            block.push(
                Candidate::new(
                    e.surface.clone(),
                    e.commit_count as f32,
                    CandidateSource::History,
                    0,
                )
                .with_consumed_end(query_len)
                .with_word_count(1)
                .with_multi_char_word(e.surface.chars().count() >= 2)
                .with_display_label("历史")
                .with_syllable_ends(ends),
            );
            g.note_shown_scoped(scope, query, &e.surface);
        }
        block
    }

    fn suggest_prefix_scoped(
        &self,
        scheme: InputScheme,
        query: &str,
        limit: usize,
    ) -> Vec<kernel::protocol::stage::PersonalSuggestion> {
        // 只读：`suggest_scoped` 不推进 shown/commit，也不落盘。
        // 存盘键带 scheme 前缀，返回给补全层必须是裸拼音。
        let scope = self.learning_scope(scheme);
        self.inner
            .lock()
            .unwrap()
            .suggest_scoped(scope, query, limit)
            .into_iter()
            .filter_map(|e| {
                let (entry_scheme, canonical) = auri_protocol::identity::split_storage_key(&e.key)?;
                (entry_scheme == scope).then(|| kernel::protocol::stage::PersonalSuggestion {
                    key: canonical.to_string(),
                    surface: e.surface,
                })
            })
            .collect()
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
        if let Ok(store) = InputHistoryStore::open(dir, DEFAULT_CAPACITY) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::DEFAULT_RECENT_USAGE_TAU_MS;
    use tempfile::tempdir;

    #[test]
    fn retrieve_scoped_returns_history_candidates_without_mutating_base() {
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "泥壕", 100);
        let base = vec![Candidate::new(
            "你好".to_string(),
            1.0,
            CandidateSource::Viterbi,
            2,
        )];
        let retrieved =
            svc.retrieve_scoped(kernel::protocol::mode::InputScheme::FullPinyin, "nihao");
        assert_eq!(retrieved.len(), 1);
        assert_eq!(retrieved[0].text, "泥壕");
        assert_eq!(retrieved[0].source, CandidateSource::History);
        assert_eq!(retrieved[0].consumed_end, 5);
        assert_eq!(base.len(), 1, "retrieval 不得修改 base 列表");
        assert_eq!(base[0].text, "你好");
    }

    #[test]
    fn single_writer_flushes_without_drop() {
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "泥壕", 100);
        let path = dir.path().join("history.bin");
        for _ in 0..200 {
            if path.is_file() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(path.is_file(), "进程级单 writer 应异步落盘");
    }

    #[test]
    fn clear_does_not_resurrect_async_snapshot() {
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "泥壕", 100);
        svc.clear();
        drop(svc);
        let reopened = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        assert!(reopened.len() == 0, "clear 后旧异步快照不得复活");
    }

    #[test]
    fn recent_usage_reads_commits_ignores_shown_and_survives_reopen() {
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "泥壕", 1_000);
        // 建议展示只增加 shown，不得推进近期使用。
        let mut candidates = vec![Candidate::new(
            "你好".to_string(),
            1.0,
            CandidateSource::Viterbi,
            2,
        )];
        svc.inject("nihao", &mut candidates);
        let tau = DEFAULT_RECENT_USAGE_TAU_MS;
        let rows = svc.recent_usage_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            1_000 + tau,
            8,
        );
        assert_eq!(rows.len(), 1, "曝光不产生新的近期使用样本");
        assert!((rows[0].score - (-1.0f32).exp()).abs() < 1e-5);
        assert_eq!(rows[0].key, "nihao");
        {
            let g = svc.inner.lock().unwrap();
            assert_eq!(g.suggest_exact("nihao", 1)[0].commit_count, 1);
        }

        // Focus/Session 重建（drop + reopen）后聚合状态仍在。
        drop(svc);
        let reopened = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        let rows = reopened.recent_usage_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            1_000 + tau,
            8,
        );
        assert_eq!(rows.len(), 1);
        assert!((rows[0].score - (-1.0f32).exp()).abs() < 1e-5);
        let g = reopened.inner.lock().unwrap();
        assert_eq!(g.suggest_exact("nihao", 1)[0].last_committed_at, 1_000);
    }

    #[test]
    fn suggest_prefix_scoped_returns_canonical_keys_without_counting_shown() {
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record("zhongguorenmin", "中国人民", 1_000);
        svc.record("zhongguo", "中国", 900);
        let hints = svc.suggest_prefix_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "zhongguo",
            8,
        );
        assert_eq!(hints.len(), 2, "精确键 + 前缀键都要返回: {hints:?}");
        assert!(
            hints.iter().all(|h| !h.key.contains('|')),
            "返回给补全层的 key 必须是裸拼音（不得带 scheme 前缀）: {hints:?}"
        );
        assert!(hints
            .iter()
            .any(|h| h.key == "zhongguorenmin" && h.surface == "中国人民"));
        {
            let g = svc.inner.lock().unwrap();
            let entry = &g.suggest_exact("zhongguorenmin", 1)[0];
            assert_eq!(entry.shown_count, 0, "只读线索不得计 shown");
        }
    }

    #[test]
    fn dismiss_and_forget_persist_across_reopen() {
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "泥壕", 1_000);
        assert!(svc.dismiss_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            "泥壕"
        ));
        drop(svc);
        let reopened = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        {
            let g = reopened.inner.lock().unwrap();
            assert!(g
                .suggest_exact("nihao", 8)
                .iter()
                .all(|e| e.surface != "泥壕"));
        }
        assert!(reopened.forget_scoped(
            kernel::protocol::mode::InputScheme::FullPinyin,
            "nihao",
            "泥壕"
        ));
        drop(reopened);
        let final_state = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        assert_eq!(final_state.len(), 0);
    }

    #[test]
    fn read_only_adapter_reloads_without_flushing_stale_state() {
        let dir = tempdir().unwrap();
        let writer = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        writer.record("nihao", "你好", 100);
        writer.flush();
        let reader = InputHistoryServiceAdapter::open_read_only(dir.path()).unwrap();
        assert_eq!(reader.len(), 1);

        writer.record("nihao", "泥壕", 200);
        writer.flush();
        reader.reload_from_disk().unwrap();
        assert_eq!(reader.len(), 2);
        assert!(reader
            .recent_usage_scoped(kernel::protocol::mode::InputScheme::FullPinyin, 1_000, 8)
            .iter()
            .any(|r| r.surface == "泥壕"));

        // reader 丢弃时不得把已经过期的本地快照写回。
        writer.record("nihao", "你号", 300);
        writer.flush();
        drop(reader);
        let reopened = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        assert_eq!(reopened.len(), 3);
        assert!(reopened
            .recent_usage_scoped(kernel::protocol::mode::InputScheme::FullPinyin, 1_000, 8)
            .iter()
            .any(|r| r.surface == "你号"));
    }

    #[test]
    fn inject_counts_shown_and_record_persists_it() {
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record("nihao", "泥壕", 100);
        let mut candidates = vec![Candidate::new(
            "你好".to_string(),
            1.0,
            CandidateSource::Viterbi,
            2,
        )];
        svc.inject("nihao", &mut candidates);
        assert_eq!(candidates[0].text, "泥壕");
        {
            let g = svc.inner.lock().unwrap();
            let entry = &g.suggest_exact("nihao", 1)[0];
            assert_eq!(entry.shown_count, 1, "实际插入的 History 候选必须计 shown");
        }
        // drop 时 worker 会 flush；重开确认 shown 落盘。
        svc.record("nihao", "泥壕", 200);
        drop(svc);
        let reopened = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        let g = reopened.inner.lock().unwrap();
        assert_eq!(g.suggest_exact("nihao", 1)[0].shown_count, 1);
    }

    #[test]
    fn retrieve_scoped_attaches_han_aligned_syllable_ends_for_full_pinyin_only() {
        use kernel::protocol::mode::InputScheme;
        let dir = tempdir().unwrap();
        let svc = InputHistoryServiceAdapter::open(dir.path()).unwrap();
        svc.record_scoped(
            InputScheme::FullPinyin,
            "shurufahouxuanci",
            "输入法后续按次",
            100,
        );
        svc.record_scoped(InputScheme::Shuangpin, "xian", "西安", 200);

        let full = svc.retrieve_scoped(InputScheme::FullPinyin, "shurufahouxuanci");
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].syllable_ends, vec![3, 5, 7, 10, 12, 14, 16]);

        let sp = svc.retrieve_scoped(InputScheme::Shuangpin, "xian");
        assert_eq!(sp.len(), 1);
        assert!(sp[0].syllable_ends.is_empty());
    }

    #[test]
    fn shuangpin_layouts_do_not_recall_each_other_or_legacy_sp() {
        use auri_protocol::identity::scoped_storage_key;
        let svc = InputHistoryServiceAdapter::new();
        svc.set_learning_shuangpin(ShuangpinScheme::Xiaohe);
        svc.record_scoped(InputScheme::Shuangpin, "ui", "水", 100);
        assert_eq!(svc.retrieve_scoped(InputScheme::Shuangpin, "ui").len(), 1);

        svc.set_learning_shuangpin(ShuangpinScheme::Mspy);
        assert!(svc.retrieve_scoped(InputScheme::Shuangpin, "ui").is_empty());

        svc.set_learning_shuangpin(ShuangpinScheme::Xiaohe);
        assert_eq!(svc.retrieve_scoped(InputScheme::Shuangpin, "ui").len(), 1);

        // 旧 `sp` 记录无法判断键位，不并进任何方案。
        {
            let mut g = svc.inner.lock().unwrap();
            g.record_scoped(InputScheme::Shuangpin, "ui", "谁", 200);
        }
        assert_eq!(
            svc.retrieve_scoped(InputScheme::Shuangpin, "ui")
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["水"]
        );
        let legacy = scoped_storage_key(InputScheme::Shuangpin, "ui");
        let live = scoped_storage_key(
            LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Xiaohe),
            "ui",
        );
        let g = svc.inner.lock().unwrap();
        assert!(g
            .suggest_exact_scoped(InputScheme::Shuangpin, "ui", 8)
            .iter()
            .any(|e| e.key == legacy));
        assert!(g
            .suggest_exact_scoped(
                LearningScheme::live(InputScheme::Shuangpin, ShuangpinScheme::Xiaohe),
                "ui",
                8
            )
            .iter()
            .any(|e| e.key == live));
    }
}
