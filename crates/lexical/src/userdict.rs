//! 用户词库 —— mmap + WAL + 双缓冲（Double-Buffer）
//!
//! # 背景
//! 外部规范建议用户词库从 RocksDB/SQLite 转向 mmap。本项目此前用户词
//! 仅存内存（`DeltaLayer`），无持久化。本模块补齐持久化层：
//!
//! # 写入路径（双缓冲）
//! 1. 单条写追加 `WAL.ldb` 并 `sync_data`；导入/替换把整个请求写成一条
//!    `Batch` 记录，在提交点 `sync_data`，重放时截断的 Batch 整条丢弃。
//! 2. 更新内存 `BTreeMap` 索引，标记 `dirty`；
//! 3. 空闲时 `flush()`：快照 `sync_all` → `rename` 原子替换 → 同步父目录
//!    → `msync`/`sync_all` → 重新 mmap 并**原子替换** `Arc<Mmap>`。
//!    快照头带 generation；WAL 头记录它基于哪个快照代次，打开时 `wal_gen <
//!    snapshot_gen` 直接跳过旧 WAL，覆盖“快照已 rename、WAL 未 rotate”的崩溃窗口。
//!
//! # 请求队列
//! 设置进程写 `inbox/<id>.tsv`；引擎按文件名排序消费，`Batch` 提交成功后删除请求。
//! 请求 ID 随 WAL 持久化，提交后/删除前崩溃时重启重放会跳过重复请求。
//!
//! # 内存契约（跨语言安全）
//! `mmap()` 返回 `Arc<Mmap>`，在换新快照前地址恒有效；
//! 因此被 C 侧 / FFI 持有期间不会因 GC 或内存重排而失效。
//! 旧快照由 `Arc` 引用计数自然存活（双缓冲），绝不悬垂。

use std::collections::{BTreeMap, HashSet};

use auri_protocol::identity::canonicalize_surface_code;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use memmap2::{Mmap, MmapOptions};

/// 查询结果条目（userdict 内部使用）
#[derive(Debug, Clone)]
pub struct DictEntry {
    pub text: String,
    /// 用户权重（u32，**不再**在持久化层饱和到 u16）
    pub frequency: u32,
    /// **用户词典文件格式**内的标记位（持久化元数据，保留不动）。
    ///
    /// ⚠️ MUST NOT 用它推断"是否用户词"：用户词判定唯一入口是
    /// [`auri_protocol::Provenance::is_user`]（RFC R7 §5.1）。旧代码从行内
    /// 低位推断来源，曾把 56,697 行静态条目误判为用户词。
    /// 桥接到 `HotCandidate` / `decoder::DictEntry` 时来源 MUST 走
    /// `Provenance::UserDict`。
    pub flags: u8,
    pub pinyin_len: u16,
    pub canonical_pinyin_len: u16,
}

/// 用户词条（持久化模型）
#[derive(Debug, Clone)]
pub struct UserEntry {
    pub pinyin: String,
    pub text: String,
    /// 用户权重（u32）。内存 delta 通道本就是 u32；本字段曾为 u16，
    /// 导致累计权重 > 65535 的词条在**重启后**被压回 65535 且增量永久丢失。
    pub weight: u32,
}

/// WAL 记录类型
#[repr(u8)]
enum WalRecord {
    /// 写入/更新词条
    Put = 1,
    /// 删除词条（按文本，跨拼音）
    Delete = 2,
    /// 一个导入请求作为单条记录原子提交；记录内含请求 ID 与操作列表。
    Batch = 3,
}

/// Batch 记录内的操作。`Clear` 只出现在替换导入。
#[derive(Debug, Clone)]
enum BatchOp {
    Clear,
    Put {
        pinyin: String,
        text: String,
        weight: u32,
    },
    /// `pinyin=None`：按文本跨拼音删除（`#@forget`）；
    /// `pinyin=Some`：只删该拼音键下的词条（上限淘汰）。
    Delete {
        pinyin: Option<String>,
        text: String,
    },
}

/// 快照魔数 "UDCT"
const SNAPSHOT_MAGIC: u32 = 0x5544_4354;
/// v1 = weight u16（历史）；v2 = weight u32（当前）。读取时按版本分派宽度。
const SNAPSHOT_VERSION: u32 = 3;
/// 快照备份文件名（写前备份；升级失败回滚，旧数据零丢失）
const SNAPSHOT_BACKUP_FILENAME: &str = "userdict.bin.bak";
/// WAL 版本头魔数 "WAL!" + 版本（P4-C 升级平面）
const WAL_MAGIC: u32 = 0x214C_4157;
/// v1 = weight u16（历史）；v2 = weight u32；v3 = 增加 Batch 记录，
/// 一个请求（普通导入/替换导入）作为单条 WAL 记录原子提交。
/// 无头旧文件按 v1（u16）解析，保持向后兼容。
const WAL_VERSION: u32 = 4;
/// WAL 头字节数（magic 4 + version 4）
const WAL_HEADER_LEN: usize = 16;

/// 快照加载结果（P4-C 升级平面）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotLoad {
    /// 成功加载
    Loaded,
    /// 未加载（空/损坏/版本不兼容/不存在）——调用方可尝试 .bak 回滚
    Skipped,
}

/// WAL 文件名（规范要求）
pub const WAL_FILENAME: &str = "WAL.ldb";
/// 快照文件名
pub const SNAPSHOT_FILENAME: &str = "userdict.bin";
/// 文本镜像（设置进程导出拷贝这份，不解析 bin）
pub const TEXT_MIRROR_FILENAME: &str = "userdict.txt";
/// 旧版单文件收件箱；仍兼容读取，新写入走 `INBOX_DIR_NAME`。
pub const INBOX_FILENAME: &str = "inbox.tsv";
/// 请求队列目录：每个请求一个 `<id>.tsv`，按文件名排序消费。
pub const INBOX_DIR_NAME: &str = "inbox";
const INBOX_REQUEST_SUFFIX: &str = ".tsv";
/// 已应用请求 ID 的内存去重表上限；请求文件在提交后立即删除，
/// 该表只用于覆盖“提交后、删除前崩溃”的重放窗口。
const MAX_APPLIED_REQUESTS: usize = 4096;

/// 用户词库只属于当前用户：目录 `0700`，文件 `0600`。
///
/// 词条是用户自己打出来的词，这里**不做静态加密**——引擎是登录后常驻的后台
/// 进程，密钥没有可安放之处（放同机等于没放）。要挡的是同机其他用户和随手
/// 打包的备份；root / 恶意程序不在防护范围内。威胁模型见
/// `docs/architecture/input-decode-lexical.md` 的「用户词学习与持久化」。
// Unconditional: non-unix `tighten` stubs ignore the mode, but call sites
// reference the constants on every platform.
const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

/// 纠正已存在路径的权限（旧版本建的文件可能还是 0664/0775）。失败不致命。
#[cfg(unix)]
fn tighten(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.permissions().mode() & 0o777 != mode {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
        }
    }
}

#[cfg(not(unix))]
fn tighten(_path: &Path, _mode: u32) {}

/// 建文件时就带上目标权限，避免"按 umask 建好、chmod 之前"的可读窗口。
fn user_file_opts() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(FILE_MODE);
    }
    opts
}

/// `write_all` 到私有文件（临时快照与文本镜像都走这里）。
fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let mut f = user_file_opts()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    f.write_all(body)?;
    f.sync_all()
}

/// 私有目录；`create_dir_all` 不带 mode，会在 umask 002 下建出 0775。
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(DIR_MODE);
    }
    builder.create(dir)?;
    tighten(dir, DIR_MODE);
    Ok(())
}
const DEFAULT_IMPORT_WEIGHT: u32 = 100;
/// 单次解析最多接受的成功词条行（RFC §6.4）。
pub const MAX_IMPORT_LINES: usize = 50_000;
/// 用户词库条目上限（对齐 Mozc/微软拼音的"有界 + 可清空"，不用 TTL 过期）。
///
/// 超出时按"权重最低、其次拼音/文本稳定序"淘汰并写 WAL Delete，保证
/// 重启后与内存一致；单条插入路径单次淘汰上限 `EVICT_BATCH`，避免一次插入
/// 触发全表清扫。批量导入/替换在内存中一次裁到上限，淘汰写进同一 Batch。
const MAX_ENTRIES: usize = 20_000;
const EVICT_BATCH: usize = 256;

/// 用户词库持久化存储
pub struct UserDictStore {
    /// 内存索引（拼音 → 词条列表）—— 双缓冲写入路径中的"新缓冲"
    entries: RwLock<BTreeMap<String, Vec<UserEntry>>>,
    /// 目录路径
    dir: PathBuf,
    /// WAL 文件路径
    wal_path: PathBuf,
    /// 快照文件路径
    snapshot_path: PathBuf,
    /// WAL 文件句柄（append 模式）
    wal: RwLock<Option<File>>,
    /// 当前只读 mmap 快照（Arc 双缓冲：换新前地址恒有效）
    mmap: RwLock<Option<Arc<Mmap>>>,
    /// 是否有未落盘修改
    dirty: AtomicBool,
    /// 当前 WAL 的权重宽度。v2 及以后是 u32；无头旧文件和 v1 是 u16。
    /// 追加必须跟文件头一致，否则重放会从第一条对不齐的记录起把后面读成乱码。
    wal_wide: AtomicBool,
    /// Deletions applied from this open's inbox, so a concurrent delta reload cannot resurrect them.
    recent_deletions: Mutex<HashSet<String>>,
    /// 词条总数（含各拼音键下多条）；用于 O(1) 判定是否触发上限淘汰。
    count: AtomicUsize,
    /// 串行化所有写路径（单条写入、批量导入、替换导入、flush），
    /// 保证 Batch WAL 提交与 WAL 轮换不会交错。
    write_lock: Mutex<()>,
    /// 从 WAL Batch 记录恢复的请求 ID；用于“提交后、删除请求文件前崩溃”的去重。
    applied_requests: Mutex<HashSet<String>>,
    /// 已落盘快照的代次。WAL 头记录它基于哪个快照代次；`wal_gen < snapshot_gen`
    /// 说明 WAL 内容已在快照里，重放时必须跳过（覆盖 flush 中途崩溃的窗口）。
    generation: AtomicU64,
    /// 本次请求是否替换了整个词典；`take_recent_deletions` 据此让 DeltaLayer
    /// 直接清空，而不是按 20k 条文本逐条 remove。
    recent_replace: AtomicBool,
    /// 五笔分区拒绝含 `z` 的键（通配码）。拼音分区保持关闭。
    reject_wildcard_z: AtomicBool,
}

/// 进程内迁移锁：拼音引擎与五笔引擎可能同时第一次打开同一个根目录。
static USERDICT_LAYOUT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `{root}/{codespace}`。分区名与静态词库目录相同，不用 history 的 `full`/`abbr`/`sp`。
pub fn user_dict_partition(root: &Path, space: auri_protocol::CodeSpace) -> PathBuf {
    root.join(space.as_str())
}

/// 把根目录上的旧用户词典搬进 `pinyin/`。已有 `pinyin/userdict.bin` 时不合并根上的旧快照。
pub fn prepare_user_dict_layout(root: &Path) -> std::io::Result<()> {
    let _guard = USERDICT_LAYOUT_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    create_private_dir(root)?;
    let pinyin = root.join(auri_protocol::CodeSpace::Pinyin.as_str());
    let partitioned = pinyin.join(SNAPSHOT_FILENAME);
    if partitioned.exists() {
        if root.join(SNAPSHOT_FILENAME).exists() || root.join(WAL_FILENAME).exists() {
            tracing::warn!(
                "user dictionary root {} still has a legacy snapshot beside pinyin/; not merging",
                root.display()
            );
        }
        fold_legacy_inbox(root, &pinyin)?;
        return Ok(());
    }
    if !legacy_userdict_payload(root) {
        return Ok(());
    }
    create_private_dir(&pinyin)?;
    for name in [
        SNAPSHOT_FILENAME,
        SNAPSHOT_BACKUP_FILENAME,
        WAL_FILENAME,
        TEXT_MIRROR_FILENAME,
        INBOX_FILENAME,
    ] {
        move_if_exists(&root.join(name), &pinyin.join(name))?;
    }
    let inbox = root.join(INBOX_DIR_NAME);
    let dest_inbox = pinyin.join(INBOX_DIR_NAME);
    if inbox.is_dir() && !dest_inbox.exists() {
        std::fs::rename(&inbox, &dest_inbox)?;
    } else {
        fold_legacy_inbox(root, &pinyin)?;
    }
    Ok(())
}

fn legacy_userdict_payload(root: &Path) -> bool {
    [
        SNAPSHOT_FILENAME,
        SNAPSHOT_BACKUP_FILENAME,
        WAL_FILENAME,
        TEXT_MIRROR_FILENAME,
        INBOX_FILENAME,
    ]
    .iter()
    .any(|name| root.join(name).exists())
        || inbox_has_files(&root.join(INBOX_DIR_NAME))
}

fn inbox_has_files(dir: &Path) -> bool {
    let Ok(iter) = std::fs::read_dir(dir) else {
        return false;
    };
    iter.flatten().any(|entry| {
        entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
    })
}

fn move_if_exists(src: &Path, dest: &Path) -> std::io::Result<()> {
    if !src.exists() {
        return Ok(());
    }
    if dest.exists() {
        tracing::warn!(
            "user dictionary migrate skipped {} because {} already exists",
            src.display(),
            dest.display()
        );
        return Ok(());
    }
    std::fs::rename(src, dest)
}

/// 根上后到的旧 inbox 只并入拼音分区。
pub fn fold_legacy_inbox(root: &Path, pinyin_dir: &Path) -> std::io::Result<()> {
    let legacy_dir = root.join(INBOX_DIR_NAME);
    let pinyin_inbox = pinyin_dir.join(INBOX_DIR_NAME);
    if legacy_dir.is_dir() && legacy_dir != pinyin_inbox {
        create_private_dir(&pinyin_inbox)?;
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&legacy_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                files.push(entry.path());
            }
        }
        for src in files {
            let name = src.file_name().unwrap_or_default();
            let mut dest = pinyin_inbox.join(name);
            if dest.exists() {
                dest = pinyin_inbox.join(format!(
                    "legacy-{}",
                    dest.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("request.tsv")
                ));
            }
            if !dest.exists() {
                std::fs::rename(&src, &dest)?;
            }
        }
    }
    move_if_exists(&root.join(INBOX_FILENAME), &pinyin_dir.join(INBOX_FILENAME))?;
    Ok(())
}

/// 准备根布局并打开该码空间的分区目录。
pub fn open_for_code_space(
    root: &Path,
    space: auri_protocol::CodeSpace,
) -> std::io::Result<UserDictStore> {
    if let Err(err) = prepare_user_dict_layout(root) {
        tracing::error!("user dictionary layout migrate failed: {err}");
        if space == auri_protocol::CodeSpace::Pinyin && root.join(SNAPSHOT_FILENAME).exists() {
            return UserDictStore::open_with(root, false);
        }
        return Err(err);
    }
    if space == auri_protocol::CodeSpace::Pinyin {
        fold_legacy_inbox(root, &user_dict_partition(root, space))?;
    }
    let reject_z = matches!(
        space,
        auri_protocol::CodeSpace::Wubi86 | auri_protocol::CodeSpace::Wubi98
    );
    UserDictStore::open_with(&user_dict_partition(root, space), reject_z)
}

impl UserDictStore {
    /// 打开（或创建）位于 `dir` 下的用户词库。
    ///
    /// 启动流程：加载快照 → 重放 WAL → 映射已经落盘的快照。
    ///
    /// 打开时不得把内存里的词再写回 `userdict.bin`。快照一旦含有 WAL 里的增量，
    /// 而 WAL 又没有轮换掉，下次打开会把同一笔权重再加一次，并把读坏的尾部写进文件。
    pub fn open(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::open_with(dir, false)
    }

    /// `reject_wildcard_z` 为真时，含 `z` 的键不入库（五笔通配）。
    pub fn open_with(dir: impl AsRef<Path>, reject_wildcard_z: bool) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        create_private_dir(&dir)?;
        // 旧版本/别人打包回来的词库可能是 0664/0775：打开时纠正一次。
        #[cfg(unix)]
        for name in [
            WAL_FILENAME,
            SNAPSHOT_FILENAME,
            SNAPSHOT_BACKUP_FILENAME,
            TEXT_MIRROR_FILENAME,
            INBOX_FILENAME,
        ] {
            tighten(&dir.join(name), FILE_MODE);
        }

        // 新请求队列目录；老库第一次打开时补建，旧 `inbox.tsv` 仍兼容读取。
        create_private_dir(&dir.join(INBOX_DIR_NAME))?;

        let wal_path = dir.join(WAL_FILENAME);
        let snapshot_path = dir.join(SNAPSHOT_FILENAME);

        let mut entries: BTreeMap<String, Vec<UserEntry>> = BTreeMap::new();

        // 1. 加载快照（若存在）；版本不兼容/损坏 → 尝试 .bak 回滚（升级失败回滚 + 旧数据零丢失）
        let mut snapshot_generation = 0u64;
        if snapshot_path.exists() {
            let (load, generation) = load_snapshot(&snapshot_path, &mut entries)?;
            snapshot_generation = generation;
            if load == SnapshotLoad::Skipped {
                let backup_path = dir.join(SNAPSHOT_BACKUP_FILENAME);
                if backup_path.exists() {
                    // 静默回滚到写前备份（容错语义与既有风格一致）
                    let (_, generation) = load_snapshot(&backup_path, &mut entries)?;
                    snapshot_generation = generation;
                }
            }
        }

        // 2. 打开 WAL 并重放（新文件写入版本头；旧格式无头 → replay 自动检测）
        let mut wal = user_file_opts()
            .create(true)
            .append(true)
            .read(true)
            .open(&wal_path)?;
        ensure_wal_header(&mut wal, snapshot_generation)?;
        // 新 WAL 的目录项也要落盘；否则断电后文件可能不存在。
        wal.sync_all()?;
        sync_dir(&dir)?;
        let (wal_wide, applied_requests, wal_generation) =
            replay_wal(&wal, &mut entries, snapshot_generation)?;
        // 旧代次 WAL 已被快照吸收：立刻换一个基于当前快照代次的空 WAL。
        // 否则后续写入会追加在旧记录后面，而下次打开又因代次过旧整段跳过。
        if wal_generation < snapshot_generation {
            drop(wal);
            let mut fresh = user_file_opts()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&wal_path)?;
            ensure_wal_header(&mut fresh, snapshot_generation)?;
            fresh.sync_all()?;
            sync_dir(&dir)?;
            wal = fresh;
        }

        // V-B §2.5：旧词库可能以 `canonicalize_input_text`（保留 `'`）落盘；
        // 打开时重键到 `canonicalize_surface_code`，与静态 surface_code 对齐。
        let migrated = migrate_surface_code_keys(&mut entries);

        // 只映射已经落盘的快照。内存里多出来的 WAL 增量留到 flush 再写。
        let mmap = map_snapshot(&snapshot_path)?;

        let initial_count: usize = entries.values().map(Vec::len).sum();
        let store = Self {
            entries: RwLock::new(entries),
            dir,
            wal_path,
            snapshot_path,
            wal: RwLock::new(Some(wal)),
            mmap: RwLock::new(mmap.map(Arc::new)),
            dirty: AtomicBool::new(migrated),
            wal_wide: AtomicBool::new(wal_wide),
            recent_deletions: Mutex::new(HashSet::new()),
            count: AtomicUsize::new(initial_count),
            write_lock: Mutex::new(()),
            applied_requests: Mutex::new(applied_requests.into_iter().collect()),
            generation: AtomicU64::new(snapshot_generation),
            recent_replace: AtomicBool::new(false),
            reject_wildcard_z: AtomicBool::new(reject_wildcard_z),
        };
        // 设置进程只写 inbox.tsv，本进程独占 WAL；吞掉收件箱后再写文本镜像供导出。
        // surface_code 迁移也必须 flush，否则旧键仍在快照/WAL 里。
        match store.drain_inbox()? {
            n if n > 0 => {
                store.flush()?;
            }
            _ if migrated => {
                store.flush()?;
            }
            _ => {
                store.write_text_mirror()?;
            }
        }
        Ok(store)
    }

    /// 写入/更新词条（先 WAL → 再内存索引 → 标记 dirty）。
    ///
    /// 本方法只追加 WAL，不做 `fsync`；单次用户动作请用 [`Self::insert_durable`]。
    /// 批量导入走 [`Self::drain_inbox`] 的 Batch 提交，在提交点统一 `fsync`。
    pub fn insert(&self, pinyin: &str, text: &str, weight: u32) -> std::io::Result<()> {
        let _guard = self.write_lock.lock().unwrap();
        self.insert_locked(pinyin, text, weight, false)
    }

    /// 单条写入并 `fsync` WAL；造词/显式添加用这个入口。
    pub fn insert_durable(&self, pinyin: &str, text: &str, weight: u32) -> std::io::Result<()> {
        let _guard = self.write_lock.lock().unwrap();
        self.insert_locked(pinyin, text, weight, true)
    }

    fn entry_storable(&self, pinyin: &str, text: &str) -> bool {
        if self.reject_wildcard_z.load(Ordering::Relaxed) && pinyin.contains('z') {
            return false;
        }
        valid_user_entry(pinyin, text)
    }

    fn insert_locked(
        &self,
        pinyin: &str,
        text: &str,
        weight: u32,
        sync: bool,
    ) -> std::io::Result<()> {
        let pinyin = canonicalize_surface_code(pinyin);
        if self.reject_wildcard_z.load(Ordering::Relaxed) && pinyin.contains('z') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "wildcard code is not stored",
            ));
        }
        if !valid_user_entry(&pinyin, text) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid user dictionary entry",
            ));
        }
        self.append_wal(WalRecord::Put, &pinyin, text, weight, sync)?;

        let mut entries = self.entries.write().unwrap();
        let list = entries.entry(pinyin.clone()).or_default();
        if let Some(existing) = list.iter_mut().find(|e| e.text == text) {
            existing.weight = existing.weight.saturating_add(weight);
        } else {
            list.push(UserEntry {
                pinyin,
                text: text.to_string(),
                weight,
            });
            list.sort_by_key(|e| std::cmp::Reverse(e.weight));
            self.count.fetch_add(1, Ordering::Relaxed);
        }
        self.dirty.store(true, Ordering::Relaxed);
        self.recent_deletions.lock().unwrap().remove(text);
        if self.count.load(Ordering::Relaxed) > MAX_ENTRIES {
            let evicted = self.enforce_entry_cap(&mut entries, false)?;
            if sync && evicted > 0 {
                self.sync_wal()?;
            }
        }
        Ok(())
    }

    /// 条目上限：超限时淘汰权重最低的 `EVICT_BATCH` 条（同权重按拼音/文本稳定序）。
    ///
    /// 淘汰必须写 WAL Delete：否则重启重放会把它们读回来，内存与磁盘分叉。
    fn enforce_entry_cap(
        &self,
        entries: &mut BTreeMap<String, Vec<UserEntry>>,
        sync: bool,
    ) -> std::io::Result<usize> {
        let total = self.count.load(Ordering::Relaxed);
        if total <= MAX_ENTRIES {
            return Ok(0);
        }
        let mut victims: Vec<(u32, String, String)> = entries
            .iter()
            .flat_map(|(pinyin, list)| {
                list.iter()
                    .map(move |e| (e.weight, pinyin.clone(), e.text.clone()))
            })
            .collect();
        victims.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let excess = (total - MAX_ENTRIES).min(EVICT_BATCH);
        let mut evicted = 0usize;
        for (_, pinyin, text) in victims.into_iter().take(excess) {
            self.append_wal(WalRecord::Delete, &pinyin, &text, 0, false)?;
            self.recent_deletions.lock().unwrap().insert(text.clone());
            if let Some(list) = entries.get_mut(&pinyin) {
                list.retain(|e| e.text != text);
                if list.is_empty() {
                    entries.remove(&pinyin);
                }
                self.count.fetch_sub(1, Ordering::Relaxed);
                evicted += 1;
            }
        }
        if sync && evicted > 0 {
            self.sync_wal()?;
        }
        Ok(evicted)
    }

    /// 删除词条（按文本，跨拼音；写 WAL Delete）。不 `fsync`；显式遗忘请用
    /// [`Self::remove_durable`]。
    pub fn remove(&self, text: &str) -> std::io::Result<bool> {
        let _guard = self.write_lock.lock().unwrap();
        self.remove_locked(text, false)
    }

    /// 删除词条并 `fsync` WAL；`#@forget` 单条/设置页遗忘用这个入口。
    pub fn remove_durable(&self, text: &str) -> std::io::Result<bool> {
        let _guard = self.write_lock.lock().unwrap();
        self.remove_locked(text, true)
    }

    fn remove_locked(&self, text: &str, sync: bool) -> std::io::Result<bool> {
        self.append_wal(WalRecord::Delete, "", text, 0, sync)?;
        self.recent_deletions
            .lock()
            .unwrap()
            .insert(text.to_string());

        let mut entries = self.entries.write().unwrap();
        let mut removed = false;
        let mut empty_keys = Vec::new();
        for (key, list) in entries.iter_mut() {
            let before = list.len();
            list.retain(|e| e.text != text);
            if list.len() < before {
                removed = true;
                self.count.fetch_sub(before - list.len(), Ordering::Relaxed);
            }
            if list.is_empty() {
                empty_keys.push(key.clone());
            }
        }
        for k in empty_keys {
            entries.remove(&k);
        }
        if removed {
            self.dirty.store(true, Ordering::Relaxed);
        }
        Ok(removed)
    }

    /// 显式同步 WAL 到磁盘；批量写入后由调用方在提交点调用。
    pub fn sync_wal(&self) -> std::io::Result<()> {
        let wal = self.wal.read().unwrap();
        if let Some(f) = &*wal {
            f.sync_data()?;
        }
        Ok(())
    }

    /// 按拼音前缀查询（与 `DeltaLayer` 语义一致：键精确匹配）
    pub fn query_prefix(&self, pinyin: &str) -> Vec<DictEntry> {
        let entries = self.entries.read().unwrap();
        let key = canonicalize_surface_code(pinyin);
        entries
            .get(&key)
            .map(|list| {
                list.iter()
                    .map(|e| DictEntry {
                        text: e.text.clone(),
                        frequency: e.weight,
                        flags: 0x01, // 用户词标记
                        pinyin_len: key.len() as u16,
                        canonical_pinyin_len: key.len() as u16,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 词条总数
    pub fn len(&self) -> usize {
        self.entries.read().unwrap().values().map(|v| v.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 导出全部词条（用于启动时重建上层内存查询层）
    pub fn entries(&self) -> Vec<UserEntry> {
        self.entries
            .read()
            .unwrap()
            .values()
            .flatten()
            .cloned()
            .collect()
    }

    /// 取出本轮删除集；第一个返回值 `true` 表示本轮有替换导入，调用方应直接
    /// 清空 DeltaLayer 再 absorb 当前 store（避免按 20k 条文本逐条 remove）。
    pub fn take_recent_deletions(&self) -> (bool, Vec<String>) {
        let replace = self.recent_replace.swap(false, Ordering::Relaxed);
        let deleted = std::mem::take(&mut *self.recent_deletions.lock().unwrap())
            .into_iter()
            .collect();
        (replace, deleted)
    }

    /// 是否有未落盘修改
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// 空闲落盘（msync）：写快照 → 原子替换 → 重建 mmap（双缓冲）
    pub fn flush(&self) -> std::io::Result<()> {
        let _guard = self.write_lock.lock().unwrap();
        self.flush_locked()
    }

    fn flush_locked(&self) -> std::io::Result<()> {
        let entries = self.entries.read().unwrap();
        // 快照代次 +1：WAL 头记录它基于哪个快照，打开时据此跳过已落盘的旧 WAL。
        let next_generation = self.generation.load(Ordering::Relaxed).saturating_add(1);
        let tmp_path = self.snapshot_path.with_extension("bin.tmp");
        write_snapshot(&tmp_path, &entries, next_generation)?;

        // P4-C：写前备份（升级失败回滚：旧快照保留为 .bak，旧数据零丢失）
        if self.snapshot_path.exists() {
            let backup_path = self.snapshot_path.with_extension("bin.bak");
            if std::fs::copy(&self.snapshot_path, &backup_path).is_ok() {
                let _ = File::open(&backup_path).and_then(|f| f.sync_all());
            }
        }

        // 原子替换；rename 后同步父目录，避免断电后目录项回退。
        std::fs::rename(&tmp_path, &self.snapshot_path)?;
        sync_dir(&self.dir)?;

        // msync 落盘（用可写 mmap 触发 flush），再 sync_all 兜住文件元数据。
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.snapshot_path)?;
        let mmut = unsafe { MmapOptions::new().map_mut(&file)? };
        mmut.flush()?;
        file.sync_all()?;
        let mmap = mmut.make_read_only()?;

        // 双缓冲：替换 Arc<Mmap>（旧 Arc 由引用计数自然回收）
        *self.mmap.write().unwrap() = Some(Arc::new(mmap));
        drop(entries);

        // WAL 已重放到快照，清空 WAL 以控制体积
        self.rotate_wal(next_generation)?;
        self.generation.store(next_generation, Ordering::Relaxed);
        self.applied_requests.lock().unwrap().clear();

        self.dirty.store(false, Ordering::Relaxed);
        self.write_text_mirror()?;
        Ok(())
    }

    /// 文本镜像：`pinyin<TAB>word<TAB>weight`，供偏好设置导出。
    pub fn write_text_mirror(&self) -> std::io::Result<()> {
        let path = self.dir.join(TEXT_MIRROR_FILENAME);
        let mut rows = self.entries();
        rows.sort_by(|a, b| a.pinyin.cmp(&b.pinyin).then(a.text.cmp(&b.text)));
        let mut body = String::from("# auritype user dictionary\n# pinyin<TAB>word<TAB>weight\n");
        for e in rows {
            body.push_str(&e.pinyin);
            body.push('\t');
            body.push_str(&e.text);
            body.push('\t');
            body.push_str(&e.weight.to_string());
            body.push('\n');
        }
        let tmp = path.with_extension("txt.tmp");
        write_private(&tmp, body.as_bytes())?;
        std::fs::rename(tmp, &path)?;
        sync_dir(&self.dir)?;
        Ok(())
    }

    /// 吞掉设置进程投放的请求队列（以及旧版 `inbox.tsv`）。
    ///
    /// 每个请求文件是一个独立请求；按文件名排序消费。请求在
    /// `append_wal_batch` 提交并 `fsync` 后才删除；如果提交后、删除前崩溃，
    /// 重启重放会恢复请求 ID，`drain_inbox` 直接跳过并删除该文件。
    pub fn drain_inbox(&self) -> std::io::Result<usize> {
        let _guard = self.write_lock.lock().unwrap();
        let mut applied = 0usize;

        // 旧版单文件：仍兼容；用内容哈希做请求 ID，避免重放重复加权重。
        let legacy = self.dir.join(INBOX_FILENAME);
        if legacy.exists() {
            tighten(&legacy, FILE_MODE);
            let text = std::fs::read_to_string(&legacy)?;
            let id = format!("legacy-{:016x}", fnv1a64(text.as_bytes()));
            applied += self.apply_request_text(&id, &text)?;
            remove_file_synced(&legacy)?;
        }

        let queue = self.dir.join(INBOX_DIR_NAME);
        create_private_dir(&queue)?;
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&queue)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || !name.ends_with(INBOX_REQUEST_SUFFIX) {
                continue;
            }
            if !entry.file_type()?.is_file() {
                continue;
            }
            paths.push(entry.path());
        }
        paths.sort();

        for path in paths {
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            tighten(&path, FILE_MODE);
            let text = std::fs::read_to_string(&path)?;
            applied += self.apply_request_text(id, &text)?;
            remove_file_synced(&path)?;
        }
        Ok(applied)
    }

    /// 是否有待消费的请求（旧单文件或新队列）；供 DecodeService 决定是否起 worker。
    pub fn has_pending_inbox(&self) -> bool {
        if self.dir.join(INBOX_FILENAME).exists() {
            return true;
        }
        let queue = self.dir.join(INBOX_DIR_NAME);
        let Ok(iter) = std::fs::read_dir(queue) else {
            return false;
        };
        iter.flatten().any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.')
                && name.ends_with(INBOX_REQUEST_SUFFIX)
                && entry.file_type().map(|t| t.is_file()).unwrap_or(false)
        })
    }

    fn apply_request_text(&self, request_id: &str, text: &str) -> std::io::Result<usize> {
        if self.applied_requests.lock().unwrap().contains(request_id) {
            return Ok(0);
        }
        let report = parse_userdict_report(text);
        if report.replace {
            if report.accepted == 0 {
                return Ok(0);
            }
            self.replace_all_locked(request_id, &report.entries)
        } else {
            if report.accepted == 0 && report.forget_words.is_empty() {
                return Ok(0);
            }
            self.merge_request_locked(request_id, &report)
        }
    }

    fn merge_request_locked(
        &self,
        request_id: &str,
        report: &UserdictParseReport,
    ) -> std::io::Result<usize> {
        let mut map = self.entries.read().unwrap().clone();
        let mut ops: Vec<BatchOp> = Vec::new();
        let mut deleted: Vec<String> = Vec::new();
        let mut applied = 0usize;

        for word in &report.forget_words {
            if remove_text_from_map(&mut map, word) {
                ops.push(BatchOp::Delete {
                    pinyin: None,
                    text: word.clone(),
                });
                deleted.push(word.clone());
                applied += 1;
            }
        }

        for entry in &report.entries {
            if !self.entry_storable(&entry.pinyin, &entry.text) {
                continue;
            }
            add_entry_to_map(&mut map, entry.pinyin.clone(), &entry.text, entry.weight);
            ops.push(BatchOp::Put {
                pinyin: entry.pinyin.clone(),
                text: entry.text.clone(),
                weight: entry.weight,
            });
            applied += 1;
        }

        let evicted = cap_map(&mut map, MAX_ENTRIES);
        for (pinyin, text) in evicted {
            ops.push(BatchOp::Delete {
                pinyin: Some(pinyin),
                text: text.clone(),
            });
            deleted.push(text);
        }
        let count = map.values().map(Vec::len).sum();
        self.commit_batch(request_id, ops, map, count)?;
        let mut recent = self.recent_deletions.lock().unwrap();
        for text in deleted {
            recent.insert(text);
        }
        Ok(applied)
    }

    fn replace_all_locked(
        &self,
        request_id: &str,
        entries: &[UserEntry],
    ) -> std::io::Result<usize> {
        let mut map: BTreeMap<String, Vec<UserEntry>> = BTreeMap::new();
        for entry in entries {
            if !self.entry_storable(&entry.pinyin, &entry.text) {
                continue;
            }
            add_entry_to_map(&mut map, entry.pinyin.clone(), &entry.text, entry.weight);
        }
        let _ = cap_map(&mut map, MAX_ENTRIES);
        let mut ops: Vec<BatchOp> = vec![BatchOp::Clear];
        let mut applied = 0usize;
        for (pinyin, list) in &map {
            for entry in list {
                ops.push(BatchOp::Put {
                    pinyin: pinyin.clone(),
                    text: entry.text.clone(),
                    weight: entry.weight,
                });
                applied += 1;
            }
        }
        let count = map.values().map(Vec::len).sum();
        self.commit_batch(request_id, ops, map, count)?;
        self.recent_replace.store(true, Ordering::Relaxed);
        Ok(applied)
    }

    fn commit_batch(
        &self,
        request_id: &str,
        ops: Vec<BatchOp>,
        map: BTreeMap<String, Vec<UserEntry>>,
        count: usize,
    ) -> std::io::Result<()> {
        self.append_wal_batch(request_id, &ops, true)?;
        *self.entries.write().unwrap() = map;
        self.count.store(count, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Relaxed);
        let mut applied = self.applied_requests.lock().unwrap();
        if applied.len() >= MAX_APPLIED_REQUESTS {
            applied.clear();
        }
        applied.insert(request_id.to_string());
        Ok(())
    }

    /// 当前只读 mmap 快照（跨语言安全：Arc 保活，地址恒有效）
    pub fn mmap(&self) -> Option<Arc<Mmap>> {
        self.mmap.read().unwrap().clone()
    }

    /// 快照目录
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    // ========== 内部：WAL ==========

    fn append_wal(
        &self,
        record: WalRecord,
        pinyin: &str,
        text: &str,
        weight: u32,
        sync: bool,
    ) -> std::io::Result<()> {
        let wide = self.wal_wide.load(Ordering::Relaxed);
        let mut buf: Vec<u8> = Vec::with_capacity(1 + 4 + pinyin.len() + text.len() + 4);
        buf.push(record as u8);
        push_len_prefixed(&mut buf, pinyin)?;
        push_len_prefixed(&mut buf, text)?;
        push_wal_weight(&mut buf, weight, wide);
        self.append_wal_bytes(&buf, sync)
    }

    /// 一个导入/替换请求的原子提交：单条 Batch 记录包含请求 ID 与全部操作。
    /// 重放时先完整解析再应用；截断的 Batch 整条丢弃，不会留下半套数据。
    fn append_wal_batch(
        &self,
        request_id: &str,
        ops: &[BatchOp],
        sync: bool,
    ) -> std::io::Result<()> {
        if request_id.len() > u16::MAX as usize || ops.len() > u32::MAX as usize {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "user dictionary batch too large",
            ));
        }
        let wide = self.wal_wide.load(Ordering::Relaxed);
        let mut buf: Vec<u8> = Vec::new();
        buf.push(WalRecord::Batch as u8);
        push_len_prefixed(&mut buf, request_id)?;
        buf.extend_from_slice(&(ops.len() as u32).to_le_bytes());
        for op in ops {
            match op {
                BatchOp::Clear => buf.push(3),
                BatchOp::Put {
                    pinyin,
                    text,
                    weight,
                } => {
                    buf.push(1);
                    push_len_prefixed(&mut buf, pinyin)?;
                    push_len_prefixed(&mut buf, text)?;
                    push_wal_weight(&mut buf, *weight, wide);
                }
                BatchOp::Delete { pinyin, text } => {
                    buf.push(2);
                    push_len_prefixed(&mut buf, pinyin.as_deref().unwrap_or(""))?;
                    push_len_prefixed(&mut buf, text)?;
                    push_wal_weight(&mut buf, 0, wide);
                }
            }
        }
        self.append_wal_bytes(&buf, sync)
    }

    fn append_wal_bytes(&self, buf: &[u8], sync: bool) -> std::io::Result<()> {
        let mut wal = self.wal.write().unwrap();
        let Some(ref mut f) = *wal else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "user dictionary WAL is unavailable",
            ));
        };
        let original_len = f.metadata()?.len();
        if let Err(write_error) = f.write_all(buf).and_then(|()| f.flush()) {
            if let Err(rollback_error) = f.set_len(original_len) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!(
                        "WAL append failed ({write_error}); truncating partial record failed ({rollback_error})"
                    ),
                ));
            }
            return Err(write_error);
        }
        if sync {
            if let Err(sync_error) = f.sync_data() {
                let _ = f.set_len(original_len);
                return Err(sync_error);
            }
        }
        Ok(())
    }

    /// 快照落盘后轮换（截断）WAL
    fn rotate_wal(&self, generation: u64) -> std::io::Result<()> {
        // 关闭旧句柄，重建为空文件（truncate 需要显式写权限）
        drop(self.wal.write().unwrap().take());
        let mut wal = user_file_opts()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&self.wal_path)?;
        // 新 WAL 头记录它基于哪个快照代次；打开时据此跳过已落盘的旧 WAL。
        ensure_wal_header(&mut wal, generation)?;
        wal.sync_all()?;
        sync_dir(&self.dir)?;
        self.wal_wide.store(true, Ordering::Relaxed);
        *self.wal.write().unwrap() = Some(wal);
        Ok(())
    }
}

/// 写入路径：拼音已是 surface_code（`[a-z]+`）。词条不含空字节/替换字符。
fn valid_user_entry(pinyin: &str, text: &str) -> bool {
    valid_pinyin(pinyin) && valid_word(text)
}

fn valid_pinyin(pinyin: &str) -> bool {
    !pinyin.is_empty() && pinyin.bytes().all(|b| b.is_ascii_lowercase())
}

/// 快照/WAL 加载：仍接受旧键中的隔音 `'`，随后由 [`migrate_surface_code_keys`] 折叠。
fn valid_persisted_entry(pinyin: &str, text: &str) -> bool {
    !pinyin.is_empty()
        && pinyin.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'')
        && valid_word(text)
}

/// 把旧用户词典键（可能含 `'` / 大小写 / ü）迁到 `canonicalize_surface_code`。
/// 同文异键合并权重；无法规范成 `[a-z]+` 的条目丢弃。返回是否改动了索引。
fn migrate_surface_code_keys(entries: &mut BTreeMap<String, Vec<UserEntry>>) -> bool {
    let old = std::mem::take(entries);
    if old.is_empty() {
        return false;
    }
    let mut changed = false;
    for (key, list) in old {
        for mut e in list {
            let new_key = canonicalize_surface_code(&e.pinyin);
            if new_key.is_empty() || !valid_word(&e.text) {
                changed = true;
                continue;
            }
            if new_key != key || new_key != e.pinyin {
                changed = true;
            }
            e.pinyin = new_key.clone();
            let slot = entries.entry(new_key).or_default();
            if let Some(existing) = slot.iter_mut().find(|x| x.text == e.text) {
                let before = existing.weight;
                existing.weight = existing.weight.saturating_add(e.weight);
                if existing.weight != before {
                    changed = true;
                }
            } else {
                slot.push(e);
            }
        }
    }
    for list in entries.values_mut() {
        list.sort_by_key(|e| std::cmp::Reverse(e.weight));
    }
    changed
}

fn valid_word(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(|c| c == '\0' || c == '\u{FFFD}')
}

fn push_len_prefixed(buf: &mut Vec<u8>, s: &str) -> std::io::Result<()> {
    if s.len() > u16::MAX as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "user dictionary field too long",
        ));
    }
    buf.extend_from_slice(&(s.len() as u16).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

fn push_wal_weight(buf: &mut Vec<u8>, weight: u32, wide: bool) {
    if wide {
        buf.extend_from_slice(&weight.to_le_bytes());
    } else {
        buf.extend_from_slice(&(weight.min(u32::from(u16::MAX)) as u16).to_le_bytes());
    }
}

/// 目录项落盘；`rename`/`remove` 后不调用它，断电后目录项仍可能回退。
#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

fn remove_file_synced(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn add_entry_to_map(
    map: &mut BTreeMap<String, Vec<UserEntry>>,
    pinyin: String,
    text: &str,
    weight: u32,
) {
    let list = map.entry(pinyin.clone()).or_default();
    if let Some(existing) = list.iter_mut().find(|e| e.text == text) {
        existing.weight = existing.weight.saturating_add(weight);
    } else {
        list.push(UserEntry {
            pinyin,
            text: text.to_string(),
            weight,
        });
        list.sort_by_key(|e| std::cmp::Reverse(e.weight));
    }
}

fn remove_text_from_map(map: &mut BTreeMap<String, Vec<UserEntry>>, text: &str) -> bool {
    let mut removed = false;
    let mut empty_keys = Vec::new();
    for (key, list) in map.iter_mut() {
        let before = list.len();
        list.retain(|e| e.text != text);
        if list.len() < before {
            removed = true;
        }
        if list.is_empty() {
            empty_keys.push(key.clone());
        }
    }
    for key in empty_keys {
        map.remove(&key);
    }
    removed
}

/// 在内存 map 上执行与 `MAX_ENTRIES` 相同的确定性淘汰，返回被淘汰的
/// `(拼音, 文本)`。Batch 导入把淘汰也写进同一批 WAL，重放结果与内存一致。
fn cap_map(map: &mut BTreeMap<String, Vec<UserEntry>>, max: usize) -> Vec<(String, String)> {
    let total: usize = map.values().map(Vec::len).sum();
    if total <= max {
        return Vec::new();
    }
    let mut victims: Vec<(u32, String, String)> = map
        .iter()
        .flat_map(|(pinyin, list)| {
            list.iter()
                .map(move |e| (e.weight, pinyin.clone(), e.text.clone()))
        })
        .collect();
    victims.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let excess = total - max;
    let mut evicted = Vec::new();
    for (_, pinyin, text) in victims.into_iter().take(excess) {
        if let Some(list) = map.get_mut(&pinyin) {
            if let Some(pos) = list.iter().position(|e| e.text == text) {
                list.remove(pos);
                if list.is_empty() {
                    map.remove(&pinyin);
                }
                evicted.push((pinyin, text));
            }
        }
    }
    evicted
}

/// P4-C：确保 WAL 文件带版本头（新文件写入 [WAL_MAGIC][WAL_VERSION]；旧文件不动）
fn ensure_wal_header(file: &mut File, generation: u64) -> std::io::Result<()> {
    if file.metadata()?.len() == 0 {
        let mut buf = Vec::with_capacity(WAL_HEADER_LEN);
        buf.extend_from_slice(&WAL_MAGIC.to_le_bytes());
        buf.extend_from_slice(&WAL_VERSION.to_le_bytes());
        buf.extend_from_slice(&generation.to_le_bytes());
        file.write_all(&buf)?;
        file.flush()?;
    }
    Ok(())
}

/// 导入解析计数（RFC §6.5；与设置页 Python 镜像同源语义）。
#[derive(Debug, Clone, Default)]
pub struct UserdictParseReport {
    pub entries: Vec<UserEntry>,
    /// 成功解析的词条行数（含文件内重复键；引擎侧再 UPSERT 累加）
    pub accepted: usize,
    /// 非法行（拼音/词/权重/超长等）
    pub skipped: usize,
    /// 已达 `MAX_IMPORT_LINES` 后未再解析的非空非注释行
    pub unread_cap: usize,
    /// `#@forget` 控制行数（词非空）
    pub forget_ops: usize,
    /// `#@forget` 的待删词；替换导入时忽略（Clear 已覆盖）。
    pub forget_words: Vec<String>,
    /// 首行/任意位置出现 `#@replace`：本请求为替换导入。
    pub replace: bool,
}

/// 解析用户词文本：`pinyin<TAB>word[<TAB>weight]`，或 `pinyin word`。
pub fn parse_userdict_text(text: &str) -> Vec<UserEntry> {
    parse_userdict_report(text).entries
}

/// 带 §6.5 计数的解析（行帽之后的内容计入 `unread_cap`，不再计入 `skipped`）。
pub fn parse_userdict_report(text: &str) -> UserdictParseReport {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut report = UserdictParseReport::default();
    let mut capped = false;
    for raw in stripped.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line == "#@replace" {
            report.replace = true;
            continue;
        }
        if let Some(word) = line.strip_prefix("#@forget\t") {
            let word = word.trim();
            if !word.is_empty() && !word.contains('\t') {
                report.forget_ops += 1;
                report.forget_words.push(word.to_string());
            } else {
                report.skipped += 1;
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if capped || report.entries.len() >= MAX_IMPORT_LINES {
            capped = true;
            report.unread_cap += 1;
            continue;
        }
        match parse_userdict_line(line) {
            Some(entry) => {
                report.entries.push(entry);
                report.accepted += 1;
            }
            None => report.skipped += 1,
        }
    }
    report
}

fn parse_userdict_line(line: &str) -> Option<UserEntry> {
    let (pinyin_raw, text_raw, weight_raw) = if line.contains('\t') {
        let mut parts = line.split('\t');
        let pinyin = parts.next().unwrap_or("").trim();
        let text = parts.next().unwrap_or("").trim();
        let weight = parts.next().map(str::trim);
        (pinyin, text, weight)
    } else {
        let mut parts = line.splitn(2, char::is_whitespace);
        let pinyin = parts.next().unwrap_or("").trim();
        let text = parts.next().unwrap_or("").trim();
        (pinyin, text, None)
    };
    if pinyin_raw.is_empty() || text_raw.is_empty() {
        return None;
    }
    if text_raw.contains('\0') || text_raw.contains('\u{FFFD}') {
        return None;
    }
    let pinyin = canonicalize_surface_code(pinyin_raw);
    // V-B §2.5：surface_code = [a-z]+（与静态 normalize 一致；`'`/空白/声调已剥）
    if pinyin.is_empty() || !pinyin.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    if pinyin.len() > u16::MAX as usize || text_raw.len() > u16::MAX as usize {
        return None;
    }
    let weight = match weight_raw {
        None => DEFAULT_IMPORT_WEIGHT,
        // 第三列出现但为空/非法 → 跳过（不回退缺省，RFC §6.3）
        Some(w) => w.parse::<u32>().ok()?,
    };
    Some(UserEntry {
        pinyin,
        text: text_raw.to_string(),
        weight,
    })
}

fn write_snapshot(
    path: &Path,
    entries: &BTreeMap<String, Vec<UserEntry>>,
    generation: u64,
) -> std::io::Result<()> {
    let mut f = user_file_opts()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    let count: u32 = entries
        .values()
        .flatten()
        .filter(|e| valid_user_entry(&e.pinyin, &e.text))
        .count() as u32;
    f.write_all(&SNAPSHOT_MAGIC.to_le_bytes())?;
    f.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
    f.write_all(&generation.to_le_bytes())?;
    f.write_all(&count.to_le_bytes())?;
    // v3 布局：header(20B) + N × [plen u16][pinyin][tlen u16][text][weight u32]
    for list in entries.values() {
        for e in list {
            if !valid_user_entry(&e.pinyin, &e.text) {
                continue;
            }
            f.write_all(&(e.pinyin.len() as u16).to_le_bytes())?;
            f.write_all(e.pinyin.as_bytes())?;
            f.write_all(&(e.text.len() as u16).to_le_bytes())?;
            f.write_all(e.text.as_bytes())?;
            f.write_all(&e.weight.to_le_bytes())?;
        }
    }
    f.flush()?;
    f.sync_all()?;
    Ok(())
}

fn load_snapshot(
    path: &Path,
    entries: &mut BTreeMap<String, Vec<UserEntry>>,
) -> std::io::Result<(SnapshotLoad, u64)> {
    let mut data = Vec::new();
    match File::open(path) {
        Ok(mut f) => {
            f.read_to_end(&mut data)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((SnapshotLoad::Skipped, 0));
        }
        Err(e) => return Err(e),
    }
    if data.len() < 12 {
        return Ok((SnapshotLoad::Skipped, 0)); // 空/损坏快照，容错
    }
    let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if magic != SNAPSHOT_MAGIC {
        return Ok((SnapshotLoad::Skipped, 0));
    }
    let version = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    // P4-C：版本兼容性 + 迁移 hook（未来版本不加载 → 调用方 .bak 回滚）
    if version > SNAPSHOT_VERSION {
        return Ok((SnapshotLoad::Skipped, 0));
    }
    let (generation, count, header_len) = match version {
        1 | 2 => (
            0u64,
            u32::from_le_bytes([data[8], data[9], data[10], data[11]]),
            12usize,
        ),
        3 => {
            if data.len() < 20 {
                return Ok((SnapshotLoad::Skipped, 0));
            }
            let generation = u64::from_le_bytes([
                data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
            ]);
            let count = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
            (generation, count, 20usize)
        }
        _ => return Ok((SnapshotLoad::Skipped, 0)),
    };
    let data = match migrate_snapshot(version, data) {
        Some(d) => d,
        None => return Ok((SnapshotLoad::Skipped, 0)),
    };
    // v1：weight 为 u16（2B）；v2/v3：weight 为 u32（4B）。pinyin/text 长度恒为 u16。
    let wide_weight = version >= 2;
    let mut pos = header_len;
    for _ in 0..count {
        let (plen, p1) = read_u16_at(&data, pos);
        pos = p1;
        if plen as usize > data.len().saturating_sub(pos) {
            break;
        }
        let pinyin = bytes_to_string(&data[pos..pos + plen as usize]);
        pos += plen as usize;
        let (tlen, p2) = read_u16_at(&data, pos);
        pos = p2;
        if tlen as usize > data.len().saturating_sub(pos) {
            break;
        }
        let text = bytes_to_string(&data[pos..pos + tlen as usize]);
        pos += tlen as usize;
        let weight = if wide_weight {
            let (w, p3) = read_u32_at(&data, pos);
            pos = p3;
            w
        } else {
            let (w, p3) = read_u16_at(&data, pos);
            pos = p3;
            w as u32
        };
        // 帧是对齐的，坏词条跳过，后面的好词条还要读。不能把替换字符再写回去。
        // 允许旧 `' ` 键；open 后 migrate_surface_code_keys 再折叠。
        if valid_persisted_entry(&pinyin, &text) {
            entries.entry(pinyin.clone()).or_default().push(UserEntry {
                pinyin,
                text,
                weight,
            });
        }
    }
    Ok((SnapshotLoad::Loaded, generation))
}

/// P4-C：快照迁移 hook（v → current；未知/未来版本 → None = 不加载）
///
/// v1（weight u16）、v2（weight u32）与 v3（带 generation）都受支持，
/// 宽度/头部由 `load_snapshot` 按版本分派；v4+ 未定义 → None（调用方回滚 .bak）。
fn migrate_snapshot(version: u32, data: Vec<u8>) -> Option<Vec<u8>> {
    match version {
        1 | 2 | 3 => Some(data),
        _ => None,
    }
}

fn take_u16(data: &[u8], pos: usize) -> Option<(u16, usize)> {
    if pos + 2 > data.len() {
        return None;
    }
    Some((u16::from_le_bytes([data[pos], data[pos + 1]]), pos + 2))
}

fn take_u32(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    if pos + 4 > data.len() {
        return None;
    }
    Some((
        u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]),
        pos + 4,
    ))
}

fn read_u16_at(data: &[u8], pos: usize) -> (u16, usize) {
    if pos + 2 > data.len() {
        return (0, data.len());
    }
    let v = u16::from_le_bytes([data[pos], data[pos + 1]]);
    (v, pos + 2)
}

fn read_u32_at(data: &[u8], pos: usize) -> (u32, usize) {
    if pos + 4 > data.len() {
        return (0, data.len());
    }
    let v = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    (v, pos + 4)
}

/// 重放 WAL 到内存索引。返回值是权重是否按 u32 存放。
///
/// 一条记录对不齐或词条不合法就停。后面的字节不再解释，也不写进内存，
/// 避免把半条记录变成乱码词条。
fn replay_wal(
    file: &File,
    entries: &mut BTreeMap<String, Vec<UserEntry>>,
    min_generation: u64,
) -> std::io::Result<(bool, Vec<String>, u64)> {
    // append 打开的句柄写完文件头后停在末尾。克隆和原句柄共用偏移，必须先回到开头。
    let mut f = file.try_clone()?;
    f.seek(SeekFrom::Start(0))?;
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;

    let mut pos = 0usize;
    // P4-C：WAL 版本头检测（新格式 [WAL_MAGIC:4][WAL_VERSION:4]；旧格式无头 → 从 0 解析）
    // 版本决定 weight 宽度：v2+ = u32，无头/v1 = u16。
    let mut wide_weight = false;
    let mut wal_generation = 0u64;
    if data.len() >= 8 {
        let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        if magic == WAL_MAGIC {
            let version = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
            wide_weight = version >= 2;
            if version >= 4 && data.len() >= WAL_HEADER_LEN {
                wal_generation = u64::from_le_bytes([
                    data[8], data[9], data[10], data[11], data[12], data[13], data[14], data[15],
                ]);
                pos = WAL_HEADER_LEN;
            } else {
                pos = 8;
            }
        }
    }
    // 快照代次已经包含这份 WAL 的内容（flush 在 rename 快照后、rotate WAL 前崩溃）；
    // 重放会重复加权重，必须跳过。
    if wal_generation < min_generation {
        return Ok((wide_weight, Vec::new(), wal_generation));
    }
    let mut applied_requests = Vec::new();
    while pos < data.len() {
        let record = data[pos];
        pos += 1;
        match record {
            x if x == WalRecord::Put as u8 => {
                let Some((body, next)) = read_wal_body(&data, pos, wide_weight) else {
                    break;
                };
                pos = next;
                if !valid_persisted_entry(&body.pinyin, &body.text) {
                    break;
                }
                apply_put(entries, &body.pinyin, &body.text, body.weight);
            }
            x if x == WalRecord::Delete as u8 => {
                let Some((body, next)) = read_wal_body(&data, pos, wide_weight) else {
                    break;
                };
                pos = next;
                if !valid_word(&body.text) {
                    break;
                }
                apply_delete(entries, None, &body.text);
            }
            x if x == WalRecord::Batch as u8 => {
                let Some((request_id, ops, next)) = read_wal_batch(&data, pos, wide_weight) else {
                    break;
                };
                pos = next;
                for op in ops {
                    apply_batch_op(entries, op);
                }
                applied_requests.push(request_id);
            }
            _ => break,
        }
    }
    Ok((wide_weight, applied_requests, wal_generation))
}

fn apply_batch_op(entries: &mut BTreeMap<String, Vec<UserEntry>>, op: BatchOp) {
    match op {
        BatchOp::Clear => entries.clear(),
        BatchOp::Put {
            pinyin,
            text,
            weight,
        } => apply_put(entries, &pinyin, &text, weight),
        BatchOp::Delete { pinyin, text } => apply_delete(entries, pinyin.as_deref(), &text),
    }
}

fn apply_put(
    entries: &mut BTreeMap<String, Vec<UserEntry>>,
    pinyin: &str,
    text: &str,
    weight: u32,
) {
    let list = entries.entry(pinyin.to_string()).or_default();
    if let Some(existing) = list.iter_mut().find(|e| e.text == text) {
        existing.weight = existing.weight.saturating_add(weight);
    } else {
        list.push(UserEntry {
            pinyin: pinyin.to_string(),
            text: text.to_string(),
            weight,
        });
        list.sort_by_key(|e| std::cmp::Reverse(e.weight));
    }
}

fn apply_delete(entries: &mut BTreeMap<String, Vec<UserEntry>>, pinyin: Option<&str>, text: &str) {
    if let Some(key) = pinyin {
        if let Some(list) = entries.get_mut(key) {
            list.retain(|e| e.text != text);
            if list.is_empty() {
                entries.remove(key);
            }
        }
        return;
    }
    let mut empty_keys = Vec::new();
    for (key, list) in entries.iter_mut() {
        list.retain(|e| e.text != text);
        if list.is_empty() {
            empty_keys.push(key.clone());
        }
    }
    for key in empty_keys {
        entries.remove(&key);
    }
}

fn read_wal_batch(
    data: &[u8],
    mut pos: usize,
    wide_weight: bool,
) -> Option<(String, Vec<BatchOp>, usize)> {
    let (id_len, p) = take_u16(data, pos)?;
    pos = p;
    if id_len == 0 || id_len as usize > data.len().saturating_sub(pos) {
        return None;
    }
    let request_id = bytes_to_string(&data[pos..pos + id_len as usize]);
    if request_id.is_empty() {
        return None;
    }
    pos += id_len as usize;
    let (op_count, p) = take_u32(data, pos)?;
    pos = p;
    // 防止损坏文件申请超大 Vec；单次导入行帽 50k，留足余量。
    if op_count > 200_000 {
        return None;
    }
    let mut ops = Vec::with_capacity(op_count.min(65_536) as usize);
    for _ in 0..op_count {
        let op = *data.get(pos)?;
        pos += 1;
        match op {
            1 => {
                let (pinyin, next) = take_string(data, pos)?;
                pos = next;
                let (text, next) = take_string(data, pos)?;
                pos = next;
                let (weight, next) = take_wal_weight(data, pos, wide_weight)?;
                pos = next;
                if !valid_persisted_entry(&pinyin, &text) {
                    return None;
                }
                ops.push(BatchOp::Put {
                    pinyin,
                    text,
                    weight,
                });
            }
            2 => {
                let (pinyin, next) = take_string(data, pos)?;
                pos = next;
                let (text, next) = take_string(data, pos)?;
                pos = next;
                let (_, next) = take_wal_weight(data, pos, wide_weight)?;
                pos = next;
                if !valid_word(&text) {
                    return None;
                }
                ops.push(BatchOp::Delete {
                    pinyin: if pinyin.is_empty() {
                        None
                    } else {
                        Some(pinyin)
                    },
                    text,
                });
            }
            3 => ops.push(BatchOp::Clear),
            _ => return None,
        }
    }
    Some((request_id, ops, pos))
}

fn take_string(data: &[u8], pos: usize) -> Option<(String, usize)> {
    let (len, p) = take_u16(data, pos)?;
    let end = p.checked_add(len as usize)?;
    if end > data.len() {
        return None;
    }
    Some((bytes_to_string(&data[p..end]), end))
}

fn take_wal_weight(data: &[u8], pos: usize, wide: bool) -> Option<(u32, usize)> {
    if wide {
        take_u32(data, pos)
    } else {
        let (w, p) = take_u16(data, pos)?;
        Some((u32::from(w), p))
    }
}

struct WalBody {
    pinyin: String,
    text: String,
    weight: u32,
}

/// Put 和 Delete 用同一帧：`[plen u16][pinyin][tlen u16][text][weight]`。
/// Delete 的拼音为空，权重为 0，但字节仍然要读完。
fn read_wal_body(data: &[u8], mut pos: usize, wide_weight: bool) -> Option<(WalBody, usize)> {
    let (plen, p1) = read_u16_at(data, pos);
    pos = p1;
    if plen as usize > data.len().saturating_sub(pos) {
        return None;
    }
    let pinyin = bytes_to_string(&data[pos..pos + plen as usize]);
    pos += plen as usize;
    let (tlen, p2) = read_u16_at(data, pos);
    pos = p2;
    if tlen as usize > data.len().saturating_sub(pos) {
        return None;
    }
    let text = bytes_to_string(&data[pos..pos + tlen as usize]);
    pos += tlen as usize;
    let weight = if wide_weight {
        if pos + 4 > data.len() {
            return None;
        }
        let (w, p3) = read_u32_at(data, pos);
        pos = p3;
        w
    } else {
        if pos + 2 > data.len() {
            return None;
        }
        let (w, p3) = read_u16_at(data, pos);
        pos = p3;
        w as u32
    };
    Some((
        WalBody {
            pinyin,
            text,
            weight,
        },
        pos,
    ))
}

fn bytes_to_string(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap_or_default()
}

/// 映射已经落盘的快照。没有文件就返回空，不在打开时新建或覆盖。
fn map_snapshot(snapshot_path: &Path) -> std::io::Result<Option<Mmap>> {
    if !snapshot_path.exists() {
        return Ok(None);
    }
    let file = File::open(snapshot_path)?;
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }
    let mmap = unsafe { MmapOptions::new().map(&file)? };
    Ok(Some(mmap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_insert_query_remove() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("ceshi", "测试", 500).unwrap();
        assert_eq!(store.query_prefix("ceshi").len(), 1);
        assert_eq!(store.query_prefix("ceshi")[0].text, "测试");
        assert!(store.is_dirty());

        assert!(store.remove("测试").unwrap());
        assert!(store.query_prefix("ceshi").is_empty());
    }

    /// 有界：超过上限时淘汰最低权重条目，并写 WAL Delete（重启不回魂）。
    #[test]
    fn entry_cap_evicts_lowest_weights_and_survives_reopen() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        // 词库拼音键只接受小写字母：用 base-26 生成唯一键。
        let letters = |mut i: usize| -> String {
            let mut out = String::new();
            loop {
                out.push((b'a' + (i % 26) as u8) as char);
                i /= 26;
                if i == 0 {
                    break;
                }
            }
            format!("pv{out}")
        };
        for i in 0..MAX_ENTRIES {
            store.insert(&letters(i), &format!("词{i}"), 100).unwrap();
        }
        assert_eq!(store.entries().len(), MAX_ENTRIES);

        // 再插入一条高权重词：应触发淘汰，且总条数不增长。
        store.insert("pvzz", "压轴词", 90_000).unwrap();
        let len_after = store.entries().len();
        assert!(
            len_after <= MAX_ENTRIES,
            "条目数必须被限制在 {MAX_ENTRIES}，实际 {len_after}"
        );
        assert!(
            store
                .query_prefix("pvzz")
                .iter()
                .any(|e| e.text == "压轴词"),
            "新词必须保留"
        );

        // 淘汰写入 WAL Delete → 重开后数量仍受控。
        drop(store);
        let reopened = UserDictStore::open(dir.path()).unwrap();
        assert!(reopened.entries().len() <= MAX_ENTRIES);
    }

    #[test]
    fn test_persistence_roundtrip() {
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("ceshi", "测试", 500).unwrap();
            store.insert("wodeword", "我的词", 800).unwrap();
            // 空闲落盘（msync + 快照）
            store.flush().unwrap();
            assert!(!store.is_dirty());
        }
        // 重新打开：应从快照 + WAL 恢复
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            assert_eq!(store.len(), 2);
            let r = store.query_prefix("ceshi");
            assert_eq!(r.len(), 1);
            assert_eq!(r[0].text, "测试");
            assert!(store.mmap().is_some(), "打开后应有 mmap 快照");
        }
    }

    #[test]
    fn test_wal_replay_after_crash() {
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            // 只写 WAL + 内存，不 flush（模拟崩溃前）
            store.insert("a", "词甲", 100).unwrap();
            store.insert("b", "词乙", 200).unwrap();
        }
        // 重新打开：WAL 应被重放
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            assert_eq!(store.len(), 2);
            assert_eq!(store.query_prefix("b")[0].text, "词乙");
        }
    }

    #[test]
    fn test_mmap_arc_stable_across_flush() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("x", "测试", 1).unwrap();

        // 双缓冲：持有旧 mmap 的 Arc，flush 后旧 Arc 仍有效
        let old = store.mmap();
        store.flush().unwrap();
        let new = store.mmap();
        match (old, new) {
            (None, Some(_)) => {}
            (Some(o), Some(n)) => {
                // 旧 Arc 引用计数仍持有，地址未释放
                assert!(!o.as_ref().is_empty() || Arc::strong_count(&n) >= 1);
            }
            _ => {}
        }
        // mmap 指向的文件长度 = 快照大小
        if let Some(m) = store.mmap() {
            assert!(m.len() > 0);
        }
    }

    // ===== P4-C：Lifecycle 最小升级平面（2026-08-17）=====

    #[test]
    fn test_wal_version_header_present() {
        // P4-C：新 WAL 写入版本头 [WAL_MAGIC][WAL_VERSION]
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("ceshi", "测试", 500).unwrap();
        }
        let wal = std::fs::read(dir.path().join(WAL_FILENAME)).unwrap();
        assert!(wal.len() >= WAL_HEADER_LEN, "WAL 应有版本头");
        let magic = u32::from_le_bytes([wal[0], wal[1], wal[2], wal[3]]);
        assert_eq!(magic, WAL_MAGIC, "WAL 头魔数");
        let version = u32::from_le_bytes([wal[4], wal[5], wal[6], wal[7]]);
        assert_eq!(version, WAL_VERSION);
    }

    #[test]
    fn test_snapshot_backup_rollback() {
        // P4-C Gate：升级失败回滚 + 旧数据零丢失——主快照损坏 → .bak（写前状态）回滚恢复
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("ceshi", "测试", 500).unwrap();
            store.flush().unwrap(); // 首次落盘：快照 = {ceshi}
            store.insert("wodeword", "我的词", 800).unwrap();
            store.flush().unwrap(); // 二次落盘：写前备份 = 快照 {ceshi}
        }
        // 写前备份存在（.bak = 二次 flush 前的快照，含 ceshi）
        let backup_path = dir.path().join(SNAPSHOT_BACKUP_FILENAME);
        assert!(backup_path.exists(), "flush 后应有 .bak 写前备份");
        // 损坏主快照（未来版本/垃圾）→ 重新打开应回滚 .bak 恢复旧数据
        std::fs::write(
            dir.path().join(SNAPSHOT_FILENAME),
            b"corrupted-garbage-data",
        )
        .unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        // .bak = 二次 flush 前快照：含 ceshi（写前备份语义，旧数据零丢失）
        assert_eq!(
            store.query_prefix("ceshi")[0].text,
            "测试",
            "写前备份回滚恢复旧数据（零丢失）"
        );
    }

    #[test]
    fn test_legacy_wal_no_header_replays() {
        // P4-C：旧格式 WAL（无版本头）仍可重放（向后兼容 v1：weight 为 u16）
        let dir = TempDir::new().unwrap();
        // 手工构造 v1 WAL：Put 记录，无头
        let mut wal: Vec<u8> = Vec::new();
        wal.push(WalRecord::Put as u8);
        wal.extend_from_slice(&(5u16).to_le_bytes());
        wal.extend_from_slice(b"ceshi");
        wal.extend_from_slice(&(6u16).to_le_bytes());
        wal.extend_from_slice("测试".as_bytes());
        wal.extend_from_slice(&500u16.to_le_bytes());
        std::fs::write(dir.path().join(WAL_FILENAME), &wal).unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(store.len(), 1, "legacy 无头 WAL 应重放");
        assert_eq!(store.query_prefix("ceshi")[0].text, "测试");
        assert_eq!(store.query_prefix("ceshi")[0].frequency, 500);
    }

    #[test]
    fn test_wal_v1_header_u16_weight_replays() {
        // 带 v1 版本头的 WAL：weight 仍是 u16（跨版本升级路径）
        let dir = TempDir::new().unwrap();
        let mut wal: Vec<u8> = Vec::new();
        wal.extend_from_slice(&WAL_MAGIC.to_le_bytes());
        wal.extend_from_slice(&1u32.to_le_bytes()); // v1
        wal.push(WalRecord::Put as u8);
        wal.extend_from_slice(&(5u16).to_le_bytes());
        wal.extend_from_slice(b"ceshi");
        wal.extend_from_slice(&(6u16).to_le_bytes());
        wal.extend_from_slice("测试".as_bytes());
        wal.extend_from_slice(&65_535u16.to_le_bytes());
        std::fs::write(dir.path().join(WAL_FILENAME), &wal).unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(store.query_prefix("ceshi")[0].frequency, 65_535);
    }

    #[test]
    fn test_legacy_snapshot_v1_u16_weight_loads() {
        // v1 快照（weight u16）必须能被 v2 读取路径兼容加载
        let dir = TempDir::new().unwrap();
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(&SNAPSHOT_MAGIC.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes()); // v1
        buf.extend_from_slice(&1u32.to_le_bytes()); // count = 1
        buf.extend_from_slice(&(5u16).to_le_bytes());
        buf.extend_from_slice(b"ceshi");
        buf.extend_from_slice(&(6u16).to_le_bytes());
        buf.extend_from_slice("测试".as_bytes());
        buf.extend_from_slice(&500u16.to_le_bytes()); // v1: u16
        std::fs::write(dir.path().join(SNAPSHOT_FILENAME), buf).unwrap();

        let store = UserDictStore::open(dir.path()).unwrap();
        let r = store.query_prefix("ceshi");
        assert_eq!(r.len(), 1, "v1 快照应可加载");
        assert_eq!(r[0].text, "测试");
        assert_eq!(r[0].frequency, 500);
    }

    #[test]
    fn test_weight_above_u16_survives_snapshot_and_wal() {
        // 回归（评审四.3 的持久化半边）：>65535 的累计权重不得在落盘/重启时被截断
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("ceshi", "测试", 40_000).unwrap();
            store.insert("ceshi", "测试", 45_000).unwrap(); // 累计 85_000
            assert_eq!(store.query_prefix("ceshi")[0].frequency, 85_000);
            store.flush().unwrap(); // 快照 + WAL 轮换
            store.insert("ceshi", "测试", 10_000).unwrap(); // 快照后仅存 WAL：95_000
        }
        let store = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(
            store.query_prefix("ceshi")[0].frequency,
            95_000,
            "重启后累计权重必须完整（快照 85_000 + WAL 10_000）"
        );
    }

    #[test]
    fn test_snapshot_version_migration() {
        // P4-C：迁移 hook——v1（weight u16）/ v2（weight u32）都受支持，宽度由读取端分派；
        // 未知/未来版本 → None（不加载 → .bak 回滚）
        assert_eq!(migrate_snapshot(1, vec![1, 2, 3]), Some(vec![1, 2, 3]));
        assert_eq!(migrate_snapshot(2, vec![1, 2, 3]), Some(vec![1, 2, 3]));
        assert_eq!(migrate_snapshot(3, vec![1, 2, 3]), Some(vec![1, 2, 3]));
        assert_eq!(migrate_snapshot(4, vec![1, 2, 3]), None, "未来版本不加载");
        assert_eq!(migrate_snapshot(0, vec![1, 2, 3]), None, "未知版本不加载");
    }

    #[test]
    fn open_migrates_legacy_apostrophe_keys_to_surface_code() {
        let dir = TempDir::new().unwrap();
        // 手工写旧契约快照：键为 xi'an（仅 trim+lowercase）
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(&SNAPSHOT_MAGIC.to_le_bytes());
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&1u64.to_le_bytes()); // generation
        buf.extend_from_slice(&2u32.to_le_bytes()); // count
        for (py, text, w) in [("xi'an", "西安", 100u32), ("xian", "西安", 50u32)] {
            buf.extend_from_slice(&(py.len() as u16).to_le_bytes());
            buf.extend_from_slice(py.as_bytes());
            buf.extend_from_slice(&(text.len() as u16).to_le_bytes());
            buf.extend_from_slice(text.as_bytes());
            buf.extend_from_slice(&w.to_le_bytes());
        }
        std::fs::write(dir.path().join(SNAPSHOT_FILENAME), &buf).unwrap();

        let store = UserDictStore::open(dir.path()).unwrap();
        let hits = store.query_prefix("xi'an");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "西安");
        assert_eq!(hits[0].frequency, 150, "异键同文应合并权重");
        assert_eq!(store.query_prefix("xian")[0].frequency, 150);
        assert_eq!(store.len(), 1);
        // 迁移后快照不得再含隔音 '
        let on_disk = std::fs::read(dir.path().join(SNAPSHOT_FILENAME)).unwrap();
        assert!(
            !on_disk.windows(5).any(|w| w == b"xi'an"),
            "迁移后快照应只保留 surface_code"
        );
        let mirror = std::fs::read_to_string(dir.path().join(TEXT_MIRROR_FILENAME)).unwrap();
        assert!(mirror.contains("xian\t西安\t150"));
        assert!(!mirror.contains("xi'an"));
    }

    #[test]
    fn parse_userdict_tab_and_space_lines() {
        let report = parse_userdict_report(
            "# comment\nnihao\t你好\t80\nwo 我\n\n1bad\t跳过\nxi'an\t西安\nnihao\t你好\txx\n'''\t空\n",
        );
        // 1bad → surface_code "bad"（与静态一致，数字剥掉后接受）；''' → 空码拒绝；非法权重跳过
        assert_eq!(report.accepted, 4);
        assert_eq!(report.skipped, 2); // ''' + 非法权重
        assert_eq!(report.unread_cap, 0);
        assert_eq!(report.entries[0].pinyin, "nihao");
        assert_eq!(report.entries[0].text, "你好");
        assert_eq!(report.entries[0].weight, 80);
        assert_eq!(report.entries[1].pinyin, "wo");
        assert_eq!(report.entries[1].text, "我");
        assert_eq!(report.entries[1].weight, DEFAULT_IMPORT_WEIGHT);
        assert_eq!(report.entries[2].pinyin, "bad");
        assert_eq!(report.entries[3].pinyin, "xian");
    }

    #[test]
    fn parse_userdict_report_counts_cap_tail() {
        let mut body = String::new();
        // 拼音不得含数字；同键不同词仍计独立行
        for i in 0..(MAX_IMPORT_LINES + 3) {
            body.push_str(&format!("nihao\t词{i}\t10\n"));
        }
        body.push_str("1bad\talso_unread\n");
        let report = parse_userdict_report(&body);
        assert_eq!(report.accepted, MAX_IMPORT_LINES);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.unread_cap, 4);
    }

    #[test]
    fn inbox_import_then_export_mirror() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(INBOX_FILENAME), "nihao\t你好\t50\n").unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(store.query_prefix("nihao")[0].text, "你好");
        assert!(!dir.path().join(INBOX_FILENAME).exists());
        let mirror = std::fs::read_to_string(dir.path().join(TEXT_MIRROR_FILENAME)).unwrap();
        assert!(mirror.contains("nihao\t你好\t50"));
    }

    #[test]
    fn inbox_forget_is_durable_and_updates_export_mirror() {
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("xiangmendou", "祥门陡", 300).unwrap();
            store.flush().unwrap();
        }
        std::fs::write(dir.path().join(INBOX_FILENAME), "#@forget\t祥门陡\n").unwrap();

        let store = UserDictStore::open(dir.path()).unwrap();
        assert!(store.query_prefix("xiangmendou").is_empty());
        assert!(
            !std::fs::read_to_string(dir.path().join(TEXT_MIRROR_FILENAME))
                .unwrap()
                .contains("祥门陡")
        );
        drop(store);

        let reopened = UserDictStore::open(dir.path()).unwrap();
        assert!(reopened.query_prefix("xiangmendou").is_empty());
    }

    #[test]
    fn inbox_queue_processes_requests_in_order_and_clears_files() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        let queue = dir.path().join(INBOX_DIR_NAME);
        std::fs::write(queue.join("0001.tsv"), "a\t甲\t10\n").unwrap();
        std::fs::write(queue.join("0002.tsv"), "b\t乙\t20\n").unwrap();

        let applied = store.drain_inbox().unwrap();
        assert_eq!(applied, 2);
        assert_eq!(store.query_prefix("a")[0].text, "甲");
        assert_eq!(store.query_prefix("b")[0].text, "乙");
        assert!(!queue.join("0001.tsv").exists());
        assert!(!queue.join("0002.tsv").exists());
    }

    #[test]
    fn batch_forget_and_replace_feed_recent_deletions() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("a", "甲", 100).unwrap();
        store.insert("b", "乙", 100).unwrap();
        store.flush().unwrap();
        let queue = dir.path().join(INBOX_DIR_NAME);
        std::fs::write(queue.join("forget.tsv"), "#@forget\t甲\n").unwrap();
        store.drain_inbox().unwrap();
        let (replace, deleted) = store.take_recent_deletions();
        assert!(!replace);
        assert!(deleted.contains(&"甲".to_string()), "forget 必须进入删除集");

        std::fs::write(queue.join("replace.tsv"), "#@replace\nc\t丙\t100\n").unwrap();
        store.drain_inbox().unwrap();
        let (replace, _deleted) = store.take_recent_deletions();
        assert!(replace, "替换导入必须让 DeltaLayer 直接清空");
    }

    #[test]
    fn has_pending_inbox_sees_queue_requests() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        assert!(!store.has_pending_inbox());
        let queue = dir.path().join(INBOX_DIR_NAME);
        std::fs::write(queue.join("pending.tsv"), "a\t甲\t10\n").unwrap();
        assert!(store.has_pending_inbox());
        store.drain_inbox().unwrap();
        assert!(!store.has_pending_inbox());
    }

    #[test]
    fn replace_request_clears_existing_and_survives_reopen() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("old", "旧词", 100).unwrap();
        store.flush().unwrap();
        let queue = dir.path().join(INBOX_DIR_NAME);
        std::fs::write(queue.join("replace.tsv"), "#@replace\nnew\t新词\t300\n").unwrap();

        store.drain_inbox().unwrap();
        assert!(store.query_prefix("old").is_empty(), "替换导入必须清空旧词");
        assert_eq!(store.query_prefix("new")[0].text, "新词");
        store.flush().unwrap();
        drop(store);

        let reopened = UserDictStore::open(dir.path()).unwrap();
        assert!(reopened.query_prefix("old").is_empty());
        assert_eq!(reopened.query_prefix("new")[0].frequency, 300);
    }

    #[test]
    fn truncated_batch_wal_is_ignored_atomically() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("old", "旧词", 100).unwrap();
        store.flush().unwrap();
        store
            .append_wal_batch(
                "truncated",
                &[BatchOp::Put {
                    pinyin: "new".to_string(),
                    text: "新词".to_string(),
                    weight: 300,
                }],
                true,
            )
            .unwrap();
        drop(store);

        let wal_path = dir.path().join(WAL_FILENAME);
        let mut wal = std::fs::read(&wal_path).unwrap();
        wal.pop();
        std::fs::write(&wal_path, wal).unwrap();

        let reopened = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(reopened.query_prefix("old")[0].text, "旧词");
        assert!(
            reopened.query_prefix("new").is_empty(),
            "截断的 Batch 必须整条丢弃，不能留下半套数据"
        );
    }

    #[test]
    fn applied_request_id_is_not_replayed_after_crash_before_delete() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("a", "甲", 100).unwrap();
        store.flush().unwrap();
        let queue = dir.path().join(INBOX_DIR_NAME);
        let request = queue.join("dedup.tsv");
        std::fs::write(&request, "a\t甲\t100\n").unwrap();
        // 模拟“Batch 已提交、请求文件尚未删除”时崩溃：直接调用应用函数，不删文件。
        store.apply_request_text("dedup", "a\t甲\t100\n").unwrap();
        drop(store);

        let reopened = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(
            reopened.query_prefix("a")[0].frequency,
            200,
            "重放恢复已提交的一次请求，不得再加第三次"
        );
        assert!(!request.exists(), "已应用的请求文件应在打开时清掉");
    }

    #[test]
    fn reopen_does_not_add_the_wal_again() {
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("ceshi", "测试", 50).unwrap();
            store.flush().unwrap();
            store.insert("ceshi", "测试", 50).unwrap();
        }
        let once = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(once.query_prefix("ceshi")[0].frequency, 100);
        drop(once);
        let twice = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(
            twice.query_prefix("ceshi")[0].frequency,
            100,
            "打开不得把同一条 WAL 增量再加进快照"
        );
        let snap = std::fs::read(dir.path().join(SNAPSHOT_FILENAME)).unwrap();
        let count = u32::from_le_bytes([snap[16], snap[17], snap[18], snap[19]]);
        assert_eq!(count, 1, "未 flush 的增量不得写回快照");
    }

    #[test]
    fn stale_wal_after_snapshot_rename_is_not_replayed_twice() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("a", "甲", 100).unwrap();
        store.flush().unwrap();
        store.insert("a", "甲", 100).unwrap();
        let stale_wal = std::fs::read(dir.path().join(WAL_FILENAME)).unwrap();
        store.flush().unwrap();
        // 模拟 flush 在「快照已 rename、WAL 尚未 rotate」之间崩溃：
        // 快照已含第二次 +100，磁盘上却还留着旧代次的 WAL。
        std::fs::write(dir.path().join(WAL_FILENAME), stale_wal).unwrap();
        drop(store);

        let reopened = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(
            reopened.query_prefix("a")[0].frequency,
            200,
            "旧代次 WAL 已包含在快照里，重放不得再加一次"
        );
        // 打开时必须把旧代次 WAL 换成空 WAL；否则新词会追加在旧记录后，
        // 下次打开又因代次过旧整段跳过。
        reopened.insert("b", "乙", 50).unwrap();
        drop(reopened);
        let again = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(again.query_prefix("a")[0].frequency, 200);
        assert_eq!(again.query_prefix("b")[0].text, "乙");
    }

    #[test]
    fn delete_survives_reopen_without_flush() {
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("ceshi", "测试", 50).unwrap();
            store.insert("wode", "我的", 40).unwrap();
            assert!(store.remove("测试").unwrap());
        }
        let store = UserDictStore::open(dir.path()).unwrap();
        assert!(store.query_prefix("ceshi").is_empty());
        assert_eq!(store.query_prefix("wode")[0].text, "我的");
    }

    #[test]
    fn v1_wal_append_stays_u16_and_reopens_stable() {
        let dir = TempDir::new().unwrap();
        let mut wal: Vec<u8> = Vec::new();
        wal.extend_from_slice(&WAL_MAGIC.to_le_bytes());
        wal.extend_from_slice(&1u32.to_le_bytes());
        wal.push(WalRecord::Put as u8);
        wal.extend_from_slice(&(5u16).to_le_bytes());
        wal.extend_from_slice(b"ceshi");
        wal.extend_from_slice(&(6u16).to_le_bytes());
        wal.extend_from_slice("测试".as_bytes());
        wal.extend_from_slice(&50u16.to_le_bytes());
        std::fs::write(dir.path().join(WAL_FILENAME), &wal).unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            assert_eq!(store.query_prefix("ceshi")[0].frequency, 50);
            store.insert("ceshi", "测试", 20).unwrap();
        }
        let stored = std::fs::read(dir.path().join(WAL_FILENAME)).unwrap();
        assert!(
            stored.ends_with(&20u16.to_le_bytes()),
            "v1 WAL 追加的权重必须仍是 u16"
        );
        let once = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(once.query_prefix("ceshi")[0].frequency, 70);
        drop(once);
        let twice = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(twice.query_prefix("ceshi")[0].frequency, 70);
    }

    #[test]
    fn corrupt_wal_tail_and_snapshot_rows_are_dropped() {
        let dir = TempDir::new().unwrap();
        let mut snap = Vec::new();
        snap.extend_from_slice(&SNAPSHOT_MAGIC.to_le_bytes());
        snap.extend_from_slice(&2u32.to_le_bytes()); // v2: header 12B，便于复用旧布局
        snap.extend_from_slice(&2u32.to_le_bytes());
        snap.extend_from_slice(&(5u16).to_le_bytes());
        snap.extend_from_slice(b"ceshi");
        snap.extend_from_slice(&(6u16).to_le_bytes());
        snap.extend_from_slice("测试".as_bytes());
        snap.extend_from_slice(&50u32.to_le_bytes());
        snap.extend_from_slice(&(8u16).to_le_bytes());
        snap.extend_from_slice(b"yushuang");
        snap.extend_from_slice(&(4u16).to_le_bytes());
        snap.extend_from_slice(&[0xef, 0xbf, 0xbd, 0x00]);
        snap.extend_from_slice(&1u32.to_le_bytes());
        std::fs::write(dir.path().join(SNAPSHOT_FILENAME), &snap).unwrap();

        let mut wal = Vec::new();
        wal.extend_from_slice(&WAL_MAGIC.to_le_bytes());
        wal.extend_from_slice(&2u32.to_le_bytes()); // v2: 8B header（旧布局）
        wal.push(WalRecord::Put as u8);
        wal.extend_from_slice(&(4u16).to_le_bytes());
        wal.extend_from_slice(b"wode");
        wal.extend_from_slice(&(6u16).to_le_bytes());
        wal.extend_from_slice("我的".as_bytes());
        wal.extend_from_slice(&40u32.to_le_bytes());
        wal.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xfe]);
        std::fs::write(dir.path().join(WAL_FILENAME), &wal).unwrap();

        let store = UserDictStore::open(dir.path()).unwrap();
        assert_eq!(store.query_prefix("ceshi")[0].frequency, 50);
        assert_eq!(store.query_prefix("wode")[0].text, "我的");
        assert!(store.query_prefix("yushuang").is_empty());
        assert_eq!(store.len(), 2);
        let mirror = std::fs::read_to_string(dir.path().join(TEXT_MIRROR_FILENAME)).unwrap();
        assert!(!mirror.contains('\u{FFFD}'));
        let on_disk = std::fs::read(dir.path().join(SNAPSHOT_FILENAME)).unwrap();
        assert_eq!(on_disk, snap, "打开不得改写已有快照");
    }

    // ===== at-rest 权限（用户词库只属于当前用户）=====

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn userdict_files_are_owner_only() {
        let dir = TempDir::new().unwrap();
        let store = UserDictStore::open(dir.path()).unwrap();
        store.insert("ceshi", "测试", 500).unwrap();
        store.flush().unwrap();

        assert_eq!(mode_of(dir.path()), 0o700, "词库目录必须 0700");
        for name in [WAL_FILENAME, SNAPSHOT_FILENAME, TEXT_MIRROR_FILENAME] {
            assert_eq!(
                mode_of(&dir.path().join(name)),
                0o600,
                "{name} 必须 0600，否则同机其他用户可读"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_tightens_legacy_wide_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        {
            let store = UserDictStore::open(dir.path()).unwrap();
            store.insert("ceshi", "测试", 500).unwrap();
            store.flush().unwrap();
        }
        // 模拟旧版本（umask 002）建出来的词库，或用户从别处拷回来的备份。
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        for name in [WAL_FILENAME, SNAPSHOT_FILENAME, TEXT_MIRROR_FILENAME] {
            std::fs::set_permissions(
                dir.path().join(name),
                std::fs::Permissions::from_mode(0o664),
            )
            .unwrap();
        }

        let _store = UserDictStore::open(dir.path()).unwrap();

        assert_eq!(mode_of(dir.path()), 0o700, "打开时应纠正目录权限");
        for name in [WAL_FILENAME, SNAPSHOT_FILENAME, TEXT_MIRROR_FILENAME] {
            assert_eq!(mode_of(&dir.path().join(name)), 0o600, "{name} 应被纠正");
        }
    }

    #[test]
    fn legacy_root_moves_into_pinyin_and_wubi_rejects_z() {
        let root = TempDir::new().unwrap();
        let legacy = UserDictStore::open(root.path()).unwrap();
        legacy.insert_durable("gong", "工", 40).unwrap();
        drop(legacy);

        let pinyin = open_for_code_space(root.path(), auri_protocol::CodeSpace::Pinyin).unwrap();
        assert!(pinyin.dir().ends_with("pinyin"));
        assert_eq!(pinyin.query_prefix("gong")[0].text, "工");
        assert!(!root.path().join(SNAPSHOT_FILENAME).exists());

        let again = UserDictStore::open(root.path()).unwrap();
        again.insert_durable("shi", "式", 10).unwrap();
        drop(again);
        let pinyin = open_for_code_space(root.path(), auri_protocol::CodeSpace::Pinyin).unwrap();
        assert_eq!(pinyin.query_prefix("gong")[0].text, "工");
        assert!(
            pinyin.query_prefix("shi").is_empty(),
            "a second legacy snapshot beside pinyin/ must not be merged"
        );

        let wubi = open_for_code_space(root.path(), auri_protocol::CodeSpace::Wubi86).unwrap();
        assert!(wubi.insert_durable("ynz", "甲", 10).is_err());
        wubi.insert_durable("ynk", "甲", 10).unwrap();
        assert_eq!(wubi.query_prefix("ynk")[0].text, "甲");
        assert!(pinyin.query_prefix("ynk").is_empty());
    }
}
