//! Zeroizing byte buffer and a stream frame assembler built on it.

use crate::frame::{parse_header, Frame, FrameError, HEADER_LEN};
use zeroize::Zeroize;

/// Capacity above which a drained buffer is shrunk.
pub const SHRINK_THRESHOLD: usize = 16 * 1024;

/// Byte buffer that wipes its memory on drop, on `consume`, and when it shrinks.
#[derive(Default)]
pub struct SecureBuffer {
    data: Vec<u8>,
}

impl SecureBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.data.capacity()
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    /// Append bytes. Growth reallocation wipes the old allocation.
    pub fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.data.capacity() - self.data.len() < bytes.len() {
            let want = (self.data.len() + bytes.len()).max(self.data.capacity() * 2);
            let mut bigger = Vec::with_capacity(want);
            bigger.extend_from_slice(&self.data);
            self.data.zeroize();
            self.data = bigger;
        }
        self.data.extend_from_slice(bytes);
    }

    /// Drop the first `n` bytes (clamped), wiping them, then shrink if oversized.
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.data.len());
        let len = self.data.len();
        self.data.copy_within(n.., 0);
        self.data[len - n..].zeroize();
        self.data.truncate(len - n);
        self.maybe_shrink();
    }

    /// Wipe and empty; shrinks if above threshold.
    pub fn clear(&mut self) {
        self.data.zeroize(); // zeroes then truncates
        self.maybe_shrink();
    }

    fn maybe_shrink(&mut self) {
        if self.data.capacity() > SHRINK_THRESHOLD && self.data.len() <= SHRINK_THRESHOLD {
            let mut small = Vec::with_capacity(self.data.len().max(256));
            small.extend_from_slice(&self.data);
            self.data.zeroize(); // wipes whole old allocation
            self.data = small;
        }
    }
}

impl Drop for SecureBuffer {
    fn drop(&mut self) {
        self.data.zeroize();
    }
}

impl std::fmt::Debug for SecureBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureBuffer")
            .field("len", &self.data.len())
            .finish()
    }
}

/// Reassembles frames from an arbitrary byte stream. The header is validated as
/// soon as it is complete, so an oversize `payload_len` is rejected before the
/// payload is buffered or allocated.
#[derive(Debug, Default)]
pub struct FrameAssembler {
    buf: SecureBuffer,
}

impl FrameAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// `Ok(None)` = need more bytes. On `Err` the stream is desynchronised; the
    /// buffer is wiped and the caller should drop the connection.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        if self.buf.len() < HEADER_LEN {
            return Ok(None);
        }
        let h = match parse_header(self.buf.as_slice()) {
            Ok(h) => h,
            Err(e) => {
                self.buf.clear();
                return Err(e);
            }
        };
        let total = HEADER_LEN + h.payload_len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let payload = self.buf.as_slice()[HEADER_LEN..total].to_vec();
        self.buf.consume(total);
        Ok(Some(Frame {
            version: h.version,
            kind: h.kind,
            payload,
        }))
    }
}
