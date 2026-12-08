//! Port of `node:src/rtmp/connection.ts`: one RTMP ingest connection (handshake, chunk stream, commands, admission,
//! timers, close).
//!
//! The connection runs on the engine thread. State sits in `Cell`/`RefCell` fields, none is borrowed while external code
//! (sink, observer, callbacks, socket) runs, because those calls are re-entrant in Node too (a sink may fail the connection
//! from inside `on_video`). A JS `throw` is a returned [`SinkError`]; a panic of the sink, the observer or a callback is
//! caught where Node has a `try`/`catch` (`catch_unwind`) and handled the same way.
//!
//! Socket events (`data`, `end`, `close`, `error`) come from [`crate::netsock::Socket`] as top-level callbacks;
//! timers and the hook completion go through [`crate::evloop`].

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::{Rc, Weak};

use bytes::Bytes;
use serde_json::{Value, json};

use super::amf0::{Amf0Object, Amf0Value, decode_all, encode};
use super::chunk::{
    ChunkParser, ChunkParserOptions, ChunkWriter, MSG_ACK, MSG_AGGREGATE, MSG_AUDIO,
    MSG_COMMAND_AMF0, MSG_COMMAND_AMF3, MSG_DATA_AMF0, MSG_DATA_AMF3, MSG_SET_CHUNK_SIZE,
    MSG_SET_PEER_BANDWIDTH, MSG_USER_CONTROL, MSG_VIDEO, MSG_WINDOW_ACK_SIZE, RtmpMessage,
};
use super::errors::ProtocolError;
use super::handshake::ServerHandshake;
use super::lifecycle::{LifecycleObserver, Snapshot, SnapshotState};
use super::sink::{CloseReason, IngestInfo, MediaSink, SinkControl, SinkError, SinkFactory};
use crate::admission::hook::{HookDenyDetail, HookRequest, HookResult, call_hook};
use crate::config::{Config, HookConfig, TranscodeEncoder};
use crate::evloop::{self, AbortSignal, TimerId};
use crate::identity::new_connection_id;
use crate::log::{Clock, LogLevel, Logger, MonoClock};
use crate::netsock::{Socket, SocketListener};
use crate::transcode::capacity::{TranscodeCapacity, TranscodeLease};
use crate::transcode::types::IngestTranscode;

/// Bytes of incomplete RTMP messages a connection may hold, and the longest message it accepts, until a publish is
/// admitted: `min(PRE_ADMISSION_LIMIT, rtmp.maxMessageBytes)`. The admitted path lifts it to the configured
/// limits (`maxMessageBytes` per message, 2 × `maxMessageBytes` incomplete). Review-closeout R3.1: a deviation from
/// Node `v0.1.0` (which allows `maxMessageBytes` before the hook), approved by the user.
pub const PRE_ADMISSION_LIMIT: usize = 65536;

const OWN_WINDOW_ACK_SIZE: u32 = 5_000_000;
const OWN_PEER_BANDWIDTH: u32 = 5_000_000;
const OWN_CHUNK_SIZE: usize = 4096;
const FLUSH_GRACE_MS: f64 = 2000.0;
const MESSAGE_STREAM_ID: u32 = 1;
/// Max bytes queued in the socket's write buffer before the peer is considered too slow.
const MAX_WRITE_BACKLOG: usize = 256 * 1024;

const CSID_CONTROL: u32 = 2;
const CSID_COMMAND: u32 = 3;
const CSID_STREAM: u32 = 5;

const UC_STREAM_BEGIN: u16 = 0;
const UC_PING_REQUEST: u16 = 6;
const UC_PING_RESPONSE: u16 = 7;

/// Outcome of an admission as applied (P5 design §6, first row).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionResult {
    Allowed,
    Denied,
    HookError,
    HookTimeout,
    Capacity,
    Draining,
    TranscodeCapacity,
}

impl AdmissionResult {
    /// The string of the Node code (the `result` label of the admission metric).
    pub fn as_str(self) -> &'static str {
        match self {
            AdmissionResult::Allowed => "allowed",
            AdmissionResult::Denied => "denied",
            AdmissionResult::HookError => "hook_error",
            AdmissionResult::HookTimeout => "hook_timeout",
            AdmissionResult::Capacity => "capacity",
            AdmissionResult::Draining => "draining",
            AdmissionResult::TranscodeCapacity => "transcode_capacity",
        }
    }
}

/// `ADMISSION_RESULT[detail] ?? "hook_error"` for a denied hook answer.
fn admission_result_of(detail: HookDenyDetail) -> AdmissionResult {
    match detail {
        HookDenyDetail::HookDenied => AdmissionResult::Denied,
        HookDenyDetail::HookTimeout => AdmissionResult::HookTimeout,
        HookDenyDetail::HookUnreachable
        | HookDenyDetail::HookStatus
        | HookDenyDetail::HookInvalid => AdmissionResult::HookError,
    }
}

/// `onAdmission(result, seconds?)`.
pub type AdmissionCallback = Rc<dyn Fn(AdmissionResult, Option<f64>)>;
/// `onClosed(conn)`.
pub type ClosedCallback = Rc<dyn Fn(&Rc<RtmpConnection>)>;
/// `register(conn, connectionId)`.
pub type RegisterCallback = Rc<dyn Fn(&Rc<RtmpConnection>, &str)>;

pub struct ConnectionDeps {
    pub config: Rc<Config>,
    pub node_id: String,
    pub boot_id: String,
    pub logger: Logger,
    pub sink_factory: SinkFactory,
    /// Called once the underlying socket has actually closed.
    pub on_closed: ClosedCallback,
    pub observer: Rc<dyn LifecycleObserver>,
    /// Source address: the PROXY header address or the TCP peer address.
    pub remote_address: String,
    /// True while new publishes must be rejected before any hook call.
    pub is_draining: Rc<dyn Fn() -> bool>,
    /// True when the stream count is at the maximum (a publish must be rejected before the hook).
    pub is_full: Rc<dyn Fn() -> bool>,
    /// Current `hook.secret`, read for every hook call.
    pub hook_secret: Rc<dyn Fn() -> String>,
    /// Takes one admission hook slot; false when `hook.maxConcurrent` calls are in flight.
    pub try_acquire_hook: Rc<dyn Fn() -> bool>,
    /// Gives the slot back; the connection calls it exactly once per successful acquire.
    pub release_hook: Rc<dyn Fn()>,
    /// Called when an admission outcome is applied; the seconds are the hook call duration (`None` for pre-hook rejections).
    pub on_admission: Option<AdmissionCallback>,
    /// P9 D20 T1: the node's transcoding capacity. `None`: nothing can be reserved, so a hook ladder with entries is
    /// rejected (`transcode_capacity`) and an empty one passes without a lease.
    pub transcode_capacity: Option<Rc<TranscodeCapacity>>,
    /// Adds the connection to the registry (it has a connectionId and is not closed).
    pub register: RegisterCallback,
    /// Called with the length of every socket `data` event.
    pub on_ingest_bytes: Option<Rc<dyn Fn(usize)>>,
    /// Removes it again; called synchronously inside the logical close, before the observer's `closed`.
    pub unregister: Rc<dyn Fn(&str)>,
    /// Wall clock for the snapshot timestamps `startedAt` / `lastMediaAt` (`Date.now()`).
    pub now: Clock,
    /// Monotonic clock for durations (`durationMs`, R1.7); never compared with `now`.
    pub mono: MonoClock,
}

/// `errMessage(e)` of a caught panic payload.
fn panic_message(p: &(dyn Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

/// `performance.now()` in ms (monotonic, from the first use on the engine thread).
fn performance_now() -> f64 {
    thread_local! {
        static ORIGIN: tokio::time::Instant = tokio::time::Instant::now();
    }
    ORIGIN.with(|o| o.elapsed().as_secs_f64() * 1000.0)
}

fn amf_str(s: &str) -> Amf0Value {
    Amf0Value::String(s.to_string())
}

fn status_info(level: &str, code: &str, description: &str) -> Amf0Value {
    Amf0Value::Object(Amf0Object::from([
        ("level", amf_str(level)),
        ("code", amf_str(code)),
        ("description", amf_str(description)),
    ]))
}

pub struct RtmpConnection {
    weak: Weak<RtmpConnection>,
    socket: Rc<Socket>,
    deps: ConnectionDeps,
    cfg: Rc<Config>,
    log: Logger,
    remote_address: String,
    /// Bitrate cap state (design §3.4): one counter per second of the window, `bucket_sec` = second of the last write.
    buckets: RefCell<Option<Vec<u64>>>,
    bucket_sec: Cell<u64>,
    window_bytes: Cell<u64>,
    hook_held: Cell<bool>,
    log_extra: RefCell<Vec<(&'static str, Value)>>,
    handshake: RefCell<ServerHandshake>,
    parser: Rc<ChunkParser>,
    writer: RefCell<ChunkWriter>,
    hook_abort: AbortSignal,

    handshaken: Cell<bool>,
    closed: Cell<bool>,
    close_reason: Cell<Option<CloseReason>>,

    connection_id: RefCell<Option<String>>,
    stream_id: RefCell<Option<String>>,
    app: RefCell<Option<String>>,
    connected: Cell<bool>,
    stream_created: Cell<bool>,
    publish_received: Cell<bool>,
    admitted: Cell<bool>,
    is_ready: Cell<bool>,
    stalled: Cell<bool>,
    /// Wall-clock timestamp (snapshot `startedAt`); never used for a duration.
    started_at: Cell<i64>,
    /// `mono` at `started_at` (R1.7): the connection's `durationMs` is `mono() - started_mono`.
    started_mono: Cell<i64>,
    last_media_at: Cell<Option<i64>>,
    registered: Cell<bool>,

    sink: RefCell<Option<Rc<dyn MediaSink>>>,
    /// T1 reservation; released when the connection closes.
    lease: RefCell<Option<Rc<TranscodeLease>>>,
    idle_timer: Cell<Option<TimerId>>,
    startup_timer: Cell<Option<TimerId>>,
    no_media_timer: Cell<Option<TimerId>>,
    stall_timer: Cell<Option<TimerId>>,
    max_duration_timer: Cell<Option<TimerId>>,
    flush_timer: Cell<Option<TimerId>>,

    received_bytes: Cell<u64>,
    peer_window: Cell<u32>,
    last_ack_at: Cell<u64>,
}

/// Forwards the socket events to the connection.
struct ConnListener {
    conn: Weak<RtmpConnection>,
}

impl SocketListener for ConnListener {
    fn data(&self, chunk: Bytes) {
        if let Some(c) = self.conn.upgrade() {
            c.ingest(chunk);
        }
    }

    fn end(&self) {
        if let Some(c) = self.conn.upgrade() {
            c.close(CloseReason::Disconnected, Some("peer_closed"), false);
        }
    }

    fn error(&self, code: Option<String>) {
        if let Some(c) = self.conn.upgrade() {
            let code = code.unwrap_or_else(|| "socket_error".to_string());
            c.close(CloseReason::Disconnected, Some(&code), false);
        }
    }

    fn close(&self) {
        if let Some(c) = self.conn.upgrade() {
            c.close(CloseReason::Disconnected, Some("socket_closed"), false);
            clear_timer(&c.flush_timer);
            (c.deps.on_closed)(&c);
        }
    }
}

fn clear_timer(cell: &Cell<Option<TimerId>>) {
    if let Some(t) = cell.take() {
        evloop::clear_timeout(t);
    }
}

impl RtmpConnection {
    pub fn new(socket: Rc<Socket>, deps: ConnectionDeps) -> Rc<RtmpConnection> {
        let cfg = Rc::clone(&deps.config);
        let log = deps.logger.clone();
        let remote_address = deps.remote_address.clone();
        let conn = Rc::new_cyclic(|weak: &Weak<RtmpConnection>| {
            let w = weak.clone();
            let parser = ChunkParser::new(ChunkParserOptions {
                max_message_bytes: cfg.rtmp.max_message_bytes as usize,
                initial_limit: Some(PRE_ADMISSION_LIMIT),
                on_message: Box::new(move |m| {
                    if let Some(c) = w.upgrade() {
                        c.on_message(m);
                    }
                }),
            });
            RtmpConnection {
                weak: weak.clone(),
                socket: Rc::clone(&socket),
                deps,
                cfg: Rc::clone(&cfg),
                log,
                remote_address,
                buckets: RefCell::new(None),
                bucket_sec: Cell::new(0),
                window_bytes: Cell::new(0),
                hook_held: Cell::new(false),
                log_extra: RefCell::new(Vec::new()),
                handshake: RefCell::new(ServerHandshake::new()),
                parser: Rc::new(parser),
                writer: RefCell::new(ChunkWriter::new()),
                hook_abort: AbortSignal::new(),
                handshaken: Cell::new(false),
                closed: Cell::new(false),
                close_reason: Cell::new(None),
                connection_id: RefCell::new(None),
                stream_id: RefCell::new(None),
                app: RefCell::new(None),
                connected: Cell::new(false),
                stream_created: Cell::new(false),
                publish_received: Cell::new(false),
                admitted: Cell::new(false),
                is_ready: Cell::new(false),
                stalled: Cell::new(false),
                started_at: Cell::new(0),
                started_mono: Cell::new(0),
                last_media_at: Cell::new(None),
                registered: Cell::new(false),
                sink: RefCell::new(None),
                lease: RefCell::new(None),
                idle_timer: Cell::new(None),
                startup_timer: Cell::new(None),
                no_media_timer: Cell::new(None),
                stall_timer: Cell::new(None),
                max_duration_timer: Cell::new(None),
                flush_timer: Cell::new(None),
                received_bytes: Cell::new(0),
                peer_window: Cell::new(0),
                last_ack_at: Cell::new(0),
            }
        });
        // socket.on("data" | "end" | "close" | "error")
        socket.listen(Rc::new(ConnListener {
            conn: Rc::downgrade(&conn),
        }));
        conn.idle_timer
            .set(Some(conn.after(conn.cfg.rtmp.idle_timeout_ms, |c| {
                c.close(CloseReason::Timeout, Some("idle"), false)
            })));
        conn
    }

    fn rc(&self) -> Rc<RtmpConnection> {
        self.weak.upgrade().expect("connection is alive")
    }

    /// `setTimeout(() => …, ms)` that does nothing when the connection is gone.
    fn after(&self, ms: u64, f: impl Fn(&Rc<RtmpConnection>) + 'static) -> TimerId {
        let w = self.weak.clone();
        evloop::set_timeout(ms as f64, move || {
            if let Some(c) = w.upgrade() {
                f(&c);
            }
        })
    }

    /// `connectionId` as a log field (absent from the line when undefined).
    fn id_field(&self) -> Option<(&'static str, Value)> {
        self.connection_id
            .borrow()
            .as_ref()
            .map(|id| ("connectionId", json!(id)))
    }

    /// Bytes read from the socket (or delivered after a PROXY header): counted, rate-checked, then parsed.
    pub fn ingest(&self, d: Bytes) {
        if let Some(f) = &self.deps.on_ingest_bytes {
            f(d.len());
        }
        if self.admitted.get()
            && !self.closed.get()
            && self.cfg.rtmp.max_ingest_bitrate > 0
            && self.over_bitrate(d.len() as u64)
        {
            let w = self.cfg.rtmp.ingest_bitrate_window_sec as f64;
            let bps = ((self.window_bytes.get() as f64 * 8.0) / w + 0.5).floor();
            *self.log_extra.borrow_mut() = vec![("ingestBitrateBps", json!(bps as i64))];
            self.close(CloseReason::LimitExceeded, Some("ingest_bitrate"), false);
            return;
        }
        self.on_data(d);
    }

    /// Adds `n` bytes to the current 1 s bucket; true when the last W buckets exceed the cap (design D3).
    fn over_bitrate(&self, n: u64) -> bool {
        let w = self.cfg.rtmp.ingest_bitrate_window_sec;
        let sec = (performance_now() / 1000.0).floor() as u64;
        let mut guard = self.buckets.borrow_mut();
        match guard.as_mut() {
            None => {
                *guard = Some(vec![0; w as usize]);
                self.bucket_sec.set(sec);
            }
            Some(b) => {
                if sec > self.bucket_sec.get() {
                    let gap = sec - self.bucket_sec.get();
                    if gap >= w {
                        b.fill(0);
                        self.window_bytes.set(0);
                    } else {
                        for i in 1..=gap {
                            let idx = ((self.bucket_sec.get() + i) % w) as usize;
                            self.window_bytes.set(self.window_bytes.get() - b[idx]);
                            b[idx] = 0;
                        }
                    }
                    self.bucket_sec.set(sec);
                }
            }
        }
        let b = guard.as_mut().expect("buckets exist");
        b[(sec % w) as usize] += n;
        self.window_bytes.set(self.window_bytes.get() + n);
        self.window_bytes.get() * 8 > self.cfg.rtmp.max_ingest_bitrate * w
    }

    /// Server shutdown: closes the connection and force-destroys the socket, also if it is still flushing.
    pub fn shutdown(&self) {
        self.close(CloseReason::Shutdown, Some("shutdown"), false);
        self.socket.destroy();
    }

    /// Control API termination, in any state (a pending hook call is aborted).
    pub fn terminate(&self) {
        self.close(CloseReason::Terminated, Some("terminated"), false);
    }

    /// `None` until a connectionId was assigned.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let connection_id = self.connection_id.borrow().clone()?;
        Some(Snapshot {
            connection_id,
            stream_id: self.stream_id.borrow().clone(),
            state: if !self.admitted.get() {
                SnapshotState::Admitting
            } else if self.is_ready.get() {
                SnapshotState::Ready
            } else {
                SnapshotState::Publishing
            },
            stalled: self.stalled.get(),
            started_at: self.started_at.get(),
            last_media_at: self.last_media_at.get(),
        })
    }

    fn notify(&self, f: impl FnOnce(&dyn LifecycleObserver, &Snapshot)) {
        let Some(s) = self.snapshot() else {
            return;
        };
        let observer = Rc::clone(&self.deps.observer);
        if let Err(e) = catch_unwind(AssertUnwindSafe(|| f(&*observer, &s))) {
            self.log.error(
                "lifecycle observer failed",
                &[
                    ("connectionId", json!(s.connection_id)),
                    ("error", json!(panic_message(&*e))),
                ],
            );
        }
    }

    fn on_stall(&self) {
        if self.closed.get() || self.stalled.get() {
            return;
        }
        self.stalled.set(true);
        self.notify(|o, s| o.stalled(s));
    }

    // ------------------------------------------------------------ input

    fn on_data(&self, data: Bytes) {
        if self.closed.get() {
            return;
        }
        let r = (|| -> Result<(), SinkError> {
            self.received_bytes
                .set(self.received_bytes.get() + data.len() as u64);
            if !self.handshaken.get() {
                let r = self.handshake.borrow_mut().push(data)?;
                if let Some(reply) = r.reply {
                    self.send_raw(reply);
                }
                if !r.done {
                    return Ok(());
                }
                self.handshaken.set(true);
                self.parser.push(r.rest)?;
            } else {
                self.parser.push(data)?;
            }
            self.maybe_ack()
        })();
        if let Err(e) = r {
            self.fail(e);
        }
    }

    fn fail(&self, e: SinkError) {
        match e {
            SinkError::Protocol(p) => {
                self.close(CloseReason::ProtocolError, Some(&p.message), false);
            }
            SinkError::Internal(m) => {
                self.close(CloseReason::ProtocolError, Some("internal_error"), false);
                let mut f = Vec::new();
                f.extend(self.id_field());
                f.push(("error", json!(m)));
                self.log.error("internal error", &f);
            }
        }
    }

    fn on_message(&self, msg: RtmpMessage) {
        if self.closed.get() {
            return;
        }
        // A panic of the sink is the JS exception that `fail` handles.
        let r = match catch_unwind(AssertUnwindSafe(|| self.dispatch(&msg))) {
            Ok(r) => r,
            Err(e) => Err(SinkError::Internal(panic_message(&*e))),
        };
        if let Err(e) = r {
            self.fail(e);
        }
    }

    fn dispatch(&self, msg: &RtmpMessage) -> Result<(), SinkError> {
        let p = &msg.payload;
        match msg.type_id {
            MSG_ACK => Ok(()),
            MSG_USER_CONTROL => {
                if p.len() < 2 {
                    return Err(ProtocolError::new("malformed User Control message").into());
                }
                if u16::from_be_bytes([p[0], p[1]]) == UC_PING_REQUEST {
                    if p.len() < 6 {
                        return Err(ProtocolError::new("malformed PingRequest").into());
                    }
                    let mut resp = [0u8; 6];
                    resp[0..2].copy_from_slice(&UC_PING_RESPONSE.to_be_bytes());
                    resp[2..6].copy_from_slice(&p[2..6]);
                    self.send_control(MSG_USER_CONTROL, &resp)?;
                }
                Ok(())
            }
            MSG_WINDOW_ACK_SIZE => {
                if p.len() < 4 {
                    return Err(ProtocolError::new("malformed Window Acknowledgement Size").into());
                }
                self.peer_window
                    .set(u32::from_be_bytes([p[0], p[1], p[2], p[3]]));
                self.maybe_ack()
            }
            MSG_SET_PEER_BANDWIDTH => {
                if p.len() < 5 {
                    return Err(ProtocolError::new("malformed Set Peer Bandwidth").into());
                }
                Ok(())
            }
            MSG_COMMAND_AMF0 => self.on_command(msg),
            MSG_COMMAND_AMF3 => {
                // D16: format byte 0 = the rest is an AMF0 command; full AMF3 values stay unsupported (R3.3).
                if p.is_empty() || p[0] != 0 {
                    return Err(ProtocolError::new("unsupported AMF3 command encoding").into());
                }
                let mut m = msg.clone();
                m.payload = p.slice(1..);
                self.on_command(&m)
            }
            MSG_AGGREGATE => self.on_aggregate(msg),
            // @setDataFrame onMetaData etc.: ignored
            MSG_DATA_AMF0 | MSG_DATA_AMF3 => Ok(()),
            MSG_AUDIO | MSG_VIDEO => {
                let sink = self.sink.borrow().clone();
                let sink = match sink {
                    Some(s) if self.admitted.get() => s,
                    _ => return Err(ProtocolError::new("media before admission").into()),
                };
                if let Some(t) = self.no_media_timer.get() {
                    evloop::refresh_timeout(t);
                }
                self.last_media_at.set(Some((self.deps.now)()));
                if msg.type_id == MSG_AUDIO {
                    sink.on_audio(msg.timestamp, p.clone())?;
                } else {
                    sink.on_video(msg.timestamp, p.clone())?;
                }
                // Only after the sink accepted the message and the connection is still open (design §3.3).
                if !self.closed.get() {
                    if let Some(t) = self.stall_timer.get() {
                        evloop::refresh_timeout(t);
                        if self.stalled.get() {
                            self.stalled.set(false);
                            self.notify(|o, s| o.recovered(s));
                        }
                    }
                }
                Ok(())
            }
            other => {
                let mut f = Vec::new();
                f.extend(self.id_field());
                f.push(("type", json!(other)));
                self.log.debug("message ignored", &f);
                Ok(())
            }
        }
    }

    /// D15: unpacks the FLV tags of an aggregate message and dispatches each as a message of the aggregate's stream.
    fn on_aggregate(&self, msg: &RtmpMessage) -> Result<(), SinkError> {
        let p = &msg.payload;
        let mut pos = 0usize;
        let mut first_ts: Option<u32> = None;
        while pos < p.len() {
            if self.closed.get() {
                return Ok(());
            }
            if p.len() - pos < 11 {
                return Err(ProtocolError::new("truncated aggregate tag header").into());
            }
            let type_id = p[pos];
            let size = (usize::from(p[pos + 1]) << 16)
                | (usize::from(p[pos + 2]) << 8)
                | usize::from(p[pos + 3]);
            let sub_ts = u32::from_be_bytes([p[pos + 7], p[pos + 4], p[pos + 5], p[pos + 6]]);
            if p.len() - pos - 11 < size + 4 {
                return Err(ProtocolError::new("truncated aggregate tag").into());
            }
            if type_id != MSG_AUDIO
                && type_id != MSG_VIDEO
                && type_id != MSG_DATA_AMF0
                && type_id != MSG_DATA_AMF3
            {
                return Err(ProtocolError::new(format!(
                    "unsupported aggregate sub-message type {type_id}"
                ))
                .into());
            }
            let first = *first_ts.get_or_insert(sub_ts);
            let payload = p.slice(pos + 11..pos + 11 + size);
            pos += 11 + size + 4; // header, data, previous tag size
            self.dispatch(&RtmpMessage {
                csid: msg.csid,
                timestamp: msg.timestamp.wrapping_add(sub_ts).wrapping_sub(first),
                type_id,
                stream_id: msg.stream_id,
                payload,
            })?;
        }
        Ok(())
    }

    fn maybe_ack(&self) -> Result<(), SinkError> {
        if self.closed.get() || self.peer_window.get() == 0 {
            return Ok(());
        }
        if self.received_bytes.get() - self.last_ack_at.get() >= u64::from(self.peer_window.get()) {
            self.last_ack_at.set(self.received_bytes.get());
            // `receivedBytes >>> 0`
            let b = (self.received_bytes.get() as u32).to_be_bytes();
            self.send_control(MSG_ACK, &b)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ commands

    fn on_command(&self, msg: &RtmpMessage) -> Result<(), SinkError> {
        let vals = decode_all(&msg.payload)
            .map_err(|e| ProtocolError::new(format!("malformed AMF0 command: {}", e.message)))?;
        let (Some(Amf0Value::String(name)), Some(Amf0Value::Number(txn))) =
            (vals.first(), vals.get(1))
        else {
            return Err(ProtocolError::new("malformed command").into());
        };
        let txn = *txn;

        if name == "connect" {
            if self.connected.get() {
                return Err(ProtocolError::new("duplicate connect").into());
            }
            self.log.debug("rtmp command", &[("command", json!(name))]);
            let app = match vals.get(2) {
                Some(Amf0Value::Object(o)) => o.get("app"),
                _ => None,
            };
            let Some(Amf0Value::String(app)) = app else {
                return Err(ProtocolError::new("connect without app").into());
            };
            *self.app.borrow_mut() = Some(app.clone());
            self.connected.set(true);
            return self.on_connect(txn);
        }
        if !self.connected.get() {
            return Err(ProtocolError::new("command before connect").into());
        }

        match name.as_str() {
            "releaseStream" | "FCPublish" => {
                self.log.debug("rtmp command", &[("command", json!(name))]);
                if txn > 0.0 {
                    self.send_command(
                        CSID_COMMAND,
                        0,
                        &[
                            amf_str("_result"),
                            Amf0Value::Number(txn),
                            Amf0Value::Null,
                            Amf0Value::Undefined,
                        ],
                    )?;
                }
                Ok(())
            }
            "createStream" => {
                self.log.debug("rtmp command", &[("command", json!(name))]);
                if self.stream_created.get() {
                    return Err(ProtocolError::new("duplicate createStream").into());
                }
                self.stream_created.set(true);
                self.send_command(
                    CSID_COMMAND,
                    0,
                    &[
                        amf_str("_result"),
                        Amf0Value::Number(txn),
                        Amf0Value::Null,
                        Amf0Value::Number(f64::from(MESSAGE_STREAM_ID)),
                    ],
                )
            }
            "publish" => {
                self.log.debug("rtmp command", &[("command", json!(name))]);
                if !self.stream_created.get() {
                    return Err(ProtocolError::new("publish before createStream").into());
                }
                if self.publish_received.get() {
                    return Err(ProtocolError::new("duplicate publish").into());
                }
                let key = match vals.get(3) {
                    Some(Amf0Value::String(k)) if !k.is_empty() => k,
                    _ => return Err(ProtocolError::new("publish without name").into()),
                };
                self.publish_received.set(true);
                self.start_admission(key);
                Ok(())
            }
            "FCUnpublish" | "deleteStream" => {
                self.log.debug("rtmp command", &[("command", json!(name))]);
                if self.publish_received.get() {
                    self.close(CloseReason::Unpublished, None, false);
                }
                Ok(())
            }
            _ => {
                let mut f = Vec::new();
                f.extend(self.id_field());
                // `name.slice(0, 64)`: 64 UTF-16 code units
                let units: Vec<u16> = name.encode_utf16().take(64).collect();
                f.push(("command", json!(String::from_utf16_lossy(&units))));
                self.log.debug("unknown command ignored", &f);
                Ok(())
            }
        }
    }

    fn on_connect(&self, txn: f64) -> Result<(), SinkError> {
        self.send_control(MSG_WINDOW_ACK_SIZE, &OWN_WINDOW_ACK_SIZE.to_be_bytes())?;
        let mut bw = OWN_PEER_BANDWIDTH.to_be_bytes().to_vec();
        bw.push(2); // 2 = dynamic
        self.send_control(MSG_SET_PEER_BANDWIDTH, &bw)?;
        self.send_control(MSG_SET_CHUNK_SIZE, &(OWN_CHUNK_SIZE as u32).to_be_bytes())?;
        self.writer.borrow_mut().chunk_size = OWN_CHUNK_SIZE;
        let num = |n: f64| Amf0Value::Number(n);
        let obj = |a: &[(&str, Amf0Value)]| {
            let mut o = Amf0Object::new();
            for (k, v) in a {
                o.insert(*k, v.clone());
            }
            Amf0Value::Object(o)
        };
        // E-RTMP (R3.20, design P9 D6): ModEx (4) and Multitrack (2) are parsed; every FourCC listed can be forwarded
        // (4 = CanForward). Opus, fLaC and ac-3 are decoded (1 = CanDecode) for the AAC transcoding (R3.18) when an encoder
        // is configured. The client's fourCcList / *FourCcInfoMap / capsEx on connect are accepted and ignored.
        let audio_map = if self.cfg.transcode.encoder == TranscodeEncoder::None {
            obj(&[("mp4a", num(4.0))])
        } else {
            obj(&[
                ("mp4a", num(4.0)),
                ("Opus", num(1.0)),
                ("fLaC", num(1.0)),
                ("ac-3", num(1.0)),
            ])
        };
        self.send_command(
            CSID_COMMAND,
            0,
            &[
                amf_str("_result"),
                num(txn),
                obj(&[
                    ("fmsVer", amf_str("FMS/3,0,1,123")),
                    ("capabilities", num(31.0)),
                    ("capsEx", num(6.0)),
                    (
                        "videoFourCcInfoMap",
                        obj(&[("avc1", num(4.0)), ("hvc1", num(4.0)), ("av01", num(4.0))]),
                    ),
                    ("audioFourCcInfoMap", audio_map),
                ]),
                obj(&[
                    ("level", amf_str("status")),
                    ("code", amf_str("NetConnection.Connect.Success")),
                    ("description", amf_str("Connection succeeded.")),
                    ("objectEncoding", num(0.0)),
                ]),
            ],
        )
    }

    // ------------------------------------------------------------ admission

    fn start_admission(&self, stream_key: &str) {
        let connection_id = new_connection_id();
        *self.connection_id.borrow_mut() = Some(connection_id.clone());
        self.started_at.set((self.deps.now)());
        self.started_mono.set((self.deps.mono)());
        let app = self.app.borrow().clone().unwrap_or_default();
        clear_timer(&self.idle_timer);
        // Pre-hook checks (P5 design D2): draining, then maximum streams, then hook concurrency.
        // Answered before any hook call; a rejected publish never enters the registry (P1 design §6.1).
        let pre_hook: Option<(AdmissionResult, &str)> = if (self.deps.is_draining)() {
            Some((AdmissionResult::Draining, "draining"))
        } else if (self.deps.is_full)() {
            Some((AdmissionResult::Capacity, "max_streams"))
        } else if !(self.deps.try_acquire_hook)() {
            Some((AdmissionResult::Capacity, "hook_busy"))
        } else {
            None
        };
        if let Some((result, detail)) = pre_hook {
            self.emit_admission(result, None);
            if let Err(e) = self.send_publish_rejected() {
                self.fail(e);
                return;
            }
            self.close(CloseReason::Rejected, Some(detail), true);
            return;
        }
        self.hook_held.set(true);
        self.registered.set(true);
        (self.deps.register)(&self.rc(), &connection_id);
        self.max_duration_timer.set(Some(
            self.after(self.cfg.rtmp.max_connection_duration_ms, |c| {
                c.close(CloseReason::MaxDuration, None, false)
            }),
        ));
        // Stop all input: nothing already buffered may be processed before the hook settles.
        self.parser.pause();
        self.socket.pause();
        let hook_start = performance_now();
        let cfg = HookConfig {
            secret: (self.deps.hook_secret)(), // read at use time (P7 design D4)
            ..self.cfg.hook.clone()
        };
        let req = HookRequest {
            connection_id: connection_id.clone(),
            node_id: self.deps.node_id.clone(),
            boot_id: self.deps.boot_id.clone(),
            app: app.clone(),
            stream_key: stream_key.to_string(),
            remote_address: self.remote_address.clone(),
        };
        let signal = self.hook_abort.clone();
        let conn = self.rc();
        crate::task::spawn(async move {
            let r = call_hook(&cfg, &req, Some(&signal)).await;
            evloop::run_callback(|| {
                conn.release_hook();
                conn.on_admission(
                    r,
                    &connection_id,
                    &app,
                    (performance_now() - hook_start) / 1000.0,
                );
            });
        });
    }

    fn send_publish_rejected(&self) -> Result<(), SinkError> {
        self.send_command(
            CSID_STREAM,
            MESSAGE_STREAM_ID,
            &[
                amf_str("onStatus"),
                Amf0Value::Number(0.0),
                Amf0Value::Null,
                status_info("error", "NetStream.Publish.BadName", "Publish rejected."),
            ],
        )
    }

    /// Releases the hook slot, once: on settle or when the connection closes (abort), whichever comes first.
    fn release_hook(&self) {
        if !self.hook_held.replace(false) {
            return;
        }
        (self.deps.release_hook)();
    }

    fn emit_admission(&self, result: AdmissionResult, seconds: Option<f64>) {
        let Some(f) = self.deps.on_admission.clone() else {
            return;
        };
        if let Err(e) = catch_unwind(AssertUnwindSafe(|| f(result, seconds))) {
            let mut fields = Vec::new();
            fields.extend(self.id_field());
            fields.push(("error", json!(panic_message(&*e))));
            self.log.error("admission callback failed", &fields);
        }
    }

    fn on_admission(&self, result: HookResult, connection_id: &str, app: &str, seconds: f64) {
        if self.closed.get() {
            return;
        }
        // P10 D2: `record: true` needs configured storage; checked before the T1 lease so nothing is held.
        if let HookResult::Allowed {
            stream_id,
            record: true,
            ..
        } = &result
            && self.cfg.recording.storage.is_none()
        {
            *self.stream_id.borrow_mut() = Some(stream_id.clone()); // the `closed` event carries it
            self.emit_admission(AdmissionResult::Denied, Some(seconds));
            match self.send_publish_rejected() {
                Ok(()) => self.close(CloseReason::Rejected, Some("record_unsupported"), true),
                Err(e) => self.fail(e),
            }
            return;
        }
        // T1 (D20): a non-empty ladder reserves its length before the connection is admitted. Held from here on, so any
        // close releases it.
        let mut t1_failed = false;
        if let HookResult::Allowed { transcode, .. } = &result {
            let lease = self
                .deps
                .transcode_capacity
                .as_ref()
                .and_then(|c| c.lease(transcode.len()))
                .map(Rc::new);
            t1_failed = lease.is_none() && !transcode.is_empty();
            *self.lease.borrow_mut() = lease;
        }
        self.emit_admission(
            match &result {
                HookResult::Allowed { .. } if t1_failed => AdmissionResult::TranscodeCapacity,
                HookResult::Allowed { .. } => AdmissionResult::Allowed,
                HookResult::Denied { detail } => admission_result_of(*detail),
            },
            Some(seconds),
        );
        if let Err(e) = self.admit(result, t1_failed, connection_id, app) {
            self.fail(e);
        }
    }

    /// The `try` block of `onAdmission` after the outcome was reported.
    fn admit(
        &self,
        result: HookResult,
        t1_failed: bool,
        connection_id: &str,
        app: &str,
    ) -> Result<(), SinkError> {
        let (stream_id, ladder, record) = match result {
            HookResult::Allowed {
                stream_id,
                transcode,
                record,
            } => {
                if t1_failed {
                    *self.stream_id.borrow_mut() = Some(stream_id); // the `closed` event carries it
                    self.send_publish_rejected()?;
                    self.close(CloseReason::Rejected, Some("transcode_capacity"), true);
                    return Ok(());
                }
                (stream_id, transcode, record)
            }
            HookResult::Denied { detail } => {
                self.send_publish_rejected()?;
                self.close(CloseReason::Rejected, Some(detail.as_str()), true);
                return Ok(());
            }
        };
        *self.stream_id.borrow_mut() = Some(stream_id.clone());
        let lease = self.lease.borrow().clone();
        let mut begin = [0u8; 6];
        begin[0..2].copy_from_slice(&UC_STREAM_BEGIN.to_be_bytes());
        begin[2..6].copy_from_slice(&MESSAGE_STREAM_ID.to_be_bytes());
        self.send_control(MSG_USER_CONTROL, &begin)?;
        self.send_command(
            CSID_STREAM,
            MESSAGE_STREAM_ID,
            &[
                amf_str("onStatus"),
                Amf0Value::Number(0.0),
                Amf0Value::Null,
                status_info("status", "NetStream.Publish.Start", "Publishing."),
            ],
        )?;
        self.admitted.set(true);
        self.log.info(
            "publish accepted",
            &[
                ("connectionId", json!(connection_id)),
                ("streamId", json!(stream_id)),
                ("app", json!(app)),
            ],
        );

        let ctl = {
            let (w1, w2, w3) = (self.weak.clone(), self.weak.clone(), self.weak.clone());
            SinkControl::new(
                move || {
                    if let Some(c) = w1.upgrade() {
                        c.sink_ready();
                    }
                },
                move |detail| {
                    if let Some(c) = w2.upgrade() {
                        c.close(CloseReason::ProtocolError, Some(detail), false);
                    }
                },
                move |detail| {
                    if let Some(c) = w3.upgrade() {
                        c.close(CloseReason::LimitExceeded, Some(detail), false);
                    }
                },
            )
        };
        let sink = (self.deps.sink_factory)(
            IngestInfo {
                connection_id: connection_id.to_string(),
                stream_id,
                app: app.to_string(),
                transcode: lease.map(|lease| IngestTranscode { ladder, lease }),
                record,
            },
            ctl,
        )?;
        *self.sink.borrow_mut() = Some(sink);
        if self.closed.get() {
            // ctl.fail() was called while the factory was running.
            self.call_sink_close(
                self.close_reason
                    .get()
                    .unwrap_or(CloseReason::ProtocolError),
            );
            return Ok(());
        }
        if !self.is_ready.get() {
            self.startup_timer
                .set(Some(self.after(self.cfg.rtmp.startup_timeout_ms, |c| {
                    c.close(CloseReason::Timeout, Some("startup"), false)
                })));
        }
        self.no_media_timer
            .set(Some(self.after(self.cfg.rtmp.no_media_timeout_ms, |c| {
                c.close(CloseReason::Timeout, Some("no_media"), false)
            })));
        // Input buffered during the hook is still unparsed (parser paused): lift before it is processed.
        self.parser.lift_limit();
        self.parser.resume()?;
        if !self.closed.get() {
            self.socket.resume();
        }
        Ok(())
    }

    /// `SinkControl.ready`.
    fn sink_ready(&self) {
        if self.closed.get() || self.is_ready.get() {
            return;
        }
        self.is_ready.set(true);
        clear_timer(&self.startup_timer);
        self.stall_timer.set(Some(
            self.after(self.cfg.rtmp.stall_timeout_ms, |c| c.on_stall()),
        ));
        self.notify(|o, s| o.ready(s));
    }

    // ------------------------------------------------------------ output

    fn send_raw(&self, buf: Bytes) {
        if !self.socket.writable() {
            return;
        }
        if self.socket.writable_length() + buf.len() > MAX_WRITE_BACKLOG {
            self.close(CloseReason::Disconnected, Some("write_backpressure"), false);
            return;
        }
        self.socket.write(buf);
    }

    fn send_control(&self, type_id: u8, payload: &[u8]) -> Result<(), SinkError> {
        let buf = self
            .writer
            .borrow()
            .write(CSID_CONTROL, type_id, 0, 0, payload)
            .map_err(|e| SinkError::Internal(e.message.to_string()))?;
        self.send_raw(buf);
        Ok(())
    }

    fn send_command(
        &self,
        csid: u32,
        stream_id: u32,
        values: &[Amf0Value],
    ) -> Result<(), SinkError> {
        let payload = encode(values).map_err(|e| SinkError::Internal(e.message))?;
        let buf = self
            .writer
            .borrow()
            .write(csid, MSG_COMMAND_AMF0, stream_id, 0, &payload)
            .map_err(|e| SinkError::Internal(e.message.to_string()))?;
        self.send_raw(buf);
        Ok(())
    }

    // ------------------------------------------------------------ close

    fn call_sink_close(&self, reason: CloseReason) {
        let sink = self.sink.borrow().clone();
        let Some(sink) = sink else {
            return;
        };
        if let Err(e) = catch_unwind(AssertUnwindSafe(|| sink.close(reason))) {
            let mut f = Vec::new();
            f.extend(self.id_field());
            f.push(("error", json!(panic_message(&*e))));
            self.log.error("sink close failed", &f);
        }
    }

    /// Closes the connection. Only the first call has an effect (first cause wins).
    pub fn close(&self, reason: CloseReason, detail: Option<&str>, flush: bool) {
        if self.closed.replace(true) {
            return;
        }
        self.close_reason.set(Some(reason));
        for t in [
            &self.idle_timer,
            &self.startup_timer,
            &self.no_media_timer,
            &self.stall_timer,
            &self.max_duration_timer,
        ] {
            clear_timer(t);
        }
        if self.registered.get()
            && let Some(id) = self.connection_id.borrow().clone()
        {
            self.registered.set(false);
            (self.deps.unregister)(&id);
        }
        self.hook_abort.abort();
        self.release_hook();
        // D20: units are released on close, also before T2
        let lease = self.lease.borrow_mut().take();
        if let Some(l) = lease {
            l.release();
        }
        self.parser.pause();

        if flush && self.socket.writable() {
            // Let the final onStatus reach the peer, then destroy.
            self.socket.destroy_soon();
            let socket = Rc::clone(&self.socket);
            self.flush_timer
                .set(Some(evloop::set_timeout(FLUSH_GRACE_MS, move || {
                    socket.destroy();
                })));
        } else {
            self.socket.destroy();
        }

        self.call_sink_close(reason);
        // R10.7: with a connectionId at info (warn for protocol_error / limit_exceeded); before one exists, debug only.
        let connection_id = self.connection_id.borrow().clone();
        match connection_id {
            None => {
                let mut f = vec![("reason", json!(reason.as_str()))];
                if let Some(d) = detail {
                    f.push(("detail", json!(d)));
                }
                f.push(("remoteAddress", json!(self.remote_address)));
                self.log.debug("connection closed", &f);
            }
            Some(id) => {
                let mut f = vec![("connectionId", json!(id))];
                if let Some(s) = self.stream_id.borrow().as_ref() {
                    f.push(("streamId", json!(s)));
                }
                f.push(("reason", json!(reason.as_str())));
                if let Some(d) = detail {
                    f.push(("detail", json!(d)));
                }
                f.push(("remoteAddress", json!(self.remote_address)));
                f.push((
                    "durationMs",
                    json!((self.deps.mono)() - self.started_mono.get()),
                ));
                f.extend(self.log_extra.borrow().iter().cloned());
                let level = if matches!(
                    reason,
                    CloseReason::ProtocolError | CloseReason::LimitExceeded
                ) {
                    LogLevel::Warn
                } else {
                    LogLevel::Info
                };
                self.log.log(level, "connection closed", &f);
            }
        }
        self.notify(|o, s| o.closed(s, reason));
    }
}
