//! Binary frame header + encode/decode. Oversize is rejected before any allocation.

use thiserror::Error;

/// Maximum payload size (header excluded).
pub const MAX_FRAME_BYTES: usize = 65_536;
/// v2 (ADR-0019 Tab continuation + TOP-1 sentence): `SentenceRecommend` gained
/// `right_context`; `Continuation` was redefined (left/right/task_context/max_tokens).
/// The layouts are wire-incompatible with v1, so `MIN_COMPATIBLE` is raised too.
pub const PROTOCOL_VERSION: u16 = 2;
pub const MIN_COMPATIBLE: u16 = 2;
/// "AURC"
pub const MAGIC: u32 = 0x4155_5243;
/// magic(4) + version(2) + kind(2) + payload_len(4)
pub const HEADER_LEN: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum FrameKind {
    Hello = 1,
    HelloAck = 2,
    SentenceRecommend = 3,
    Continuation = 4,
    Cancel = 5,
    CancelSession = 6,
    Health = 7,
    Response = 8,
    Error = 9,
}

impl FrameKind {
    pub fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            1 => Self::Hello,
            2 => Self::HelloAck,
            3 => Self::SentenceRecommend,
            4 => Self::Continuation,
            5 => Self::Cancel,
            6 => Self::CancelSession,
            7 => Self::Health,
            8 => Self::Response,
            9 => Self::Error,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FrameError {
    #[error("frame truncated: need {need} bytes, have {have}")]
    Truncated { need: usize, have: usize },
    #[error("bad magic 0x{0:08x}")]
    BadMagic(u32),
    #[error("unsupported protocol version {0}")]
    UnsupportedVersion(u16),
    #[error("unknown frame kind {0}")]
    UnknownKind(u16),
    #[error("payload length {len} exceeds MAX_FRAME_BYTES ({max})")]
    Oversize { len: usize, max: usize },
    #[error("{0} trailing bytes after frame")]
    Trailing(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub version: u16,
    pub kind: FrameKind,
    pub payload_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub version: u16,
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

/// Parse and validate the first [`HEADER_LEN`] bytes. Never allocates.
pub fn parse_header(buf: &[u8]) -> Result<FrameHeader, FrameError> {
    if buf.len() < HEADER_LEN {
        return Err(FrameError::Truncated {
            need: HEADER_LEN,
            have: buf.len(),
        });
    }
    let magic = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if magic != MAGIC {
        return Err(FrameError::BadMagic(magic));
    }
    let version = u16::from_be_bytes([buf[4], buf[5]]);
    if !(MIN_COMPATIBLE..=PROTOCOL_VERSION).contains(&version) {
        return Err(FrameError::UnsupportedVersion(version));
    }
    let kind_raw = u16::from_be_bytes([buf[6], buf[7]]);
    let kind = FrameKind::from_u16(kind_raw).ok_or(FrameError::UnknownKind(kind_raw))?;
    let payload_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    if payload_len > MAX_FRAME_BYTES {
        return Err(FrameError::Oversize {
            len: payload_len,
            max: MAX_FRAME_BYTES,
        });
    }
    Ok(FrameHeader {
        version,
        kind,
        payload_len,
    })
}

/// Encode one frame (current [`PROTOCOL_VERSION`]).
pub fn encode_frame(kind: FrameKind, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FrameError::Oversize {
            len: payload.len(),
            max: MAX_FRAME_BYTES,
        });
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&MAGIC.to_be_bytes());
    out.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    out.extend_from_slice(&(kind as u16).to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decode exactly one complete frame; trailing bytes are an error.
pub fn decode_frame(buf: &[u8]) -> Result<Frame, FrameError> {
    let h = parse_header(buf)?;
    let total = HEADER_LEN + h.payload_len;
    if buf.len() < total {
        return Err(FrameError::Truncated {
            need: total,
            have: buf.len(),
        });
    }
    if buf.len() > total {
        return Err(FrameError::Trailing(buf.len() - total));
    }
    Ok(Frame {
        version: h.version,
        kind: h.kind,
        payload: buf[HEADER_LEN..total].to_vec(),
    })
}
