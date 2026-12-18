//! `PathUdsTransport` — std-only AF_UNIX client transport (Linux/Unix default).
//!
//! Local IPC only: `std::os::unix::net`, no tokio, no TLS, no HTTP stack. The path
//! knowledge (`$XDG_RUNTIME_DIR/auritype/cloud.sock`) deliberately lives here and
//! never in `kernel` (ADR-0019 §3.1). Android/iOS use a different [`CloudTransport`].
//!
//! Robustness (ADR-0019 §7): bounded write time (`WRITE_TIMEOUT`), frame header is
//! validated by [`FrameAssembler`] before payload buffering, EOF → `Closed`.

use crate::buffer::FrameAssembler;
use crate::frame::{encode_frame, HEADER_LEN, MAX_FRAME_BYTES};
use crate::transport::{CloudTransport, TransportError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

pub const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
/// `$XDG_RUNTIME_DIR`-relative socket path.
pub const DEFAULT_SOCKET_RELATIVE: &str = "auritype/cloud.sock";

const READ_CHUNK: usize = 4096;

/// `$XDG_RUNTIME_DIR/auritype/cloud.sock`; `None` when the runtime dir is unset
/// (treated as "helper absent" by the caller).
pub fn default_socket_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    if dir.is_empty() {
        return None;
    }
    Some(PathBuf::from(dir).join(DEFAULT_SOCKET_RELATIVE))
}

pub struct PathUdsTransport {
    stream: UnixStream,
    asm: FrameAssembler,
    /// Sticky EOF / desync: further calls return `Closed`.
    dead: bool,
}

impl PathUdsTransport {
    /// Connect to `path`. A missing socket / refused connection is an `Io` error the
    /// caller maps to `HelperMissing`. Local `connect(2)` does not block on a live
    /// listener beyond its accept backlog.
    pub fn connect(path: &Path) -> Result<Self, TransportError> {
        let stream = UnixStream::connect(path).map_err(|e| TransportError::Io(e.to_string()))?;
        Self::from_stream(stream)
    }

    /// Wrap an already-connected stream (tests / host-injected fd).
    pub fn from_stream(stream: UnixStream) -> Result<Self, TransportError> {
        stream
            .set_nonblocking(true)
            .map_err(|e| TransportError::Io(e.to_string()))?;
        Ok(Self {
            stream,
            asm: FrameAssembler::new(),
            dead: false,
        })
    }
}

impl CloudTransport for PathUdsTransport {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        if self.dead {
            return Err(TransportError::Closed);
        }
        if frame.len() > HEADER_LEN + MAX_FRAME_BYTES {
            return Err(TransportError::FrameTooLarge {
                len: frame.len(),
                max: HEADER_LEN + MAX_FRAME_BYTES,
            });
        }
        let deadline = Instant::now() + WRITE_TIMEOUT;
        let mut off = 0;
        while off < frame.len() {
            match self.stream.write(&frame[off..]) {
                Ok(0) => {
                    self.dead = true;
                    return Err(TransportError::Closed);
                }
                Ok(n) => off += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        // A half-written frame desynchronises the stream.
                        self.dead = off > 0;
                        return Err(if off > 0 {
                            TransportError::Closed
                        } else {
                            TransportError::Full
                        });
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => {
                    self.dead = true;
                    return Err(match e.kind() {
                        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset => {
                            TransportError::Closed
                        }
                        _ => TransportError::Io(e.to_string()),
                    });
                }
            }
        }
        Ok(())
    }

    fn try_recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        // Complete frames already buffered are returned before touching the socket.
        loop {
            match self.asm.next_frame() {
                Ok(Some(mut f)) => {
                    let out = encode_frame(f.kind, &f.payload)
                        .map_err(|e| TransportError::Io(e.to_string()))?;
                    f.payload.zeroize();
                    return Ok(Some(out));
                }
                Ok(None) => {}
                Err(e) => {
                    self.dead = true;
                    return Err(TransportError::Io(e.to_string()));
                }
            }
            if self.dead {
                return Err(TransportError::Closed);
            }
            let mut chunk = [0u8; READ_CHUNK];
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    self.dead = true;
                    return Err(TransportError::Closed);
                }
                Ok(n) => {
                    self.asm.feed(&chunk[..n]);
                    chunk[..n].zeroize();
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => {
                    self.dead = true;
                    return Err(match e.kind() {
                        ErrorKind::ConnectionReset => TransportError::Closed,
                        _ => TransportError::Io(e.to_string()),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{FrameKind, MAGIC, PROTOCOL_VERSION};
    use crate::message::{Cancel, Wire};
    use auri_protocol::SessionId;

    fn pair() -> (PathUdsTransport, PathUdsTransport) {
        let (a, b) = UnixStream::pair().unwrap();
        (
            PathUdsTransport::from_stream(a).unwrap(),
            PathUdsTransport::from_stream(b).unwrap(),
        )
    }

    fn recv_blocking(t: &mut PathUdsTransport) -> Result<Vec<u8>, TransportError> {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(f) = t.try_recv_frame()? {
                return Ok(f);
            }
            assert!(Instant::now() < end, "timeout");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn roundtrip_over_socketpair() {
        let (mut a, mut b) = pair();
        let frame = Cancel {
            session: SessionId(7),
            request_id: 9,
        }
        .encode()
        .unwrap();
        a.send_frame(&frame).unwrap();
        assert_eq!(recv_blocking(&mut b).unwrap(), frame);
        assert_eq!(b.try_recv_frame().unwrap(), None);
    }

    #[test]
    fn byte_fragmented_frame_is_reassembled() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let mut b_t = {
            let _ = &mut b;
            PathUdsTransport::from_stream(b).unwrap()
        };
        let frame = Cancel {
            session: SessionId(1),
            request_id: 2,
        }
        .encode()
        .unwrap();
        let mut a = a;
        for byte in &frame {
            a.write_all(&[*byte]).unwrap();
            // Partial prefixes never yield a frame.
            if b_t.asm.buffered() + 1 < frame.len() {
                let _ = b_t.try_recv_frame().unwrap();
            }
        }
        assert_eq!(recv_blocking(&mut b_t).unwrap(), frame);
    }

    #[test]
    fn oversize_header_is_rejected_before_payload() {
        let (mut a, mut b_raw) = UnixStream::pair().unwrap();
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&MAGIC.to_be_bytes());
        hdr.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        hdr.extend_from_slice(&(FrameKind::Response as u16).to_be_bytes());
        hdr.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes());
        a.write_all(&hdr).unwrap();
        let _ = &mut b_raw;
        let mut b = PathUdsTransport::from_stream(b_raw).unwrap();
        let err = {
            let end = Instant::now() + Duration::from_secs(2);
            loop {
                match b.try_recv_frame() {
                    Err(e) => break e,
                    Ok(_) => {
                        assert!(Instant::now() < end);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        };
        assert!(matches!(err, TransportError::Io(_)));
        assert_eq!(b.try_recv_frame(), Err(TransportError::Closed));
    }

    #[test]
    fn peer_close_reports_closed_after_drain() {
        let (mut a, mut b) = pair();
        let frame = Cancel {
            session: SessionId(1),
            request_id: 1,
        }
        .encode()
        .unwrap();
        a.send_frame(&frame).unwrap();
        drop(a);
        assert_eq!(recv_blocking(&mut b).unwrap(), frame);
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            match b.try_recv_frame() {
                Err(TransportError::Closed) => break,
                other => {
                    assert!(Instant::now() < end, "{other:?}");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    #[test]
    fn connect_to_missing_path_is_io_error() {
        let p = std::env::temp_dir().join("auri-no-such-cloud.sock");
        assert!(matches!(
            PathUdsTransport::connect(&p),
            Err(TransportError::Io(_))
        ));
    }
}
