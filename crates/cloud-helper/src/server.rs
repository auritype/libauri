//! The daemon: AF_UNIX listener, per-connection protocol state machine, in-flight
//! bookkeeping and idle exit (ADR-0019 §3/§7).
//!
//! Runs on a `current_thread` tokio runtime (one OS thread). Each connection is a
//! task; each request is a child task so it can be aborted on `Cancel` /
//! `CancelSession` / EOF without touching its siblings.
//!
//! Limits: [`MAX_CONNECTIONS`] live connections, [`MAX_IN_FLIGHT`] requests per
//! connection, 64 KiB frames (`auri-cloud-proto`). Same-UID only (`SO_PEERCRED`).
//! Never logs user text.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use auri_cloud_proto::{
    CloudCandidate, CloudHealthCode, ErrorMsg, Frame, FrameAssembler, FrameKind, Health, Hello,
    HelloAck, Message, MessageError, Response, Wire, MIN_COMPATIBLE, PROTOCOL_VERSION,
};
use auri_protocol::SessionId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::{AbortHandle, JoinSet};
use tracing::{debug, info, warn};
use zeroize::Zeroize;

use crate::backend::{Backend, BackendError, ContinuationInput, SentenceInput};

pub const MAX_CONNECTIONS: usize = 16;
pub const MAX_IN_FLIGHT: usize = 4;
/// Idle (no in-flight request) seconds before the daemon exits; socket activation
/// relaunches it on the next connect.
pub const IDLE_EXIT_SECS: u64 = 300;
/// A new connection must say `Hello` within this long.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Score reported for a single TOP-1 sentence / continuation answer (thousandths).
const ANSWER_SCORE_MILLI: i32 = 900;

#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// `None` = never exit on idle.
    pub idle_exit: Option<Duration>,
    pub max_connections: usize,
    pub max_in_flight: usize,
    pub hello_timeout: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            idle_exit: Some(Duration::from_secs(IDLE_EXIT_SECS)),
            max_connections: MAX_CONNECTIONS,
            max_in_flight: MAX_IN_FLIGHT,
            hello_timeout: HELLO_TIMEOUT,
        }
    }
}

/// Why [`serve`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// No in-flight request for `idle_exit`.
    Idle,
    /// The shutdown future completed (SIGTERM / SIGINT).
    Shutdown,
}

// ---------------------------------------------------------------------------
// Listener setup
// ---------------------------------------------------------------------------

/// A bound / inherited listener plus whether we own (and must unlink) the path.
pub struct BoundListener {
    pub listener: std::os::unix::net::UnixListener,
    pub owns_socket: bool,
}

/// systemd socket activation (`LISTEN_PID == our pid`, `LISTEN_FDS == 1` → fd 3), else
/// bind `path` (parent dir created `0700`, socket `0600`). `path` is only needed in the
/// bind case, so an activated helper works without `XDG_RUNTIME_DIR`.
pub fn bind_or_inherit(path: Option<&Path>) -> io::Result<BoundListener> {
    if let Some(listener) = take_systemd_listener()? {
        listener.set_nonblocking(true)?;
        return Ok(BoundListener {
            listener,
            owns_socket: false,
        });
    }
    let path = path.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no socket path: XDG_RUNTIME_DIR is unset (use --socket)",
        )
    })?;
    let listener = bind_path(path)?;
    Ok(BoundListener {
        listener,
        owns_socket: true,
    })
}

/// Bind a fresh private socket. A live socket at `path` is an error; a stale file
/// (crash leftover) is replaced.
pub fn bind_path(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        // Only newly created directories get 0700; an existing parent may be /tmp etc.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("socket already in use: {}", path.display()),
                ))
            }
            Err(_) => std::fs::remove_file(path)?,
        }
    }
    // No umask games (process-global, racy with other threads). The parent directory is
    // 0700 when we create it, the node is chmod 0600 right after bind, and every peer
    // must still pass the SO_PEERCRED same-uid check.
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Consume `LISTEN_FDS` / `LISTEN_PID` (once). `Ok(None)` when not socket-activated.
fn take_systemd_listener() -> io::Result<Option<std::os::unix::net::UnixListener>> {
    use std::os::fd::FromRawFd;
    let (Ok(pid), Ok(fds)) = (std::env::var("LISTEN_PID"), std::env::var("LISTEN_FDS")) else {
        return Ok(None);
    };
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
    let pid: u32 = pid
        .parse()
        .map_err(|_| bad("LISTEN_PID is not an integer"))?;
    if pid != std::process::id() {
        return Ok(None);
    }
    let n: u32 = fds
        .parse()
        .map_err(|_| bad("LISTEN_FDS is not an integer"))?;
    match n {
        0 => return Ok(None),
        1 => {}
        _ => return Err(bad("expected exactly 1 LISTEN_FDS")),
    }
    const SD_LISTEN_FDS_START: i32 = 3;
    // Validate before taking ownership: a bogus LISTEN_FDS must be an error, not an
    // "IO safety violation" abort inside std.
    // SAFETY: fstat on an arbitrary integer is memory-safe.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(SD_LISTEN_FDS_START, &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK
    {
        return Err(bad("LISTEN_FDS set but fd 3 is not an open socket"));
    }
    // SAFETY: systemd guarantees fd 3 is open and passed to us when LISTEN_PID matches.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(SD_LISTEN_FDS_START) };
    for var in ["LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES"] {
        std::env::remove_var(var);
    }
    Ok(Some(listener))
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

struct Shared {
    backend: Arc<dyn Backend>,
    opts: ServerOptions,
    conns: AtomicUsize,
    in_flight: AtomicUsize,
    last_busy: Mutex<Instant>,
    /// Last observed plane health (`CloudHealthCode as u8`), advertised in `HelloAck`.
    health: AtomicU8,
    uid: u32,
    /// Wakes the accept loop to re-evaluate the idle deadline (in-flight dropped to 0).
    wake: tokio::sync::Notify,
}

impl Shared {
    fn touch(&self) {
        *self.last_busy.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn set_health(&self, code: CloudHealthCode) {
        self.health.store(code as u8, Ordering::Relaxed);
    }

    fn current_health(&self) -> CloudHealthCode {
        match self.backend.readiness() {
            CloudHealthCode::Ok => CloudHealthCode::from_u8(self.health.load(Ordering::Relaxed))
                .unwrap_or(CloudHealthCode::Ok),
            not_ready => not_ready,
        }
    }
}

/// Decrements the live-connection count on drop.
struct ConnGuard(Arc<Shared>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.conns.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
    }
}

/// Decrements the in-flight count on drop (also when the task is aborted).
struct InFlightGuard(Arc<Shared>);
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
        self.0.wake.notify_one();
    }
}

type Key = (u64, u64);

struct Entry {
    cancel: Arc<AtomicBool>,
    abort: Option<AbortHandle>,
}

struct Conn {
    writer: tokio::sync::Mutex<OwnedWriteHalf>,
    in_flight: Mutex<HashMap<Key, Entry>>,
    alive: AtomicBool,
}

impl Conn {
    fn table(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Entry>> {
        self.in_flight.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancel_entry(e: Entry) {
        e.cancel.store(true, Ordering::Release);
        if let Some(a) = e.abort {
            a.abort();
        }
    }

    fn cancel_one(&self, key: Key) {
        if let Some(e) = self.table().remove(&key) {
            Self::cancel_entry(e);
        }
    }

    fn cancel_session(&self, session: u64) {
        let gone: Vec<Entry> = {
            let mut t = self.table();
            let keys: Vec<Key> = t.keys().filter(|k| k.0 == session).copied().collect();
            keys.into_iter().filter_map(|k| t.remove(&k)).collect()
        };
        gone.into_iter().for_each(Self::cancel_entry);
    }

    fn cancel_all(&self) {
        let gone: Vec<Entry> = self.table().drain().map(|(_, e)| e).collect();
        gone.into_iter().for_each(Self::cancel_entry);
    }

    /// Encode + write one frame atomically (writers serialize on the mutex).
    async fn send<M: Wire>(&self, msg: &M) -> io::Result<()> {
        let mut frame = msg
            .encode()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let res = async {
            let mut w = self.writer.lock().await;
            tokio::time::timeout(WRITE_TIMEOUT, w.write_all(&frame))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timeout"))?
        }
        .await;
        frame.zeroize();
        if res.is_err() {
            self.alive.store(false, Ordering::Release);
        }
        res
    }
}

// ---------------------------------------------------------------------------
// Accept loop
// ---------------------------------------------------------------------------

/// Serve until idle-exit or `shutdown` resolves. Dropping the returned future /
/// runtime aborts every connection and request task.
pub async fn serve(
    listener: UnixListener,
    backend: Arc<dyn Backend>,
    opts: ServerOptions,
    shutdown: impl Future<Output = ()>,
) -> io::Result<ExitReason> {
    let shared = Arc::new(Shared {
        backend,
        opts,
        conns: AtomicUsize::new(0),
        in_flight: AtomicUsize::new(0),
        last_busy: Mutex::new(Instant::now()),
        health: AtomicU8::new(CloudHealthCode::Ok as u8),
        wake: tokio::sync::Notify::new(),
        // SAFETY: geteuid is always safe.
        uid: unsafe { libc::geteuid() },
    });
    tokio::pin!(shutdown);
    // Dropping the set (any return path) aborts every connection task, which in turn
    // cancels their requests via `CancelOnDrop`.
    let mut conns: JoinSet<()> = JoinSet::new();
    loop {
        while conns.try_join_next().is_some() {}
        let idle_deadline = shared.opts.idle_exit.and_then(|d| {
            (shared.in_flight.load(Ordering::Acquire) == 0)
                .then(|| *shared.last_busy.lock().unwrap_or_else(|e| e.into_inner()) + d)
        });
        let idle = async {
            match idle_deadline {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => on_accept(&shared, &mut conns, stream),
                Err(e) => {
                    // EMFILE etc.: back off instead of spinning.
                    warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = idle => {
                let quiet = shared.in_flight.load(Ordering::Acquire) == 0;
                let waited = shared.last_busy.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
                if quiet && shared.opts.idle_exit.is_some_and(|d| waited >= d) {
                    info!("idle for {}s with nothing in flight; exiting", waited.as_secs());
                    return Ok(ExitReason::Idle);
                }
            }
            _ = shared.wake.notified() => {}
            _ = &mut shutdown => return Ok(ExitReason::Shutdown),
        }
    }
}

fn on_accept(shared: &Arc<Shared>, conns: &mut JoinSet<()>, stream: UnixStream) {
    shared.touch();
    match stream.peer_cred() {
        Ok(cred) if cred.uid() == shared.uid => {}
        Ok(cred) => {
            warn!("rejecting connection from uid {}", cred.uid());
            return;
        }
        Err(e) => {
            warn!("SO_PEERCRED failed: {e}");
            return;
        }
    }
    if shared.conns.fetch_add(1, Ordering::AcqRel) >= shared.opts.max_connections {
        shared.conns.fetch_sub(1, Ordering::AcqRel);
        warn!(
            "connection limit {} reached; dropping",
            shared.opts.max_connections
        );
        return;
    }
    let guard = ConnGuard(Arc::clone(shared));
    let shared = Arc::clone(shared);
    conns.spawn(async move {
        let _guard = guard;
        match serve_conn(&shared, stream).await {
            Ok(()) => debug!("connection closed"),
            Err(e) => debug!("connection ended: {e}"),
        }
    });
}

// ---------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------

enum Flow {
    Continue,
    Close,
}

async fn serve_conn(shared: &Arc<Shared>, stream: UnixStream) -> io::Result<()> {
    let (mut rd, wr) = stream.into_split();
    let conn = Arc::new(Conn {
        writer: tokio::sync::Mutex::new(wr),
        in_flight: Mutex::new(HashMap::new()),
        alive: AtomicBool::new(true),
    });
    // EOF / error / protocol violation / task abort: cancel every in-flight HTTPS call
    // of this peer (runs on every exit path, including abort at shutdown).
    let _cancel = CancelOnDrop(Arc::clone(&conn));
    let mut asm = FrameAssembler::new();
    conn_loop(shared, &conn, &mut rd, &mut asm).await
}

struct CancelOnDrop(Arc<Conn>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}

fn io_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

async fn conn_loop(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    rd: &mut OwnedReadHalf,
    asm: &mut FrameAssembler,
) -> io::Result<()> {
    // --- handshake: first frame must be Hello, within hello_timeout ---
    let first = tokio::time::timeout(shared.opts.hello_timeout, next_message(rd, asm))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no Hello"))??;
    let Some(Message::Hello(hello)) = first else {
        return Err(io_err("first frame was not Hello"));
    };
    let compatible = hello.min_compatible <= PROTOCOL_VERSION && MIN_COMPATIBLE <= hello.version;
    let ack = HelloAck {
        version: PROTOCOL_VERSION,
        min_compatible: MIN_COMPATIBLE,
        accepted: compatible,
        health: if compatible {
            shared.current_health()
        } else {
            CloudHealthCode::VersionMismatch
        },
    };
    conn.send(&ack).await?;
    if !compatible {
        return Err(io_err(format!(
            "version mismatch (peer {}..={})",
            hello.min_compatible, hello.version
        )));
    }
    shared.touch();

    // --- steady state ---
    while let Some(msg) = next_message(rd, asm).await? {
        match handle_message(shared, conn, msg).await? {
            Flow::Continue => {}
            Flow::Close => break,
        }
        if !conn.alive.load(Ordering::Acquire) {
            break;
        }
    }
    Ok(())
}

/// Read until one complete message. `Ok(None)` = clean EOF (no partial frame pending).
async fn next_message(
    rd: &mut OwnedReadHalf,
    asm: &mut FrameAssembler,
) -> io::Result<Option<Message>> {
    let mut chunk = [0u8; 4096];
    loop {
        match asm.next_frame() {
            Ok(Some(frame)) => return decode(frame).map(Some).map_err(io_err),
            Ok(None) => {}
            Err(e) => return Err(io_err(e)),
        }
        let n = rd.read(&mut chunk).await?;
        if n == 0 {
            return if asm.buffered() == 0 {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated frame",
                ))
            };
        }
        asm.feed(&chunk[..n]);
        chunk[..n].zeroize();
    }
}

fn decode(mut f: Frame) -> Result<Message, MessageError> {
    let p = f.payload.as_slice();
    let r = match f.kind {
        FrameKind::Hello => Hello::decode_payload(p).map(Message::Hello),
        FrameKind::HelloAck => HelloAck::decode_payload(p).map(Message::HelloAck),
        FrameKind::SentenceRecommend => {
            auri_cloud_proto::SentenceRecommend::decode_payload(p).map(Message::SentenceRecommend)
        }
        FrameKind::Continuation => {
            auri_cloud_proto::Continuation::decode_payload(p).map(Message::Continuation)
        }
        FrameKind::Cancel => auri_cloud_proto::Cancel::decode_payload(p).map(Message::Cancel),
        FrameKind::CancelSession => {
            auri_cloud_proto::CancelSession::decode_payload(p).map(Message::CancelSession)
        }
        FrameKind::Health => Health::decode_payload(p).map(Message::Health),
        FrameKind::Response => Response::decode_payload(p).map(Message::Response),
        FrameKind::Error => ErrorMsg::decode_payload(p).map(Message::Error),
    };
    f.payload.zeroize();
    r
}

async fn handle_message(shared: &Arc<Shared>, conn: &Arc<Conn>, msg: Message) -> io::Result<Flow> {
    match msg {
        Message::SentenceRecommend(m) => {
            let key = (m.session.0, m.request_id);
            admit(shared, conn, key, Req::Sentence(m)).await?;
            Ok(Flow::Continue)
        }
        Message::Continuation(m) => {
            let key = (m.session.0, m.request_id);
            admit(shared, conn, key, Req::Continuation(m)).await?;
            Ok(Flow::Continue)
        }
        Message::Cancel(c) => {
            conn.cancel_one((c.session.0, c.request_id));
            Ok(Flow::Continue)
        }
        Message::CancelSession(c) => {
            conn.cancel_session(c.session.0);
            Ok(Flow::Continue)
        }
        // Probe: answer with the current plane health.
        Message::Health(_) => {
            conn.send(&Health {
                code: shared.current_health(),
                retry_after_ms: 0,
            })
            .await?;
            Ok(Flow::Continue)
        }
        // A second Hello, or helper→runtime frames from the runtime side, are
        // protocol violations: drop the connection (cancels its work).
        Message::Hello(_) | Message::HelloAck(_) | Message::Response(_) | Message::Error(_) => {
            warn!("protocol violation: unexpected frame after handshake");
            Ok(Flow::Close)
        }
    }
}

enum Req {
    Sentence(auri_cloud_proto::SentenceRecommend),
    Continuation(auri_cloud_proto::Continuation),
}

/// Admission (per-connection cap, duplicate ids) then spawn the request task.
async fn admit(shared: &Arc<Shared>, conn: &Arc<Conn>, key: Key, req: Req) -> io::Result<()> {
    let session = SessionId(key.0);
    let reject = |code: CloudHealthCode, detail: &str| ErrorMsg {
        session,
        request_id: key.1,
        code,
        detail: detail.to_string(),
    };
    let cancel = Arc::new(AtomicBool::new(false));
    // Decide under the lock, answer (await) outside it.
    let verdict = {
        let mut t = conn.table();
        if t.contains_key(&key) {
            Some(reject(
                CloudHealthCode::NetworkError,
                "duplicate request id",
            ))
        } else if t.len() >= shared.opts.max_in_flight {
            Some(reject(
                CloudHealthCode::RateLimited,
                "too many in-flight requests",
            ))
        } else {
            t.insert(
                key,
                Entry {
                    cancel: Arc::clone(&cancel),
                    abort: None,
                },
            );
            None
        }
    };
    if let Some(err) = verdict {
        return conn.send(&err).await;
    }
    shared.in_flight.fetch_add(1, Ordering::AcqRel);
    shared.touch();
    let guard = InFlightGuard(Arc::clone(shared));
    let task = {
        let shared = Arc::clone(shared);
        let conn = Arc::clone(conn);
        let cancel = Arc::clone(&cancel);
        tokio::spawn(async move {
            let _guard = guard;
            run_request(&shared, &conn, key, req, &cancel).await;
        })
    };
    // Attach the abort handle (unless the request already finished / was cancelled).
    if let Some(e) = conn.table().get_mut(&key) {
        e.abort = Some(task.abort_handle());
    }
    Ok(())
}

async fn run_request(shared: &Shared, conn: &Conn, key: Key, req: Req, cancel: &AtomicBool) {
    let session = SessionId(key.0);
    let outcome: Result<Vec<String>, BackendError> = match &req {
        Req::Sentence(m) => {
            shared
                .backend
                .recommend(
                    SentenceInput {
                        pinyin: &m.pinyin,
                        left: &m.left_context,
                        right: &m.right_context,
                        max_candidates: m.max_candidates.max(1),
                    },
                    cancel,
                )
                .await
        }
        Req::Continuation(m) => shared
            .backend
            .continue_text(
                ContinuationInput {
                    left: &m.left_context,
                    right: &m.right_context,
                    task_context: &m.task_context,
                    max_tokens: m.max_tokens,
                },
                cancel,
            )
            .await
            .map(|t| if t.is_empty() { Vec::new() } else { vec![t] }),
    };
    drop(req); // zeroizes the request text

    // Cancelled while running (entry gone / flag set): the runtime already gave up on
    // this id, so a reply would only be a late reply.
    let still_ours = conn.table().remove(&key).is_some();
    if !still_ours || cancel.load(Ordering::Acquire) {
        return;
    }
    let sent = match outcome {
        Ok(texts) => {
            shared.set_health(CloudHealthCode::Ok);
            let resp = Response {
                session,
                request_id: key.1,
                candidates: texts
                    .into_iter()
                    .enumerate()
                    .map(|(i, text)| CloudCandidate {
                        text,
                        score_milli: ANSWER_SCORE_MILLI - i as i32,
                    })
                    .collect(),
            };
            conn.send(&resp).await
        }
        Err(e) => match e.health_code() {
            None => Ok(()),
            Some(code) => {
                shared.set_health(code);
                debug!("request failed: {e}");
                conn.send(&ErrorMsg {
                    session,
                    request_id: key.1,
                    code,
                    detail: String::new(),
                })
                .await
            }
        },
    };
    if let Err(e) = sent {
        debug!("reply failed: {e}");
    }
}

/// Convenience used by the binary: adopt a std listener into the running runtime.
pub fn into_tokio(listener: std::os::unix::net::UnixListener) -> io::Result<UnixListener> {
    listener.set_nonblocking(true)?;
    UnixListener::from_std(listener)
}

/// Unlink the socket path we created (never the systemd-owned one).
pub fn cleanup_socket(path: &PathBuf, owns: bool) {
    if owns {
        let _ = std::fs::remove_file(path);
    }
}
