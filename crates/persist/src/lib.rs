//! 进程级单写者 + 有界重试的个性化快照持久化。
//!
//! Habit/History store 通过 `Sink::new` 注册；`record` 只 mark dirty，
//! 全局唯一 writer 线程每 250ms 合并并调用 `Snapshot::write_snapshot`。
//! 写失败保留 dirty，下轮重试。多进程写入由 `WriteLock`（flock）串行化，
//! 但仍只保证“无撕裂写”，不保证跨进程 last-writer 合并。

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

/// 可被单写者写出的不可变快照。
pub trait Snapshot: Clone + Send + 'static {
    fn write_snapshot(&self) -> io::Result<()>;
}

/// 单写者队列中的可 flush 单元。
pub trait Flushable: Send + Sync {
    fn flush_if_dirty(&self) -> io::Result<()>;
}

/// 一个 store 的 dirty/generation 控制块；多个 adapter 可共享同一 Arc。
pub struct Sink<S: Snapshot> {
    inner: Arc<Mutex<S>>,
    dirty: AtomicBool,
    generation: AtomicU64,
    flush_lock: Mutex<()>,
}

impl<S: Snapshot> Sink<S> {
    pub fn new(inner: Arc<Mutex<S>>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            dirty: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            flush_lock: Mutex::new(()),
        })
    }

    pub fn inner(&self) -> Arc<Mutex<S>> {
        Arc::clone(&self.inner)
    }

    /// 标记 dirty 并递增 generation：任何一次状态变更都会使已经取到的旧快照
    /// 在 flush 锁等待结束后被识别为 stale，避免旧快照覆盖新状态（如 Forget 后复活）。
    pub fn mark_dirty(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.dirty.store(true, Ordering::Release);
        wake();
    }

    /// clear/open_path 时递增，旧快照不得覆盖新状态。
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.dirty.store(false, Ordering::Release);
    }

    pub fn replace(&self, value: S) {
        *self.inner.lock().unwrap() = value;
    }

    pub fn flush_now(&self) -> io::Result<()> {
        self.dirty.store(false, Ordering::Release);
        // 显式 flush 也做有界重试：若等待 writer 锁期间状态又变，重新取最新快照。
        for _ in 0..3 {
            let generation = self.generation.load(Ordering::Acquire);
            let snapshot = self.inner.lock().unwrap().clone();
            let _guard = self.flush_lock.lock().unwrap();
            if self.generation.load(Ordering::Acquire) != generation {
                continue;
            }
            return snapshot.write_snapshot();
        }
        let snapshot = self.inner.lock().unwrap().clone();
        let _guard = self.flush_lock.lock().unwrap();
        snapshot.write_snapshot()
    }

    /// 在 writer 写锁内执行 clear/open_path，避免旧快照在删除后落盘。
    pub fn with_write_lock<T>(&self, f: impl FnOnce() -> T) -> T {
        let _guard = self.flush_lock.lock().unwrap();
        f()
    }
}

impl<S: Snapshot> Flushable for Sink<S> {
    fn flush_if_dirty(&self) -> io::Result<()> {
        let gen = self.generation.load(Ordering::Acquire);
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let snapshot = self.inner.lock().unwrap().clone();
        let _guard = self.flush_lock.lock().unwrap();
        if self.generation.load(Ordering::Acquire) != gen {
            return Ok(());
        }
        match snapshot.write_snapshot() {
            Ok(()) => Ok(()),
            Err(e) => {
                self.dirty.store(true, Ordering::Release);
                Err(e)
            }
        }
    }
}

struct Writer {
    sinks: Mutex<Vec<Weak<dyn Flushable>>>,
    tx: mpsc::Sender<()>,
}

static WRITER: OnceLock<Writer> = OnceLock::new();

pub fn register(sink: Weak<dyn Flushable>) {
    let writer = WRITER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("auri-personalization-writer".into())
            .spawn(move || writer_loop(rx))
            .ok();
        Writer {
            sinks: Mutex::new(Vec::new()),
            tx,
        }
    });
    writer.sinks.lock().unwrap().push(sink);
    wake();
}

pub fn wake() {
    if let Some(writer) = WRITER.get() {
        let _ = writer.tx.send(());
    }
}

fn writer_loop(rx: mpsc::Receiver<()>) {
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(()) => while rx.try_recv().is_ok() {},
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let Some(writer) = WRITER.get() else {
            // register 的 OnceLock 初始化与线程启动有极短竞态；下一 tick 重试。
            std::thread::sleep(Duration::from_millis(2));
            continue;
        };
        let mut sinks = writer.sinks.lock().unwrap();
        sinks.retain(|weak| {
            let Some(sink) = weak.upgrade() else {
                return false;
            };
            if let Err(e) = sink.flush_if_dirty() {
                tracing::error!("personalization snapshot flush failed: {e}");
            }
            true
        });
        // 失败/新 dirty 会在下个 250ms tick 重试；没有额外队列。
    }
}

/// 多进程写锁：串行化同一快照文件的写入，避免撕裂；不做跨进程合并。
pub struct WriteLock {
    #[cfg(unix)]
    file: File,
}

impl WriteLock {
    pub fn acquire(snapshot: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Self::acquire_unix(snapshot, libc::LOCK_EX)
        }
        #[cfg(not(unix))]
        {
            // Non-Unix: no multi-process flock; single-process writers only.
            let _ = snapshot;
            Ok(Self {})
        }
    }

    /// 非阻塞变体：daemon 启动时用来检测同一 Profile 是否已有 writer，
    /// 第二个实例直接失败而不是挂起。
    pub fn try_acquire(snapshot: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Self::acquire_unix(snapshot, libc::LOCK_EX | libc::LOCK_NB)
        }
        #[cfg(not(unix))]
        {
            let _ = snapshot;
            Ok(Self {})
        }
    }

    #[cfg(unix)]
    fn acquire_unix(snapshot: &Path, flags: libc::c_int) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let lock_path = snapshot.with_extension("lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&lock_path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), flags) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file })
    }
}

impl Drop for WriteLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone, Default)]
    struct TestSnapshot {
        writes: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }
    impl Snapshot for TestSnapshot {
        fn write_snapshot(&self) -> io::Result<()> {
            if self.fail.load(Ordering::Relaxed) {
                return Err(io::Error::other("injected failure"));
            }
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[derive(Default)]
    struct SignalSnapshot {
        writes: Arc<AtomicUsize>,
        cloned: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl Clone for SignalSnapshot {
        fn clone(&self) -> Self {
            let (lock, cv) = &*self.cloned;
            *lock.lock().unwrap() = true;
            cv.notify_all();
            Self {
                writes: Arc::clone(&self.writes),
                cloned: Arc::clone(&self.cloned),
            }
        }
    }

    impl Snapshot for SignalSnapshot {
        fn write_snapshot(&self) -> io::Result<()> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn stale_snapshot_after_mutation_is_not_written() {
        let writes = Arc::new(AtomicUsize::new(0));
        let cloned = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let sink = Sink::new(Arc::new(Mutex::new(SignalSnapshot {
            writes: Arc::clone(&writes),
            cloned: Arc::clone(&cloned),
        })));
        sink.mark_dirty();
        let flush_sink = Arc::clone(&sink);
        let (lock, cv) = &*cloned;
        let mut handle = None;
        sink.with_write_lock(|| {
            handle = Some(std::thread::spawn(move || {
                flush_sink.flush_if_dirty().unwrap()
            }));
            let mut ready = lock.lock().unwrap();
            while !*ready {
                ready = cv.wait(ready).unwrap();
            }
            drop(ready);
            sink.mark_dirty();
        });
        handle.unwrap().join().unwrap();
        assert_eq!(writes.load(Ordering::Relaxed), 0, "stale snapshot 不得写出");
        sink.flush_if_dirty().unwrap();
        assert_eq!(writes.load(Ordering::Relaxed), 1, "重试必须写出最新状态");
    }

    #[test]
    fn dirty_sink_is_flushed_and_clear_invalidates() {
        let writes = Arc::new(AtomicUsize::new(0));
        let sink = Sink::new(Arc::new(Mutex::new(TestSnapshot {
            writes: Arc::clone(&writes),
            fail: Arc::new(AtomicBool::new(false)),
        })));
        sink.mark_dirty();
        sink.flush_if_dirty().unwrap();
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        sink.mark_dirty();
        sink.invalidate();
        sink.flush_if_dirty().unwrap();
        assert_eq!(
            writes.load(Ordering::Relaxed),
            1,
            "invalidate 后旧快照不得写出"
        );
    }

    #[test]
    fn try_acquire_rejects_second_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile");
        let first = WriteLock::try_acquire(&path).unwrap();
        let err = match WriteLock::try_acquire(&path) {
            Ok(_) => panic!("second writer must be rejected"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(first);
        let _second = WriteLock::try_acquire(&path).unwrap();
    }

    #[test]
    fn write_lock_creates_and_releases_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("state.bin");
        {
            let _lock = WriteLock::acquire(&snapshot).unwrap();
            assert!(
                snapshot.with_extension("lock").is_file(),
                "写锁应创建 .lock 文件"
            );
        }
        let _lock = WriteLock::acquire(&snapshot).unwrap();
    }

    #[test]
    fn failed_flush_keeps_dirty_and_retries() {
        let writes = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(true));
        let sink = Sink::new(Arc::new(Mutex::new(TestSnapshot {
            writes: Arc::clone(&writes),
            fail: Arc::clone(&fail),
        })));
        sink.mark_dirty();
        assert!(sink.flush_if_dirty().is_err(), "注入失败应返回错误");
        fail.store(false, Ordering::Relaxed);
        sink.flush_if_dirty().unwrap();
        assert_eq!(
            writes.load(Ordering::Relaxed),
            1,
            "失败后 dirty 必须保留并重试"
        );
    }
}
