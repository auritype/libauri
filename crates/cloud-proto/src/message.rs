//! Typed messages with manual big-endian encode/decode.
//!
//! Strings: `u32 BE len | utf8`. Decoding is bounded by the remaining payload, so
//! a lying length prefix can never trigger a large allocation. Trailing bytes are
//! rejected. Messages that carry user text zeroize it on drop.

use crate::frame::{decode_frame, encode_frame, Frame, FrameError, FrameKind, MAX_FRAME_BYTES};
use auri_protocol::SessionId;
use thiserror::Error;
use zeroize::Zeroize;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MessageError {
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("payload truncated")]
    Truncated,
    #[error("{0} trailing payload bytes")]
    Trailing(usize),
    #[error("invalid utf-8 in string field")]
    BadUtf8,
    #[error("unknown health code {0}")]
    BadHealthCode(u8),
    #[error("invalid boolean byte {0}")]
    BadBool(u8),
    #[error("too many items: {0}")]
    TooMany(usize),
    #[error("frame kind {got:?} does not match expected {want:?}")]
    KindMismatch { want: FrameKind, got: FrameKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CloudHealthCode {
    Ok = 0,
    HelperMissing = 1,
    AuthError = 2,
    RateLimited = 3,
    NetworkError = 4,
    CircuitOpen = 5,
    VersionMismatch = 6,
    Timeout = 7,
}

impl CloudHealthCode {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Ok,
            1 => Self::HelperMissing,
            2 => Self::AuthError,
            3 => Self::RateLimited,
            4 => Self::NetworkError,
            5 => Self::CircuitOpen,
            6 => Self::VersionMismatch,
            7 => Self::Timeout,
            _ => return None,
        })
    }
}

// ---------- low-level codec ----------

/// Encoder cursor (implementation detail of [`Wire`]).
#[doc(hidden)]
pub struct W(Vec<u8>);
impl W {
    fn new() -> Self {
        W(Vec::with_capacity(64))
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }
    fn session(&mut self, s: SessionId) {
        self.u64(s.0);
    }
}

/// Decoder cursor (implementation detail of [`Wire`]).
#[doc(hidden)]
pub struct R<'a>(&'a [u8]);
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], MessageError> {
        if self.0.len() < n {
            return Err(MessageError::Truncated);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, MessageError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, MessageError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, MessageError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i32(&mut self) -> Result<i32, MessageError> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> Result<u64, MessageError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }
    fn bool(&mut self) -> Result<bool, MessageError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(MessageError::BadBool(v)),
        }
    }
    fn str(&mut self) -> Result<String, MessageError> {
        let n = self.u32()? as usize;
        let b = self.take(n)?; // bounded by remaining payload before allocating
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_| MessageError::BadUtf8)
    }
    fn session(&mut self) -> Result<SessionId, MessageError> {
        Ok(SessionId(self.u64()?))
    }
    fn health(&mut self) -> Result<CloudHealthCode, MessageError> {
        let v = self.u8()?;
        CloudHealthCode::from_u8(v).ok_or(MessageError::BadHealthCode(v))
    }
    fn finish(self) -> Result<(), MessageError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(MessageError::Trailing(self.0.len()))
        }
    }
}

fn into_frame(kind: FrameKind, mut w: W) -> Result<Vec<u8>, MessageError> {
    let r = encode_frame(kind, &w.0).map_err(MessageError::from);
    w.0.zeroize();
    r
}

fn payload_of(buf: &[u8], want: FrameKind) -> Result<Frame, MessageError> {
    let f = decode_frame(buf)?;
    if f.kind != want {
        return Err(MessageError::KindMismatch { want, got: f.kind });
    }
    Ok(f)
}

// ---------- messages ----------

/// Helper-side and runtime-side message: implemented by every struct below.
pub trait Wire: Sized {
    const KIND: FrameKind;
    fn write(&self, w: &mut W);
    fn read(r: &mut R<'_>) -> Result<Self, MessageError>;

    /// Encode as a complete frame.
    fn encode(&self) -> Result<Vec<u8>, MessageError> {
        let mut w = W::new();
        self.write(&mut w);
        into_frame(Self::KIND, w)
    }
    /// Decode from a complete frame.
    fn decode(frame: &[u8]) -> Result<Self, MessageError> {
        let mut f = payload_of(frame, Self::KIND)?;
        let r = Self::decode_payload(&f.payload);
        f.payload.zeroize();
        r
    }
    /// Decode from a bare payload (kind already established).
    fn decode_payload(payload: &[u8]) -> Result<Self, MessageError> {
        let mut r = R(payload);
        let v = Self::read(&mut r)?;
        r.finish()?;
        Ok(v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub version: u16,
    pub min_compatible: u16,
    pub session: SessionId,
    pub capabilities: u32,
}
impl Wire for Hello {
    const KIND: FrameKind = FrameKind::Hello;
    fn write(&self, w: &mut W) {
        w.u16(self.version);
        w.u16(self.min_compatible);
        w.session(self.session);
        w.u32(self.capabilities);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            version: r.u16()?,
            min_compatible: r.u16()?,
            session: r.session()?,
            capabilities: r.u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAck {
    pub version: u16,
    pub min_compatible: u16,
    pub accepted: bool,
    pub health: CloudHealthCode,
}
impl Wire for HelloAck {
    const KIND: FrameKind = FrameKind::HelloAck;
    fn write(&self, w: &mut W) {
        w.u16(self.version);
        w.u16(self.min_compatible);
        w.u8(self.accepted as u8);
        w.u8(self.health as u8);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            version: r.u16()?,
            min_compatible: r.u16()?,
            accepted: r.bool()?,
            health: r.health()?,
        })
    }
}

/// Request a TOP-1 whole-sentence recommendation (ADR-0019 §1). Text fields are
/// zeroized on drop.
///
/// `left_context` / `right_context` are already windowed and anonymized by the
/// runtime before they reach the wire (ADR-0019 §4).
#[derive(Clone, PartialEq, Eq)]
pub struct SentenceRecommend {
    pub session: SessionId,
    pub request_id: u64,
    pub pinyin: String,
    pub left_context: String,
    pub right_context: String,
    pub max_candidates: u16,
}
impl Wire for SentenceRecommend {
    const KIND: FrameKind = FrameKind::SentenceRecommend;
    fn write(&self, w: &mut W) {
        w.session(self.session);
        w.u64(self.request_id);
        w.u16(self.max_candidates);
        w.str(&self.pinyin);
        w.str(&self.left_context);
        w.str(&self.right_context);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            session: r.session()?,
            request_id: r.u64()?,
            max_candidates: r.u16()?,
            pinyin: r.str()?,
            left_context: r.str()?,
            right_context: r.str()?,
        })
    }
}
impl Drop for SentenceRecommend {
    fn drop(&mut self) {
        self.pinyin.zeroize();
        self.left_context.zeroize();
        self.right_context.zeroize();
    }
}
impl std::fmt::Debug for SentenceRecommend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print user text.
        f.debug_struct("SentenceRecommend")
            .field("session", &self.session)
            .field("request_id", &self.request_id)
            .field("max_candidates", &self.max_candidates)
            .finish_non_exhaustive()
    }
}

/// Tab ghost / free-text continuation (ADR-0019 §1 `CloudContinuation*`).
///
/// This is **not** a candidate continuation: it carries the text on both sides of
/// the caret plus an optional `task_context` (host `field_purpose`, may be empty).
/// The reply is a [`Response`] whose first candidate holds the raw delta text
/// (empty `candidates` = no continuation). Text fields are zeroized on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct Continuation {
    pub session: SessionId,
    pub request_id: u64,
    pub left_context: String,
    pub right_context: String,
    /// Host-supplied field purpose / task hint; empty when unknown.
    pub task_context: String,
    pub max_tokens: u16,
}
impl Wire for Continuation {
    const KIND: FrameKind = FrameKind::Continuation;
    fn write(&self, w: &mut W) {
        w.session(self.session);
        w.u64(self.request_id);
        w.u16(self.max_tokens);
        w.str(&self.left_context);
        w.str(&self.right_context);
        w.str(&self.task_context);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            session: r.session()?,
            request_id: r.u64()?,
            max_tokens: r.u16()?,
            left_context: r.str()?,
            right_context: r.str()?,
            task_context: r.str()?,
        })
    }
}
impl Drop for Continuation {
    fn drop(&mut self) {
        self.left_context.zeroize();
        self.right_context.zeroize();
        self.task_context.zeroize();
    }
}
impl std::fmt::Debug for Continuation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print user text.
        f.debug_struct("Continuation")
            .field("session", &self.session)
            .field("request_id", &self.request_id)
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancel {
    pub session: SessionId,
    pub request_id: u64,
}
impl Wire for Cancel {
    const KIND: FrameKind = FrameKind::Cancel;
    fn write(&self, w: &mut W) {
        w.session(self.session);
        w.u64(self.request_id);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            session: r.session()?,
            request_id: r.u64()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelSession {
    pub session: SessionId,
}
impl Wire for CancelSession {
    const KIND: FrameKind = FrameKind::CancelSession;
    fn write(&self, w: &mut W) {
        w.session(self.session);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            session: r.session()?,
        })
    }
}

/// Health report / probe answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Health {
    pub code: CloudHealthCode,
    pub retry_after_ms: u32,
}
impl Wire for Health {
    const KIND: FrameKind = FrameKind::Health;
    fn write(&self, w: &mut W) {
        w.u8(self.code as u8);
        w.u32(self.retry_after_ms);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            code: r.health()?,
            retry_after_ms: r.u32()?,
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CloudCandidate {
    pub text: String,
    /// Score in thousandths; higher is better.
    pub score_milli: i32,
}
impl Drop for CloudCandidate {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}
impl std::fmt::Debug for CloudCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudCandidate")
            .field("score_milli", &self.score_milli)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    pub session: SessionId,
    pub request_id: u64,
    pub candidates: Vec<CloudCandidate>,
}
impl Wire for Response {
    const KIND: FrameKind = FrameKind::Response;
    fn write(&self, w: &mut W) {
        w.session(self.session);
        w.u64(self.request_id);
        w.u16(self.candidates.len().min(u16::MAX as usize) as u16);
        for c in self.candidates.iter().take(u16::MAX as usize) {
            w.i32(c.score_milli);
            w.str(&c.text);
        }
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        let session = r.session()?;
        let request_id = r.u64()?;
        let n = r.u16()? as usize;
        // Each candidate needs >= 8 bytes; reject counts the payload cannot hold
        // before reserving.
        if n > MAX_FRAME_BYTES / 8 || n * 8 > r.0.len() {
            return Err(MessageError::TooMany(n));
        }
        let mut candidates = Vec::with_capacity(n);
        for _ in 0..n {
            let score_milli = r.i32()?;
            let text = r.str()?;
            candidates.push(CloudCandidate { text, score_milli });
        }
        Ok(Self {
            session,
            request_id,
            candidates,
        })
    }
}
impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("session", &self.session)
            .field("request_id", &self.request_id)
            .field("candidates", &self.candidates.len())
            .finish()
    }
}

/// Request-scoped failure. `request_id == 0` means session/global.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ErrorMsg {
    pub session: SessionId,
    pub request_id: u64,
    pub code: CloudHealthCode,
    pub detail: String,
}
impl Wire for ErrorMsg {
    const KIND: FrameKind = FrameKind::Error;
    fn write(&self, w: &mut W) {
        w.session(self.session);
        w.u64(self.request_id);
        w.u8(self.code as u8);
        w.str(&self.detail);
    }
    fn read(r: &mut R<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            session: r.session()?,
            request_id: r.u64()?,
            code: r.health()?,
            detail: r.str()?,
        })
    }
}

/// Any decoded message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Hello(Hello),
    HelloAck(HelloAck),
    SentenceRecommend(SentenceRecommend),
    Continuation(Continuation),
    Cancel(Cancel),
    CancelSession(CancelSession),
    Health(Health),
    Response(Response),
    Error(ErrorMsg),
}

impl Message {
    pub fn kind(&self) -> FrameKind {
        match self {
            Message::Hello(_) => FrameKind::Hello,
            Message::HelloAck(_) => FrameKind::HelloAck,
            Message::SentenceRecommend(_) => FrameKind::SentenceRecommend,
            Message::Continuation(_) => FrameKind::Continuation,
            Message::Cancel(_) => FrameKind::Cancel,
            Message::CancelSession(_) => FrameKind::CancelSession,
            Message::Health(_) => FrameKind::Health,
            Message::Response(_) => FrameKind::Response,
            Message::Error(_) => FrameKind::Error,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        match self {
            Message::Hello(m) => m.encode(),
            Message::HelloAck(m) => m.encode(),
            Message::SentenceRecommend(m) => m.encode(),
            Message::Continuation(m) => m.encode(),
            Message::Cancel(m) => m.encode(),
            Message::CancelSession(m) => m.encode(),
            Message::Health(m) => m.encode(),
            Message::Response(m) => m.encode(),
            Message::Error(m) => m.encode(),
        }
    }

    /// Decode a complete frame of any kind.
    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        let mut f = decode_frame(buf)?;
        let p = f.payload.as_slice();
        let r = match f.kind {
            FrameKind::Hello => Hello::decode_payload(p).map(Message::Hello),
            FrameKind::HelloAck => HelloAck::decode_payload(p).map(Message::HelloAck),
            FrameKind::SentenceRecommend => {
                SentenceRecommend::decode_payload(p).map(Message::SentenceRecommend)
            }
            FrameKind::Continuation => Continuation::decode_payload(p).map(Message::Continuation),
            FrameKind::Cancel => Cancel::decode_payload(p).map(Message::Cancel),
            FrameKind::CancelSession => {
                CancelSession::decode_payload(p).map(Message::CancelSession)
            }
            FrameKind::Health => Health::decode_payload(p).map(Message::Health),
            FrameKind::Response => Response::decode_payload(p).map(Message::Response),
            FrameKind::Error => ErrorMsg::decode_payload(p).map(Message::Error),
        };
        f.payload.zeroize();
        r
    }
}
