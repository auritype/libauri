//! Shared user-dictionary runtime (store, delta, inbox, mirror).
//!
//! Pinyin and table sessions each hold one instance, opened on their own
//! code-space directory. The reload/add race stays in this one place.

use std::path::Path;
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};

use crate::lattice::EditCache;
use auri_lexical::userdict::{open_for_code_space, UserDictStore};
use auri_protocol::CodeSpace;
use tracing::{error, info, warn};

use crate::delta::DeltaLayer;

struct MirrorJob {
    store: Arc<UserDictStore>,
}

struct MirrorSlot(Mutex<Option<MirrorJob>>);

fn spawn_mirror_worker() -> Option<(Arc<MirrorSlot>, SyncSender<()>)> {
    let slot = Arc::new(MirrorSlot(Mutex::new(None)));
    let worker_slot = Arc::clone(&slot);
    let (sender, receiver) = sync_channel::<()>(1);
    match std::thread::Builder::new()
        .name("auri-userdict-mirror".into())
        .spawn(move || {
            while receiver.recv().is_ok() {
                std::thread::sleep(std::time::Duration::from_millis(150));
                let Some(job) = worker_slot.0.lock().unwrap().take() else {
                    continue;
                };
                if let Err(e) = job.store.write_text_mirror() {
                    error!("user dictionary text mirror refresh failed: {e}");
                }
            }
        }) {
        Ok(_) => Some((slot, sender)),
        Err(e) => {
            error!("could not start user dictionary mirror worker: {e}");
            None
        }
    }
}

/// One code space's user dictionary, including the in-memory delta.
pub struct UserDictRuntime {
    delta: Arc<RwLock<DeltaLayer>>,
    user_dict: Arc<RwLock<Option<Arc<UserDictStore>>>>,
    learning_gate: Arc<Mutex<()>>,
    mirror: Option<(Arc<MirrorSlot>, SyncSender<()>)>,
    edit_cache: Option<Arc<RwLock<Option<EditCache>>>>,
}

impl UserDictRuntime {
    pub fn new(edit_cache: Option<Arc<RwLock<Option<EditCache>>>>) -> Self {
        Self {
            delta: Arc::new(RwLock::new(DeltaLayer::new())),
            user_dict: Arc::new(RwLock::new(None)),
            learning_gate: Arc::new(Mutex::new(())),
            mirror: spawn_mirror_worker(),
            edit_cache,
        }
    }

    pub fn delta(&self) -> &Arc<RwLock<DeltaLayer>> {
        &self.delta
    }

    pub fn store_slot(&self) -> &Arc<RwLock<Option<Arc<UserDictStore>>>> {
        &self.user_dict
    }

    pub fn learning_gate(&self) -> &Arc<Mutex<()>> {
        &self.learning_gate
    }

    /// Open `{root}/{space}` after migrating a legacy root layout into `pinyin/`.
    pub fn bind(&self, root: &str, space: CodeSpace) {
        let partition = auri_lexical::userdict::user_dict_partition(Path::new(root), space);
        if let Some(store) = self
            .user_dict
            .read()
            .unwrap()
            .as_ref()
            .filter(|store| store.dir() == partition)
            .cloned()
        {
            if !store.has_pending_inbox() {
                return;
            }
            self.spawn_inbox(store);
            return;
        }

        let delta = Arc::clone(&self.delta);
        let user_dict = Arc::clone(&self.user_dict);
        let edit_cache = self.edit_cache.clone();
        let root = root.to_string();
        let _ = std::thread::Builder::new()
            .name(format!("auri-userdict-reload-{}", space.as_str()))
            .spawn(move || match open_for_code_space(Path::new(&root), space) {
                Ok(store) => {
                    match finish_user_dict_reload(&delta, &user_dict, edit_cache.as_ref(), store) {
                        Ok(()) => info!("user dict opened for {} at {}", space.as_str(), root),
                        Err(e) => error!("user dict reload for {} failed: {e}", space.as_str()),
                    }
                }
                Err(e) => error!(
                    "user dict open for {} at {root} failed: {e}",
                    space.as_str()
                ),
            });
    }

    fn spawn_inbox(&self, store: Arc<UserDictStore>) {
        let delta = Arc::clone(&self.delta);
        let edit_cache = self.edit_cache.clone();
        let learning_gate = Arc::clone(&self.learning_gate);
        if let Err(e) = std::thread::Builder::new()
            .name("auri-userdict-inbox".into())
            .spawn(move || {
                let _learning = learning_gate.lock().unwrap();
                match store.drain_inbox() {
                    Ok(0) => {}
                    Ok(_) => {
                        let (replace, deleted) = store.take_recent_deletions();
                        let mut imported = DeltaLayer::new();
                        for entry in store.entries() {
                            imported.insert(&entry.pinyin, &entry.text, entry.weight);
                        }
                        let mut current = delta.write().unwrap();
                        if replace {
                            current.clear();
                        } else {
                            for text in deleted {
                                current.remove(&text);
                            }
                        }
                        current.absorb(&imported);
                        drop(current);
                        if let Some(cache) = &edit_cache {
                            *cache.write().unwrap() = None;
                        }
                        if let Err(e) = store.flush() {
                            error!("user dictionary inbox applied but compaction failed: {e}");
                        }
                    }
                    Err(e) => error!("user dictionary inbox processing failed: {e}"),
                }
            })
        {
            error!("could not start user dictionary inbox worker: {e}");
        }
    }

    pub fn flush(&self) -> Result<(), String> {
        if let Some(store) = self.user_dict.read().unwrap().as_ref() {
            store.flush().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn add(&self, pinyin: &str, text: &str, freq: u32) {
        let store = self.user_dict.read().unwrap().clone();
        if let Some(store) = store {
            if let Err(e) = store.insert_durable(pinyin, text, freq) {
                error!("user dictionary write failed for {text:?}: {e}");
                return;
            }
            self.request_mirror(Arc::clone(&store));
        } else {
            warn!("user dictionary is not ready; cannot persist {text:?}");
        }
        self.delta.write().unwrap().insert(pinyin, text, freq);
    }

    pub fn exact(&self, pinyin: &str) -> Vec<(String, u32)> {
        let mut out: Vec<(String, u32)> = self
            .delta
            .read()
            .unwrap()
            .query_exact(pinyin, 0)
            .into_iter()
            .map(|entry| (entry.text, u32::from(entry.frequency)))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        out
    }

    pub fn prefix(&self, prefix: &str, limit: usize) -> Vec<(String, String, u32)> {
        self.delta
            .read()
            .unwrap()
            .query_prefix_weighted(prefix, limit)
    }

    pub fn remove(&self, text: &str) -> bool {
        let removed_delta = self.delta.write().unwrap().remove(text);
        if let Some(store) = self.user_dict.read().unwrap().clone() {
            match store.remove_durable(text) {
                Ok(removed_store) => {
                    self.request_mirror(store);
                    return removed_store || removed_delta;
                }
                Err(e) => {
                    error!("user dictionary removal failed for {text:?}: {e}");
                    return false;
                }
            }
        }
        removed_delta
    }

    fn request_mirror(&self, store: Arc<UserDictStore>) {
        let Some((slot, wake)) = &self.mirror else {
            return;
        };
        *slot.0.lock().unwrap() = Some(MirrorJob { store });
        match wake.try_send(()) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {
                error!("user dictionary mirror worker stopped unexpectedly");
            }
        }
    }
}

/// Publish a store and fold in-flight delta upserts. Holds the store write lock
/// across the sweep so `add` cannot land in memory without a durable write.
pub fn finish_user_dict_reload(
    delta: &Arc<RwLock<DeltaLayer>>,
    user_dict: &Arc<RwLock<Option<Arc<UserDictStore>>>>,
    edit_cache: Option<&Arc<RwLock<Option<EditCache>>>>,
    store: UserDictStore,
) -> std::io::Result<()> {
    let mut new_delta = DeltaLayer::new();
    for entry in store.entries() {
        new_delta.insert(&entry.pinyin, &entry.text, entry.weight);
    }
    let mut slot = user_dict.write().unwrap();
    {
        let mut guard = delta.write().unwrap();
        let (replace, deleted) = store.take_recent_deletions();
        if replace {
            guard.clear();
        } else {
            for text in deleted {
                guard.remove(&text);
            }
        }
        let existing: std::collections::HashSet<(String, String)> = store
            .entries()
            .into_iter()
            .map(|entry| (entry.pinyin, entry.text))
            .collect();
        for (pinyin, text, weight) in guard.upserts() {
            if !existing.contains(&(pinyin.to_lowercase(), text.clone())) {
                store.insert(&pinyin, &text, weight)?;
            }
        }
        store.sync_wal()?;
        new_delta.absorb(&guard);
        *guard = new_delta;
    }
    *slot = Some(Arc::new(store));
    drop(slot);
    if let Some(cache) = edit_cache {
        *cache.write().unwrap() = None;
    }
    Ok(())
}
