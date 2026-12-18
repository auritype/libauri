//! `auritype-personalizationd` — per-UID single-writer daemon.
//!
//! 典型启动（systemd user service / socket activation）：
//! ```text
//! auritype-personalizationd \
//!   --socket %t/auritype/personalization.sock \
//!   --history-dir %h/.local/share/auritype/input_history \
//!   --habit-dir %h/.local/share/auritype/segment_habit
//! ```
//!
//! `LISTEN_FDS=1` 时继承 systemd 传入的监听 fd；否则自行 bind `--socket`。
//! SIGTERM/SIGINT → 最终 flush 全部 Profile 后退出（P2-2-c）。

use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use auri_personalizationd::{ProfilePaths, Registry, Server};

/// 信号处理函数只写这个 fd：`Server::run` 的 poll 被唤醒后做最终 flush。
static STOP_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_stop(_sig: libc::c_int) {
    let fd = STOP_WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        let _ = unsafe { libc::write(fd, &byte as *const u8 as *const libc::c_void, 1) };
    }
}

fn install_stop_signals(wake_fd: RawFd) {
    STOP_WAKE_FD.store(wake_fd, Ordering::Release);
    unsafe {
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
    }
}

fn main() {
    let mut socket = None;
    let mut history_dir = None;
    let mut habit_dir = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                socket = Some(PathBuf::from(
                    args.next().unwrap_or_else(|| usage("--socket")),
                ));
            }
            "--history-dir" => {
                history_dir = Some(PathBuf::from(
                    args.next().unwrap_or_else(|| usage("--history-dir")),
                ));
            }
            "--habit-dir" => {
                habit_dir = Some(PathBuf::from(
                    args.next().unwrap_or_else(|| usage("--habit-dir")),
                ));
            }
            "-h" | "--help" => {
                println!(
                    "usage: auritype-personalizationd --socket <path> \
                     [--history-dir <dir>] [--habit-dir <dir>]"
                );
                return;
            }
            other => usage(&format!("unknown argument {other}")),
        }
    }

    let socket = socket.unwrap_or_else(default_socket);
    let registry = match (history_dir, habit_dir) {
        (Some(history), Some(habit)) => {
            match Registry::with_default(ProfilePaths::new(history, habit)) {
                Ok(registry) => registry,
                Err(err) => {
                    eprintln!("auritype-personalizationd: open default profile failed: {err}");
                    std::process::exit(1);
                }
            }
        }
        // 无默认 Profile：由连接 Hello 指定路径，服务同一 UID 的多组 Profile。
        (None, None) => Registry::new(),
        _ => usage("--history-dir and --habit-dir must be provided together"),
    };
    let server = match Server::bind_systemd_or_path(&socket, Arc::new(registry)) {
        Ok(server) => server,
        Err(err) => {
            eprintln!(
                "auritype-personalizationd: bind {} failed: {err}",
                socket.display()
            );
            std::process::exit(1);
        }
    };
    eprintln!(
        "auritype-personalizationd: serving uid={} socket={} owns_socket={}",
        auri_personalizationd::current_uid(),
        server.socket_path().display(),
        server.owns_socket()
    );

    install_stop_signals(server.shutdown_wakeup_fd());

    if let Err(err) = server.run() {
        eprintln!("auritype-personalizationd: server error: {err}");
        std::process::exit(1);
    }
}

fn default_socket() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(format!(
                "/tmp/auritype-{}",
                auri_personalizationd::current_uid()
            ))
        });
    runtime.join("auritype").join("personalization.sock")
}

fn usage(message: &str) -> ! {
    eprintln!("auritype-personalizationd: {message}");
    eprintln!(
        "usage: auritype-personalizationd --socket <path> [--history-dir <dir>] [--habit-dir <dir>]"
    );
    std::process::exit(2);
}
