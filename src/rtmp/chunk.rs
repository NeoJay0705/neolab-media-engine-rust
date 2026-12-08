//! Port of `node:src/rtmp/chunk.ts`: chunk-stream parser and writer.
//!
//! `ChunkParser` is shared by reference (`Rc<ChunkParser>`): the message callback can call `pause()` while the parser
//! is delivering, as the Node connection does. All methods take `&self`; internal state sits in `RefCell`/`Cell` and is
//! never borrowed while the callback runs.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use bytes::{Bytes, BytesMut};

use super::errors::ProtocolError;

#[derive(Clone, Debug)]
pub struct RtmpMessage {
    pub csid: u32,
    /// Absolute message timestamp in ms (uint32).
    pub timestamp: u32,
    pub type_id: u8,
    pub stream_id: u32,
    pub payload: Bytes,
}

pub const MSG_SET_CHUNK_SIZE: u8 = 1;
pub const MSG_ABORT: u8 = 2;
pub const MSG_ACK: u8 = 3;
pub const MSG_USER_CONTROL: u8 = 4;
pub const MSG_WINDOW_ACK_SIZE: u8 = 5;
pub const MSG_SET_PEER_BANDWIDTH: u8 = 6;
pub const MSG_AUDIO: u8 = 8;
pub const MSG_VIDEO: u8 = 9;
pub const MSG_DATA_AMF3: u8 = 15;
pub const MSG_COMMAND_AMF3: u8 = 17;
pub const MSG_DATA_AMF0: u8 = 18;
pub const MSG_COMMAND_AMF0: u8 = 20;
pub const MSG_AGGREGATE: u8 = 22;

pub const DEFAULT_CHUNK_SIZE: usize = 128;
pub const MAX_CHUNK_SIZE: usize = 65536;
const EXT_TS: u32 = 0xffffff;
const FMT_HEADER_SIZE: [usize; 4] = [11, 7, 3, 0];
/// Max concurrently known chunk streams per connection.
pub const MAX_CHUNK_STREAMS: usize = 64;

struct ChunkStreamState {
    timestamp: u32,
    delta: u32,
    length: usize,
    type_id: u8,
    stream_id: u32,
    /// The last fmt 0/1/2 header of this chunk stream used an extended timestamp.
    extended: bool,
    /// Copy of the bytes of the incomplete message received so far.
    parts: BytesMut,
    received: usize,
}

pub struct ChunkParserOptions {
    pub max_message_bytes: usize,
    /// When set, the message limit and the incomplete-bytes limit both start at `min(initial_limit, max_message_bytes)`
    /// until `lift_limit()`; otherwise they are `max_message_bytes` and `2 * max_message_bytes`.
    pub initial_limit: Option<usize>,
    pub on_message: Box<dyn FnMut(RtmpMessage)>,
}

struct Inner {
    buf: Bytes,
    pos: usize,
    chunk_size: usize,
    states: HashMap<u32, ChunkStreamState>,
    /// Bytes of incomplete messages currently buffered across all chunk streams.
    buffered_bytes: usize,
}

enum Step {
    NeedMore,
    Continue,
    Message(RtmpMessage),
}

/// Incremental chunk-stream parser. Set Chunk Size (1) and Abort (2) are applied internally, in stream order,
/// and are not delivered. Delivery can be stopped with `pause()` (also for bytes already buffered) and resumed.
/// Violations are returned from `push()`/`resume()`; the parser must not be used afterwards.
pub struct ChunkParser {
    max_message_bytes: usize,
    /// Active limit of one message's declared length.
    message_limit: Cell<usize>,
    /// Active limit of incomplete-message bytes buffered across all chunk streams.
    buffered_limit: Cell<usize>,
    on_message: RefCell<Box<dyn FnMut(RtmpMessage)>>,
    inner: RefCell<Inner>,
    paused: Cell<bool>,
    draining: Cell<bool>,
}

fn u24(b: &[u8]) -> u32 {
    (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2])
}

fn u32_be(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

impl ChunkParser {
    pub fn new(opts: ChunkParserOptions) -> ChunkParser {
        let (message_limit, buffered_limit) = match opts.initial_limit {
            Some(x) => {
                let l = x.min(opts.max_message_bytes);
                (l, l)
            }
            None => (opts.max_message_bytes, 2 * opts.max_message_bytes),
        };
        ChunkParser {
            max_message_bytes: opts.max_message_bytes,
            message_limit: Cell::new(message_limit),
            buffered_limit: Cell::new(buffered_limit),
            on_message: RefCell::new(opts.on_message),
            inner: RefCell::new(Inner {
                buf: Bytes::new(),
                pos: 0,
                chunk_size: DEFAULT_CHUNK_SIZE,
                states: HashMap::new(),
                buffered_bytes: 0,
            }),
            paused: Cell::new(false),
            draining: Cell::new(false),
        }
    }

    /// Sets the full limits (`max_message_bytes` and `2 * max_message_bytes`).
    pub fn lift_limit(&self) {
        self.message_limit.set(self.max_message_bytes);
        self.buffered_limit.set(2 * self.max_message_bytes);
    }

    /// Bytes of incomplete messages currently buffered across all chunk streams.
    pub fn buffered_bytes(&self) -> usize {
        self.inner.borrow().buffered_bytes
    }

    pub fn peer_chunk_size(&self) -> usize {
        self.inner.borrow().chunk_size
    }

    pub fn push(&self, data: Bytes) -> Result<(), ProtocolError> {
        if !data.is_empty() {
            let mut s = self.inner.borrow_mut();
            s.buf = if s.pos < s.buf.len() {
                let mut v = BytesMut::with_capacity(s.buf.len() - s.pos + data.len());
                v.extend_from_slice(&s.buf[s.pos..]);
                v.extend_from_slice(&data);
                v.freeze()
            } else {
                data
            };
            s.pos = 0;
        }
        self.drain()
    }

    pub fn pause(&self) {
        self.paused.set(true);
    }

    pub fn resume(&self) -> Result<(), ProtocolError> {
        self.paused.set(false);
        self.drain()
    }

    fn drain(&self) -> Result<(), ProtocolError> {
        if self.draining.get() {
            return Ok(());
        }
        self.draining.set(true);
        let result = self.drain_loop();
        self.draining.set(false);
        let mut s = self.inner.borrow_mut();
        if s.pos >= s.buf.len() {
            // Fully consumed: do not keep the last socket buffer alive.
            s.buf = Bytes::new();
            s.pos = 0;
        }
        result
    }

    fn drain_loop(&self) -> Result<(), ProtocolError> {
        while !self.paused.get() {
            let step = self
                .inner
                .borrow_mut()
                .step(self.message_limit.get(), self.buffered_limit.get())?;
            match step {
                Step::NeedMore => break,
                Step::Continue => {}
                Step::Message(msg) => (self.on_message.borrow_mut())(msg),
            }
        }
        Ok(())
    }
}

impl Inner {
    /// Parses at most one chunk. `NeedMore` when more bytes are needed.
    fn step(&mut self, message_limit: usize, buffered_limit: usize) -> Result<Step, ProtocolError> {
        let buf = self.buf.clone();
        let avail = buf.len();
        let mut q = self.pos;
        if avail - q < 1 {
            return Ok(Step::NeedMore);
        }

        let b0 = buf[q];
        let fmt = usize::from(b0 >> 6);
        let mut csid = u32::from(b0 & 0x3f);
        if csid == 0 {
            if avail - q < 2 {
                return Ok(Step::NeedMore);
            }
            csid = u32::from(buf[q + 1]) + 64;
            q += 2;
        } else if csid == 1 {
            if avail - q < 3 {
                return Ok(Step::NeedMore);
            }
            csid = u32::from(buf[q + 1]) + u32::from(buf[q + 2]) * 256 + 64;
            q += 3;
        } else {
            q += 1;
        }

        if avail - q < FMT_HEADER_SIZE[fmt] {
            return Ok(Step::NeedMore);
        }
        let st = self.states.get(&csid);
        if st.is_none() && fmt != 0 {
            return Err(ProtocolError::new(format!(
                "chunk stream {csid} starts with fmt {fmt}"
            )));
        }
        if st.is_none() && self.states.len() >= MAX_CHUNK_STREAMS {
            return Err(ProtocolError::new(format!(
                "more than {MAX_CHUNK_STREAMS} chunk streams"
            )));
        }

        let mut ts_field = 0u32;
        let mut length = st.map_or(0, |s| s.length);
        let mut type_id = st.map_or(0, |s| s.type_id);
        let mut stream_id = st.map_or(0, |s| s.stream_id);
        if fmt <= 2 {
            ts_field = u24(&buf[q..]);
            q += 3;
        }
        if fmt <= 1 {
            length = u24(&buf[q..]) as usize;
            type_id = buf[q + 3];
            q += 4;
        }
        if fmt == 0 {
            stream_id = u32::from_le_bytes([buf[q], buf[q + 1], buf[q + 2], buf[q + 3]]);
            q += 4;
        }

        let partial = st.is_some_and(|s| s.received > 0);
        if partial && fmt != 3 {
            return Err(ProtocolError::new(format!(
                "chunk stream {csid} got fmt {fmt} inside a message"
            )));
        }
        let continuation = partial;

        // Extended timestamp: present on fmt 0/1/2 when the field is 0xFFFFFF, and on every fmt 3 chunk
        // (new message or continuation) whenever the chunk stream's last fmt 0/1/2 header used one.
        let extended = if fmt <= 2 {
            ts_field == EXT_TS
        } else {
            st.expect("fmt 3 has a chunk stream state").extended
        };
        let mut ext_value = 0u32;
        if extended {
            if avail - q < 4 {
                return Ok(Step::NeedMore);
            }
            ext_value = u32_be(&buf[q..]);
            q += 4;
        }

        if !continuation && length > message_limit {
            return Err(ProtocolError::new(format!(
                "message length {length} exceeds limit {message_limit}"
            )));
        }

        let received = if continuation {
            st.expect("continuation has state").received
        } else {
            0
        };
        let n = self.chunk_size.min(length - received);
        if avail - q < n {
            return Ok(Step::NeedMore);
        }
        if self.buffered_bytes + n > buffered_limit {
            return Err(ProtocolError::new(format!(
                "buffered incomplete messages exceed {buffered_limit} bytes"
            )));
        }

        // ---- commit
        let (timestamp, delta) = if continuation {
            let s = st.expect("continuation has state");
            (s.timestamp, s.delta)
        } else if fmt == 0 {
            (if extended { ext_value } else { ts_field }, 0)
        } else {
            // A new fmt 3 message repeats the chunk stream's last delta (0 after a fmt 0 header, as in nginx-rtmp);
            // for an extended fmt 3 the 4 extra bytes are consumed but carry no new information.
            let s = st.expect("fmt 1/2/3 has state");
            let delta = if fmt == 3 {
                s.delta
            } else if extended {
                ext_value
            } else {
                ts_field
            };
            (s.timestamp.wrapping_add(delta), delta)
        };

        let state = self.states.entry(csid).or_insert_with(|| ChunkStreamState {
            timestamp,
            delta,
            length,
            type_id,
            stream_id,
            extended,
            parts: BytesMut::new(),
            received: 0,
        });
        state.timestamp = timestamp;
        state.delta = delta;
        state.length = length;
        state.type_id = type_id;
        state.stream_id = stream_id;
        state.extended = extended;

        let mut single: Option<Bytes> = None;
        if n > 0 {
            if received == 0 && n == length {
                // The whole message is in this chunk: a slice of the input, no copy.
                single = Some(buf.slice(q..q + n));
            } else {
                // Copy partial data so buffered parts do not pin whole (larger) socket buffers.
                state.parts.extend_from_slice(&buf[q..q + n]);
            }
        }
        state.received = received + n;
        self.buffered_bytes += n;
        self.pos = q + n;

        if state.received == state.length {
            let payload = match single {
                Some(b) => b,
                None => std::mem::take(&mut state.parts).freeze(),
            };
            self.buffered_bytes -= state.received;
            state.received = 0;
            let msg = RtmpMessage {
                csid,
                timestamp: state.timestamp,
                type_id: state.type_id,
                stream_id: state.stream_id,
                payload,
            };
            return self.complete(msg);
        }
        Ok(Step::Continue)
    }

    fn complete(&mut self, msg: RtmpMessage) -> Result<Step, ProtocolError> {
        if msg.type_id == MSG_SET_CHUNK_SIZE {
            if msg.payload.len() != 4 {
                return Err(ProtocolError::new("malformed Set Chunk Size"));
            }
            let size = u32_be(&msg.payload) as usize;
            if !(1..=MAX_CHUNK_SIZE).contains(&size) {
                return Err(ProtocolError::new(format!(
                    "peer chunk size {size} out of range 1..{MAX_CHUNK_SIZE}"
                )));
            }
            self.chunk_size = size;
            return Ok(Step::Continue);
        }
        if msg.type_id == MSG_ABORT {
            if msg.payload.len() != 4 {
                return Err(ProtocolError::new("malformed Abort Message"));
            }
            if let Some(target) = self.states.get_mut(&u32_be(&msg.payload)) {
                self.buffered_bytes -= target.received;
                target.parts = BytesMut::new();
                target.received = 0;
            }
            return Ok(Step::Continue);
        }
        Ok(Step::Message(msg))
    }
}

// ---------------------------------------------------------------- writer

/// `RangeError` of the writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeError {
    pub message: &'static str,
}

impl std::fmt::Display for RangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for RangeError {}

/// Serializes messages into chunks. Always uses a fmt 0 first chunk and fmt 3 continuations.
pub struct ChunkWriter {
    pub chunk_size: usize,
}

impl Default for ChunkWriter {
    fn default() -> Self {
        ChunkWriter::new()
    }
}

fn basic_header(out: &mut Vec<u8>, fmt: u8, csid: u32) {
    if csid < 64 {
        out.push((fmt << 6) | csid as u8);
    } else if csid < 320 {
        out.push(fmt << 6);
        out.push((csid - 64) as u8);
    } else {
        out.push((fmt << 6) | 1);
        out.push(((csid - 64) & 0xff) as u8);
        out.push(((csid - 64) >> 8) as u8);
    }
}

impl ChunkWriter {
    pub fn new() -> ChunkWriter {
        ChunkWriter {
            chunk_size: DEFAULT_CHUNK_SIZE,
        }
    }

    /// `timestamp` is taken modulo 2^32 (`timestamp >>> 0`).
    pub fn write(
        &self,
        csid: u32,
        type_id: u8,
        stream_id: u32,
        timestamp: i64,
        payload: &[u8],
    ) -> Result<Bytes, RangeError> {
        if payload.len() > 0xffffff {
            return Err(RangeError {
                message: "message too long",
            });
        }
        if !(2..=65599).contains(&csid) {
            return Err(RangeError {
                message: "invalid chunk stream id",
            });
        }
        let ts = timestamp as u32;
        let extended = ts >= EXT_TS;
        let mut out: Vec<u8> = Vec::with_capacity(payload.len() + 32);

        basic_header(&mut out, 0, csid);
        let field = if extended { EXT_TS } else { ts };
        out.extend_from_slice(&field.to_be_bytes()[1..]);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.push(type_id);
        out.extend_from_slice(&stream_id.to_le_bytes());
        if extended {
            out.extend_from_slice(&ts.to_be_bytes());
        }

        let mut off = 0;
        loop {
            let n = self.chunk_size.min(payload.len() - off);
            if off > 0 {
                basic_header(&mut out, 3, csid);
                if extended {
                    out.extend_from_slice(&ts.to_be_bytes());
                }
            }
            out.extend_from_slice(&payload[off..off + n]);
            off += n;
            if off >= payload.len() {
                break;
            }
        }
        Ok(Bytes::from(out))
    }
}
