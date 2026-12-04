//! Port of `node:src/rtmp/sink.ts`.
//!
//! Ownership differences to the TypeScript interfaces: the sink and the control are shared (`Rc`) and their methods take
//! `&self`, because a sink may call `SinkControl::fail` from inside `on_video` and the connection then calls
//! `MediaSink::close` while `on_video` is still running (as in Node, where both are plain re-entrant calls). A thrown
//! error becomes a returned [`SinkError`].

use std::fmt;
use std::rc::Rc;

use bytes::Bytes;

use super::errors::ProtocolError;
use crate::transcode::types::IngestTranscode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    Unpublished,
    Disconnected,
    Timeout,
    Rejected,
    ProtocolError,
    Terminated,
    MaxDuration,
    Shutdown,
    LimitExceeded,
}

impl CloseReason {
    /// The string of the Node code (`close` log field `reason`, event field).
    pub fn as_str(self) -> &'static str {
        match self {
            CloseReason::Unpublished => "unpublished",
            CloseReason::Disconnected => "disconnected",
            CloseReason::Timeout => "timeout",
            CloseReason::Rejected => "rejected",
            CloseReason::ProtocolError => "protocol_error",
            CloseReason::Terminated => "terminated",
            CloseReason::MaxDuration => "max_duration",
            CloseReason::Shutdown => "shutdown",
            CloseReason::LimitExceeded => "limit_exceeded",
        }
    }
}

impl fmt::Display for CloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub struct IngestInfo {
    pub connection_id: String,
    pub stream_id: String,
    pub app: String,
    /// P9: the hook ladder and the capacity lease (T1). `None` when the node wires no transcoding capacity (the ladder was
    /// empty then).
    pub transcode: Option<IngestTranscode>,
    /// P10: the hook asked for recording (R4.9); `true` only then. The sink factory then calls `recorder.track`.
    pub record: bool,
}

/// What a thrown error is in Node: `Protocol` closes with `protocol_error` and the message as detail; `Internal` closes with
/// `protocol_error` / `internal_error` and logs the message at error level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkError {
    Protocol(ProtocolError),
    Internal(String),
}

impl From<ProtocolError> for SinkError {
    fn from(e: ProtocolError) -> SinkError {
        SinkError::Protocol(e)
    }
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SinkError::Protocol(e) => e.fmt(f),
            SinkError::Internal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for SinkError {}

/// The three functions of `SinkControl`; cloneable, safe to call after the connection is gone (then they do nothing).
#[derive(Clone)]
pub struct SinkControl {
    ready: Rc<dyn Fn()>,
    fail: Rc<dyn Fn(&str)>,
    limit_exceeded: Rc<dyn Fn(&str)>,
}

impl SinkControl {
    pub fn new(
        ready: impl Fn() + 'static,
        fail: impl Fn(&str) + 'static,
        limit_exceeded: impl Fn(&str) + 'static,
    ) -> SinkControl {
        SinkControl {
            ready: Rc::new(ready),
            fail: Rc::new(fail),
            limit_exceeded: Rc::new(limit_exceeded),
        }
    }

    /// The stream is ready: stops the startup timeout.
    pub fn ready(&self) {
        (self.ready)();
    }

    /// Closes the connection with reason `protocol_error`.
    pub fn fail(&self, detail: &str) {
        (self.fail)(detail);
    }

    /// Closes the connection with reason `limit_exceeded` and `detail` (P9 D20: `transcode_capacity` at T2).
    pub fn limit_exceeded(&self, detail: &str) {
        (self.limit_exceeded)(detail);
    }
}

pub trait MediaSink {
    fn on_audio(&self, ts: u32, payload: Bytes) -> Result<(), SinkError>;
    fn on_video(&self, ts: u32, payload: Bytes) -> Result<(), SinkError>;
    /// Called exactly once when the connection closes (after admission).
    fn close(&self, reason: CloseReason);
}

/// An `Err` is a throw of the factory: the connection closes with `protocol_error`.
pub type SinkFactory = Rc<dyn Fn(IngestInfo, SinkControl) -> Result<Rc<dyn MediaSink>, SinkError>>;
