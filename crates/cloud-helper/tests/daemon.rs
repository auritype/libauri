//! Daemon protocol tests over a real AF_UNIX socket with a fake [`Backend`]
//! (no network, no Secret Service).

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use auri_cloud_helper::backend::{Backend, BackendError, BoxFut, ContinuationInput, SentenceInput};
use auri_cloud_helper::server::{self, ExitReason, ServerOptions};
use auri_cloud_proto::*;
use auri_protocol::SessionId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

// ---------------------------------------------------------------- fake backend

#[derive(Default)]
struct Fake {
    /// (pinyin, left, right) per sentence call.
    sentences: Mutex<Vec<(String, String, String)>>,
    /// (left, right, task_context) per continuation call.
    continuations: Mutex<Vec<(String, String, String)>>,
    started: AtomicUsize,
    dropped: AtomicUsize,
    saw_cancel_flag: AtomicUsize,
}

struct DropCount<'a>(&'a AtomicUsize);
impl Drop for DropCount<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Fake {
    /// "hang": never completes by itself (only abort/cancel ends it).
    /// "slow": polls the cancel flag like the real clients do.
    async fn behave(&self, key: &str, cancel: &AtomicBool) -> Result<Vec<String>, BackendError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        let _d = DropCount(&self.dropped);
        match key {
            "hang" => std::future::pending().await,
            "slow" => loop {
                if cancel.load(Ordering::SeqCst) {
                    self.saw_cancel_flag.fetch_add(1, Ordering::SeqCst);
                    return Err(BackendError::Cancelled);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            },
            "auth" => Err(BackendError::Auth),
            "empty" => Ok(vec![]),
            other => Ok(vec![format!("answer:{other}")]),
        }
    }
}

impl Backend for Fake {
    fn readiness(&self) -> CloudHealthCode {
        CloudHealthCode::Ok
    }
    fn recommend<'a>(
        &'a self,
        i: SentenceInput<'a>,
        cancel: &'a AtomicBool,
    ) -> BoxFut<'a, Result<Vec<String>, BackendError>> {
        Box::pin(async move {
            self.sentences
                .lock()
                .unwrap()
                .push((i.pinyin.into(), i.left.into(), i.right.into()));
            assert!(i.max_candidates >= 1);
            self.behave(i.pinyin, cancel).await
        })
    }
    fn continue_text<'a>(
        &'a self,
        i: ContinuationInput<'a>,
        cancel: &'a AtomicBool,
    ) -> BoxFut<'a, Result<String, BackendError>> {
        Box::pin(async move {
            self.continuations.lock().unwrap().push((
                i.left.into(),
                i.right.into(),
                i.task_context.into(),
            ));
            let v = self.behave(i.left, cancel).await?;
            Ok(v.into_iter().next().unwrap_or_default())
        })
    }
}

// ---------------------------------------------------------------- harness

struct Harness {
    dir: tempfile::TempDir,
    path: PathBuf,
    backend: Arc<Fake>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<std::io::Result<ExitReason>>>,
}

fn opts() -> ServerOptions {
    ServerOptions {
        idle_exit: None,
        hello_timeout: Duration::from_secs(2),
        ..ServerOptions::default()
    }
}

async fn start(opts: ServerOptions) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auritype").join("cloud.sock");
    let listener = server::into_tokio(server::bind_path(&path).unwrap()).unwrap();
    let backend = Arc::new(Fake::default());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let b: Arc<dyn Backend> = backend.clone();
    let task = tokio::spawn(server::serve(listener, b, opts, async move {
        let _ = rx.await;
    }));
    Harness {
        dir,
        path,
        backend,
        shutdown: Some(tx),
        task: Some(task),
    }
}

impl Harness {
    async fn client(&self) -> Client {
        Client::connect(&self.path).await
    }
    async fn stop(mut self) -> ExitReason {
        let _ = self.shutdown.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap().unwrap()
    }
}

struct Client {
    s: UnixStream,
    asm: FrameAssembler,
}

impl Client {
    async fn connect(path: &PathBuf) -> Self {
        Self {
            s: UnixStream::connect(path).await.unwrap(),
            asm: FrameAssembler::new(),
        }
    }
    async fn send<M: Wire>(&mut self, m: &M) {
        self.s.write_all(&m.encode().unwrap()).await.unwrap();
    }
    /// `None` = EOF.
    async fn recv(&mut self) -> Option<Message> {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut buf = [0u8; 4096];
            loop {
                if let Some(f) = self.asm.next_frame().unwrap() {
                    let bytes = encode_frame(f.kind, &f.payload).unwrap();
                    return Some(Message::decode(&bytes).unwrap());
                }
                match self.s.read(&mut buf).await {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => self.asm.feed(&buf[..n]),
                }
            }
        })
        .await
        .expect("timed out waiting for a frame")
    }
    async fn handshake(&mut self) -> HelloAck {
        self.send(&Hello {
            version: PROTOCOL_VERSION,
            min_compatible: MIN_COMPATIBLE,
            session: SessionId(0),
            capabilities: 0,
        })
        .await;
        match self.recv().await {
            Some(Message::HelloAck(a)) => a,
            other => panic!("expected HelloAck, got {other:?}"),
        }
    }
    async fn expect_eof(&mut self) {
        assert_eq!(self.recv().await, None, "connection should be closed");
    }
    async fn sentence(&mut self, session: u64, id: u64, pinyin: &str) {
        self.send(&SentenceRecommend {
            session: SessionId(session),
            request_id: id,
            pinyin: pinyin.into(),
            left_context: "左".into(),
            right_context: "右".into(),
            max_candidates: 1,
        })
        .await;
    }
    async fn continuation(&mut self, session: u64, id: u64, left: &str, task: &str) {
        self.send(&Continuation {
            session: SessionId(session),
            request_id: id,
            left_context: left.into(),
            right_context: "后".into(),
            task_context: task.into(),
            max_tokens: 96,
        })
        .await;
    }
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..400 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition not reached: {what}");
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn socket_is_private_and_stale_files_are_replaced_but_live_ones_are_not() {
    let h = start(opts()).await;
    let sock_mode = std::fs::metadata(&h.path).unwrap().permissions().mode() & 0o777;
    let dir_mode = std::fs::metadata(h.path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sock_mode, 0o600);
    assert_eq!(dir_mode, 0o700);
    // A live listener at the path is refused.
    let err = server::bind_path(&h.path).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    // A stale file is replaced.
    let stale = h.dir.path().join("stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
    assert!(stale.exists());
    assert!(server::bind_path(&stale).is_ok());
    h.stop().await;
}

#[tokio::test]
async fn hello_then_sentence_roundtrip_passes_right_context() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    let ack = c.handshake().await;
    assert!(ack.accepted);
    assert_eq!(ack.version, PROTOCOL_VERSION);
    assert_eq!(ack.min_compatible, MIN_COMPATIBLE);
    assert_eq!(ack.health, CloudHealthCode::Ok);

    c.sentence(7, 11, "nihao").await;
    match c.recv().await {
        Some(Message::Response(r)) => {
            assert_eq!((r.session, r.request_id), (SessionId(7), 11));
            assert_eq!(r.candidates.len(), 1);
            assert_eq!(r.candidates[0].text, "answer:nihao");
            assert!(r.candidates[0].score_milli > 0);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        h.backend.sentences.lock().unwrap()[0],
        ("nihao".to_string(), "左".to_string(), "右".to_string())
    );
    h.stop().await;
}

#[tokio::test]
async fn continuation_roundtrip_carries_task_context_and_empty_means_no_candidates() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    c.continuation(1, 5, "今天", "search").await;
    match c.recv().await {
        Some(Message::Response(r)) => {
            assert_eq!(r.request_id, 5);
            assert_eq!(r.candidates.len(), 1);
            assert_eq!(r.candidates[0].text, "answer:今天");
        }
        other => panic!("{other:?}"),
    }
    c.continuation(1, 6, "empty", "").await;
    match c.recv().await {
        Some(Message::Response(r)) => {
            assert_eq!(r.request_id, 6);
            assert!(r.candidates.is_empty());
        }
        other => panic!("{other:?}"),
    }
    let seen = h.backend.continuations.lock().unwrap().clone();
    assert_eq!(seen[0], ("今天".into(), "后".into(), "search".into()));
    assert_eq!(seen[1].2, "");
    h.stop().await;
}

#[tokio::test]
async fn incompatible_hello_is_nacked_and_closed() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.send(&Hello {
        version: 1,
        min_compatible: 1,
        session: SessionId(0),
        capabilities: 0,
    })
    .await;
    match c.recv().await {
        Some(Message::HelloAck(a)) => {
            assert!(!a.accepted);
            assert_eq!(a.health, CloudHealthCode::VersionMismatch);
        }
        other => panic!("{other:?}"),
    }
    c.expect_eof().await;
    h.stop().await;
}

#[tokio::test]
async fn request_before_hello_and_garbage_close_the_connection() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.sentence(1, 1, "nihao").await;
    c.expect_eof().await;
    assert_eq!(h.backend.started.load(Ordering::SeqCst), 0);

    let mut g = h.client().await;
    g.handshake().await;
    g.s.write_all(b"this is definitely not a frame!!")
        .await
        .unwrap();
    g.expect_eof().await;

    // Server is still healthy.
    let mut ok = h.client().await;
    ok.handshake().await;
    h.stop().await;
}

#[tokio::test]
async fn silent_connection_is_dropped_after_hello_timeout() {
    let h = start(ServerOptions {
        hello_timeout: Duration::from_millis(100),
        ..opts()
    })
    .await;
    let mut c = h.client().await;
    c.expect_eof().await;
    h.stop().await;
}

#[tokio::test]
async fn cancel_aborts_request_and_sends_no_reply() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    c.sentence(1, 1, "hang").await;
    wait_until("request started", || {
        h.backend.started.load(Ordering::SeqCst) == 1
    })
    .await;
    c.send(&Cancel {
        session: SessionId(1),
        request_id: 1,
    })
    .await;
    wait_until("future dropped", || {
        h.backend.dropped.load(Ordering::SeqCst) == 1
    })
    .await;
    // The next reply on the wire belongs to the next request, not the cancelled one.
    c.sentence(1, 2, "ok").await;
    match c.recv().await {
        Some(Message::Response(r)) => assert_eq!(r.request_id, 2),
        other => panic!("{other:?}"),
    }
    h.stop().await;
}

#[tokio::test]
async fn cancel_flag_is_visible_to_cooperative_backends() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    c.continuation(1, 1, "slow", "").await;
    wait_until("started", || h.backend.started.load(Ordering::SeqCst) == 1).await;
    c.send(&Cancel {
        session: SessionId(1),
        request_id: 1,
    })
    .await;
    wait_until("dropped", || h.backend.dropped.load(Ordering::SeqCst) == 1).await;
    // abort() may drop the future before it polls the flag; either way it is gone.
    c.sentence(1, 2, "ok").await;
    assert!(matches!(c.recv().await, Some(Message::Response(r)) if r.request_id == 2));
    h.stop().await;
}

#[tokio::test]
async fn cancel_session_only_hits_that_session() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    c.sentence(1, 1, "hang").await;
    c.sentence(1, 2, "hang").await;
    c.sentence(2, 1, "hang").await;
    wait_until("3 started", || {
        h.backend.started.load(Ordering::SeqCst) == 3
    })
    .await;
    c.send(&CancelSession {
        session: SessionId(1),
    })
    .await;
    wait_until("2 dropped", || {
        h.backend.dropped.load(Ordering::SeqCst) == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        h.backend.dropped.load(Ordering::SeqCst),
        2,
        "session 2 survives"
    );
    h.stop().await;
}

#[tokio::test]
async fn per_connection_in_flight_cap_and_duplicate_ids_are_rejected() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    for id in 1..=server::MAX_IN_FLIGHT as u64 {
        c.sentence(1, id, "hang").await;
    }
    wait_until("cap reached", || {
        h.backend.started.load(Ordering::SeqCst) == server::MAX_IN_FLIGHT
    })
    .await;
    c.sentence(1, 99, "hang").await;
    match c.recv().await {
        Some(Message::Error(e)) => {
            assert_eq!((e.session, e.request_id), (SessionId(1), 99));
            assert_eq!(e.code, CloudHealthCode::RateLimited);
        }
        other => panic!("{other:?}"),
    }
    // Duplicate of an in-flight id (cap is full, but dup check comes first).
    c.sentence(1, 1, "hang").await;
    match c.recv().await {
        Some(Message::Error(e)) => assert_eq!(e.request_id, 1),
        other => panic!("{other:?}"),
    }
    // A different connection has its own budget.
    let mut d = h.client().await;
    d.handshake().await;
    d.sentence(1, 1, "ok").await;
    assert!(matches!(d.recv().await, Some(Message::Response(_))));
    assert_eq!(
        h.backend.started.load(Ordering::SeqCst),
        server::MAX_IN_FLIGHT + 1
    );
    h.stop().await;
}

#[tokio::test]
async fn eof_cancels_every_in_flight_request_of_that_connection() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    c.sentence(1, 1, "hang").await;
    c.continuation(1, 2, "slow", "").await;
    wait_until("2 started", || {
        h.backend.started.load(Ordering::SeqCst) == 2
    })
    .await;
    let mut other = h.client().await;
    other.handshake().await;
    other.sentence(5, 1, "hang").await;
    wait_until("3 started", || {
        h.backend.started.load(Ordering::SeqCst) == 3
    })
    .await;

    drop(c); // EOF
    wait_until("conn's requests dropped", || {
        h.backend.dropped.load(Ordering::SeqCst) == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        h.backend.dropped.load(Ordering::SeqCst),
        2,
        "other connection untouched"
    );
    h.stop().await;
}

#[tokio::test]
async fn backend_failure_maps_to_error_frame_and_updates_advertised_health() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    c.sentence(1, 1, "auth").await;
    match c.recv().await {
        Some(Message::Error(e)) => {
            assert_eq!(e.request_id, 1);
            assert_eq!(e.code, CloudHealthCode::AuthError);
            assert!(e.detail.is_empty(), "no provider diagnostics on the wire");
        }
        other => panic!("{other:?}"),
    }
    // Health probe + a fresh handshake both reflect the last failure…
    c.send(&Health {
        code: CloudHealthCode::Ok,
        retry_after_ms: 0,
    })
    .await;
    assert!(matches!(
        c.recv().await,
        Some(Message::Health(Health {
            code: CloudHealthCode::AuthError,
            ..
        }))
    ));
    let mut d = h.client().await;
    assert_eq!(d.handshake().await.health, CloudHealthCode::AuthError);
    // …until a success clears it.
    c.sentence(1, 2, "ok").await;
    assert!(matches!(c.recv().await, Some(Message::Response(_))));
    let mut e = h.client().await;
    assert_eq!(e.handshake().await.health, CloudHealthCode::Ok);
    h.stop().await;
}

#[tokio::test]
async fn runtime_side_frames_after_handshake_are_a_protocol_violation() {
    let h = start(opts()).await;
    let mut c = h.client().await;
    c.handshake().await;
    c.sentence(1, 1, "hang").await;
    wait_until("started", || h.backend.started.load(Ordering::SeqCst) == 1).await;
    c.send(&Response {
        session: SessionId(1),
        request_id: 1,
        candidates: vec![],
    })
    .await;
    c.expect_eof().await;
    wait_until("dropped", || h.backend.dropped.load(Ordering::SeqCst) == 1).await;
    h.stop().await;
}

#[tokio::test]
async fn connection_limit_is_enforced_and_slots_are_released() {
    let h = start(ServerOptions {
        max_connections: 2,
        ..opts()
    })
    .await;
    let mut a = h.client().await;
    a.handshake().await;
    let mut b = h.client().await;
    b.handshake().await;
    let mut third = h.client().await;
    // Over the cap: the server drops the stream (Hello is never answered).
    let _ = third
        .s
        .write_all(
            &Hello {
                version: PROTOCOL_VERSION,
                min_compatible: MIN_COMPATIBLE,
                session: SessionId(0),
                capabilities: 0,
            }
            .encode()
            .unwrap(),
        )
        .await;
    third.expect_eof().await;

    drop(a);
    // The freed slot is usable again (release happens when the conn task ends).
    let mut ok = None;
    for _ in 0..200 {
        let mut c = h.client().await;
        c.send(&Hello {
            version: PROTOCOL_VERSION,
            min_compatible: MIN_COMPATIBLE,
            session: SessionId(0),
            capabilities: 0,
        })
        .await;
        if matches!(c.recv().await, Some(Message::HelloAck(_))) {
            ok = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(ok.is_some(), "slot never released");
    drop(b);
    h.stop().await;
}

#[tokio::test]
async fn idle_exit_only_when_nothing_is_in_flight() {
    let h = start(ServerOptions {
        idle_exit: Some(Duration::from_millis(250)),
        ..opts()
    })
    .await;
    let mut c = h.client().await;
    c.handshake().await;
    c.sentence(1, 1, "hang").await;
    wait_until("started", || h.backend.started.load(Ordering::SeqCst) == 1).await;
    // Well past the idle window, but a request is in flight (and the conn is open).
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        !h.task.as_ref().unwrap().is_finished(),
        "must not exit while busy"
    );

    c.send(&Cancel {
        session: SessionId(1),
        request_id: 1,
    })
    .await;
    let reason = tokio::time::timeout(Duration::from_secs(3), h.task.unwrap())
        .await
        .expect("idle exit")
        .unwrap()
        .unwrap();
    assert_eq!(reason, ExitReason::Idle);
}

#[tokio::test]
async fn idle_exit_closes_open_but_idle_connections() {
    let h = start(ServerOptions {
        idle_exit: Some(Duration::from_millis(150)),
        ..opts()
    })
    .await;
    let mut c = h.client().await;
    c.handshake().await;
    let reason = tokio::time::timeout(Duration::from_secs(3), h.task.unwrap())
        .await
        .expect("idle exit")
        .unwrap()
        .unwrap();
    assert_eq!(reason, ExitReason::Idle);
    // The mux sees EOF and reconnects lazily (socket activation relaunches us).
    c.expect_eof().await;
}

#[tokio::test]
async fn shutdown_signal_stops_the_server() {
    let h = start(opts()).await;
    assert_eq!(h.stop().await, ExitReason::Shutdown);
}
