//! P2：本地读缓存 + per-UID daemon 写入。
//!
//! 引擎不再直接写 store；写操作通过 `$XDG_RUNTIME_DIR/auritype/personalization.sock`
//! 发给 `personalizationd`。本地 adapter 设为只读，按 store 文件 mtime 重载，
//! 因此同 UID 的多个引擎进程共享一个 writer，读路径仍在本进程完成。

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use auri_input_history::InputHistoryServiceAdapter;
use auri_personalizationd::{Client, Response, Target};
use auri_segment_habit::SegmentHabitServiceAdapter;
use kernel::foundation::candidate::Candidate;
use kernel::protocol::mode::InputScheme;
use kernel::protocol::stage::{InputHistoryService, RecentUsageSample, SegmentHabitService};

fn unique_client_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("pid-{}-{nanos:x}", std::process::id())
}

fn log_rpc_error(what: &str, err: impl std::fmt::Display) {
    tracing::warn!("personalizationd {what} failed: {err}");
}

fn response_applied(what: &str, response: Response) -> usize {
    match response {
        Response::Inbox { applied, .. } => applied,
        Response::Error { message } => {
            tracing::warn!("personalizationd {what} rejected: {message}");
            0
        }
        other => {
            tracing::warn!("personalizationd {what} unexpected response: {other:?}");
            0
        }
    }
}

const OUTBOX_CAPACITY: usize = 256;

#[derive(Debug, Clone)]
enum PendingOp {
    Record {
        client_id: String,
        event_id: u64,
        scheme: String,
        layer: Target,
        key: String,
        surface: String,
        timestamp_ms: u64,
    },
    Dismiss {
        target: Target,
        scheme: String,
        key: String,
        surface: String,
    },
    Forget {
        target: Target,
        scheme: String,
        key: String,
        surface: String,
    },
    Clear {
        target: Target,
    },
}

struct Rpc {
    socket: PathBuf,
    history_dir: Option<PathBuf>,
    habit_dir: Option<PathBuf>,
    client_id: String,
    next_event: AtomicU64,
    client: Mutex<Option<Client>>,
    /// daemon 短暂不可用时的有界操作队列；恢复后按顺序补发。
    outbox: Mutex<VecDeque<PendingOp>>,
    /// 跟踪 daemon 最新的快照代次（代次确认与可恢复读取，P1-1）
    last_daemon_generation: AtomicU64,
}

impl Rpc {
    fn new(socket: PathBuf, history_dir: Option<PathBuf>, habit_dir: Option<PathBuf>) -> Self {
        Self {
            socket,
            history_dir,
            habit_dir,
            client_id: unique_client_id(),
            next_event: AtomicU64::new(0),
            client: Mutex::new(None),
            outbox: Mutex::new(VecDeque::new()),
            last_daemon_generation: AtomicU64::new(0),
        }
    }

    fn with_client<T>(
        &self,
        what: &str,
        f: impl FnOnce(&mut Client) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut guard = self.client.lock().unwrap();
        if guard.is_none() {
            let mut client = Client::connect(&self.socket)?;
            match client.hello_with_profile(
                &self.client_id,
                self.history_dir.as_deref(),
                self.habit_dir.as_deref(),
            )? {
                Response::Hello { generation, .. } => {
                    self.last_daemon_generation
                        .store(generation, Ordering::Release);
                }
                Response::Error { message } => {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected hello response: {other:?}"),
                    ));
                }
            }
            *guard = Some(client);
        }
        let result = f(guard.as_mut().expect("client just connected"));
        if result.is_err() {
            *guard = None;
        }
        if let Err(err) = &result {
            log_rpc_error(what, err);
        }
        result
    }

    fn next_event(&self) -> u64 {
        self.next_event.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn record_layer(&self, layer: Target, scheme: &str, key: &str, surface: &str, now_ms: u64) {
        self.enqueue(PendingOp::Record {
            client_id: self.client_id.clone(),
            event_id: self.next_event(),
            scheme: scheme.to_string(),
            layer,
            key: key.to_string(),
            surface: surface.to_string(),
            timestamp_ms: now_ms,
        });
        self.flush_outbox();
    }

    fn enqueue(&self, op: PendingOp) {
        let mut outbox = self.outbox.lock().unwrap();
        if outbox.len() >= OUTBOX_CAPACITY {
            if let Some(dropped) = outbox.pop_front() {
                tracing::warn!("personalizationd outbox full; dropping oldest operation");
                let _ = dropped;
            }
        }
        outbox.push_back(op);
    }

    /// 按顺序补发操作；遇到连接失败立即保留剩余队列，避免乱序/重复。
    fn flush_outbox(&self) {
        loop {
            let Some(op) = ({
                let outbox = self.outbox.lock().unwrap();
                outbox.front().cloned()
            }) else {
                return;
            };
            let response = match &op {
                PendingOp::Record {
                    client_id,
                    event_id,
                    scheme,
                    layer,
                    key,
                    surface,
                    timestamp_ms,
                } => self.with_client("record", |client| {
                    client.record_layer(
                        client_id,
                        *event_id,
                        scheme,
                        *layer,
                        key,
                        surface,
                        *timestamp_ms,
                    )
                }),
                PendingOp::Dismiss {
                    target,
                    scheme,
                    key,
                    surface,
                } => self.with_client("dismiss", |client| {
                    client.dismiss(*target, scheme, key, surface)
                }),
                PendingOp::Forget {
                    target,
                    scheme,
                    key,
                    surface,
                } => self.with_client("forget", |client| {
                    client.forget(*target, scheme, key, surface)
                }),
                PendingOp::Clear { target } => {
                    self.with_client("clear", |client| client.clear(*target))
                }
            };
            match response {
                Ok(Response::Ack {
                    duplicate,
                    generation,
                    ..
                }) => {
                    self.last_daemon_generation
                        .store(generation, Ordering::Release);
                    self.outbox.lock().unwrap().pop_front();
                    if duplicate {
                        tracing::debug!("personalizationd replayed duplicate operation");
                    }
                }
                Ok(Response::Inbox { generation, .. }) => {
                    self.last_daemon_generation
                        .store(generation, Ordering::Release);
                    self.outbox.lock().unwrap().pop_front();
                }
                Ok(Response::Error { message }) => {
                    tracing::warn!("personalizationd operation rejected: {message}");
                    // 服务端明确拒绝的操作不再重试，避免永久卡住队列。
                    self.outbox.lock().unwrap().pop_front();
                }
                Ok(other) => {
                    tracing::warn!("personalizationd operation unexpected response: {other:?}");
                    self.outbox.lock().unwrap().pop_front();
                }
                Err(_) => return,
            }
        }
    }

    fn dismiss(&self, target: Target, scheme: &str, key: &str, surface: &str) -> bool {
        // 先补发旧操作，再直接执行；只有传输失败才入队，保留“是否真的 changed”。
        self.flush_outbox();
        match self.with_client("dismiss", |client| {
            client.dismiss(target, scheme, key, surface)
        }) {
            Ok(Response::Ack {
                changed,
                generation,
                ..
            }) => {
                self.last_daemon_generation
                    .store(generation, Ordering::Release);
                changed
            }
            Ok(Response::Error { message }) => {
                tracing::warn!("personalizationd dismiss rejected: {message}");
                false
            }
            Ok(other) => {
                tracing::warn!("personalizationd dismiss unexpected response: {other:?}");
                false
            }
            Err(_) => {
                self.enqueue(PendingOp::Dismiss {
                    target,
                    scheme: scheme.to_string(),
                    key: key.to_string(),
                    surface: surface.to_string(),
                });
                self.flush_outbox();
                // 入队即接受用户意图；daemon 恢复后按顺序执行。
                true
            }
        }
    }

    fn forget(&self, target: Target, scheme: &str, key: &str, surface: &str) -> bool {
        self.flush_outbox();
        match self.with_client("forget", |client| {
            client.forget(target, scheme, key, surface)
        }) {
            Ok(Response::Ack {
                changed,
                generation,
                ..
            }) => {
                self.last_daemon_generation
                    .store(generation, Ordering::Release);
                changed
            }
            Ok(Response::Error { message }) => {
                tracing::warn!("personalizationd forget rejected: {message}");
                false
            }
            Ok(other) => {
                tracing::warn!("personalizationd forget unexpected response: {other:?}");
                false
            }
            Err(_) => {
                self.enqueue(PendingOp::Forget {
                    target,
                    scheme: scheme.to_string(),
                    key: key.to_string(),
                    surface: surface.to_string(),
                });
                self.flush_outbox();
                true
            }
        }
    }

    fn drain_inbox(&self) -> usize {
        self.flush_outbox();
        self.with_client("drain_inbox", |client| client.drain_inbox())
            .ok()
            .map(|r| response_applied("drain_inbox", r))
            .unwrap_or(0)
    }

    fn clear(&self, target: Target) {
        self.flush_outbox();
        match self.with_client("clear", |client| client.clear(target)) {
            Ok(_) => {}
            Err(_) => {
                self.enqueue(PendingOp::Clear { target });
                self.flush_outbox();
            }
        }
    }

    fn daemon_generation(&self) -> u64 {
        self.last_daemon_generation.load(Ordering::Acquire)
    }

    fn pending_ops_count(&self) -> usize {
        self.outbox.lock().unwrap().len()
    }

    fn is_connected(&self) -> bool {
        self.client.lock().unwrap().is_some()
    }
}

/// History 的远端写 / 本地读组合。
pub struct RemoteInputHistoryService {
    local: Arc<InputHistoryServiceAdapter>,
    rpc: Rpc,
}

impl RemoteInputHistoryService {
    pub fn new(
        local: Arc<InputHistoryServiceAdapter>,
        socket: PathBuf,
        history_dir: Option<PathBuf>,
        habit_dir: Option<PathBuf>,
    ) -> Self {
        local.set_read_only();
        Self {
            local,
            rpc: Rpc::new(socket, history_dir, habit_dir),
        }
    }

    pub fn daemon_generation(&self) -> u64 {
        self.rpc.daemon_generation()
    }

    pub fn pending_ops_count(&self) -> usize {
        self.rpc.pending_ops_count()
    }

    pub fn is_connected(&self) -> bool {
        self.rpc.is_connected()
    }

    pub fn flush_outbox(&self) {
        self.rpc.flush_outbox();
    }

    fn reload(&self) {
        if let Err(err) = self.local.reload_from_disk() {
            log_rpc_error("reload history", err);
        }
    }
}

impl InputHistoryService for RemoteInputHistoryService {
    fn record(&self, key: &str, surface: &str, now_ms: u64) {
        self.record_scoped(InputScheme::FullPinyin, key, surface, now_ms);
    }

    fn set_learning_shuangpin(&self, layout: kernel::protocol::mode::ShuangpinScheme) {
        self.local.set_learning_shuangpin(layout);
    }

    fn record_scoped(&self, scheme: InputScheme, key: &str, surface: &str, now_ms: u64) {
        let tag = self.local.learning_scope(scheme).tag();
        self.rpc
            .record_layer(Target::History, tag, key, surface, now_ms);
        self.reload();
    }

    fn inject(&self, query: &str, candidates: &mut Vec<Candidate>) {
        self.reload();
        self.local.inject(query, candidates);
    }

    fn suggest_prefix_scoped(
        &self,
        scheme: InputScheme,
        query: &str,
        limit: usize,
    ) -> Vec<kernel::protocol::stage::PersonalSuggestion> {
        // 读路径走本地只读快照（daemon 落盘 → reload），不经 RPC。
        self.reload();
        self.local.suggest_prefix_scoped(scheme, query, limit)
    }

    fn inject_scoped(&self, scheme: InputScheme, query: &str, candidates: &mut Vec<Candidate>) {
        self.reload();
        self.local.inject_scoped(scheme, query, candidates);
    }

    fn recent_usage_scoped(
        &self,
        scheme: InputScheme,
        now_ms: u64,
        limit: usize,
    ) -> Vec<RecentUsageSample> {
        self.reload();
        self.local.recent_usage_scoped(scheme, now_ms, limit)
    }

    fn recent_usage_for_scoped(
        &self,
        scheme: InputScheme,
        now_ms: u64,
        surfaces: &[&str],
    ) -> Vec<RecentUsageSample> {
        self.reload();
        self.local.recent_usage_for_scoped(scheme, now_ms, surfaces)
    }

    fn dismiss_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        let tag = self.local.learning_scope(scheme).tag();
        let changed = self.rpc.dismiss(Target::History, tag, key, surface);
        self.reload();
        changed
    }

    fn forget_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        let tag = self.local.learning_scope(scheme).tag();
        let changed = self.rpc.forget(Target::History, tag, key, surface);
        self.reload();
        changed
    }

    fn drain_control_inbox(&self) -> usize {
        let applied = self.rpc.drain_inbox();
        self.reload();
        applied
    }

    fn retrieve_scoped(&self, scheme: InputScheme, query: &str) -> Vec<Candidate> {
        self.reload();
        self.local.retrieve_scoped(scheme, query)
    }

    fn clear(&self) {
        self.rpc.clear(Target::History);
        self.reload();
    }

    fn open_path(&self, _dir: &str) {
        // Profile 路径变化由 PersonalizationService 重新绑定；远端 socket 也随
        // Profile key 重建。单 adapter 原地换目录不在 P2 支持范围。
        tracing::warn!("remote input-history open_path ignored; rebind profile instead");
    }

    fn flush(&self) {
        // daemon 每次写操作同步 flush；这里不触发本地只读 adapter 回写。
    }

    fn len(&self) -> usize {
        self.reload();
        self.local.len()
    }
}

/// Segment Habit 的远端写 / 本地读组合。
pub struct RemoteSegmentHabitService {
    local: Arc<SegmentHabitServiceAdapter>,
    rpc: Rpc,
}

impl RemoteSegmentHabitService {
    pub fn new(
        local: Arc<SegmentHabitServiceAdapter>,
        socket: PathBuf,
        history_dir: Option<PathBuf>,
        habit_dir: Option<PathBuf>,
    ) -> Self {
        local.set_read_only();
        Self {
            local,
            rpc: Rpc::new(socket, history_dir, habit_dir),
        }
    }

    pub fn daemon_generation(&self) -> u64 {
        self.rpc.daemon_generation()
    }

    pub fn pending_ops_count(&self) -> usize {
        self.rpc.pending_ops_count()
    }

    pub fn is_connected(&self) -> bool {
        self.rpc.is_connected()
    }

    pub fn flush_outbox(&self) {
        self.rpc.flush_outbox();
    }

    fn reload(&self) {
        if let Err(err) = self.local.reload_from_disk() {
            log_rpc_error("reload habit", err);
        }
    }
}

impl SegmentHabitService for RemoteSegmentHabitService {
    fn record(&self, key: &str, surface: &str, now_ms: u64) {
        self.record_scoped(InputScheme::FullPinyin, key, surface, now_ms);
    }

    fn set_learning_shuangpin(&self, layout: kernel::protocol::mode::ShuangpinScheme) {
        self.local.set_learning_shuangpin(layout);
    }

    fn record_scoped(&self, scheme: InputScheme, key: &str, surface: &str, now_ms: u64) {
        let tag = self.local.learning_scope(scheme).tag();
        self.rpc
            .record_layer(Target::Habit, tag, key, surface, now_ms);
        self.reload();
    }

    fn touch(&self, _key: &str, _surface: &str, _now_ms: u64) {
        // ADR-0012 R2：槽 0 原样上屏不再刷新 LRU；远端模式同样 no-op。
    }

    fn reorder(&self, key: &str, candidates: &mut Vec<Candidate>) {
        self.reload();
        self.local.reorder(key, candidates);
    }

    fn reorder_scoped(&self, scheme: InputScheme, key: &str, candidates: &mut Vec<Candidate>) {
        self.reload();
        self.local.reorder_scoped(scheme, key, candidates);
    }

    fn reorder_prefixes(&self, raw: &str, candidates: &mut Vec<Candidate>) {
        self.reload();
        self.local.reorder_prefixes(raw, candidates);
    }

    fn reorder_prefixes_scoped(
        &self,
        scheme: InputScheme,
        raw: &str,
        candidates: &mut Vec<Candidate>,
    ) {
        self.reload();
        self.local.reorder_prefixes_scoped(scheme, raw, candidates);
    }

    fn top_surface_scoped(&self, scheme: InputScheme, key: &str) -> Option<String> {
        self.reload();
        self.local.top_surface_scoped(scheme, key)
    }

    fn preference_evidence_scoped(
        &self,
        scheme: InputScheme,
        key: &str,
        surfaces: &[&str],
    ) -> Vec<kernel::protocol::lexical::preference::UserPreferenceEvidence> {
        self.reload();
        self.local.preference_evidence_scoped(scheme, key, surfaces)
    }

    fn dismiss_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        let tag = self.local.learning_scope(scheme).tag();
        let changed = self.rpc.dismiss(Target::Habit, tag, key, surface);
        self.reload();
        changed
    }

    fn forget_scoped(&self, scheme: InputScheme, key: &str, surface: &str) -> bool {
        let tag = self.local.learning_scope(scheme).tag();
        let changed = self.rpc.forget(Target::Habit, tag, key, surface);
        self.reload();
        changed
    }

    fn drain_control_inbox(&self) -> usize {
        let applied = self.rpc.drain_inbox();
        self.reload();
        applied
    }

    fn clear(&self) {
        self.rpc.clear(Target::Habit);
        self.reload();
    }

    fn open_path(&self, _dir: &str) {
        tracing::warn!("remote segment-habit open_path ignored; rebind profile instead");
    }

    fn flush(&self) {
        // daemon 每次写操作同步 flush。
    }

    fn len(&self) -> usize {
        self.reload();
        self.local.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    use auri_personalizationd::{ProfilePaths, Registry, Server};

    struct Daemon {
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
        _root: tempfile::TempDir,
        history_dir: PathBuf,
        habit_dir: PathBuf,
        socket: PathBuf,
    }

    impl Daemon {
        fn start() -> Self {
            let root = tempfile::tempdir().unwrap();
            let history_dir = root.path().join("input_history");
            let habit_dir = root.path().join("segment_habit");
            let socket = root.path().join("run").join("personalization.sock");
            let registry = Arc::new(
                Registry::with_default(ProfilePaths::new(&history_dir, &habit_dir)).unwrap(),
            );
            let server = Server::bind(&socket, registry).unwrap();
            let shutdown = server.shutdown_flag();
            let join = thread::spawn(move || {
                let _ = server.run();
            });
            Self {
                shutdown,
                join: Some(join),
                _root: root,
                history_dir,
                habit_dir,
                socket,
            }
        }
    }

    impl Drop for Daemon {
        fn drop(&mut self) {
            self.shutdown
                .store(true, std::sync::atomic::Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
            let _ = &self.history_dir;
            let _ = &self.habit_dir;
        }
    }

    #[test]
    fn remote_history_writes_and_refreshes_read_cache() {
        let daemon = Daemon::start();
        let local =
            Arc::new(InputHistoryServiceAdapter::open_read_only(&daemon.history_dir).unwrap());
        let remote = RemoteInputHistoryService::new(
            local,
            daemon.socket.clone(),
            Some(daemon.history_dir.clone()),
            Some(daemon.habit_dir.clone()),
        );
        remote.record("nihao", "你好", 1_000);
        let rows = remote.recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].surface, "你好");

        // 另一个只读视图（模拟另一个引擎）也能读到 daemon 的快照。
        let other = InputHistoryServiceAdapter::open_read_only(&daemon.history_dir).unwrap();
        other.reload_from_disk().unwrap();
        assert_eq!(
            other
                .recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8)
                .len(),
            1
        );
    }

    #[test]
    fn two_remote_engines_share_daemon_without_lost_updates() {
        let daemon = Daemon::start();
        let local_a =
            Arc::new(InputHistoryServiceAdapter::open_read_only(&daemon.history_dir).unwrap());
        let local_b =
            Arc::new(InputHistoryServiceAdapter::open_read_only(&daemon.history_dir).unwrap());
        let a = RemoteInputHistoryService::new(
            local_a,
            daemon.socket.clone(),
            Some(daemon.history_dir.clone()),
            Some(daemon.habit_dir.clone()),
        );
        let b = RemoteInputHistoryService::new(
            local_b,
            daemon.socket.clone(),
            Some(daemon.history_dir.clone()),
            Some(daemon.habit_dir.clone()),
        );
        a.record("nihao", "你好", 1_000);
        b.record("nihao", "泥壕", 2_000);
        let surfaces: Vec<_> = b
            .recent_usage_scoped(InputScheme::FullPinyin, 3_000, 8)
            .into_iter()
            .map(|r| r.surface)
            .collect();
        assert!(surfaces.contains(&"你好".to_string()), "{surfaces:?}");
        assert!(surfaces.contains(&"泥壕".to_string()), "{surfaces:?}");
    }

    #[test]
    fn missing_daemon_keeps_engine_read_only_without_local_write() {
        let root = tempfile::tempdir().unwrap();
        let history_dir = root.path().join("history");
        let local = Arc::new(InputHistoryServiceAdapter::open_read_only(&history_dir).unwrap());
        let remote = RemoteInputHistoryService::new(
            local,
            root.path().join("missing.sock"),
            Some(history_dir.clone()),
            Some(root.path().join("habit")),
        );
        remote.record("nihao", "你好", 1_000);
        assert!(remote
            .recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8)
            .is_empty());
        // 不自动回退本地 writer：文件最多是空快照，不得出现这次提交。
        let reader = InputHistoryServiceAdapter::open_read_only(&history_dir).unwrap();
        reader.reload_from_disk().unwrap();
        assert!(reader
            .recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8)
            .is_empty());
    }

    #[test]
    fn outbox_replays_events_after_daemon_starts() {
        let root = tempfile::tempdir().unwrap();
        let history_dir = root.path().join("input_history");
        let habit_dir = root.path().join("segment_habit");
        let socket = root.path().join("run").join("personalization.sock");
        let local = Arc::new(InputHistoryServiceAdapter::open_read_only(&history_dir).unwrap());
        let remote = RemoteInputHistoryService::new(
            local,
            socket.clone(),
            Some(history_dir.clone()),
            Some(habit_dir.clone()),
        );
        // daemon 未启动：两条进入有界 outbox。
        remote.record("nihao", "你好", 1_000);
        remote.record("nihao", "泥壕", 2_000);

        let registry =
            Arc::new(Registry::with_default(ProfilePaths::new(&history_dir, &habit_dir)).unwrap());
        let server = Server::bind(&socket, registry).unwrap();
        let shutdown = server.shutdown_flag();
        let join = thread::spawn(move || {
            let _ = server.run();
        });

        // 下一个事件触发重连，并先补发队列中的两条，再发当前事件。
        remote.record("nihao", "你号", 3_000);
        // 补发可靠性边界：单次 flush 受 client 500ms 超时约束，负载下某条 RPC
        // 超时即中断、剩余操作留在队列等下一次 flush（读路径不 flush，只 reload
        // 本地文件）。如同生产中下一条提交会再次触发补发，这里轮询“flush + 读”
        // 至三条齐全（超时才失败），服务端按 (client_id,event_id) 去重保证不重复。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let surfaces: Vec<_> = loop {
            remote.flush_outbox();
            let rows = remote.recent_usage_scoped(InputScheme::FullPinyin, 4_000, 8);
            let surfaces: Vec<_> = rows.into_iter().map(|r| r.surface).collect();
            if ["你好", "泥壕", "你号"]
                .iter()
                .all(|want| surfaces.iter().any(|s| s == want))
            {
                break surfaces;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "补发后 10s 内三条仍未齐全: {surfaces:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };

        shutdown.store(true, std::sync::atomic::Ordering::Release);
        join.join().unwrap();
    }

    #[test]
    fn remote_habit_records_and_reorders_from_shared_daemon() {
        use kernel::foundation::candidate::CandidateSource;

        let daemon = Daemon::start();
        let local =
            Arc::new(SegmentHabitServiceAdapter::open_read_only(&daemon.habit_dir).unwrap());
        let remote = RemoteSegmentHabitService::new(
            local,
            daemon.socket.clone(),
            Some(daemon.history_dir.clone()),
            Some(daemon.habit_dir.clone()),
        );
        remote.record("nihao", "泥壕", 1_000);
        let mut candidates = vec![
            Candidate::new("你好".to_string(), 2.0, CandidateSource::Viterbi, 1),
            Candidate::new("泥壕".to_string(), 1.0, CandidateSource::Viterbi, 1),
        ];
        remote.reorder("nihao", &mut candidates);
        assert_eq!(candidates[0].text, "泥壕");
        assert_eq!(remote.len(), 1);
        let evidence =
            remote.preference_evidence_scoped(InputScheme::FullPinyin, "nihao", &["你好", "泥壕"]);
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].surface, "泥壕");
        assert_eq!(
            evidence[0].preference_kind,
            kernel::protocol::lexical::preference::PreferenceKind::Preferred
        );
        assert!(remote.dismiss_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert!(remote.forget_scoped(InputScheme::FullPinyin, "nihao", "泥壕"));
        assert_eq!(remote.len(), 0);
    }

    #[test]
    fn remote_history_forget_and_clear_are_applied_by_daemon() {
        let daemon = Daemon::start();
        let local =
            Arc::new(InputHistoryServiceAdapter::open_read_only(&daemon.history_dir).unwrap());
        let remote = RemoteInputHistoryService::new(
            local,
            daemon.socket.clone(),
            Some(daemon.history_dir.clone()),
            Some(daemon.habit_dir.clone()),
        );
        remote.record("nihao", "你好", 1_000);
        assert!(remote.forget_scoped(InputScheme::FullPinyin, "nihao", "你好"));
        assert!(remote
            .recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8)
            .is_empty());

        remote.record("nihao", "泥壕", 3_000);
        remote.clear();
        assert!(remote
            .recent_usage_scoped(InputScheme::FullPinyin, 4_000, 8)
            .is_empty());
        assert!(!daemon.history_dir.join("history.bin").is_file());
    }

    #[test]
    fn remote_drain_inbox_is_applied_by_daemon() {
        let daemon = Daemon::start();
        let local =
            Arc::new(InputHistoryServiceAdapter::open_read_only(&daemon.history_dir).unwrap());
        let remote = RemoteInputHistoryService::new(
            local,
            daemon.socket.clone(),
            Some(daemon.history_dir.clone()),
            Some(daemon.habit_dir.clone()),
        );
        remote.record("nihao", "你好", 1_000);
        let inbox = daemon.history_dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join("1.tsv"), "forget\tfull\tnihao\t你好\n").unwrap();
        assert_eq!(remote.drain_control_inbox(), 1);
        assert!(remote
            .recent_usage_scoped(InputScheme::FullPinyin, 2_000, 8)
            .is_empty());
    }

    #[test]
    fn test_unavailable_daemon_input_unaffected_read_only_cache() {
        // 验证 1 & 2：服务不可用时，按键输入与读取零阻塞，学习操作安全进入 outbox
        let root = tempfile::tempdir().unwrap();
        let history_dir = root.path().join("history");
        let local = Arc::new(InputHistoryServiceAdapter::open_read_only(&history_dir).unwrap());
        let remote = RemoteInputHistoryService::new(
            local,
            root.path().join("nonexistent_daemon.sock"),
            Some(history_dir.clone()),
            Some(root.path().join("habit")),
        );

        // 1. 尝试写操作：不会 panic、不会阻塞，安全记录入 outbox
        assert_eq!(remote.pending_ops_count(), 0);
        remote.record("shuru", "输入", 1000);
        assert_eq!(remote.pending_ops_count(), 1, "未送达操作必须排队在 outbox");

        // 2. 读操作：按键热路径纯本地读取，不走 IPC，完全正常
        let samples = remote.recent_usage_scoped(InputScheme::FullPinyin, 2000, 8);
        assert!(samples.is_empty());
    }

    #[test]
    fn test_idempotency_duplicate_events_acknowledged_without_double_learning() {
        // 验证 3：重复发送幂等性，不造成重复学习
        let daemon = Daemon::start();
        // 生产默认 500ms 超时防止卡死输入线程；这里测的是幂等语义，CI 负载下
        // 首次落盘可能 >500ms，用宽松超时避免偶发 WouldBlock。
        let mut client = auri_personalizationd::Client::connect_with_timeout(
            &daemon.socket,
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let hello = client
            .hello_with_profile(
                "client-1",
                Some(daemon.history_dir.as_path()),
                Some(daemon.habit_dir.as_path()),
            )
            .unwrap();
        assert!(matches!(
            hello,
            auri_personalizationd::Response::Hello { .. }
        ));

        // 首次发送事件 42
        let resp1 = client
            .record_layer(
                "client-1",
                42,
                auri_personalizationd::scheme_tag(InputScheme::FullPinyin),
                auri_personalizationd::Target::History,
                "chongfu",
                "重复",
                1000,
            )
            .unwrap();
        assert_eq!(
            resp1,
            auri_personalizationd::Response::Ack {
                changed: true,
                duplicate: false,
                generation: 1
            }
        );

        // 重复发送同一事件 42
        let resp2 = client
            .record_layer(
                "client-1",
                42,
                auri_personalizationd::scheme_tag(InputScheme::FullPinyin),
                auri_personalizationd::Target::History,
                "chongfu",
                "重复",
                1000,
            )
            .unwrap();
        assert_eq!(
            resp2,
            auri_personalizationd::Response::Ack {
                changed: false,
                duplicate: true,
                generation: 1
            }
        );
    }

    #[test]
    fn test_daemon_restart_generation_confirmation() {
        // 验证 5：快照代次确认
        let daemon = Daemon::start();
        let local =
            Arc::new(InputHistoryServiceAdapter::open_read_only(&daemon.history_dir).unwrap());
        let remote = RemoteInputHistoryService::new(
            local,
            daemon.socket.clone(),
            Some(daemon.history_dir.clone()),
            Some(daemon.habit_dir.clone()),
        );

        assert_eq!(remote.daemon_generation(), 0);
        remote.record("daici", "代次", 1000);
        assert_eq!(remote.daemon_generation(), 1);

        remote.record("gengxin", "更新", 2000);
        assert_eq!(remote.daemon_generation(), 2);
    }
}
