//! Synchronous, poll-style transport abstraction + in-memory duplex for tests.

use crate::frame::{HEADER_LEN, MAX_FRAME_BYTES};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use zeroize::Zeroize;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    #[error("peer closed")]
    Closed,
    #[error("send queue full")]
    Full,
    #[error("frame of {len} bytes exceeds limit {max}")]
    FrameTooLarge { len: usize, max: usize },
    #[error("transport io: {0}")]
    Io(String),
}

/// Frame-granular, non-blocking transport. Each `send_frame` argument and each
/// `try_recv_frame` result is one complete encoded frame (header + payload).
pub trait CloudTransport {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), TransportError>;
    /// `Ok(None)` = nothing available now. `Err(Closed)` only after the peer is
    /// gone *and* its queued frames have been drained.
    fn try_recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError>;
}

const MAX_WIRE_FRAME: usize = HEADER_LEN + MAX_FRAME_BYTES;
const DEFAULT_QUEUE_CAP: usize = 64;

#[derive(Default)]
struct Queue {
    frames: VecDeque<Vec<u8>>,
    /// Sender side dropped.
    closed: bool,
}

impl Drop for Queue {
    fn drop(&mut self) {
        for f in self.frames.iter_mut() {
            f.zeroize();
        }
    }
}

/// One end of an in-memory duplex pair.
pub struct MemoryDuplex {
    tx: Arc<Mutex<Queue>>,
    rx: Arc<Mutex<Queue>>,
    cap: usize,
}

impl MemoryDuplex {
    pub fn pair() -> (Self, Self) {
        Self::pair_with_capacity(DEFAULT_QUEUE_CAP)
    }

    pub fn pair_with_capacity(cap: usize) -> (Self, Self) {
        let a2b = Arc::new(Mutex::new(Queue::default()));
        let b2a = Arc::new(Mutex::new(Queue::default()));
        (
            Self {
                tx: a2b.clone(),
                rx: b2a.clone(),
                cap,
            },
            Self {
                tx: b2a,
                rx: a2b,
                cap,
            },
        )
    }
}

fn lock(q: &Mutex<Queue>) -> std::sync::MutexGuard<'_, Queue> {
    q.lock().unwrap_or_else(|p| p.into_inner())
}

impl CloudTransport for MemoryDuplex {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        if frame.len() > MAX_WIRE_FRAME {
            return Err(TransportError::FrameTooLarge {
                len: frame.len(),
                max: MAX_WIRE_FRAME,
            });
        }
        // Peer gone? (we hold one Arc, peer holds the other)
        if Arc::strong_count(&self.tx) < 2 {
            return Err(TransportError::Closed);
        }
        let mut q = lock(&self.tx);
        if q.frames.len() >= self.cap {
            return Err(TransportError::Full);
        }
        q.frames.push_back(frame.to_vec());
        Ok(())
    }

    fn try_recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut q = lock(&self.rx);
        if let Some(f) = q.frames.pop_front() {
            return Ok(Some(f));
        }
        if q.closed || Arc::strong_count(&self.rx) < 2 {
            return Err(TransportError::Closed);
        }
        Ok(None)
    }
}

impl Drop for MemoryDuplex {
    fn drop(&mut self) {
        lock(&self.tx).closed = true;
    }
}
