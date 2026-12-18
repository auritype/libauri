//! CloudMux — process-wide cloud-plane multiplexer (ADR-0019 §3/§6).
//!
//! A single lazily-spawned **std** thread owns one connection to the optional
//! `auritype-cloud-helper` (AF_UNIX `$XDG_RUNTIME_DIR/auritype/cloud.sock`, frames
//! from `auri-cloud-proto`). `libauri` never opens a network socket, never links
//! TLS/HTTP and never reads credentials; with no helper every cloud job is a no-op
//! (continuations get a `Failed` terminal) and [`cloud_health`] reports
//! `HelperMissing`.
//!
//! The state machine ([`MuxCore`]) is transport-agnostic and unit-tested over
//! `MemoryDuplex`:
//!
//! * handshake (`Hello`/`HelloAck`) bounded by [`HANDSHAKE_TIMEOUT`]; incompatible
//!   version → `VersionMismatch`, long backoff;
//! * connect failures back off exponentially (never in the key path — this thread);
//! * every request has a local deadline → synthetic `Timeout` (+ wire `Cancel`);
//! * `cancel_flag` / `CancelInFlight` / session drop → wire `Cancel` / `CancelSession`;
//!   a reply for a cancelled / dead session / unknown request is dropped (late-reply
//!   drop);
//! * a panic while handling one job is caught; the thread survives.
//!
//! Tab continuation (`CloudPayload::Continuation`) goes out as a protocol-v2
//! `Continuation` frame (`left`/`right` free text + `task_context` from the host
//! `field_purpose` + `max_tokens`). A `Response` is folded through
//! `continuation_terminal_for` into exactly one [`ContinuationPost`] terminal; a
//! missing / failing helper yields a `Failed` terminal (never a local fallback).
//! `continuation_config.idle_trigger_ms > 0` is honoured here as a debounce that
//! still reacts to `cancel_flag`.
//!
//! Transport selection (ADR-0019 §3.3/§6): by default the Linux path transport; a
//! host may inject an already-connected socket with [`inject_transport_fd`]
//! (`auri_session_set_cloud_transport_fd`), or switch the plane off (`fd < 0`).

use std::collections::HashMap;
#[cfg(all(unix, feature = "uds-ipc"))]
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use auri_cloud_proto::{
    Cancel, CancelSession, CloudHealthCode, CloudTransport, Continuation, Hello, Message,
    SentenceRecommend, TransportError, Wire, MIN_COMPATIBLE, PROTOCOL_VERSION,
};
use kernel::protocol::epoch::{ContinuationRequestId, SessionId};
use kernel::protocol::stage::{
    CloudJob, CloudPayload, CloudSentenceAdmit, ContinuationPost, ContinuationTerminal,
};
use kernel::protocol::stamp::ResultStamp;
use kernel::runtime::continuation_terminal::continuation_terminal_for;
use tracing::{debug, warn};
use zeroize::Zeroizing;

use super::session_registry;

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(500);
const RECONNECT_BACKOFF_MIN: Duration = Duration::from_secs(1);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(30);
const VERSION_MISMATCH_BACKOFF: Duration = Duration::from_secs(60);
const BUSY_POLL: Duration = Duration::from_millis(10);
const IDLE_POLL: Duration = Duration::from_millis(500);
/// Hard cap on in-flight cloud requests held by the mux (oldest dropped first).
const MAX_PENDING: usize = 64;
const SENTENCE_MAX_CANDIDATES: u16 = 1;
/// Matches the helper's `max_tokens` for the inline ghost (one sentence / list item).
const CONTINUATION_MAX_TOKENS: u16 = 96;

// ---------------------------------------------------------------------------
// Health (process-wide, lock-free read for UI / diagnostics)
// ---------------------------------------------------------------------------

static HEALTH: AtomicU8 = AtomicU8::new(CloudHealthCode::HelperMissing as u8);

/// Last known cloud-plane health. `HelperMissing` until a handshake succeeds.
pub fn cloud_health() -> CloudHealthCode {
    CloudHealthCode::from_u8(HEALTH.load(Ordering::Relaxed))
        .unwrap_or(CloudHealthCode::HelperMissing)
}

fn set_health(code: CloudHealthCode) {
    HEALTH.store(code as u8, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Core state machine
// ---------------------------------------------------------------------------

type BoxTransport = Box<dyn CloudTransport + Send>;
type Connector = Box<dyn FnMut() -> Result<BoxTransport, CloudHealthCode> + Send>;

enum PendingKind {
    Sentence {
        post: CloudSentenceAdmit,
        stamp: Option<ResultStamp>,
    },
    Continuation {
        post: ContinuationPost,
        request_id: ContinuationRequestId,
        /// Kept to fold the model text (echo / following-overlap strip); zeroized on drop.
        left: Zeroizing<String>,
        right: Zeroizing<String>,
    },
}

/// Continuation waiting out its `idle_trigger_ms` debounce (no I/O until `not_before`).
struct Delayed {
    not_before: Instant,
    session: SessionId,
    ticket: u64,
    cancel: Arc<AtomicBool>,
    timeout: Duration,
    request: ContJob,
}

struct ContJob {
    post: ContinuationPost,
    request_id: ContinuationRequestId,
    left: String,
    right: String,
    task_context: String,
}

struct Pending {
    session: SessionId,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    seq: u64,
    kind: PendingKind,
}

struct MuxCore {
    connect: Connector,
    live: fn(SessionId) -> bool,
    transport: Option<BoxTransport>,
    /// Earliest instant a (re)connect may be attempted.
    next_attempt: Instant,
    backoff: Duration,
    last_failure: CloudHealthCode,
    /// `(session, request_id)` → in-flight request.
    pending: HashMap<(u64, u64), Pending>,
    /// Debouncing continuations (`idle_trigger_ms > 0`).
    delayed: Vec<Delayed>,
    seq: u64,
}

impl MuxCore {
    fn new(connect: Connector, live: fn(SessionId) -> bool) -> Self {
        Self {
            connect,
            live,
            transport: None,
            next_attempt: Instant::now(),
            backoff: RECONNECT_BACKOFF_MIN,
            last_failure: CloudHealthCode::HelperMissing,
            pending: HashMap::new(),
            delayed: Vec::new(),
            seq: 0,
        }
    }

    // ----- connection -----

    fn ensure_connected(&mut self, now: Instant) -> Result<(), CloudHealthCode> {
        if self.transport.is_some() {
            return Ok(());
        }
        if now < self.next_attempt {
            return Err(self.last_failure);
        }
        let mut transport = match (self.connect)() {
            Ok(t) => t,
            Err(code) => return Err(self.connect_failed(code, now, None)),
        };
        match handshake(transport.as_mut()) {
            Ok(code) => {
                self.transport = Some(transport);
                self.backoff = RECONNECT_BACKOFF_MIN;
                self.last_failure = CloudHealthCode::HelperMissing;
                set_health(code);
                Ok(())
            }
            Err(code) => {
                let fixed =
                    (code == CloudHealthCode::VersionMismatch).then_some(VERSION_MISMATCH_BACKOFF);
                Err(self.connect_failed(code, now, fixed))
            }
        }
    }

    fn connect_failed(
        &mut self,
        code: CloudHealthCode,
        now: Instant,
        fixed_backoff: Option<Duration>,
    ) -> CloudHealthCode {
        let wait = fixed_backoff.unwrap_or(self.backoff);
        self.next_attempt = now + wait;
        self.backoff = (self.backoff * 2).min(RECONNECT_BACKOFF_MAX);
        self.last_failure = code;
        set_health(code);
        code
    }

    /// Peer vanished (EOF / IO): fail every in-flight request, reconnect lazily.
    /// A helper idle-exit is routine, so health is left unchanged and the next job
    /// reconnects immediately (a failing reconnect then enters backoff).
    fn drop_transport(&mut self) {
        self.transport = None;
        self.next_attempt = Instant::now();
        let all: Vec<_> = self.pending.drain().map(|(_, p)| p).collect();
        for p in all {
            fail_pending(p, Terminal::Failed);
        }
    }

    /// Transport source changed: fail in-flight work, reconnect on the next job
    /// without waiting out a previous backoff.
    fn reset_transport(&mut self) {
        self.drop_transport();
        self.backoff = RECONNECT_BACKOFF_MIN;
        self.last_failure = CloudHealthCode::HelperMissing;
        if self.transport.is_none() {
            set_health(CloudHealthCode::HelperMissing);
        }
    }

    fn send(&mut self, msg: &Message) -> bool {
        let Some(t) = self.transport.as_mut() else {
            return false;
        };
        let Ok(frame) = msg.encode() else {
            return false;
        };
        match t.send_frame(&frame) {
            Ok(()) => true,
            Err(TransportError::Full) => false,
            Err(_) => {
                self.drop_transport();
                false
            }
        }
    }

    // ----- commands -----

    fn handle_job(&mut self, job: CloudJob) {
        let CloudJob {
            session_id,
            generation: _,
            ticket,
            cancel_flag,
            endpoint,
            sentence_post,
            payload,
        } = job;
        let now = Instant::now();
        match payload {
            CloudPayload::CancelInFlight => self.cancel_session_requests(session_id, false),
            CloudPayload::Continuation {
                left,
                right,
                task_context,
                request_id,
                continuation_config,
                continuation,
            } => {
                let timeout = Duration::from_secs(endpoint.timeout_secs.clamp(3, 30));
                let request = ContJob {
                    post: continuation,
                    request_id,
                    left,
                    right,
                    task_context,
                };
                if cancel_flag.load(Ordering::Relaxed) {
                    self.resolve_cont(
                        session_id,
                        &request,
                        ContinuationTerminal::Cancelled { request_id },
                    );
                    return;
                }
                let debounce = Duration::from_millis(continuation_config.idle_trigger_ms);
                if debounce.is_zero() {
                    self.start_continuation(session_id, ticket, cancel_flag, timeout, request, now);
                } else {
                    self.delayed.push(Delayed {
                        not_before: now + debounce,
                        session: session_id,
                        ticket,
                        cancel: cancel_flag,
                        timeout,
                        request,
                    });
                }
            }
            CloudPayload::SentenceRecommend {
                left,
                right,
                normalized_pinyin,
                stamp,
            } => {
                let Some(post) = sentence_post else { return };
                if cancel_flag.load(Ordering::Relaxed) || !(self.live)(session_id) {
                    return;
                }
                if self.ensure_connected(now).is_err() {
                    return; // helper absent / handshake failed → cloud no-op
                }
                let msg = Message::SentenceRecommend(SentenceRecommend {
                    session: session_id,
                    request_id: ticket,
                    pinyin: normalized_pinyin,
                    left_context: left,
                    right_context: right,
                    max_candidates: SENTENCE_MAX_CANDIDATES,
                });
                if !self.send(&msg) {
                    return;
                }
                let timeout = Duration::from_secs(endpoint.timeout_secs.clamp(1, 30));
                self.seq += 1;
                self.pending.insert(
                    (session_id.0, ticket),
                    Pending {
                        session: session_id,
                        cancel: cancel_flag,
                        deadline: now + timeout,
                        seq: self.seq,
                        kind: PendingKind::Sentence { post, stamp },
                    },
                );
                self.enforce_cap();
            }
        }
    }

    /// Deliver a terminal for a continuation that never entered `pending`
    /// (skipped when the session is already gone — nobody can consume it).
    fn resolve_cont(&self, session: SessionId, job: &ContJob, terminal: ContinuationTerminal) {
        if (self.live)(session) {
            (job.post)(terminal);
        }
    }

    /// Connect (lazily), send the `Continuation` frame and register the request.
    /// Every failure path yields exactly one terminal.
    fn start_continuation(
        &mut self,
        session: SessionId,
        ticket: u64,
        cancel: Arc<AtomicBool>,
        timeout: Duration,
        job: ContJob,
        now: Instant,
    ) {
        let request_id = job.request_id;
        if cancel.load(Ordering::Relaxed) {
            return self.resolve_cont(
                session,
                &job,
                ContinuationTerminal::Cancelled { request_id },
            );
        }
        if !(self.live)(session) {
            return;
        }
        if self.ensure_connected(now).is_err() {
            debug!(
                "cloud continuation: helper unavailable, request_id={}",
                request_id.0
            );
            return self.resolve_cont(session, &job, ContinuationTerminal::Failed { request_id });
        }
        let ContJob {
            post,
            request_id,
            left,
            right,
            task_context,
        } = job;
        let msg = Message::Continuation(Continuation {
            session,
            request_id: ticket,
            left_context: left.clone(),
            right_context: right.clone(),
            task_context,
            max_tokens: CONTINUATION_MAX_TOKENS,
        });
        if !self.send(&msg) {
            if (self.live)(session) {
                post(ContinuationTerminal::Failed { request_id });
            }
            return;
        }
        self.seq += 1;
        self.pending.insert(
            (session.0, ticket),
            Pending {
                session,
                cancel,
                deadline: now + timeout,
                seq: self.seq,
                kind: PendingKind::Continuation {
                    post,
                    request_id,
                    left: Zeroizing::new(left),
                    right: Zeroizing::new(right),
                },
            },
        );
        self.enforce_cap();
    }

    fn enforce_cap(&mut self) {
        while self.pending.len() > MAX_PENDING {
            let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.seq)
                .map(|(k, _)| *k)
            else {
                return;
            };
            if let Some(p) = self.pending.remove(&oldest) {
                self.send(&Message::Cancel(Cancel {
                    session: p.session,
                    request_id: oldest.1,
                }));
                fail_pending(p, Terminal::Cancelled);
            }
        }
    }

    /// Cancel every in-flight request of `session` (wire `Cancel` each, or one
    /// `CancelSession` when the session is going away).
    fn cancel_session_requests(&mut self, session: SessionId, whole_session: bool) {
        let keys: Vec<(u64, u64)> = self
            .pending
            .keys()
            .filter(|(s, _)| *s == session.0)
            .copied()
            .collect();
        if whole_session {
            if self.transport.is_some() {
                self.send(&Message::CancelSession(CancelSession { session }));
            }
        } else {
            for k in &keys {
                self.send(&Message::Cancel(Cancel {
                    session,
                    request_id: k.1,
                }));
            }
        }
        for k in keys {
            if let Some(p) = self.pending.remove(&k) {
                fail_pending(p, Terminal::Cancelled);
            }
        }
        // Debouncing continuations never reached the wire: terminal only.
        let (gone, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.delayed)
            .into_iter()
            .partition(|d| d.session == session);
        self.delayed = keep;
        for d in gone {
            let request_id = d.request.request_id;
            self.resolve_cont(
                d.session,
                &d.request,
                ContinuationTerminal::Cancelled { request_id },
            );
        }
    }

    // ----- periodic -----

    fn poll_interval(&self) -> Option<Duration> {
        if !self.delayed.is_empty() {
            return Some(BUSY_POLL);
        }
        match (&self.transport, self.pending.is_empty()) {
            (None, _) => None,
            (Some(_), false) => Some(BUSY_POLL),
            (Some(_), true) => Some(IDLE_POLL),
        }
    }

    fn tick(&mut self, now: Instant) {
        self.release_delayed(now);
        self.read_frames();
        // Cancel flags + local deadlines.
        let expired: Vec<((u64, u64), bool)> = self
            .pending
            .iter()
            .filter_map(|(k, p)| {
                if p.cancel.load(Ordering::Relaxed) {
                    Some((*k, false))
                } else if now >= p.deadline {
                    Some((*k, true))
                } else {
                    None
                }
            })
            .collect();
        for (key, timed_out) in expired {
            if let Some(p) = self.pending.remove(&key) {
                self.send(&Message::Cancel(Cancel {
                    session: p.session,
                    request_id: key.1,
                }));
                if timed_out {
                    set_health(CloudHealthCode::Timeout);
                    fail_pending(p, Terminal::TimedOut);
                } else {
                    fail_pending(p, Terminal::Cancelled);
                }
            }
        }
    }

    /// Start debounced continuations whose wait elapsed; cancelled ones end `Cancelled`.
    fn release_delayed(&mut self, now: Instant) {
        if self.delayed.is_empty() {
            return;
        }
        let (ready, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.delayed)
            .into_iter()
            .partition(|d| now >= d.not_before || d.cancel.load(Ordering::Relaxed));
        self.delayed = wait;
        for d in ready {
            self.start_continuation(d.session, d.ticket, d.cancel, d.timeout, d.request, now);
        }
    }

    fn read_frames(&mut self) {
        loop {
            let Some(t) = self.transport.as_mut() else {
                return;
            };
            match t.try_recv_frame() {
                Ok(Some(frame)) => match Message::decode(&frame) {
                    Ok(msg) => self.on_message(msg),
                    Err(e) => {
                        warn!("cloud helper sent an undecodable frame: {e}");
                        self.drop_transport();
                        return;
                    }
                },
                Ok(None) => return,
                Err(_) => {
                    self.drop_transport();
                    return;
                }
            }
        }
    }

    fn on_message(&mut self, msg: Message) {
        match msg {
            Message::Response(r) => {
                // Unknown / already-cancelled request → late reply, dropped.
                let Some(p) = self.pending.remove(&(r.session.0, r.request_id)) else {
                    return;
                };
                if !(self.live)(p.session) {
                    return;
                }
                if p.cancel.load(Ordering::Relaxed) {
                    // Sentence: late reply dropped. Continuation: still owes one terminal.
                    fail_pending(p, Terminal::Cancelled);
                    return;
                }
                set_health(CloudHealthCode::Ok);
                match p.kind {
                    PendingKind::Sentence { post, stamp } => {
                        let best = r.candidates.iter().max_by_key(|c| c.score_milli);
                        if let Some(c) = best {
                            let epoch = stamp
                                .as_ref()
                                .map(|s| s.captured_fence.core_epoch.0)
                                .unwrap_or(0);
                            post(c.text.clone(), c.score_milli as f32 / 1000.0, epoch, stamp);
                        }
                    }
                    PendingKind::Continuation {
                        post,
                        request_id,
                        left,
                        right,
                    } => {
                        // Helper contract: first candidate = raw delta text; none = empty.
                        let raw = r
                            .candidates
                            .iter()
                            .max_by_key(|c| c.score_milli)
                            .map(|c| c.text.clone())
                            .unwrap_or_default();
                        post(continuation_terminal_for(
                            request_id, &left, &right, raw, false,
                        ));
                    }
                }
            }
            Message::Error(e) => {
                if e.code != CloudHealthCode::Ok {
                    set_health(e.code);
                }
                if let Some(p) = self.pending.remove(&(e.session.0, e.request_id)) {
                    fail_pending(p, Terminal::Failed);
                }
            }
            Message::Health(h) => set_health(h.code),
            // Helper → client only: everything else is protocol noise.
            _ => {}
        }
    }
}

enum Terminal {
    Failed,
    Cancelled,
    TimedOut,
}

/// Resolve a pending request without a result. Sentences simply vanish (the
/// Scheduler keeps the local candidates); continuations get exactly one terminal.
fn fail_pending(p: Pending, how: Terminal) {
    if let PendingKind::Continuation {
        post, request_id, ..
    } = p.kind
    {
        post(match how {
            Terminal::Failed => ContinuationTerminal::Failed { request_id },
            Terminal::Cancelled => ContinuationTerminal::Cancelled { request_id },
            Terminal::TimedOut => ContinuationTerminal::TimedOut { request_id },
        });
    }
}

/// `Hello` → `HelloAck`, bounded by [`HANDSHAKE_TIMEOUT`]. `Ok(health)` on accept.
fn handshake(t: &mut (dyn CloudTransport + Send)) -> Result<CloudHealthCode, CloudHealthCode> {
    let hello = Hello {
        version: PROTOCOL_VERSION,
        min_compatible: MIN_COMPATIBLE,
        session: SessionId(0),
        capabilities: 0,
    }
    .encode()
    .map_err(|_| CloudHealthCode::NetworkError)?;
    t.send_frame(&hello)
        .map_err(|_| CloudHealthCode::HelperMissing)?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        match t.try_recv_frame() {
            Ok(Some(frame)) => {
                return match Message::decode(&frame) {
                    Ok(Message::HelloAck(ack)) if ack.accepted => Ok(ack.health),
                    Ok(Message::HelloAck(_)) => Err(CloudHealthCode::VersionMismatch),
                    _ => Err(CloudHealthCode::HelperMissing),
                };
            }
            Ok(None) => {}
            Err(_) => return Err(CloudHealthCode::HelperMissing),
        }
        if Instant::now() >= deadline {
            return Err(CloudHealthCode::Timeout);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

// ---------------------------------------------------------------------------
// Process-wide handle + thread
// ---------------------------------------------------------------------------

enum MuxCmd {
    Job(CloudJob),
    CancelSession(SessionId),
    /// Transport source changed (fd injected / cleared): drop the live connection so
    /// the next job reconnects through the new source.
    Reset,
}

static MUX: OnceLock<Mutex<Sender<MuxCmd>>> = OnceLock::new();

/// Where the next connection comes from (ADR-0019 §3.3).
enum TransportSource {
    /// Linux default: `$XDG_RUNTIME_DIR/auritype/cloud.sock`.
    DefaultPath,
    /// Host-injected, already-connected socket. `None` once consumed by a connection:
    /// a host that injects owns the transport, so there is no silent path fallback.
    #[cfg(all(unix, feature = "uds-ipc"))]
    Injected(Option<OwnedFd>),
    /// `inject_transport_fd(<0)`: cloud plane off (every job is a no-op / `Failed`).
    Noop,
}

static SOURCE: Mutex<TransportSource> = Mutex::new(TransportSource::DefaultPath);

fn lock_source() -> std::sync::MutexGuard<'static, TransportSource> {
    SOURCE.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectError {
    /// `fd` is not an open AF_UNIX stream socket.
    InvalidFd,
    /// `fcntl(F_DUPFD_CLOEXEC)` failed (EMFILE etc.).
    DupFailed,
}

/// Host-injected transport. `raw_fd < 0` clears to Noop; otherwise the fd is
/// duplicated with `F_DUPFD_CLOEXEC` and owned by the runtime (the caller keeps and
/// closes its own copy). Process-wide: the mux has one helper connection shared by
/// all sessions. A live connection is dropped so the next job uses the new fd.
pub fn inject_transport_fd(raw_fd: i32) -> Result<(), InjectError> {
    let next = if raw_fd < 0 {
        TransportSource::Noop
    } else {
        #[cfg(all(unix, feature = "uds-ipc"))]
        {
            TransportSource::Injected(Some(dup_cloexec_socket(raw_fd)?))
        }
        #[cfg(not(all(unix, feature = "uds-ipc")))]
        {
            return Err(InjectError::InvalidFd);
        }
    };
    *lock_source() = next; // drops (closes) any previously injected, unconsumed fd
                           // The mux thread is spawned lazily; with no thread there is no connection to reset.
    if MUX.get().is_some() {
        send_cmd(MuxCmd::Reset);
    }
    Ok(())
}

/// Test hook: restore the default (path) transport source.
#[cfg(test)]
pub(crate) fn reset_transport_source_for_tests() {
    *lock_source() = TransportSource::DefaultPath;
}

#[cfg(all(unix, feature = "uds-ipc"))]
fn dup_cloexec_socket(raw_fd: i32) -> Result<OwnedFd, InjectError> {
    // SAFETY: fstat on a caller-supplied integer is memory-safe; bad fds just fail.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(raw_fd, &mut st) } != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK
    {
        return Err(InjectError::InvalidFd);
    }
    // SAFETY: `raw_fd` was just validated as open; F_DUPFD_CLOEXEC returns a fresh fd
    // (>= 3) that we exclusively own.
    let dup = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 3) };
    if dup < 0 {
        return Err(InjectError::DupFailed);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

fn default_connector() -> Connector {
    Box::new(|| {
        #[cfg(all(unix, feature = "uds-ipc"))]
        {
            {
                let mut src = lock_source();
                match &mut *src {
                    TransportSource::Noop => return Err(CloudHealthCode::HelperMissing),
                    TransportSource::Injected(slot) => {
                        let fd = slot.take().ok_or(CloudHealthCode::HelperMissing)?;
                        let stream = std::os::unix::net::UnixStream::from(fd);
                        let t = auri_cloud_proto::PathUdsTransport::from_stream(stream)
                            .map_err(|_| CloudHealthCode::HelperMissing)?;
                        return Ok(Box::new(t) as BoxTransport);
                    }
                    TransportSource::DefaultPath => {}
                }
            }
            let path =
                auri_cloud_proto::default_socket_path().ok_or(CloudHealthCode::HelperMissing)?;
            if !path.exists() {
                return Err(CloudHealthCode::HelperMissing);
            }
            let t = auri_cloud_proto::PathUdsTransport::connect(&path)
                .map_err(|_| CloudHealthCode::HelperMissing)?;
            Ok(Box::new(t) as BoxTransport)
        }
        #[cfg(not(all(unix, feature = "uds-ipc")))]
        {
            Err(CloudHealthCode::HelperMissing)
        }
    })
}

fn spawn_thread(core: MuxCore) -> Option<Sender<MuxCmd>> {
    let (tx, rx) = channel::<MuxCmd>();
    std::thread::Builder::new()
        .name("auri-cloud-mux".into())
        .spawn(move || {
            let mut core = core;
            loop {
                let cmd = match core.poll_interval() {
                    None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(d) => rx.recv_timeout(d),
                };
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match cmd {
                        Ok(MuxCmd::Job(job)) => core.handle_job(job),
                        Ok(MuxCmd::CancelSession(s)) => core.cancel_session_requests(s, true),
                        Ok(MuxCmd::Reset) => core.reset_transport(),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return false,
                    }
                    core.tick(Instant::now());
                    true
                }));
                match outcome {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(_) => {
                        warn!("cloud mux: panic while handling a job; dropping connection");
                        core.drop_transport();
                    }
                }
            }
        })
        .ok()?;
    Some(tx)
}

fn handle() -> &'static Mutex<Sender<MuxCmd>> {
    MUX.get_or_init(|| {
        // Spawn failure → a sender whose receiver is gone: every send is a silent no-op.
        let tx = spawn_thread(MuxCore::new(default_connector(), session_registry::is_live))
            .unwrap_or_else(|| channel::<MuxCmd>().0);
        Mutex::new(tx)
    })
}

fn send_cmd(cmd: MuxCmd) {
    let _ = handle().lock().unwrap_or_else(|e| e.into_inner()).send(cmd);
}

/// Hand a cloud job to the mux. The thread is spawned lazily on the first job that
/// actually needs it; a bare `CancelInFlight` before any cloud use is dropped.
pub fn submit(job: CloudJob) {
    if matches!(job.payload, CloudPayload::CancelInFlight) && MUX.get().is_none() {
        return;
    }
    send_cmd(MuxCmd::Job(job));
}

/// Session dropped: cancel everything it has in flight (no-op if the mux never ran).
pub fn cancel_session(session: SessionId) {
    if MUX.get().is_some() {
        send_cmd(MuxCmd::CancelSession(session));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auri_cloud_proto::{CloudCandidate, ErrorMsg, HelloAck, MemoryDuplex, Response};
    use kernel::protocol::stage::CloudSentenceAdmit;
    use std::sync::atomic::AtomicUsize;

    // `HEALTH` is process-global; serialise the tests that assert on it.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn always_live(_: SessionId) -> bool {
        true
    }
    fn never_live(_: SessionId) -> bool {
        false
    }

    type Posted = Arc<Mutex<Vec<(String, f32, u64)>>>;

    fn sentence_job(session: u64, ticket: u64, cancel: &Arc<AtomicBool>) -> (CloudJob, Posted) {
        let posted: Posted = Arc::default();
        let sink = Arc::clone(&posted);
        let post: CloudSentenceAdmit = Arc::new(move |text, score, epoch, _stamp| {
            sink.lock().unwrap().push((text, score, epoch));
        });
        (
            CloudJob {
                session_id: SessionId(session),
                generation: 1,
                ticket,
                cancel_flag: Arc::clone(cancel),
                endpoint: Default::default(),
                sentence_post: Some(post),
                payload: CloudPayload::SentenceRecommend {
                    left: "今天".into(),
                    right: "很好。".into(),
                    normalized_pinyin: "tian qi hen hao".into(),
                    stamp: None,
                },
            },
            posted,
        )
    }

    /// Fake helper thread: answers the handshake, then runs `on_msg` per frame.
    fn spawn_helper(
        mut peer: MemoryDuplex,
        accept: bool,
        mut on_msg: impl FnMut(&mut MemoryDuplex, Message) + Send + 'static,
    ) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match peer.try_recv_frame() {
                    Ok(Some(f)) => match Message::decode(&f).unwrap() {
                        Message::Hello(_) => {
                            let ack = HelloAck {
                                version: PROTOCOL_VERSION,
                                min_compatible: MIN_COMPATIBLE,
                                accepted: accept,
                                health: CloudHealthCode::Ok,
                            };
                            peer.send_frame(&ack.encode().unwrap()).unwrap();
                        }
                        m => on_msg(&mut peer, m),
                    },
                    Ok(None) => std::thread::sleep(Duration::from_millis(1)),
                    Err(_) => break,
                }
            }
        });
        stop
    }

    fn core_with(peer_end: MemoryDuplex, live: fn(SessionId) -> bool) -> MuxCore {
        let mut slot = Some(peer_end);
        MuxCore::new(
            Box::new(move || {
                slot.take()
                    .map(|t| Box::new(t) as BoxTransport)
                    .ok_or(CloudHealthCode::HelperMissing)
            }),
            live,
        )
    }

    fn wait_for(mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(2);
        while !f() {
            assert!(Instant::now() < end, "condition not reached");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn helper_missing_is_a_cloud_noop_and_reports_health() {
        let _g = SERIAL.lock().unwrap();
        let mut core = MuxCore::new(
            Box::new(|| Err(CloudHealthCode::HelperMissing)),
            always_live,
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, posted) = sentence_job(1, 1, &cancel);
        core.handle_job(job);
        assert!(posted.lock().unwrap().is_empty());
        assert!(core.pending.is_empty());
        assert_eq!(cloud_health(), CloudHealthCode::HelperMissing);

        // Continuation → exactly one Failed terminal, no ghost.
        let terminals: Arc<Mutex<Vec<ContinuationTerminal>>> = Arc::default();
        let sink = Arc::clone(&terminals);
        core.handle_job(CloudJob {
            session_id: SessionId(1),
            generation: 1,
            ticket: 2,
            cancel_flag: Arc::default(),
            endpoint: Default::default(),
            sentence_post: None,
            payload: CloudPayload::Continuation {
                left: "a".into(),
                right: String::new(),
                task_context: String::new(),
                request_id: ContinuationRequestId(5),
                continuation_config: kernel::protocol::config::AiContinuationConfig {
                    idle_trigger_ms: 0,
                    ..Default::default()
                },
                continuation: Arc::new(move |t| sink.lock().unwrap().push(t)),
            },
        });
        let got = terminals.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert!(matches!(
            got[0],
            ContinuationTerminal::Failed {
                request_id: ContinuationRequestId(5)
            }
        ));
    }

    #[test]
    fn failed_connect_enters_backoff_without_retrying_each_job() {
        let _g = SERIAL.lock().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let mut core = MuxCore::new(
            Box::new(move || {
                a.fetch_add(1, Ordering::Relaxed);
                Err(CloudHealthCode::HelperMissing)
            }),
            always_live,
        );
        let cancel = Arc::new(AtomicBool::new(false));
        for t in 1..=5 {
            core.handle_job(sentence_job(1, t, &cancel).0);
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn sentence_roundtrip_picks_top_score_and_marks_health_ok() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let seen = Arc::new(Mutex::new(Vec::<Message>::new()));
        let seen2 = Arc::clone(&seen);
        let stop = spawn_helper(helper, true, move |peer, m| {
            if let Message::SentenceRecommend(r) = &m {
                let resp = Response {
                    session: r.session,
                    request_id: r.request_id,
                    candidates: vec![
                        CloudCandidate {
                            text: "次".into(),
                            score_milli: 100,
                        },
                        CloudCandidate {
                            text: "今天天气很好".into(),
                            score_milli: 900,
                        },
                    ],
                };
                peer.send_frame(&resp.encode().unwrap()).unwrap();
            }
            seen2.lock().unwrap().push(m);
        });
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, posted) = sentence_job(7, 3, &cancel);
        core.handle_job(job);
        assert_eq!(cloud_health(), CloudHealthCode::Ok);
        wait_for(|| {
            core.tick(Instant::now());
            !posted.lock().unwrap().is_empty()
        });
        let got = posted.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "今天天气很好");
        assert!((got[0].1 - 0.9).abs() < 1e-6);
        assert!(core.pending.is_empty());
        let seen = seen.lock().unwrap();
        match &seen[0] {
            Message::SentenceRecommend(r) => {
                assert_eq!((r.session, r.request_id), (SessionId(7), 3));
                assert_eq!(r.pinyin, "tian qi hen hao");
                assert_eq!(r.left_context, "今天");
                assert_eq!(r.right_context, "很好。");
                assert_eq!(r.max_candidates, 1);
            }
            other => panic!("unexpected {other:?}"),
        }
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn cancel_flag_sends_wire_cancel_and_drops_late_reply() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let wire: Arc<Mutex<Vec<Message>>> = Arc::default();
        let wire2 = Arc::clone(&wire);
        let stop = spawn_helper(helper, true, move |_peer, m| wire2.lock().unwrap().push(m));
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, posted) = sentence_job(2, 9, &cancel);
        core.handle_job(job);
        cancel.store(true, Ordering::Relaxed);
        core.tick(Instant::now());
        assert!(core.pending.is_empty());
        wait_for(|| wire.lock().unwrap().len() >= 2);
        assert!(matches!(
            wire.lock().unwrap()[1],
            Message::Cancel(Cancel {
                session: SessionId(2),
                request_id: 9
            })
        ));
        // A late Response for the cancelled request must not be delivered.
        core.on_message(Message::Response(Response {
            session: SessionId(2),
            request_id: 9,
            candidates: vec![CloudCandidate {
                text: "晚".into(),
                score_milli: 1,
            }],
        }));
        assert!(posted.lock().unwrap().is_empty());
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn dead_session_reply_is_dropped_and_cancel_session_is_sent() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let wire: Arc<Mutex<Vec<Message>>> = Arc::default();
        let wire2 = Arc::clone(&wire);
        let stop = spawn_helper(helper, true, move |_p, m| wire2.lock().unwrap().push(m));
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, posted) = sentence_job(4, 1, &cancel);
        core.handle_job(job);
        core.live = never_live; // session dropped meanwhile
        core.on_message(Message::Response(Response {
            session: SessionId(4),
            request_id: 1,
            candidates: vec![CloudCandidate {
                text: "x".into(),
                score_milli: 1,
            }],
        }));
        assert!(posted.lock().unwrap().is_empty());

        core.live = always_live;
        let (job, _p2) = sentence_job(4, 2, &cancel);
        core.handle_job(job);
        core.cancel_session_requests(SessionId(4), true);
        assert!(core.pending.is_empty());
        wait_for(|| {
            wire.lock().unwrap().iter().any(|m| {
                matches!(
                    m,
                    Message::CancelSession(CancelSession {
                        session: SessionId(4)
                    })
                )
            })
        });
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn local_deadline_synthesizes_timeout() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let stop = spawn_helper(helper, true, |_p, _m| {});
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, posted) = sentence_job(5, 1, &cancel);
        core.handle_job(job);
        assert_eq!(core.pending.len(), 1);
        core.tick(Instant::now() + Duration::from_secs(60));
        assert!(core.pending.is_empty());
        assert!(posted.lock().unwrap().is_empty());
        assert_eq!(cloud_health(), CloudHealthCode::Timeout);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn incompatible_helper_reports_version_mismatch_and_backs_off() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let stop = spawn_helper(helper, false, |_p, _m| {});
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        core.handle_job(sentence_job(6, 1, &cancel).0);
        assert!(core.transport.is_none());
        assert_eq!(cloud_health(), CloudHealthCode::VersionMismatch);
        assert!(core.next_attempt > Instant::now() + Duration::from_secs(30));
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn helper_error_frame_sets_health_and_clears_request() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let stop = spawn_helper(helper, true, |peer, m| {
            if let Message::SentenceRecommend(r) = m {
                let e = ErrorMsg {
                    session: r.session,
                    request_id: r.request_id,
                    code: CloudHealthCode::AuthError,
                    detail: String::new(),
                };
                peer.send_frame(&e.encode().unwrap()).unwrap();
            }
        });
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, posted) = sentence_job(8, 1, &cancel);
        core.handle_job(job);
        wait_for(|| {
            core.tick(Instant::now());
            core.pending.is_empty()
        });
        assert!(posted.lock().unwrap().is_empty());
        assert_eq!(cloud_health(), CloudHealthCode::AuthError);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn peer_eof_drops_transport_and_reconnect_is_lazy() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let stop = spawn_helper(helper, true, |_p, _m| {});
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, _posted) = sentence_job(9, 1, &cancel);
        core.handle_job(job);
        stop.store(true, Ordering::Relaxed); // helper thread drops its end
        wait_for(|| {
            core.tick(Instant::now());
            core.transport.is_none()
        });
        assert!(core.pending.is_empty());
    }

    // ----- continuation (Tab ghost) -----

    type Terminals = Arc<Mutex<Vec<ContinuationTerminal>>>;

    fn cont_job(
        session: u64,
        ticket: u64,
        rid: u64,
        debounce_ms: u64,
        cancel: &Arc<AtomicBool>,
    ) -> (CloudJob, Terminals) {
        let terminals: Terminals = Arc::default();
        let sink = Arc::clone(&terminals);
        let mut cfg = kernel::protocol::config::AiContinuationConfig::default();
        cfg.idle_trigger_ms = debounce_ms;
        (
            CloudJob {
                session_id: SessionId(session),
                generation: 1,
                ticket,
                cancel_flag: Arc::clone(cancel),
                endpoint: Default::default(),
                sentence_post: None,
                payload: CloudPayload::Continuation {
                    left: "今天天气".into(),
                    right: "".into(),
                    task_context: "search".into(),
                    request_id: ContinuationRequestId(rid),
                    continuation_config: cfg,
                    continuation: Arc::new(move |t| sink.lock().unwrap().push(t)),
                },
            },
            terminals,
        )
    }

    #[test]
    fn continuation_roundtrip_sends_v2_frame_and_folds_response() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let seen = Arc::new(Mutex::new(Vec::<Message>::new()));
        let seen2 = Arc::clone(&seen);
        let stop = spawn_helper(helper, true, move |peer, m| {
            if let Message::Continuation(c) = &m {
                let resp = Response {
                    session: c.session,
                    request_id: c.request_id,
                    // Echoes the context: must be stripped to the incremental delta.
                    candidates: vec![CloudCandidate {
                        text: "今天天气很好".into(),
                        score_milli: 850,
                    }],
                };
                peer.send_frame(&resp.encode().unwrap()).unwrap();
            }
            seen2.lock().unwrap().push(m);
        });
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, terminals) = cont_job(11, 4, 77, 0, &cancel);
        core.handle_job(job);
        assert_eq!(core.pending.len(), 1);
        wait_for(|| {
            core.tick(Instant::now());
            !terminals.lock().unwrap().is_empty()
        });
        let got = terminals.lock().unwrap();
        assert_eq!(got.len(), 1, "exactly one terminal");
        assert_eq!(
            got[0],
            ContinuationTerminal::Succeeded {
                request_id: ContinuationRequestId(77),
                delta: "很好".into()
            }
        );
        assert!(core.pending.is_empty());
        match &seen.lock().unwrap()[0] {
            Message::Continuation(c) => {
                assert_eq!((c.session, c.request_id), (SessionId(11), 4));
                assert_eq!(c.left_context, "今天天气");
                assert_eq!(c.right_context, "");
                assert_eq!(c.task_context, "search");
                assert_eq!(c.max_tokens, CONTINUATION_MAX_TOKENS);
            }
            other => panic!("unexpected {other:?}"),
        }
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn continuation_empty_response_error_and_timeout_each_give_one_terminal() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let stop = spawn_helper(helper, true, |peer, m| {
            if let Message::Continuation(c) = m {
                let frame = match c.request_id {
                    1 => Response {
                        session: c.session,
                        request_id: 1,
                        candidates: vec![],
                    }
                    .encode(),
                    2 => ErrorMsg {
                        session: c.session,
                        request_id: 2,
                        code: CloudHealthCode::NetworkError,
                        detail: String::new(),
                    }
                    .encode(),
                    _ => return, // 3: never answered → local deadline
                };
                peer.send_frame(&frame.unwrap()).unwrap();
            }
        });
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (j1, t1) = cont_job(1, 1, 101, 0, &cancel);
        let (j2, t2) = cont_job(1, 2, 102, 0, &cancel);
        let (j3, t3) = cont_job(1, 3, 103, 0, &cancel);
        core.handle_job(j1);
        core.handle_job(j2);
        core.handle_job(j3);
        wait_for(|| {
            core.tick(Instant::now());
            core.pending.len() == 1
        });
        core.tick(Instant::now() + Duration::from_secs(120));
        assert!(core.pending.is_empty());
        assert_eq!(
            *t1.lock().unwrap(),
            vec![ContinuationTerminal::Empty {
                request_id: ContinuationRequestId(101)
            }]
        );
        assert_eq!(
            *t2.lock().unwrap(),
            vec![ContinuationTerminal::Failed {
                request_id: ContinuationRequestId(102)
            }]
        );
        assert_eq!(
            *t3.lock().unwrap(),
            vec![ContinuationTerminal::TimedOut {
                request_id: ContinuationRequestId(103)
            }]
        );
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn continuation_cancel_sends_wire_cancel_and_one_cancelled_terminal() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let wire: Arc<Mutex<Vec<Message>>> = Arc::default();
        let wire2 = Arc::clone(&wire);
        let stop = spawn_helper(helper, true, move |_p, m| wire2.lock().unwrap().push(m));
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, terminals) = cont_job(2, 6, 9, 0, &cancel);
        core.handle_job(job);
        cancel.store(true, Ordering::Relaxed);
        core.tick(Instant::now());
        // A late Response must not produce a second terminal.
        core.on_message(Message::Response(Response {
            session: SessionId(2),
            request_id: 6,
            candidates: vec![CloudCandidate {
                text: "晚".into(),
                score_milli: 1,
            }],
        }));
        assert_eq!(
            *terminals.lock().unwrap(),
            vec![ContinuationTerminal::Cancelled {
                request_id: ContinuationRequestId(9)
            }]
        );
        wait_for(|| wire.lock().unwrap().len() >= 2);
        assert!(matches!(
            wire.lock().unwrap()[1],
            Message::Cancel(Cancel {
                session: SessionId(2),
                request_id: 6
            })
        ));
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn continuation_response_after_cancel_flag_still_yields_cancelled() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let stop = spawn_helper(helper, true, |_p, _m| {});
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, terminals) = cont_job(3, 1, 55, 0, &cancel);
        core.handle_job(job);
        cancel.store(true, Ordering::Relaxed);
        core.on_message(Message::Response(Response {
            session: SessionId(3),
            request_id: 1,
            candidates: vec![CloudCandidate {
                text: "x".into(),
                score_milli: 1,
            }],
        }));
        assert_eq!(
            *terminals.lock().unwrap(),
            vec![ContinuationTerminal::Cancelled {
                request_id: ContinuationRequestId(55)
            }]
        );
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn continuation_debounce_defers_the_wire_frame_and_honours_cancel() {
        let _g = SERIAL.lock().unwrap();
        let (client, helper) = MemoryDuplex::pair();
        let wire: Arc<Mutex<Vec<Message>>> = Arc::default();
        let wire2 = Arc::clone(&wire);
        let stop = spawn_helper(helper, true, move |_p, m| wire2.lock().unwrap().push(m));
        let mut core = core_with(client, always_live);
        let cancel = Arc::new(AtomicBool::new(false));
        let (job, terminals) = cont_job(4, 1, 21, 300, &cancel);
        core.handle_job(job);
        assert_eq!(core.delayed.len(), 1);
        assert!(core.pending.is_empty());
        assert!(core.transport.is_none(), "no I/O during the debounce");
        assert_eq!(core.poll_interval(), Some(BUSY_POLL));
        core.tick(Instant::now());
        assert_eq!(core.delayed.len(), 1);

        // Cancel while debouncing: one Cancelled terminal, nothing ever hits the wire.
        cancel.store(true, Ordering::Relaxed);
        core.tick(Instant::now());
        assert!(core.delayed.is_empty());
        assert_eq!(
            *terminals.lock().unwrap(),
            vec![ContinuationTerminal::Cancelled {
                request_id: ContinuationRequestId(21)
            }]
        );
        std::thread::sleep(Duration::from_millis(30));
        assert!(wire.lock().unwrap().is_empty());

        // Elapsed debounce → frame goes out.
        let cancel2 = Arc::new(AtomicBool::new(false));
        let (job, _t) = cont_job(4, 2, 22, 300, &cancel2);
        core.handle_job(job);
        core.tick(Instant::now() + Duration::from_millis(400));
        assert_eq!(core.pending.len(), 1);
        wait_for(|| {
            wire.lock()
                .unwrap()
                .iter()
                .any(|m| matches!(m, Message::Continuation(_)))
        });

        // Session drop while debouncing → Cancelled terminal, no frame.
        let cancel3 = Arc::new(AtomicBool::new(false));
        let (job, t3) = cont_job(5, 1, 23, 300, &cancel3);
        core.handle_job(job);
        core.cancel_session_requests(SessionId(5), true);
        assert!(core.delayed.is_empty());
        assert_eq!(t3.lock().unwrap().len(), 1);
        stop.store(true, Ordering::Relaxed);
    }

    #[cfg(all(unix, feature = "uds-ipc"))]
    #[test]
    fn inject_transport_fd_validates_dups_cloexec_and_clears() {
        let _g = SERIAL.lock().unwrap();
        use std::os::fd::AsRawFd;
        assert_eq!(inject_transport_fd(9_999), Err(InjectError::InvalidFd));
        let file = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            inject_transport_fd(file.as_raw_fd()),
            Err(InjectError::InvalidFd)
        );

        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        inject_transport_fd(a.as_raw_fd()).unwrap();
        {
            let src = lock_source();
            let TransportSource::Injected(Some(fd)) = &*src else {
                panic!("expected injected fd");
            };
            assert_ne!(fd.as_raw_fd(), a.as_raw_fd(), "runtime owns a dup");
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
            assert!(flags & libc::FD_CLOEXEC != 0);
        }
        // Connector consumes the fd once; a second connect has no silent path fallback.
        let mut connect = default_connector();
        assert!(connect().is_ok());
        assert!(matches!(connect(), Err(CloudHealthCode::HelperMissing)));

        inject_transport_fd(-1).unwrap();
        assert!(matches!(&*lock_source(), TransportSource::Noop));
        assert!(matches!(
            default_connector()(),
            Err(CloudHealthCode::HelperMissing)
        ));
        *lock_source() = TransportSource::DefaultPath;
    }
}
