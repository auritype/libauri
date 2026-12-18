//! 个性化与 Profile 注册表 —— 明确管理个性化服务生命周期。
//!
//! 规则（P0-3）：
//! 1. 单一所有权：本模块为个性化服务（Habit + History + 远程守护连接）的**唯一所有者与生命周期管理器**。
//! 2. 细粒度复用：组件级缓存保证在仅切换单一路径时复用未变组件，跨 Focus 共享相同 Profile。
//! 3. 远端透明：自动探测并适配 `personalizationd` 守护进程 socket，优雅回退本地只读模式。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use auri_input_history::InputHistoryServiceAdapter;
use auri_segment_habit::SegmentHabitServiceAdapter;
use kernel::protocol::{InputHistoryService, SegmentHabitService};

#[cfg(all(unix, feature = "uds-ipc"))]
use crate::abi::shim::remote::{RemoteInputHistoryService, RemoteSegmentHabitService};

/// 一个 Profile 的个性化运行时：Habit + History 由同一个服务对象持有。
#[derive(Clone)]
pub struct PersonalizationService {
    habit: Arc<dyn SegmentHabitService>,
    history: Arc<dyn InputHistoryService>,
}

impl PersonalizationService {
    pub fn new(habit: Arc<dyn SegmentHabitService>, history: Arc<dyn InputHistoryService>) -> Self {
        Self { habit, history }
    }

    pub fn habit(&self) -> Arc<dyn SegmentHabitService> {
        Arc::clone(&self.habit)
    }

    pub fn history(&self) -> Arc<dyn InputHistoryService> {
        Arc::clone(&self.history)
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct PersonalizationKey {
    habit: Option<String>,
    history: Option<String>,
    /// 远端 writer socket；None = 进程内本地 writer。测试/旧部署不设置环境变量。
    socket: Option<String>,
}

type PersonalizationRegistry = Mutex<HashMap<PersonalizationKey, Arc<PersonalizationService>>>;
type HabitCache = Mutex<HashMap<String, Arc<dyn SegmentHabitService>>>;
type HistoryCache = Mutex<HashMap<String, Arc<dyn InputHistoryService>>>;

fn personalization_registry() -> &'static PersonalizationRegistry {
    static REG: OnceLock<PersonalizationRegistry> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn habit_cache() -> &'static HabitCache {
    static REG: OnceLock<HabitCache> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn history_cache() -> &'static HistoryCache {
    static REG: OnceLock<HistoryCache> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn habit_for(dir: Option<&str>) -> Arc<dyn SegmentHabitService> {
    let Some(dir) = dir else {
        return Arc::new(SegmentHabitServiceAdapter::new());
    };
    habit_cache()
        .lock()
        .unwrap()
        .entry(dir.to_string())
        .or_insert_with(|| match SegmentHabitServiceAdapter::open(dir) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::error!("segment_habit open({dir}) failed: {e}");
                Arc::new(SegmentHabitServiceAdapter::new())
            }
        })
        .clone()
}

fn history_for(dir: Option<&str>) -> Arc<dyn InputHistoryService> {
    let Some(dir) = dir else {
        return Arc::new(InputHistoryServiceAdapter::new());
    };
    history_cache()
        .lock()
        .unwrap()
        .entry(dir.to_string())
        .or_insert_with(|| match InputHistoryServiceAdapter::open(dir) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::error!("input_history open({dir}) failed: {e}");
                Arc::new(InputHistoryServiceAdapter::new())
            }
        })
        .clone()
}

#[cfg(all(unix, feature = "uds-ipc"))]
fn remote_socket() -> Option<String> {
    std::env::var("AURITYPE_PERSONALIZATION_SOCKET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(not(all(unix, feature = "uds-ipc")))]
fn remote_socket() -> Option<String> {
    None
}

#[cfg(all(unix, feature = "uds-ipc"))]
fn remote_history_for(
    dir: Option<&str>,
    habit_dir: Option<&str>,
    socket: &str,
) -> Arc<dyn InputHistoryService> {
    let local = match dir {
        Some(dir) => InputHistoryServiceAdapter::open_read_only(dir).map(Arc::new),
        None => {
            let adapter = Arc::new(InputHistoryServiceAdapter::new());
            adapter.set_read_only();
            Ok(adapter)
        }
    };
    let local = local.unwrap_or_else(|err| {
        tracing::error!("input_history read-only open failed: {err}");
        let adapter = Arc::new(InputHistoryServiceAdapter::new());
        adapter.set_read_only();
        adapter
    });
    Arc::new(RemoteInputHistoryService::new(
        local,
        std::path::PathBuf::from(socket),
        dir.map(std::path::PathBuf::from),
        habit_dir.map(std::path::PathBuf::from),
    ))
}

#[cfg(all(unix, feature = "uds-ipc"))]
fn remote_habit_for(
    dir: Option<&str>,
    history_dir: Option<&str>,
    socket: &str,
) -> Arc<dyn SegmentHabitService> {
    let local = match dir {
        Some(dir) => SegmentHabitServiceAdapter::open_read_only(dir).map(Arc::new),
        None => {
            let adapter = Arc::new(SegmentHabitServiceAdapter::new());
            adapter.set_read_only();
            Ok(adapter)
        }
    };
    let local = local.unwrap_or_else(|err| {
        tracing::error!("segment_habit read-only open failed: {err}");
        let adapter = Arc::new(SegmentHabitServiceAdapter::new());
        adapter.set_read_only();
        adapter
    });
    Arc::new(RemoteSegmentHabitService::new(
        local,
        std::path::PathBuf::from(socket),
        history_dir.map(std::path::PathBuf::from),
        dir.map(std::path::PathBuf::from),
    ))
}

#[cfg(not(all(unix, feature = "uds-ipc")))]
fn remote_history_for(
    dir: Option<&str>,
    _habit_dir: Option<&str>,
    _socket: &str,
) -> Arc<dyn InputHistoryService> {
    history_for(dir)
}

#[cfg(not(all(unix, feature = "uds-ipc")))]
fn remote_habit_for(
    dir: Option<&str>,
    _history_dir: Option<&str>,
    _socket: &str,
) -> Arc<dyn SegmentHabitService> {
    habit_for(dir)
}

/// 取一个 Profile 的进程级 PersonalizationService；同一路径组合跨 Focus 共享，
/// 不同路径组合隔离。Profile 动态切换时，Session 会重新绑定到新 key。
///
/// 组件级缓存保证：只改 habit 路径时，未变的 history adapter 不会被重建。
pub fn personalization_for(
    habit_dir: Option<&str>,
    history_dir: Option<&str>,
) -> Arc<PersonalizationService> {
    let socket = remote_socket();
    personalization_for_socket(habit_dir, history_dir, socket.as_deref())
}

pub(crate) fn personalization_for_socket(
    habit_dir: Option<&str>,
    history_dir: Option<&str>,
    socket: Option<&str>,
) -> Arc<PersonalizationService> {
    let key = PersonalizationKey {
        habit: habit_dir.map(str::to_owned),
        history: history_dir.map(str::to_owned),
        socket: socket.map(str::to_owned),
    };
    if habit_dir.is_none() && history_dir.is_none() {
        let service = match socket {
            Some(socket) => PersonalizationService {
                habit: remote_habit_for(None, None, socket),
                history: remote_history_for(None, None, socket),
            },
            None => PersonalizationService {
                habit: habit_for(None),
                history: history_for(None),
            },
        };
        return Arc::new(service);
    }
    if let Some(existing) = personalization_registry().lock().unwrap().get(&key) {
        return Arc::clone(existing);
    }
    let service = Arc::new(match socket {
        Some(socket) => PersonalizationService {
            habit: remote_habit_for(habit_dir, history_dir, socket),
            history: remote_history_for(history_dir, habit_dir, socket),
        },
        None => PersonalizationService {
            habit: habit_for(habit_dir),
            history: history_for(history_dir),
        },
    });
    personalization_registry()
        .lock()
        .unwrap()
        .entry(key)
        .or_insert_with(|| Arc::clone(&service))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, feature = "uds-ipc"))]
    #[test]
    fn personalization_for_socket_uses_remote_single_writer() {
        use auri_input_history::InputHistoryServiceAdapter;
        use auri_personalizationd::{ProfilePaths, Registry, Server};
        use kernel::protocol::mode::InputScheme;

        let root = tempfile::tempdir().unwrap();
        let history_dir = root.path().join("input_history");
        let habit_dir = root.path().join("segment_habit");
        let socket = root.path().join("run").join("personalization.sock");
        let registry =
            Arc::new(Registry::with_default(ProfilePaths::new(&history_dir, &habit_dir)).unwrap());
        let server = Server::bind(&socket, registry).unwrap();
        let shutdown = server.shutdown_flag();
        let join = std::thread::spawn(move || {
            let _ = server.run();
        });

        let history_arg = history_dir.to_str().unwrap();
        let habit_arg = habit_dir.to_str().unwrap();
        let socket_arg = socket.to_str().unwrap();
        let first =
            personalization_for_socket(Some(habit_arg), Some(history_arg), Some(socket_arg));
        let second =
            personalization_for_socket(Some(habit_arg), Some(history_arg), Some(socket_arg));
        assert!(
            Arc::ptr_eq(&first, &second),
            "same Profile+socket must share service"
        );

        first
            .history()
            .record_scoped(InputScheme::FullPinyin, "nihao", "你好", 1_000);
        let reader = InputHistoryServiceAdapter::open_read_only(&history_dir).unwrap();
        reader.reload_from_disk().unwrap();
        assert_eq!(
            reader
                .recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8)
                .len(),
            1
        );

        // 同一 daemon 的第二组 Profile（自定义路径）不得混入 A。
        let history_b = root.path().join("input_history_b");
        let habit_b = root.path().join("segment_habit_b");
        let profile_b = personalization_for_socket(
            Some(habit_b.to_str().unwrap()),
            Some(history_b.to_str().unwrap()),
            Some(socket_arg),
        );
        profile_b
            .history()
            .record_scoped(InputScheme::FullPinyin, "nihao", "泥壕", 2_000);
        let reader_b = InputHistoryServiceAdapter::open_read_only(&history_b).unwrap();
        reader_b.reload_from_disk().unwrap();
        assert_eq!(
            reader_b
                .recent_usage_scoped(InputScheme::FullPinyin, 3_000, 8)
                .len(),
            1
        );
        assert_eq!(
            reader
                .recent_usage_scoped(InputScheme::FullPinyin, 3_000, 8)
                .len(),
            1,
            "profile B must not leak into A"
        );

        shutdown.store(true, std::sync::atomic::Ordering::Release);
        join.join().unwrap();
    }

    #[test]
    fn personalization_registry_shares_same_path() {
        let root = std::env::temp_dir().join(format!(
            "auri-personalization-reg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let habit_dir = root.join("habit");
        let history_dir = root.join("history");
        let a = personalization_for(
            Some(habit_dir.to_str().unwrap()),
            Some(history_dir.to_str().unwrap()),
        );
        let b = personalization_for(
            Some(habit_dir.to_str().unwrap()),
            Some(history_dir.to_str().unwrap()),
        );
        assert!(
            Arc::ptr_eq(&a, &b),
            "同 Profile 必须共享同一 PersonalizationService"
        );
        assert!(Arc::ptr_eq(&a.habit(), &b.habit()), "Habit 必须共享");
        assert!(Arc::ptr_eq(&a.history(), &b.history()), "History 必须共享");
        let other = personalization_for(Some(root.join("other").to_str().unwrap()), None);
        assert!(!Arc::ptr_eq(&a, &other), "不同 Profile 必须隔离");

        // 只改 History 路径：Habit 组件必须复用，History 必须是新组件。
        let changed = personalization_for(
            Some(habit_dir.to_str().unwrap()),
            Some(root.join("history2").to_str().unwrap()),
        );
        assert!(
            !Arc::ptr_eq(&a, &changed),
            "路径组合变化应产生新 service key"
        );
        assert!(
            Arc::ptr_eq(&a.habit(), &changed.habit()),
            "未变 Habit 组件应复用"
        );
        assert!(
            !Arc::ptr_eq(&a.history(), &changed.history()),
            "变化 History 组件应重建"
        );

        // Focus 重建：同 key 取回同一运行时；状态可被后续 Focus 读到。
        a.history().record("nihao", "泥壕", 1);
        let rebuilt = personalization_for(
            Some(habit_dir.to_str().unwrap()),
            Some(history_dir.to_str().unwrap()),
        );
        assert!(Arc::ptr_eq(&a, &rebuilt), "Focus 重建必须复用同一运行时");
        assert!(
            !rebuilt
                .history()
                .retrieve_scoped(kernel::protocol::mode::InputScheme::FullPinyin, "nihao")
                .is_empty(),
            "重建后的 Focus 应看到旧 History 状态"
        );
        // 不同 Profile 不得看到彼此的内存态。
        let other_profile = personalization_for(
            Some(root.join("other2/habit").to_str().unwrap()),
            Some(root.join("other2/history").to_str().unwrap()),
        );
        assert!(
            other_profile
                .history()
                .retrieve_scoped(kernel::protocol::mode::InputScheme::FullPinyin, "nihao")
                .is_empty(),
            "不同 Profile 的 History 内存态必须隔离"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
