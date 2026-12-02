//! 极简 HTTP/1.1 mock server（std::net，零依赖；E5-D 集成测试专用）
//!
//! - `MockServer::new(responses)`：响应队列（状态码, JSON body），顺序消费，
//!   队尾复用（重试场景可重复最后响应）；
//! - `request_count()`：已接收请求数（熔断/不重试断言）；
//! - 每请求独立连接；读尽请求头后按队列响应；接受连接即计数。
//! - 仅测试资产：不参与生产路径。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub struct MockServer {
    pub addr: String,
    requests: Arc<AtomicUsize>,
    authorization_headers: Arc<Mutex<Vec<Option<String>>>>,
    _thread: std::thread::JoinHandle<()>,
}

impl MockServer {
    /// 启动（127.0.0.1 随机端口）；`responses` 至少 1 项
    pub fn new(responses: Vec<(u16, String)>) -> Self {
        assert!(!responses.is_empty(), "mock 响应队列非空");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let req_clone = Arc::clone(&requests);
        let authorization_headers = Arc::new(Mutex::new(Vec::new()));
        let headers_clone = Arc::clone(&authorization_headers);
        let responses = Arc::new(Mutex::new(responses));
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { continue };
                let resps = responses.clone();
                let reqs = Arc::clone(&req_clone);
                let headers = Arc::clone(&headers_clone);
                std::thread::spawn(move || {
                    let _ = handle_conn(&mut stream, &resps, &reqs, &headers);
                });
            }
        });
        Self {
            addr,
            requests,
            authorization_headers,
            _thread: thread,
        }
    }

    /// 已接收请求数
    pub fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub fn authorization_headers(&self) -> Vec<Option<String>> {
        self.authorization_headers.lock().unwrap().clone()
    }
}

fn handle_conn(
    stream: &mut TcpStream,
    responses: &Arc<Mutex<Vec<(u16, String)>>>,
    requests: &Arc<AtomicUsize>,
    authorization_headers: &Arc<Mutex<Vec<Option<String>>>>,
) -> std::io::Result<()> {
    requests.fetch_add(1, Ordering::SeqCst);
    // 读请求头（至 \r\n\r\n）
    let mut buf = [0u8; 4096];
    let mut received = Vec::new();
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        received.extend_from_slice(&buf[..n]);
        if received.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if received.len() > 64 * 1024 {
            break;
        }
    }
    let authorization = String::from_utf8_lossy(&received).lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_string())
    });
    authorization_headers.lock().unwrap().push(authorization);
    // 取响应：队列队首（保留末项复用）
    let (status, body) = {
        let mut q = responses.lock().unwrap();
        if q.len() > 1 {
            q.remove(0)
        } else {
            q[0].clone()
        }
    };
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()?;
    Ok(())
}
