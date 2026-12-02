//! `auri-cloud-proto` — wire protocol between the IME runtime and the cloud helper.
//!
//! Zero network, zero tokio, zero serde: frames are hand-encoded, big-endian,
//! length-prefixed. The transport is a synchronous poll-style trait so that the
//! runtime can drive it from its own loop. The only I/O here is the std-only,
//! Unix-gated [`uds::PathUdsTransport`] (local AF_UNIX; no network stack, no
//! tokio/TLS/HTTP); the cloud HTTPS client lives in the helper (`cloud-ai`).
//!
//! Frame layout (all integers big-endian):
//! `magic u32 | version u16 | kind u16 | payload_len u32 | payload[payload_len]`

pub mod buffer;
pub mod frame;
pub mod message;
pub mod transport;
#[cfg(unix)]
pub mod uds;

pub use buffer::{FrameAssembler, SecureBuffer, SHRINK_THRESHOLD};
pub use frame::{
    decode_frame, encode_frame, parse_header, Frame, FrameError, FrameHeader, FrameKind,
    HEADER_LEN, MAGIC, MAX_FRAME_BYTES, MIN_COMPATIBLE, PROTOCOL_VERSION,
};
pub use message::{
    Cancel, CancelSession, CloudCandidate, CloudHealthCode, Continuation, ErrorMsg, Health, Hello,
    HelloAck, Message, MessageError, Response, SentenceRecommend, Wire,
};
pub use transport::{CloudTransport, MemoryDuplex, TransportError};
#[cfg(unix)]
pub use uds::{default_socket_path, PathUdsTransport};
