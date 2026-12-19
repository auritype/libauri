//! Per-UID personalization daemon.
//!
//! Linux 服务器桌面允许多个用户同时登录；不同 UID 的 HOME/XDG_RUNTIME_DIR
//! 天然隔离。真正共享同一 Profile 的是**同一 UID 的多个会话**。本服务按
//! UID 运行一个实例，独占 History/Habit store，所有 engine 通过 Unix socket
//! 提交 LearningEvent，从而只有一个 writer。
//!
//! 首版协议是 JSON Lines：一行一个 [`Request`]，一行一个 [`Response`]。
//! 复杂/热路径（recent usage cache、事件批量、断线补发）在 P2 接入引擎时再优化。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use auri_input_history::{InputHistoryStore, RecentUsage};
use auri_persist::WriteLock;
use auri_protocol::identity::{parse_learning_scheme, split_storage_key, LearningScheme};
use auri_protocol::InputScheme;
use auri_segment_habit::SegmentHabitStore;
use kernel::runtime::learning::{LearningAction, LearningEvent};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

pub fn current_uid() -> u32 {
    unsafe { libc::geteuid() }
}
const MAX_REQUEST_LINE: usize = 1 << 20;
const EVENT_MEMO_CAPACITY: usize = 4_096;
/// 去重窗口保留时长；过期记录在启动/停机/压缩时清理。
const EVENT_MEMO_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const EVENT_LOG_FILENAME: &str = "events.log";
/// 每条去重记录：key_id(8) + timestamp_ms(8) + HMAC-SHA256 digest(32)。
const EVENT_RECORD_LEN: usize = 48;
const EVENT_KEY_LEN: usize = 32;
/// 去重日志的 key 会落盘；限制 client_id 长度，避免单条日志过大。
const MAX_CLIENT_ID_BYTES: usize = 128;
/// 单 daemon 的最大并发客户端连接数（引擎通常 2 条/session + 设置页）。
const MAX_CONNECTIONS: usize = 128;
/// 首个 Hello 必须在这个窗口内到达，避免半开连接长期占线程。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 运行中定期清理过期去重日志；正常停机和启动也会清理。
const EVENT_CLEANUP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// 客户端不读响应时不能让服务端线程永久阻塞。
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Hello {
        protocol_version: u32,
        client_id: String,
        /// P2：引擎可声明自己的 Profile 路径；daemon 只接受与自身绑定路径一致。
        #[serde(default)]
        history_dir: Option<String>,
        #[serde(default)]
        habit_dir: Option<String>,
    },
    /// 引擎已完成 LearningEvent 投影判定，只要求写指定层。P2 远端 adapter 使用。
    RecordLayer {
        client_id: String,
        event_id: u64,
        scheme: String,
        layer: Target,
        input_key: String,
        surface: String,
        timestamp_ms: u64,
    },
    Record {
        client_id: String,
        event_id: u64,
        scheme: String,
        action: LearningActionWire,
        input_key: Option<String>,
        surface: String,
        selected_rank: Option<u16>,
        displaced_top1: Option<String>,
        #[serde(default = "default_true")]
        learning_allowed: bool,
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
    Pin {
        scheme: String,
        key: String,
        surface: String,
    },
    Unpin {
        scheme: String,
        key: String,
        surface: String,
    },
    Recent {
        scheme: String,
        #[serde(default)]
        now_ms: u64,
        #[serde(default = "default_recent_limit")]
        limit: usize,
        #[serde(default)]
        surfaces: Vec<String>,
    },
    List {
        target: Target,
        #[serde(default)]
        offset: usize,
        #[serde(default = "default_list_limit")]
        limit: usize,
    },
    DrainInbox,
    Clear {
        target: Target,
    },
    Flush,
    Ping,
}

fn default_true() -> bool {
    true
}

fn default_recent_limit() -> usize {
    16
}

fn default_list_limit() -> usize {
    500
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LearningActionWire {
    Commit,
    ComposeWord,
    ClausePrefix,
    PrefixCompletion,
    GhostAdoption,
}

impl From<LearningActionWire> for LearningAction {
    fn from(value: LearningActionWire) -> Self {
        match value {
            LearningActionWire::Commit => LearningAction::Commit,
            LearningActionWire::ComposeWord => LearningAction::ComposeWord,
            LearningActionWire::ClausePrefix => LearningAction::ClausePrefix,
            LearningActionWire::PrefixCompletion => LearningAction::PrefixCompletion,
            LearningActionWire::GhostAdoption => LearningAction::GhostAdoption,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    History,
    Habit,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Hello {
        protocol_version: u32,
        uid: u32,
        generation: u64,
        history_len: usize,
        habit_len: usize,
    },
    Ack {
        changed: bool,
        duplicate: bool,
        generation: u64,
    },
    Recent {
        generation: u64,
        samples: Vec<RecentRow>,
    },
    Entries {
        generation: u64,
        total: usize,
        rows: Vec<EntryRow>,
    },
    Inbox {
        applied: usize,
        generation: u64,
    },
    Pong,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EntryRow {
    pub scheme: String,
    pub key: String,
    pub surface: String,
    pub count: u32,
    pub last_at: u64,
    pub state: bool,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecentRow {
    pub key: String,
    pub surface: String,
    pub score: f32,
    pub last_committed_at: u64,
    pub commit_count: u32,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct ProfilePaths {
    pub history_dir: PathBuf,
    pub habit_dir: PathBuf,
}

impl ProfilePaths {
    pub fn new(history_dir: impl Into<PathBuf>, habit_dir: impl Into<PathBuf>) -> Self {
        Self {
            history_dir: history_dir.into(),
            habit_dir: habit_dir.into(),
        }
    }
}

/// `(client_id, event_id)` 去重窗口的持久化日志。
///
/// 隐私：磁盘上不保存 `client_id` 原文，只保存 per-profile 随机密钥计算的
/// HMAC-SHA256 摘要、时间戳和 key_id。密钥在 `events.key`（0600），日志在
/// `events.log`（0600）；密钥丢失/轮换时旧记录因 key_id 不匹配被丢弃。
///
/// 存储：最多保留 [`EVENT_MEMO_CAPACITY`] 条，超过 2 倍容量时压缩；超过
/// [`EVENT_MEMO_TTL_MS`] 的记录在启动、停机、每小时和下一次写入时清理。
#[derive(Clone, Copy)]
struct EventEntry {
    digest: [u8; 32],
    timestamp_ms: u64,
}

struct EventMemo {
    path: PathBuf,
    file: File,
    key: [u8; EVENT_KEY_LEN],
    key_id: [u8; 8],
    queue: VecDeque<EventEntry>,
    set: HashSet<[u8; 32]>,
    capacity: usize,
    ttl_ms: u64,
    records_on_disk: u64,
}

impl EventMemo {
    fn open(path: PathBuf, capacity: usize) -> io::Result<Self> {
        Self::open_with_ttl(path, capacity, EVENT_MEMO_TTL_MS)
    }

    fn open_with_ttl(path: PathBuf, capacity: usize, ttl_ms: u64) -> io::Result<Self> {
        let capacity = capacity.max(1);
        let (key, key_rotated) = load_or_create_key(&path.with_extension("key"))?;
        let key_id = event_key_id(&key);
        let mut queue = VecDeque::new();
        let mut set = HashSet::new();
        let mut records_on_disk = 0u64;
        let mut needs_compact = key_rotated;
        if !key_rotated {
            if let Ok(meta) = std::fs::metadata(&path) {
                let len = meta.len();
                records_on_disk = len / EVENT_RECORD_LEN as u64;
                if len % EVENT_RECORD_LEN as u64 != 0 {
                    needs_compact = true;
                }
                // 只回读尾部最多 2 倍容量，异常大的日志不会整体进内存。
                let keep_records = (capacity as u64).saturating_mul(2);
                let start_record = records_on_disk.saturating_sub(keep_records);
                if start_record > 0 {
                    needs_compact = true;
                }
                let mut file = File::open(&path)?;
                file.seek(SeekFrom::Start(start_record * EVENT_RECORD_LEN as u64))?;
                let mut raw = Vec::new();
                file.read_to_end(&mut raw)?;
                let now = current_time_ms();
                let (records, remainder) = raw.as_chunks::<EVENT_RECORD_LEN>();
                for chunk in records {
                    let stored_key_id: [u8; 8] = chunk[0..8].try_into().expect("8-byte key id");
                    let timestamp_ms =
                        u64::from_le_bytes(chunk[8..16].try_into().expect("8-byte timestamp"));
                    let mut digest = [0u8; 32];
                    digest.copy_from_slice(&chunk[16..EVENT_RECORD_LEN]);
                    if stored_key_id != key_id {
                        needs_compact = true;
                        continue;
                    }
                    if now.saturating_sub(timestamp_ms) > ttl_ms {
                        needs_compact = true;
                        continue;
                    }
                    if !set.insert(digest) {
                        needs_compact = true;
                        continue;
                    }
                    queue.push_back(EventEntry {
                        digest,
                        timestamp_ms,
                    });
                    while queue.len() > capacity {
                        if let Some(old) = queue.pop_front() {
                            set.remove(&old.digest);
                        }
                        needs_compact = true;
                    }
                }
                if !remainder.is_empty() {
                    needs_compact = true;
                }
            }
        }
        let file = Self::open_append(&path)?;
        let mut memo = Self {
            path,
            file,
            key,
            key_id,
            queue,
            set,
            capacity,
            ttl_ms,
            records_on_disk,
        };
        if needs_compact {
            memo.compact()?;
        }
        Ok(memo)
    }

    fn open_append(path: &Path) -> io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(path)?;
        #[cfg(unix)]
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(file)
    }

    fn digest(&self, client_id: &str, event_id: u64) -> [u8; 32] {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC-SHA256 accepts any key length");
        mac.update(&(client_id.len() as u32).to_le_bytes());
        mac.update(client_id.as_bytes());
        mac.update(&event_id.to_le_bytes());
        let out = mac.finalize().into_bytes();
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&out);
        digest
    }

    #[cfg(test)]
    fn contains(&self, client_id: &str, event_id: u64) -> bool {
        self.set.contains(&self.digest(client_id, event_id))
    }

    /// 先落去重日志再应用事件：重启后的 outbox 重放不会重复计数。
    /// 崩溃窗口内可能“已记去重但 store 未落盘”，这是派生学习缓存的
    /// 可接受取舍（与 flush 失败时一致，不重复优先于不丢失）。
    fn mark(&mut self, client_id: &str, event_id: u64) -> io::Result<bool> {
        self.mark_at(client_id, event_id, current_time_ms())
    }

    fn mark_at(&mut self, client_id: &str, event_id: u64, now: u64) -> io::Result<bool> {
        let digest = self.digest(client_id, event_id);
        if self.set.contains(&digest) {
            return Ok(false);
        }
        let pruned = self.prune_front(now);
        if let Err(err) = self.append(digest, now) {
            // 写失败可能留下半条记录；用已知良好的内存窗口重写日志。
            let _ = self.compact_at(now);
            return Err(err);
        }
        self.set.insert(digest);
        self.queue.push_back(EventEntry {
            digest,
            timestamp_ms: now,
        });
        while self.queue.len() > self.capacity {
            if let Some(old) = self.queue.pop_front() {
                self.set.remove(&old.digest);
            }
        }
        if pruned > 0 || self.records_on_disk > self.capacity.saturating_mul(2) as u64 {
            // 压缩失败不能让已经成功 append 的事件变成“未记录”；日志仍可继续追加。
            if let Err(err) = self.compact_at(now) {
                eprintln!("personalizationd: event memo compact failed: {err}");
            }
        }
        Ok(true)
    }

    fn append(&mut self, digest: [u8; 32], timestamp_ms: u64) -> io::Result<()> {
        let mut record = [0u8; EVENT_RECORD_LEN];
        record[0..8].copy_from_slice(&self.key_id);
        record[8..16].copy_from_slice(&timestamp_ms.to_le_bytes());
        record[16..EVENT_RECORD_LEN].copy_from_slice(&digest);
        self.file.write_all(&record)?;
        self.file.sync_data()?;
        self.records_on_disk = self.records_on_disk.saturating_add(1);
        Ok(())
    }

    fn prune_front(&mut self, now: u64) -> usize {
        let mut removed = 0;
        loop {
            let expired = self
                .queue
                .front()
                .map(|front| now.saturating_sub(front.timestamp_ms) > self.ttl_ms)
                .unwrap_or(false);
            if !expired {
                break;
            }
            if let Some(old) = self.queue.pop_front() {
                self.set.remove(&old.digest);
                removed += 1;
            }
        }
        removed
    }

    fn prune_all(&mut self, now: u64) -> usize {
        let before = self.queue.len();
        self.queue
            .retain(|entry| now.saturating_sub(entry.timestamp_ms) <= self.ttl_ms);
        if before != self.queue.len() {
            self.set = self.queue.iter().map(|entry| entry.digest).collect();
        }
        before - self.queue.len()
    }

    /// 停机/启动时清理过期记录并压回容量内。
    fn cleanup(&mut self) -> io::Result<()> {
        self.cleanup_at(current_time_ms())
    }

    fn cleanup_at(&mut self, now: u64) -> io::Result<()> {
        let pruned = self.prune_all(now);
        if pruned > 0 || self.records_on_disk > self.capacity as u64 {
            self.compact_at(now)?;
        }
        Ok(())
    }

    fn compact(&mut self) -> io::Result<()> {
        self.compact_at(current_time_ms())
    }

    fn compact_at(&mut self, now: u64) -> io::Result<()> {
        // 压缩时顺带清理 TTL 过期项（包括时钟回拨留下的非队首过期项）。
        self.prune_all(now);
        let tmp = self.path.with_extension("log.tmp");
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        for entry in &self.queue {
            let mut record = [0u8; EVENT_RECORD_LEN];
            record[0..8].copy_from_slice(&self.key_id);
            record[8..16].copy_from_slice(&entry.timestamp_ms.to_le_bytes());
            record[16..EVENT_RECORD_LEN].copy_from_slice(&entry.digest);
            file.write_all(&record)?;
        }
        file.sync_all()?;
        #[cfg(unix)]
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        drop(file);
        // 先打开新 inode 再 rename：rename 失败时旧 append 句柄仍有效；
        // rename 成功后句柄跟着 inode 走，避免“已 rename 但重开失败”的窗口。
        let new_file = Self::open_append(&tmp)?;
        std::fs::rename(&tmp, &self.path)?;
        self.file = new_file;
        self.records_on_disk = self.queue.len() as u64;
        Ok(())
    }
}

/// 每 Profile 一把随机 HMAC key；与日志一起放在 0700 Profile 目录、0600 权限。
fn load_or_create_key(path: &Path) -> io::Result<([u8; EVENT_KEY_LEN], bool)> {
    let existing_len = match std::fs::metadata(path) {
        Ok(meta) => Some(meta.len()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    if existing_len == Some(EVENT_KEY_LEN as u64) {
        let raw = std::fs::read(path)?;
        if raw.len() == EVENT_KEY_LEN {
            let mut key = [0u8; EVENT_KEY_LEN];
            key.copy_from_slice(&raw);
            #[cfg(unix)]
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            return Ok((key, false));
        }
    }
    // 缺失/长度异常/读取竞态失败：生成新 key，旧日志通过 key_id 识别后丢弃。
    let key = random_key()?;
    write_key(path, &key)?;
    Ok((key, true))
}

fn random_key() -> io::Result<[u8; EVENT_KEY_LEN]> {
    let mut file = File::open("/dev/urandom")?;
    let mut key = [0u8; EVENT_KEY_LEN];
    file.read_exact(&mut key)?;
    Ok(key)
}

fn write_key(path: &Path, key: &[u8; EVENT_KEY_LEN]) -> io::Result<()> {
    let tmp = path.with_extension("key.tmp");
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(key)?;
    file.sync_all()?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    drop(file);
    std::fs::rename(&tmp, path)?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

fn event_key_id(key: &[u8; EVENT_KEY_LEN]) -> [u8; 8] {
    let mut hasher = Sha256::new();
    hasher.update(b"auritype-event-key-id-v1");
    hasher.update(key);
    let out = hasher.finalize();
    let mut id = [0u8; 8];
    id.copy_from_slice(&out[..8]);
    id
}

struct Inner {
    history: InputHistoryStore,
    habit: SegmentHabitStore,
    generation: u64,
    events: EventMemo,
}

/// 单 UID、单 Profile 的 writer。所有方法通过内部 mutex 串行化。
pub struct Service {
    paths: ProfilePaths,
    /// 同一 Profile 只允许一个 daemon；第二个实例 fail fast，避免两个 writer。
    /// History/Habit 目录各一把锁：只共享其中一侧的 Profile 也必须互斥。
    _profile_locks: Vec<WriteLock>,
    inner: Mutex<Inner>,
    uid: u32,
}

impl Service {
    pub fn open(paths: ProfilePaths) -> io::Result<Self> {
        std::fs::create_dir_all(&paths.history_dir)?;
        std::fs::create_dir_all(&paths.habit_dir)?;
        // 用 canonical path 比较/加锁：symlink、尾斜杠或 `..` 的别名不能绕过互斥。
        let history_dir = std::fs::canonicalize(&paths.history_dir)?;
        let habit_dir = std::fs::canonicalize(&paths.habit_dir)?;
        let mut profile_locks = Vec::new();
        profile_locks.push(WriteLock::try_acquire(
            &history_dir.join(".personalization"),
        )?);
        if habit_dir != history_dir {
            profile_locks.push(WriteLock::try_acquire(&habit_dir.join(".personalization"))?);
        }

        let mut history =
            InputHistoryStore::open(&paths.history_dir, auri_input_history::DEFAULT_CAPACITY)?;
        let mut habit =
            SegmentHabitStore::open(&paths.habit_dir, auri_segment_habit::DEFAULT_CAPACITY)?;
        // 启动时消费设置页在 daemon 未运行时留下的请求（含 clear）。
        let pending = history.drain_inbox().unwrap_or(0) + habit.drain_inbox().unwrap_or(0);
        if pending > 0 {
            let _ = flush_both(&history, &habit);
        }
        let events = EventMemo::open(
            paths.history_dir.join(EVENT_LOG_FILENAME),
            EVENT_MEMO_CAPACITY,
        )?;
        Ok(Self {
            paths,
            _profile_locks: profile_locks,
            inner: Mutex::new(Inner {
                history,
                habit,
                generation: 0,
                events,
            }),
            uid: current_uid(),
        })
    }

    pub fn paths(&self) -> &ProfilePaths {
        &self.paths
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// 停机 / ExecStop：把各 store 再刷一次盘（写路径已同步 flush，这里兜底）。
    pub fn flush_now(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        flush_both(&inner.history, &inner.habit)?;
        // 停机时顺手清理过期去重记录，避免把无用的哈希元数据留在盘上。
        inner.events.cleanup()
    }

    fn cleanup_events(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.events.cleanup()
    }

    pub fn handle(&self, request: Request) -> Response {
        let mut inner = self.inner.lock().unwrap();
        match request {
            Request::Hello {
                protocol_version,
                client_id: _,
                history_dir,
                habit_dir,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Response::Error {
                        message: format!(
                            "unsupported protocol version {protocol_version} (want {PROTOCOL_VERSION})"
                        ),
                    };
                }
                if let Some(dir) = history_dir {
                    if PathBuf::from(dir) != self.paths.history_dir {
                        return Response::Error {
                            message: format!(
                                "history profile mismatch: daemon={}",
                                self.paths.history_dir.display()
                            ),
                        };
                    }
                }
                if let Some(dir) = habit_dir {
                    if PathBuf::from(dir) != self.paths.habit_dir {
                        return Response::Error {
                            message: format!(
                                "habit profile mismatch: daemon={}",
                                self.paths.habit_dir.display()
                            ),
                        };
                    }
                }
                Response::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    uid: self.uid,
                    generation: inner.generation,
                    history_len: inner.history.len(),
                    habit_len: inner.habit.len(),
                }
            }
            Request::Ping => Response::Pong,
            Request::RecordLayer {
                client_id,
                event_id,
                scheme,
                layer,
                input_key,
                surface,
                timestamp_ms,
            } => {
                if client_id.is_empty() || event_id == 0 {
                    return Response::Error {
                        message: "client_id/event_id required".into(),
                    };
                }
                if client_id.len() > MAX_CLIENT_ID_BYTES {
                    return Response::Error {
                        message: format!("client_id too long (max {MAX_CLIENT_ID_BYTES} bytes)"),
                    };
                }
                let Some(scheme) = scheme_from_tag(&scheme) else {
                    return Response::Error {
                        message: format!("unknown scheme '{scheme}'"),
                    };
                };
                if input_key.is_empty() || surface.is_empty() {
                    return Response::Error {
                        message: "input_key/surface required".into(),
                    };
                }
                match inner.mark_event(&client_id, event_id) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Response::Ack {
                            changed: false,
                            duplicate: true,
                            generation: inner.generation,
                        };
                    }
                    Err(err) => {
                        return Response::Error {
                            message: format!("dedupe log failed: {err}"),
                        };
                    }
                }
                match layer {
                    Target::History => {
                        inner
                            .history
                            .record_scoped(scheme, &input_key, &surface, timestamp_ms);
                    }
                    Target::Habit => {
                        inner
                            .habit
                            .record_scoped(scheme, &input_key, &surface, timestamp_ms);
                    }
                }
                if let Err(err) = flush_both(&inner.history, &inner.habit) {
                    return Response::Error {
                        message: format!("flush failed: {err}"),
                    };
                }
                inner.generation = inner.generation.wrapping_add(1);
                Response::Ack {
                    changed: true,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
            Request::Record {
                client_id,
                event_id,
                scheme,
                action,
                input_key,
                surface,
                selected_rank,
                displaced_top1,
                learning_allowed,
                timestamp_ms,
            } => {
                if client_id.is_empty() || event_id == 0 {
                    return Response::Error {
                        message: "client_id/event_id required".into(),
                    };
                }
                if client_id.len() > MAX_CLIENT_ID_BYTES {
                    return Response::Error {
                        message: format!("client_id too long (max {MAX_CLIENT_ID_BYTES} bytes)"),
                    };
                }
                let Some(scope) = scheme_from_tag(&scheme) else {
                    return Response::Error {
                        message: format!("unknown scheme '{scheme}'"),
                    };
                };
                if surface.is_empty() || input_key.as_deref().unwrap_or("").is_empty() {
                    return Response::Error {
                        message: "input_key/surface required".into(),
                    };
                }
                match inner.mark_event(&client_id, event_id) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Response::Ack {
                            changed: false,
                            duplicate: true,
                            generation: inner.generation,
                        };
                    }
                    Err(err) => {
                        return Response::Error {
                            message: format!("dedupe log failed: {err}"),
                        };
                    }
                }

                let event = LearningEvent {
                    event_id,
                    scheme: scope.scheme,
                    action: action.into(),
                    input_key,
                    surface,
                    selected_rank,
                    displaced_top1,
                    learning_allowed,
                    timestamp_ms,
                };
                let projections = event.projections();
                let Some(key) = event.input_key.as_deref() else {
                    return Response::Ack {
                        changed: false,
                        duplicate: false,
                        generation: inner.generation,
                    };
                };
                if projections.history {
                    inner
                        .history
                        .record_scoped(scope, key, &event.surface, event.timestamp_ms);
                }
                if projections.habit {
                    inner
                        .habit
                        .record_scoped(scope, key, &event.surface, event.timestamp_ms);
                }
                let changed = projections.history || projections.habit;
                if changed {
                    if let Err(err) = flush_both(&inner.history, &inner.habit) {
                        return Response::Error {
                            message: format!("flush failed: {err}"),
                        };
                    }
                    inner.generation = inner.generation.wrapping_add(1);
                }
                Response::Ack {
                    changed,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
            Request::Dismiss {
                target,
                scheme,
                key,
                surface,
            } => {
                let Some(scheme) = scheme_from_tag(&scheme) else {
                    return Response::Error {
                        message: format!("unknown scheme '{scheme}'"),
                    };
                };
                let changed = match target {
                    Target::History => inner.history.dismiss_scoped(scheme, &key, &surface),
                    Target::Habit => inner.habit.dismiss_scoped(scheme, &key, &surface),
                };
                if changed {
                    if let Err(err) = flush_both(&inner.history, &inner.habit) {
                        return Response::Error {
                            message: format!("flush failed: {err}"),
                        };
                    }
                    inner.generation = inner.generation.wrapping_add(1);
                }
                Response::Ack {
                    changed,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
            Request::Forget {
                target,
                scheme,
                key,
                surface,
            } => {
                let Some(scheme) = scheme_from_tag(&scheme) else {
                    return Response::Error {
                        message: format!("unknown scheme '{scheme}'"),
                    };
                };
                let changed = match target {
                    Target::History => inner.history.forget_scoped(scheme, &key, &surface),
                    Target::Habit => inner.habit.forget_scoped(scheme, &key, &surface),
                };
                if changed {
                    if let Err(err) = flush_both(&inner.history, &inner.habit) {
                        return Response::Error {
                            message: format!("flush failed: {err}"),
                        };
                    }
                    inner.generation = inner.generation.wrapping_add(1);
                }
                Response::Ack {
                    changed,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
            Request::Pin {
                scheme,
                key,
                surface,
            } => {
                let Some(scheme) = scheme_from_tag(&scheme) else {
                    return Response::Error {
                        message: format!("unknown scheme '{scheme}'"),
                    };
                };
                let changed = inner.habit.pin_scoped(scheme, &key, &surface);
                if changed {
                    if let Err(err) = flush_both(&inner.history, &inner.habit) {
                        return Response::Error {
                            message: format!("flush failed: {err}"),
                        };
                    }
                    inner.generation = inner.generation.wrapping_add(1);
                }
                Response::Ack {
                    changed,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
            Request::Unpin {
                scheme,
                key,
                surface,
            } => {
                let Some(scheme) = scheme_from_tag(&scheme) else {
                    return Response::Error {
                        message: format!("unknown scheme '{scheme}'"),
                    };
                };
                let changed = inner.habit.unpin_scoped(scheme, &key, &surface);
                if changed {
                    if let Err(err) = flush_both(&inner.history, &inner.habit) {
                        return Response::Error {
                            message: format!("flush failed: {err}"),
                        };
                    }
                    inner.generation = inner.generation.wrapping_add(1);
                }
                Response::Ack {
                    changed,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
            Request::Recent {
                scheme,
                now_ms,
                limit,
                surfaces,
            } => {
                let Some(scheme) = scheme_from_tag(&scheme) else {
                    return Response::Error {
                        message: format!("unknown scheme '{scheme}'"),
                    };
                };
                let now = if now_ms == 0 {
                    current_time_ms()
                } else {
                    now_ms
                };
                let limit = limit.clamp(1, 256);
                let allowed: HashSet<&str> = surfaces.iter().map(String::as_str).collect();
                // 有 surface 过滤时必须先扫描完再截断：只取 top-N 再过滤会让
                // 排名靠后的匹配项被误丢。无过滤时保持原来的 limit 快速路径。
                let scan_limit = if allowed.is_empty() {
                    limit
                } else {
                    inner.history.len().max(limit)
                };
                let samples = inner
                    .history
                    .recent_usage_scoped(scheme, now, scan_limit)
                    .into_iter()
                    .filter(|row| allowed.is_empty() || allowed.contains(row.surface.as_str()))
                    .take(limit)
                    .map(recent_row)
                    .collect();
                Response::Recent {
                    generation: inner.generation,
                    samples,
                }
            }
            Request::List {
                target,
                offset,
                limit,
            } => {
                let limit = if limit == 0 {
                    500
                } else {
                    limit.clamp(1, 1_000)
                };
                let (total, rows) = match target {
                    Target::History => {
                        let all = inner.history.snapshot_entries();
                        let total = all.len();
                        let rows = all
                            .into_iter()
                            .skip(offset)
                            .take(limit)
                            .map(|entry| {
                                let (scheme, key) = split_storage_key(&entry.key)
                                    .map(|(scheme, key)| {
                                        (scheme.tag().to_string(), key.to_string())
                                    })
                                    .unwrap_or_else(|| ("full".to_string(), entry.key.clone()));
                                EntryRow {
                                    scheme,
                                    key,
                                    surface: entry.surface,
                                    count: entry.commit_count,
                                    last_at: entry.last_committed_at,
                                    state: entry.removed,
                                    pinned: false,
                                }
                            })
                            .collect();
                        (total, rows)
                    }
                    Target::Habit => {
                        let all = inner.habit.snapshot_entries();
                        let total = all.len();
                        let rows = all
                            .into_iter()
                            .skip(offset)
                            .take(limit)
                            .map(|entry| {
                                let (scheme, key) = split_storage_key(&entry.key)
                                    .map(|(scheme, key)| {
                                        (scheme.tag().to_string(), key.to_string())
                                    })
                                    .unwrap_or_else(|| ("full".to_string(), entry.key.clone()));
                                EntryRow {
                                    scheme,
                                    key,
                                    surface: entry.surface,
                                    count: entry.hits,
                                    last_at: entry.last_access_ms,
                                    state: entry.dismissed,
                                    pinned: entry.pinned,
                                }
                            })
                            .collect();
                        (total, rows)
                    }
                };
                Response::Entries {
                    generation: inner.generation,
                    total,
                    rows,
                }
            }
            Request::DrainInbox => {
                let applied = inner.history.drain_inbox().unwrap_or(0)
                    + inner.habit.drain_inbox().unwrap_or(0);
                if applied > 0 {
                    if let Err(err) = flush_both(&inner.history, &inner.habit) {
                        return Response::Error {
                            message: format!("flush failed: {err}"),
                        };
                    }
                    inner.generation = inner.generation.wrapping_add(1);
                }
                Response::Inbox {
                    applied,
                    generation: inner.generation,
                }
            }
            Request::Clear { target } => {
                let result = match target {
                    Target::History => inner.history.clear_and_persist(),
                    Target::Habit => inner.habit.clear_and_persist(),
                };
                if let Err(err) = result {
                    return Response::Error {
                        message: format!("clear failed: {err}"),
                    };
                }
                inner.generation = inner.generation.wrapping_add(1);
                Response::Ack {
                    changed: true,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
            Request::Flush => {
                if let Err(err) = flush_both(&inner.history, &inner.habit) {
                    return Response::Error {
                        message: format!("flush failed: {err}"),
                    };
                }
                Response::Ack {
                    changed: false,
                    duplicate: false,
                    generation: inner.generation,
                }
            }
        }
    }
}

impl Inner {
    /// 返回 `Ok(true)` 表示首次见到该事件；`Ok(false)` 表示重复。
    fn mark_event(&mut self, client_id: &str, event_id: u64) -> io::Result<bool> {
        self.events.mark(client_id, event_id)
    }
}

/// 同一 UID 下的 Profile 注册表。一个 daemon 可以服务多组
/// `(history_dir, habit_dir)`；每个 Profile 仍由一个独立 `Service` 独占。
pub struct Registry {
    uid: u32,
    default: Option<Arc<Service>>,
    profiles: Mutex<HashMap<ProfilePaths, Arc<Service>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            uid: current_uid(),
            default: None,
            profiles: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_default(paths: ProfilePaths) -> io::Result<Self> {
        let service = Arc::new(Service::open(paths.clone())?);
        let mut profiles = HashMap::new();
        profiles.insert(paths, Arc::clone(&service));
        Ok(Self {
            uid: current_uid(),
            default: Some(service),
            profiles: Mutex::new(profiles),
        })
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    fn cleanup_events(&self) -> io::Result<()> {
        let profiles = self.profiles.lock().unwrap();
        for service in profiles.values() {
            service.cleanup_events()?;
        }
        Ok(())
    }

    /// 对已打开的全部 Profile 做最终 flush（SIGTERM / 会话结束）。
    pub fn flush_all(&self) -> io::Result<()> {
        let profiles = self.profiles.lock().unwrap();
        for service in profiles.values() {
            service.flush_now()?;
        }
        Ok(())
    }

    /// 连接 Hello 时解析 Profile；None/None 使用 daemon 的默认 Profile。
    fn resolve(
        &self,
        history_dir: Option<&str>,
        habit_dir: Option<&str>,
    ) -> io::Result<Arc<Service>> {
        match (history_dir, habit_dir) {
            (Some(history), Some(habit)) => {
                let paths = ProfilePaths::new(history, habit);
                let mut profiles = self.profiles.lock().unwrap();
                if let Some(service) = profiles.get(&paths) {
                    return Ok(Arc::clone(service));
                }
                let service = Arc::new(Service::open(paths.clone())?);
                profiles.insert(paths, Arc::clone(&service));
                Ok(service)
            }
            (None, None) => self.default.clone().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "hello must provide history_dir/habit_dir (daemon has no default profile)",
                )
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "history_dir and habit_dir must be provided together",
            )),
        }
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

fn recent_row(row: RecentUsage) -> RecentRow {
    RecentRow {
        key: row.key,
        surface: row.surface,
        score: row.score,
        last_committed_at: row.last_committed_at,
        commit_count: row.commit_count,
    }
}

fn flush_both(history: &InputHistoryStore, habit: &SegmentHabitStore) -> io::Result<()> {
    history.flush()?;
    habit.flush()?;
    Ok(())
}

fn scheme_from_tag(tag: &str) -> Option<LearningScheme> {
    parse_learning_scheme(tag)
}

pub fn scheme_tag(scheme: InputScheme) -> &'static str {
    LearningScheme::plain(scheme).tag()
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 停机自唤醒管道：信号处理只 `write` 一个字节，`run` 用 `poll` 等待，
/// 不再以固定 5ms 周期轮询 `accept`。
struct Wakeup {
    read: UnixStream,
    write: UnixStream,
}

impl Wakeup {
    fn new() -> io::Result<Arc<Self>> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        Ok(Arc::new(Self { read, write }))
    }

    fn fd(&self) -> RawFd {
        self.write.as_raw_fd()
    }

    /// 可在信号处理函数中调用（`write(2)` 是 async-signal-safe 的）。
    /// 管道已满时忽略 `EAGAIN`：已有待处理的唤醒字节。
    fn notify(&self) {
        let byte = 1u8;
        let _ = unsafe {
            libc::write(
                self.write.as_raw_fd(),
                &byte as *const u8 as *const libc::c_void,
                1,
            )
        };
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.read.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

/// 有界连接计数：超过上限时直接关闭新连接，避免无限制 `spawn` 线程/占用 fd。
struct ConnectionLimiter {
    active: AtomicUsize,
}

impl ConnectionLimiter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            active: AtomicUsize::new(0),
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Option<ConnectionGuard> {
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if current >= MAX_CONNECTIONS {
                return None;
            }
            match self.active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ConnectionGuard {
                        limiter: Arc::clone(self),
                    });
                }
                Err(next) => current = next,
            }
        }
    }
}

struct ConnectionGuard {
    limiter: Arc<ConnectionLimiter>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.limiter.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 面向设置的 Unix socket 服务端。`run` 在收到 shutdown 前阻塞；退出前最终 flush。
pub struct Server {
    listener: UnixListener,
    registry: Arc<Registry>,
    socket_path: PathBuf,
    /// 为 true 时本进程创建了 socket 文件，Drop/停机时可 unlink；systemd 激活时为 false。
    owns_socket: bool,
    shutdown: Arc<AtomicBool>,
    /// 信号 / `request_shutdown` 唤醒 `poll`，避免空闲空转。
    wakeup: Arc<Wakeup>,
    connections: Arc<ConnectionLimiter>,
    finished: AtomicBool,
}

impl Server {
    /// 绑定 socket。已有路径若是活 socket 则报错；若是崩溃遗留文件则替换。
    pub fn bind(socket_path: impl Into<PathBuf>, registry: Arc<Registry>) -> io::Result<Self> {
        let socket_path = socket_path.into();
        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() {
                // 只给新建目录设 0700；已存在的父目录可能是 /tmp、$HOME 等，
                // 无条件 chmod 会破坏调用者的目录权限。
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(parent)?;
            }
        }
        if socket_path.exists() {
            match UnixStream::connect(&socket_path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("socket already in use: {}", socket_path.display()),
                    ));
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&socket_path);
                }
            }
        }
        let listener = UnixListener::bind(&socket_path)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            registry,
            socket_path,
            owns_socket: true,
            shutdown: Arc::new(AtomicBool::new(false)),
            wakeup: Wakeup::new()?,
            connections: ConnectionLimiter::new(),
            finished: AtomicBool::new(false),
        })
    }

    /// systemd socket activation：`LISTEN_FDS=1` 时继承 fd 3 为监听套接字。
    ///
    /// 未激活时回退到 [`Self::bind`]。`socket_path` 仍写入日志 / 客户端约定路径，
    /// 但文件由 systemd 管理，停机时不得 unlink。
    pub fn bind_systemd_or_path(
        socket_path: impl Into<PathBuf>,
        registry: Arc<Registry>,
    ) -> io::Result<Self> {
        let socket_path = socket_path.into();
        if let Some(listener) = take_systemd_unix_listener()? {
            listener.set_nonblocking(true)?;
            return Ok(Self {
                listener,
                registry,
                socket_path,
                owns_socket: false,
                shutdown: Arc::new(AtomicBool::new(false)),
                wakeup: Wakeup::new()?,
                connections: ConnectionLimiter::new(),
                finished: AtomicBool::new(false),
            });
        }
        Self::bind(socket_path, registry)
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// 信号处理函数可安全写入的 fd。`run` 观察到该 fd 可读后立即走最终 flush。
    pub fn shutdown_wakeup_fd(&self) -> RawFd {
        self.wakeup.fd()
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.wakeup.notify();
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn owns_socket(&self) -> bool {
        self.owns_socket
    }

    pub fn run(&self) -> io::Result<()> {
        let mut fds = [
            libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wakeup.read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut last_cleanup = Instant::now();
        while !self.shutdown.load(Ordering::Acquire) {
            if last_cleanup.elapsed() >= EVENT_CLEANUP_INTERVAL {
                if let Err(err) = self.registry.cleanup_events() {
                    eprintln!("personalizationd: event memo cleanup failed: {err}");
                }
                last_cleanup = Instant::now();
            }
            fds[0].revents = 0;
            fds[1].revents = 0;
            // 正常停机由 self-pipe 立即唤醒；1s 仅兜底外部直接置位 shutdown flag
            // 的旧调用方（测试），不再按 5ms 周期空转。
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1_000) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.finish();
                return Err(err);
            }
            if fds[1].revents & libc::POLLIN != 0 {
                self.wakeup.drain();
                self.shutdown.store(true, Ordering::Release);
                break;
            }
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                self.finish();
                return Err(io::Error::other("personalization listener poll error"));
            }
            if fds[0].revents & libc::POLLIN == 0 {
                continue;
            }
            // 单轮最多收 64 个连接后回到 poll：即使连接持续涌入，也能及时
            // 看到 self-pipe 的停机唤醒，不会卡在 accept 排空循环里。
            let mut accepted = 0usize;
            loop {
                match self.listener.accept() {
                    Ok((stream, _addr)) => {
                        accepted += 1;
                        let Some(guard) = self.connections.try_acquire() else {
                            // 达到上限时直接关闭；客户端会按 outbox/重连策略自愈。
                            drop(stream);
                            if accepted >= 64 {
                                break;
                            }
                            continue;
                        };
                        let registry = Arc::clone(&self.registry);
                        let spawned = std::thread::Builder::new()
                            .name("personalization-client".into())
                            .spawn(move || {
                                let _guard = guard;
                                if let Err(err) = serve_connection(stream, registry) {
                                    if !matches!(
                                        err.kind(),
                                        io::ErrorKind::BrokenPipe
                                            | io::ErrorKind::ConnectionReset
                                            | io::ErrorKind::WouldBlock
                                            | io::ErrorKind::TimedOut
                                    ) {
                                        eprintln!("personalizationd: client error: {err}");
                                    }
                                }
                            });
                        if let Err(err) = spawned {
                            eprintln!("personalizationd: spawn client thread failed: {err}");
                        }
                        if accepted >= 64 {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        self.finish();
                        return Err(err);
                    }
                }
            }
        }
        self.finish();
        Ok(())
    }

    fn finish(&self) {
        if self
            .finished
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if let Err(err) = self.registry.flush_all() {
            eprintln!("personalizationd: final flush failed: {err}");
        }
        if self.owns_socket {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.wakeup.notify();
        self.finish();
    }
}

/// 读取 systemd `LISTEN_FDS` / `LISTEN_PID`；成功则接管 fd 并清空环境变量（只消费一次）。
fn take_systemd_unix_listener() -> io::Result<Option<UnixListener>> {
    let listen_pid = match std::env::var("LISTEN_PID") {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let listen_fds = match std::env::var("LISTEN_FDS") {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let pid: u32 = listen_pid
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "LISTEN_PID is not an integer"))?;
    if pid != std::process::id() {
        return Ok(None);
    }
    let n: u32 = listen_fds
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "LISTEN_FDS is not an integer"))?;
    if n == 0 {
        return Ok(None);
    }
    if n != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected exactly 1 LISTEN_FDS, got {n}"),
        ));
    }
    // SD_LISTEN_FDS_START == 3
    const SD_LISTEN_FDS_START: RawFd = 3;
    let listener = unsafe { UnixListener::from_raw_fd(SD_LISTEN_FDS_START) };
    std::env::remove_var("LISTEN_PID");
    std::env::remove_var("LISTEN_FDS");
    std::env::remove_var("LISTEN_FDNAMES");
    Ok(Some(listener))
}

enum RequestLine {
    Eof,
    Line(String),
    TooLarge,
}

/// 有界读取一行：最多消费 `MAX_REQUEST_LINE + 1` 字节。
///
/// `BufReader::read_line` 会一直分配到换行符为止；对不可信客户端不能先读完
/// 再检查 `line.len()`，否则 1 MiB 上限形同虚设。
fn read_request_line<R: BufRead>(reader: &mut R) -> io::Result<RequestLine> {
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take((MAX_REQUEST_LINE + 1) as u64)
        .read_line(&mut line)?;
    if n == 0 {
        return Ok(RequestLine::Eof);
    }
    if line.len() > MAX_REQUEST_LINE {
        return Ok(RequestLine::TooLarge);
    }
    Ok(RequestLine::Line(line))
}

fn serve_connection(stream: UnixStream, registry: Arc<Registry>) -> io::Result<()> {
    verify_peer_uid(&stream)?;
    // Hello 前必须有超时，否则一个连上不发送的连接会永久占住线程/槽位。
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut reader = BufReader::new(stream);
    // 每个连接先 Hello，绑定到一个 Profile；之后请求都走该 Service。
    let line = match read_request_line(&mut reader)? {
        RequestLine::Eof => return Ok(()),
        RequestLine::Line(line) => line,
        RequestLine::TooLarge => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
    };
    let hello = match serde_json::from_str::<Request>(&line) {
        Ok(request @ Request::Hello { .. }) => request,
        Ok(_) => {
            write_response(
                reader.get_mut(),
                &Response::Error {
                    message: "first request must be hello".into(),
                },
            )?;
            return Ok(());
        }
        Err(err) => {
            write_response(
                reader.get_mut(),
                &Response::Error {
                    message: format!("invalid hello: {err}"),
                },
            )?;
            return Ok(());
        }
    };
    let service = match &hello {
        Request::Hello {
            history_dir,
            habit_dir,
            ..
        } => match registry.resolve(history_dir.as_deref(), habit_dir.as_deref()) {
            Ok(service) => service,
            Err(err) => {
                write_response(
                    reader.get_mut(),
                    &Response::Error {
                        message: format!("profile open failed: {err}"),
                    },
                )?;
                return Ok(());
            }
        },
        _ => unreachable!(),
    };
    write_response(reader.get_mut(), &service.handle(hello))?;
    // Hello 之后的引擎连接可以长期空闲，不应被握手超时误杀。
    reader.get_mut().set_read_timeout(None)?;
    loop {
        let line = match read_request_line(&mut reader)? {
            RequestLine::Eof => return Ok(()),
            RequestLine::Line(line) => line,
            RequestLine::TooLarge => {
                write_response(
                    reader.get_mut(),
                    &Response::Error {
                        message: "request too large".into(),
                    },
                )?;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request too large",
                ));
            }
        };
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => service.handle(request),
            Err(err) => Response::Error {
                message: format!("invalid request: {err}"),
            },
        };
        write_response(reader.get_mut(), &response)?;
    }
}

fn write_response(stream: &mut UnixStream, response: &Response) -> io::Result<()> {
    serde_json::to_writer(&mut *stream, response)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    stream.write_all(b"\n")?;
    stream.flush()
}

fn verify_peer_uid(stream: &UnixStream) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd() as RawFd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let euid = current_uid();
        if cred.uid != euid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("peer uid {} != service uid {euid}", cred.uid),
            ));
        }
    }
    Ok(())
}

/// 同步客户端；首版用于测试/后续 engine 接入。
pub struct Client {
    reader: BufReader<UnixStream>,
}

impl Client {
    pub fn connect(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        // daemon 异常时不得无限阻塞输入线程；超时后上层按写失败处理并保持只读。
        Self::connect_with_timeout(socket_path, Duration::from_millis(500))
    }

    pub fn connect_with_timeout(
        socket_path: impl AsRef<Path>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let stream = UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Self {
            reader: BufReader::new(stream),
        })
    }

    pub fn call(&mut self, request: &Request) -> io::Result<Response> {
        serde_json::to_writer(self.reader.get_mut(), request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.reader.get_mut().write_all(b"\n")?;
        self.reader.get_mut().flush()?;
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "personalizationd closed connection",
            ));
        }
        serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn hello(&mut self, client_id: &str) -> io::Result<Response> {
        self.hello_with_profile(client_id, None, None)
    }

    pub fn hello_with_profile(
        &mut self,
        client_id: &str,
        history_dir: Option<&Path>,
        habit_dir: Option<&Path>,
    ) -> io::Result<Response> {
        self.call(&Request::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_id: client_id.into(),
            history_dir: history_dir.map(|p| p.to_string_lossy().into_owned()),
            habit_dir: habit_dir.map(|p| p.to_string_lossy().into_owned()),
        })
    }

    pub fn ping(&mut self) -> io::Result<Response> {
        self.call(&Request::Ping)
    }

    pub fn record_layer(
        &mut self,
        client_id: &str,
        event_id: u64,
        scheme: &str,
        layer: Target,
        key: &str,
        surface: &str,
        timestamp_ms: u64,
    ) -> io::Result<Response> {
        self.call(&Request::RecordLayer {
            client_id: client_id.into(),
            event_id,
            scheme: scheme.into(),
            layer,
            input_key: key.into(),
            surface: surface.into(),
            timestamp_ms,
        })
    }

    pub fn dismiss(
        &mut self,
        target: Target,
        scheme: &str,
        key: &str,
        surface: &str,
    ) -> io::Result<Response> {
        self.call(&Request::Dismiss {
            target,
            scheme: scheme.into(),
            key: key.into(),
            surface: surface.into(),
        })
    }

    pub fn forget(
        &mut self,
        target: Target,
        scheme: &str,
        key: &str,
        surface: &str,
    ) -> io::Result<Response> {
        self.call(&Request::Forget {
            target,
            scheme: scheme.into(),
            key: key.into(),
            surface: surface.into(),
        })
    }

    pub fn drain_inbox(&mut self) -> io::Result<Response> {
        self.call(&Request::DrainInbox)
    }

    pub fn clear(&mut self, target: Target) -> io::Result<Response> {
        self.call(&Request::Clear { target })
    }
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
        assert_ne!(scheme_from_tag("sp"), scheme_from_tag("sp.mspy"));
        assert_eq!(scheme_tag(InputScheme::Table(TableId::Wubi86)), "wubi86");
        assert_eq!(scheme_tag(InputScheme::Table(TableId::Wubi98)), "wubi98");
    }

    struct TestServer {
        shutdown: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<io::Result<()>>>,
        socket: PathBuf,
        _root: tempfile::TempDir,
        history_dir: PathBuf,
        habit_dir: PathBuf,
    }

    impl TestServer {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let history_dir = root.path().join("input_history");
            let habit_dir = root.path().join("segment_habit");
            let socket = root.path().join("runtime").join("personalization.sock");
            let registry = Arc::new(
                Registry::with_default(ProfilePaths::new(&history_dir, &habit_dir)).unwrap(),
            );
            let server = Server::bind(&socket, registry).unwrap();
            let shutdown = server.shutdown_flag();
            let socket = server.socket_path().to_path_buf();
            let join = std::thread::spawn(move || server.run());
            Self {
                shutdown,
                join: Some(join),
                socket,
                _root: root,
                history_dir,
                habit_dir,
            }
        }

        fn client(&self, id: &str) -> Client {
            let mut client = Client::connect(&self.socket).unwrap();
            match client.hello(id).unwrap() {
                Response::Hello { .. } => client,
                other => panic!("hello failed: {other:?}"),
            }
        }

        fn stop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            if let Some(join) = self.join.take() {
                join.join().unwrap().unwrap();
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn record(client: &mut Client, id: &str, event_id: u64, surface: &str) {
        let response = client
            .call(&Request::Record {
                client_id: id.into(),
                event_id,
                scheme: "full".into(),
                action: LearningActionWire::Commit,
                input_key: Some("nihao".into()),
                surface: surface.into(),
                selected_rank: Some(0),
                displaced_top1: None,
                learning_allowed: true,
                timestamp_ms: 1_000 + event_id,
            })
            .unwrap();
        assert!(
            matches!(response, Response::Ack { changed: true, .. }),
            "{response:?}"
        );
    }

    #[test]
    fn two_clients_share_one_writer_without_lost_updates() {
        let server = TestServer::new();
        let mut a = server.client("engine-a");
        let mut b = server.client("engine-b");
        record(&mut a, "engine-a", 1, "你好");
        record(&mut b, "engine-b", 1, "泥壕");

        let recent = b
            .call(&Request::Recent {
                scheme: "full".into(),
                now_ms: 10_000,
                limit: 8,
                surfaces: vec![],
            })
            .unwrap();
        match recent {
            Response::Recent { samples, .. } => {
                let surfaces: Vec<_> = samples.into_iter().map(|r| r.surface).collect();
                assert!(surfaces.contains(&"你好".to_string()), "{surfaces:?}");
                assert!(surfaces.contains(&"泥壕".to_string()), "{surfaces:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn explicit_reselection_writes_habit_but_plain_commit_does_not() {
        let server = TestServer::new();
        let mut a = server.client("engine-a");
        let committed = a
            .call(&Request::Record {
                client_id: "engine-a".into(),
                event_id: 1,
                scheme: "full".into(),
                action: LearningActionWire::Commit,
                input_key: Some("nihao".into()),
                surface: "你好".into(),
                selected_rank: Some(0),
                displaced_top1: None,
                learning_allowed: true,
                timestamp_ms: 1_000,
            })
            .unwrap();
        assert!(matches!(committed, Response::Ack { changed: true, .. }));

        let reselected = a
            .call(&Request::Record {
                client_id: "engine-a".into(),
                event_id: 2,
                scheme: "full".into(),
                action: LearningActionWire::Commit,
                input_key: Some("nihao".into()),
                surface: "泥壕".into(),
                selected_rank: Some(1),
                displaced_top1: Some("你好".into()),
                learning_allowed: true,
                timestamp_ms: 2_000,
            })
            .unwrap();
        assert!(matches!(reselected, Response::Ack { changed: true, .. }));

        let dismiss = a
            .call(&Request::Dismiss {
                target: Target::Habit,
                scheme: "full".into(),
                key: "nihao".into(),
                surface: "泥壕".into(),
            })
            .unwrap();
        assert!(matches!(dismiss, Response::Ack { changed: true, .. }));
    }

    #[test]
    fn clause_prefix_does_not_write_history() {
        let server = TestServer::new();
        let mut a = server.client("engine-a");
        let response = a
            .call(&Request::Record {
                client_id: "engine-a".into(),
                event_id: 1,
                scheme: "full".into(),
                action: LearningActionWire::ClausePrefix,
                input_key: Some("nihao".into()),
                surface: "泥壕".into(),
                selected_rank: None,
                displaced_top1: None,
                learning_allowed: true,
                timestamp_ms: 1_000,
            })
            .unwrap();
        assert!(
            matches!(response, Response::Ack { changed: false, .. }),
            "{response:?}"
        );
        let recent = a
            .call(&Request::Recent {
                scheme: "full".into(),
                now_ms: 10_000,
                limit: 8,
                surfaces: vec![],
            })
            .unwrap();
        match recent {
            Response::Recent { samples, .. } => assert!(samples.is_empty(), "{samples:?}"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn dismiss_history_stops_recent_usage() {
        let server = TestServer::new();
        let mut a = server.client("engine-a");
        record(&mut a, "engine-a", 1, "你好");
        let dismiss = a
            .call(&Request::Dismiss {
                target: Target::History,
                scheme: "full".into(),
                key: "nihao".into(),
                surface: "你好".into(),
            })
            .unwrap();
        assert!(matches!(dismiss, Response::Ack { changed: true, .. }));
        let recent = a
            .call(&Request::Recent {
                scheme: "full".into(),
                now_ms: 10_000,
                limit: 8,
                surfaces: vec![],
            })
            .unwrap();
        match recent {
            Response::Recent { samples, .. } => assert!(samples.is_empty(), "{samples:?}"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn duplicate_event_is_idempotent() {
        let server = TestServer::new();
        let mut a = server.client("engine-a");
        record(&mut a, "engine-a", 7, "你好");
        let second = a
            .call(&Request::Record {
                client_id: "engine-a".into(),
                event_id: 7,
                scheme: "full".into(),
                action: LearningActionWire::Commit,
                input_key: Some("nihao".into()),
                surface: "你好".into(),
                selected_rank: Some(0),
                displaced_top1: None,
                learning_allowed: true,
                timestamp_ms: 1_000,
            })
            .unwrap();
        assert!(
            matches!(
                second,
                Response::Ack {
                    duplicate: true,
                    ..
                }
            ),
            "{second:?}"
        );
    }

    #[test]
    fn forget_persists_tombstone_across_reopen() {
        let mut server = TestServer::new();
        let mut a = server.client("engine-a");
        record(&mut a, "engine-a", 1, "你好");
        let forget = a
            .call(&Request::Forget {
                target: Target::History,
                scheme: "full".into(),
                key: "nihao".into(),
                surface: "你好".into(),
            })
            .unwrap();
        assert!(matches!(forget, Response::Ack { changed: true, .. }));
        drop(a);
        server.stop();
        // client 线程在 EOF 后才释放 Service Arc；给它一个很短的退出窗口。
        std::thread::sleep(std::time::Duration::from_millis(50));
        let reopened =
            Service::open(ProfilePaths::new(&server.history_dir, &server.habit_dir)).unwrap();
        let response = reopened.handle(Request::Recent {
            scheme: "full".into(),
            now_ms: 10_000,
            limit: 8,
            surfaces: vec![],
        });
        match response {
            Response::Recent { samples, .. } => assert!(samples.is_empty(), "{samples:?}"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn one_daemon_serves_two_profiles_without_mixing() {
        let server = TestServer::new();
        let mut a = server.client("engine-a");
        let other = tempfile::tempdir().unwrap();
        let history_b = other.path().join("input_history");
        let habit_b = other.path().join("segment_habit");
        let mut b = Client::connect(&server.socket).unwrap();
        match b
            .hello_with_profile("engine-b", Some(&history_b), Some(&habit_b))
            .unwrap()
        {
            Response::Hello { .. } => {}
            other => panic!("hello B failed: {other:?}"),
        }
        record(&mut a, "engine-a", 1, "你好");
        record(&mut b, "engine-b", 1, "泥壕");

        let recent_a = a
            .call(&Request::Recent {
                scheme: "full".into(),
                now_ms: 10_000,
                limit: 8,
                surfaces: vec![],
            })
            .unwrap();
        let recent_b = b
            .call(&Request::Recent {
                scheme: "full".into(),
                now_ms: 10_000,
                limit: 8,
                surfaces: vec![],
            })
            .unwrap();
        let surfaces = |response: Response| match response {
            Response::Recent { samples, .. } => {
                samples.into_iter().map(|s| s.surface).collect::<Vec<_>>()
            }
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(surfaces(recent_a), vec!["你好"]);
        assert_eq!(surfaces(recent_b), vec!["泥壕"]);
    }

    #[test]
    fn second_daemon_for_same_profile_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::new(root.path().join("history"), root.path().join("habit"));
        let first = Service::open(paths.clone()).unwrap();
        let err = match Service::open(paths) {
            Ok(_) => panic!("second writer must not start"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(first);
    }

    #[test]
    fn hello_rejects_profile_path_mismatch() {
        let root = tempfile::tempdir().unwrap();
        let service = Service::open(ProfilePaths::new(
            root.path().join("history"),
            root.path().join("habit"),
        ))
        .unwrap();
        let response = service.handle(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_id: "engine".into(),
            history_dir: Some(root.path().join("other").to_string_lossy().into_owned()),
            habit_dir: None,
        });
        assert!(matches!(response, Response::Error { .. }), "{response:?}");
    }

    #[test]
    fn list_returns_bounded_store_rows_without_tsv_mirror() {
        let root = tempfile::tempdir().unwrap();
        let history_dir = root.path().join("input_history");
        let habit_dir = root.path().join("segment_habit");
        let service = Service::open(ProfilePaths::new(&history_dir, &habit_dir)).unwrap();
        assert!(matches!(
            service.handle(Request::RecordLayer {
                client_id: "seed".into(),
                event_id: 1,
                scheme: "full".into(),
                layer: Target::History,
                input_key: "nihao".into(),
                surface: "你好".into(),
                timestamp_ms: 1_000,
            }),
            Response::Ack { changed: true, .. }
        ));
        assert!(matches!(
            service.handle(Request::RecordLayer {
                client_id: "seed".into(),
                event_id: 2,
                scheme: "full".into(),
                layer: Target::Habit,
                input_key: "nihao".into(),
                surface: "泥壕".into(),
                timestamp_ms: 1_000,
            }),
            Response::Ack { changed: true, .. }
        ));
        match service.handle(Request::List {
            target: Target::Habit,
            offset: 0,
            limit: 10,
        }) {
            Response::Entries { total, rows, .. } => {
                assert_eq!(total, 1);
                assert_eq!(rows[0].key, "nihao");
                assert_eq!(rows[0].surface, "泥壕");
                assert_eq!(rows[0].count, 1);
                assert!(!rows[0].pinned);
            }
            other => panic!("unexpected: {other:?}"),
        }
        let tsv = habit_dir.join("habit.tsv");
        assert!(
            !tsv.is_file(),
            "settings listing must not create a TSV mirror"
        );
    }

    #[test]
    fn startup_drains_pending_clear_from_settings_inbox() {
        let root = tempfile::tempdir().unwrap();
        let history_dir = root.path().join("input_history");
        let habit_dir = root.path().join("segment_habit");
        let service = Service::open(ProfilePaths::new(&history_dir, &habit_dir)).unwrap();
        let response = service.handle(Request::RecordLayer {
            client_id: "seed".into(),
            event_id: 1,
            scheme: "full".into(),
            layer: Target::History,
            input_key: "nihao".into(),
            surface: "你好".into(),
            timestamp_ms: 1_000,
        });
        assert!(matches!(response, Response::Ack { changed: true, .. }));
        drop(service);

        let inbox = history_dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join("1.tsv"), "clear\n").unwrap();
        let reopened = Service::open(ProfilePaths::new(&history_dir, &habit_dir)).unwrap();
        match reopened.handle(Request::Recent {
            scheme: "full".into(),
            now_ms: 2_000,
            limit: 8,
            surfaces: vec![],
        }) {
            Response::Recent { samples, .. } => assert!(samples.is_empty(), "{samples:?}"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn stale_socket_is_replaced_but_live_socket_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("personalization.sock");
        std::fs::write(&socket, b"stale").unwrap();
        let registry = Arc::new(
            Registry::with_default(ProfilePaths::new(
                root.path().join("h"),
                root.path().join("g"),
            ))
            .unwrap(),
        );
        let server = Server::bind(&socket, Arc::clone(&registry)).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // 已存在的父目录权限保持不变；bind 只对新建目录设 0700。
        assert_eq!(
            std::fs::metadata(socket.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            std::fs::metadata(root.path()).unwrap().permissions().mode() & 0o777
        );
        let err = match Server::bind(&socket, registry) {
            Ok(_) => panic!("second server must not bind a live socket"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        drop(server);
        assert!(!socket.exists());
    }

    #[test]
    fn request_shutdown_wakes_idle_run_without_poll_timeout() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("personalization.sock");
        let registry = Arc::new(
            Registry::with_default(ProfilePaths::new(
                root.path().join("h"),
                root.path().join("g"),
            ))
            .unwrap(),
        );
        let server = Arc::new(Server::bind(&socket, registry).unwrap());
        let runner = Arc::clone(&server);
        let join = std::thread::spawn(move || runner.run());
        // 让 run 先进入 poll；停机应走 self-pipe，而不是等 1s 兜底超时。
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        server.request_shutdown();
        join.join().unwrap().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "shutdown waited for poll timeout: {:?}",
            started.elapsed()
        );
        assert!(!socket.exists());
    }

    #[test]
    fn bind_creates_private_parent_directory() {
        let root = tempfile::tempdir().unwrap();
        let socket = root
            .path()
            .join("new")
            .join("runtime")
            .join("personalization.sock");
        let registry = Arc::new(
            Registry::with_default(ProfilePaths::new(
                root.path().join("h"),
                root.path().join("g"),
            ))
            .unwrap(),
        );
        let server = Server::bind(&socket, registry).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(socket.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        drop(server);
    }

    #[test]
    fn request_line_limit_is_enforced_during_read() {
        let exact = format!("{}\n", "x".repeat(MAX_REQUEST_LINE - 1));
        let mut reader = std::io::Cursor::new(exact.into_bytes());
        match read_request_line(&mut reader).unwrap() {
            RequestLine::Line(line) => assert_eq!(line.len(), MAX_REQUEST_LINE),
            _ => panic!("exact-length line should be accepted"),
        }

        let oversized = "x".repeat(MAX_REQUEST_LINE + 1).into_bytes();
        let mut reader = std::io::Cursor::new(oversized);
        assert!(matches!(
            read_request_line(&mut reader).unwrap(),
            RequestLine::TooLarge
        ));
    }

    #[test]
    fn connection_limiter_rejects_above_capacity() {
        let limiter = ConnectionLimiter::new();
        let mut guards = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            guards.push(limiter.try_acquire().expect("within capacity"));
        }
        assert!(limiter.try_acquire().is_none());
        guards.pop();
        assert!(limiter.try_acquire().is_some());
    }

    #[test]
    fn event_memo_persists_and_compacts_across_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(EVENT_LOG_FILENAME);
        let mut memo = EventMemo::open(path.clone(), 2).unwrap();
        assert!(memo.mark("client", 1).unwrap());
        assert!(!memo.mark("client", 1).unwrap());
        assert!(memo.mark("client", 2).unwrap());
        assert!(memo.mark("client", 3).unwrap());
        assert!(!memo.contains("client", 1));
        assert!(memo.contains("client", 2));
        assert!(memo.contains("client", 3));
        drop(memo);

        let memo = EventMemo::open(path.clone(), 2).unwrap();
        assert!(!memo.contains("client", 1));
        assert!(memo.contains("client", 2));
        assert!(memo.contains("client", 3));
        drop(memo);
        assert_eq!(
            std::fs::metadata(path).unwrap().len(),
            (2 * EVENT_RECORD_LEN) as u64
        );
    }

    #[test]
    fn event_memo_hides_client_id_and_uses_private_files() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(EVENT_LOG_FILENAME);
        let key_path = path.with_extension("key");
        let mut memo = EventMemo::open(path.clone(), 8).unwrap();
        assert!(memo.mark("client-secret", 42).unwrap());
        drop(memo);

        let raw = std::fs::read(&path).unwrap();
        let needle = b"client-secret";
        assert!(!raw.windows(needle.len()).any(|window| window == needle));
        assert_eq!(raw.len(), EVENT_RECORD_LEN);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::metadata(&key_path).unwrap().len(), 32);
    }

    #[test]
    fn event_memo_ttl_prunes_expired_records() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(EVENT_LOG_FILENAME);
        let mut memo = EventMemo::open_with_ttl(path.clone(), 8, 100).unwrap();
        assert!(memo.mark_at("client", 1, 1_000).unwrap());
        assert!(memo.mark_at("client", 2, 1_200).unwrap());
        assert!(!memo.contains("client", 1));
        assert!(memo.contains("client", 2));
        // 第 1 条已过期，写入第 2 条时触发压缩，只保留 1 条。
        assert_eq!(
            std::fs::metadata(path).unwrap().len(),
            EVENT_RECORD_LEN as u64
        );
    }

    #[test]
    fn event_memo_key_rotation_discards_old_window() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(EVENT_LOG_FILENAME);
        let key_path = path.with_extension("key");
        let mut memo = EventMemo::open(path.clone(), 8).unwrap();
        assert!(memo.mark("client", 1).unwrap());
        drop(memo);

        std::fs::remove_file(&key_path).unwrap();
        let mut memo = EventMemo::open(path.clone(), 8).unwrap();
        assert!(!memo.contains("client", 1));
        // key 轮换后旧日志在 open 时压缩为空。
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert!(memo.mark("client", 1).unwrap());
        drop(memo);

        let memo = EventMemo::open(path, 8).unwrap();
        assert!(memo.contains("client", 1));
    }

    #[test]
    fn duplicate_event_is_deduped_after_service_reopen() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::new(root.path().join("h"), root.path().join("g"));
        let service = Service::open(paths.clone()).unwrap();
        let request = |surface: &str| Request::RecordLayer {
            client_id: "engine-a".into(),
            event_id: 7,
            scheme: "full".into(),
            layer: Target::History,
            input_key: "nihao".into(),
            surface: surface.into(),
            timestamp_ms: 1_000,
        };
        assert!(matches!(
            service.handle(request("你好")),
            Response::Ack { changed: true, .. }
        ));
        drop(service);

        let service = Service::open(paths).unwrap();
        let response = service.handle(request("泥壕"));
        assert!(
            matches!(
                response,
                Response::Ack {
                    changed: false,
                    duplicate: true,
                    ..
                }
            ),
            "{response:?}"
        );
        match service.handle(Request::Recent {
            scheme: "full".into(),
            now_ms: 2_000,
            limit: 8,
            surfaces: vec![],
        }) {
            Response::Recent { samples, .. } => assert_eq!(samples.len(), 1),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn oversized_client_id_is_rejected_before_logging() {
        let root = tempfile::tempdir().unwrap();
        let service = Service::open(ProfilePaths::new(
            root.path().join("h"),
            root.path().join("g"),
        ))
        .unwrap();
        let response = service.handle(Request::RecordLayer {
            client_id: "x".repeat(MAX_CLIENT_ID_BYTES + 1),
            event_id: 1,
            scheme: "full".into(),
            layer: Target::History,
            input_key: "nihao".into(),
            surface: "你好".into(),
            timestamp_ms: 1_000,
        });
        assert!(matches!(response, Response::Error { .. }), "{response:?}");
    }

    #[test]
    fn profiles_sharing_one_store_directory_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let shared_habit = root.path().join("shared_habit");
        let first =
            Service::open(ProfilePaths::new(root.path().join("h-a"), &shared_habit)).unwrap();
        let err = match Service::open(ProfilePaths::new(root.path().join("h-b"), &shared_habit)) {
            Ok(_) => panic!("shared habit dir must be rejected"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(first);

        let shared_history = root.path().join("shared_history");
        let first =
            Service::open(ProfilePaths::new(&shared_history, root.path().join("g-a"))).unwrap();
        let err = match Service::open(ProfilePaths::new(&shared_history, root.path().join("g-b"))) {
            Ok(_) => panic!("shared history dir must be rejected"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(first);
    }

    #[test]
    fn recent_surface_filter_scans_past_top_rows() {
        let server = TestServer::new();
        let mut client = server.client("engine-a");
        for (i, key) in ["aa", "ab", "ac", "ad", "ae"].iter().enumerate() {
            let response = client
                .record_layer(
                    "engine-a",
                    i as u64 + 1,
                    scheme_tag(InputScheme::FullPinyin),
                    Target::History,
                    key,
                    "甲",
                    2_000 + i as u64 * 1_000,
                )
                .unwrap();
            assert!(
                matches!(response, Response::Ack { changed: true, .. }),
                "{response:?}"
            );
        }
        let response = client
            .record_layer(
                "engine-a",
                6,
                scheme_tag(InputScheme::FullPinyin),
                Target::History,
                "zz",
                "乙",
                1_000,
            )
            .unwrap();
        assert!(matches!(response, Response::Ack { changed: true, .. }));
        match client
            .call(&Request::Recent {
                scheme: "full".into(),
                now_ms: 10_000,
                limit: 1,
                surfaces: vec!["乙".into()],
            })
            .unwrap()
        {
            Response::Recent { samples, .. } => {
                assert_eq!(samples.len(), 1);
                assert_eq!(samples[0].surface, "乙");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn shutdown_runs_final_flush_and_removes_owned_socket() {
        let mut server = TestServer::new();
        let mut client = server.client("engine-a");
        record(&mut client, "engine-a", 1, "你好");
        let history_bin = server.history_dir.join("history.bin");
        assert!(
            history_bin.is_file(),
            "record should have flushed a snapshot"
        );
        let before = std::fs::metadata(&history_bin).unwrap().len();
        server.stop();
        assert!(!server.socket.exists(), "owned socket unlinked on stop");
        assert!(history_bin.is_file());
        assert!(std::fs::metadata(&history_bin).unwrap().len() >= before);
    }
}
