//! The visible part of Node's `http` / `https` server (`lib/_http_server.js`, llhttp), for the engine's HTTP layer. No
//! engine source file corresponds: this module stands for `node:http` as it behaves on Node 22. hyper's server cannot be
//! used because it answers parse errors itself (`Content-Length: 0` + `Date`, no `Connection: close`), has no keep-alive
//! idle timeout and different limits. Every value below was measured on Node 22.23 and is compared with a running Node
//! engine by `tests/http_node.rs`.
//!
//! Request parsing (llhttp, strict):
//! - request line `METHOD SP+ URL SP+ HTTP/d.d CRLF`, or `METHOD SP+ URL CRLF` (HTTP/0.9); methods of `http.METHODS`;
//!   versions 0.9 / 1.0 / 1.1 / 2.0 only; URL bytes `0x21..=0x7e`, first byte `/`, `*` or a scheme (`scheme://...`);
//!   leading CR / LF are skipped; a bare LF, a bare CR, obs-fold, a space before the colon or a non-token name is a
//!   parse error;
//! - header values: HTAB, `0x20..=0x7e`, `0x80..=0xff`; `Content-Length` digits only, at most one, not together with
//!   `Transfer-Encoding`; `Transfer-Encoding` ending in `chunked` is decoded, any other value is read until the client closes;
//! - limits: URL + header names + header values `>= 16384` bytes, or more than 1000 header fields: `431`; every
//!   other parse error: `400`. Both are answered `HTTP/1.1 <code> <reason>\r\nConnection: close\r\n\r\n` and closed,
//!   but only when no response is in flight: an error in the data that came in the same chunk as the previous request is
//!   not answered (that response's head was already sent), the connection is just destroyed.
//!
//! Deviation: Node starts the handlers of pipelined requests while an earlier response is pending; here the next handler
//! starts after the previous response was written (only a parse error in the pipelined data is detected at once).
//!
//! Request handling: `CONNECT` destroys the connection without a response; HTTP/1.1 without `Host` is `400` with
//! `Connection: close`; `Expect` on HTTP/1.1 containing `100-continue` gets `100 Continue` first, any other `Expect` is
//! `417` (the handler is not called). `Connection: close` (or HTTP/1.0 without keep-alive, or any version whose minor
//! number is 0, e.g. 2.0) closes after the response.
//!
//! Responses: handler headers, then `Date`, then `Connection: keep-alive` + `Keep-Alive: timeout=5`, or `Connection:
//! close`; `HEAD` responses have the headers (also `Content-Length`) and no body.
//!
//! Timeouts: after a response on a keep-alive connection the socket is closed after 5 s + 1 s without data (reset by data,
//! disarmed when the next request head is complete); a request head not complete 60 s after the connection was opened
//! or the previous message ended, and a request not complete after 300 s, are answered `408`, checked every 30 s. The
//! request is complete with its last body byte (llhttp's `on_message_complete`): a response that takes longer is not part of
//! it, and a client that withholds the body is answered `408` while the handler reads it, while it holds the request, and
//! after an early response (`tests/http_request_timeout.rs`). CR / LF before the request line and blanks after the method,
//! the URL and a header's `:` are unbounded as in Node (they do not count toward the 16 KiB) and are dropped from the buffer
//! as they are consumed, so an endless run of them costs no memory (`tests/http_flood.rs`).
//!
//! `close_idle_connections` closes the connections that completed at least one message, have no byte of the next one and
//! no response pending (a fresh connection is not idle: `closeIdleConnections` leaves it open, as Node does).
//!
//! Not reproduced: requests of one connection are handled strictly in order (Node parses ahead while a response is
//! pending).
//!
//! Request bodies: a handler that does not read the body leaves it to the server, which skips it after the response
//! (`ReqBody::read_all` collects it for the handlers that do).
//!
//! Streaming responses (`ResponseHandle::write_head` / `write` / `end`, used by the metadata subscription; design P7):
//! `write` returns `writableLength < 65536` and sets the need-drain flag when it does not; `writableLength` counts the
//! bytes of every write (head and chunk framing included) from the `write` call until the whole write request of the
//! socket they went out in is written (as Node's `Writable`: a request is accounted when it completes, not byte by
//! byte); writes of one callback go out as one `writev` (the cork), and writes made while a request is in flight wait and
//! then go out as one request; `drain` follows (microtask) when the length is back to 0 after a `write` returned false.
//! Measured on Node 22.23 and compared by `tests/http_node.rs`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::io::IoSlice;
use std::rc::{Rc, Weak};
use std::sync::OnceLock;
use std::task::Context;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::evloop;
use crate::netsock::DEFAULT_HIGH_WATER_MARK;

pub const KEEP_ALIVE_TIMEOUT_MS: u64 = 5000;
/// Node arms the socket with `keepAliveTimeout + 1000`.
const KEEP_ALIVE_BUFFER_MS: u64 = 1000;
pub const HEADERS_TIMEOUT_MS: u64 = 60_000;
pub const REQUEST_TIMEOUT_MS: u64 = 300_000;
pub const CHECK_INTERVAL_MS: u64 = 30_000;
/// First check = interval + this: the measured drift of Node's interval (fresh connection answered 408 at 60.05 s).
const CHECK_DRIFT_MS: u64 = 50;
/// `http.maxHeaderSize`.
const MAX_HEADER_SIZE: usize = 16384;
const MAX_HEADER_FIELDS: usize = 1000;
/// Bytes read ahead (pipelined requests) while a response is pending.
const MAX_READ_AHEAD: usize = 64 * 1024;
/// How long a connection that is being closed keeps draining what the client still sends (avoids a RST that could discard the response).
const LINGER: Duration = Duration::from_millis(1000);

#[derive(Clone, Debug)]
pub struct H1Options {
    pub keep_alive_ms: u64,
    pub headers_timeout_ms: u64,
    pub request_timeout_ms: u64,
    pub check_interval_ms: u64,
}

impl Default for H1Options {
    fn default() -> H1Options {
        H1Options {
            keep_alive_ms: KEEP_ALIVE_TIMEOUT_MS,
            headers_timeout_ms: HEADERS_TIMEOUT_MS,
            request_timeout_ms: REQUEST_TIMEOUT_MS,
            check_interval_ms: CHECK_INTERVAL_MS,
        }
    }
}

const METHODS: [&str; 35] = [
    "ACL",
    "BIND",
    "CHECKOUT",
    "CONNECT",
    "COPY",
    "DELETE",
    "GET",
    "HEAD",
    "LINK",
    "LOCK",
    "M-SEARCH",
    "MERGE",
    "MKACTIVITY",
    "MKCALENDAR",
    "MKCOL",
    "MOVE",
    "NOTIFY",
    "OPTIONS",
    "PATCH",
    "POST",
    "PROPFIND",
    "PROPPATCH",
    "PURGE",
    "PUT",
    "QUERY",
    "REBIND",
    "REPORT",
    "SEARCH",
    "SOURCE",
    "SUBSCRIBE",
    "TRACE",
    "UNBIND",
    "UNLINK",
    "UNLOCK",
    "UNSUBSCRIBE",
];

/// Headers of which Node keeps only the first value (`matchKnownFields`); any other repeated header is joined with ", ".
const FIRST_WINS: [&str; 18] = [
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
];

/// One parsed request (`IncomingMessage`): header names lower-case, values decoded as Latin-1 (as Node does).
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub version: (u8, u8),
    /// `req.socket.remoteAddress` (empty when the connection was served without a peer address).
    pub remote_address: String,
    /// The request body, for a handler that reads it.
    pub body: ReqBody,
    headers: Vec<(String, String)>,
}

/// Why `ReqBody::read_all` did not deliver the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyError {
    /// More than `limit` bytes arrived (the rest is discarded, as `req.resume()` does).
    TooLarge,
    /// The connection ended or the body was malformed before the body was complete.
    Aborted,
}

type BodyCb = Box<dyn FnOnce(Result<Vec<u8>, BodyError>)>;

struct BodyWant {
    limit: usize,
    cb: Option<BodyCb>,
    acc: Vec<u8>,
}

struct BodyShared {
    /// The request has a body (`Content-Length` > 0 or `Transfer-Encoding`).
    has_body: bool,
    want: RefCell<Option<BodyWant>>,
    wake: Notify,
}

/// The body of a request. A handler that never reads it leaves it to the server, which skips it after the response.
#[derive(Clone)]
pub struct ReqBody(Rc<BodyShared>);

impl std::fmt::Debug for ReqBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReqBody")
    }
}

impl ReqBody {
    fn new(has_body: bool) -> ReqBody {
        ReqBody(Rc::new(BodyShared {
            has_body,
            want: RefCell::new(None),
            wake: Notify::new(),
        }))
    }

    /// Collects the whole body (`on("data")` + `on("end")`). `cb` runs as a top-level callback with the bytes, with
    /// `TooLarge` as soon as the total exceeds `limit`, or with `Aborted`. A request without a body ends in a
    /// microtask. Call it from the handler, once.
    pub fn read_all(&self, limit: usize, cb: impl FnOnce(Result<Vec<u8>, BodyError>) + 'static) {
        if !self.0.has_body {
            evloop::queue_microtask(move || cb(Ok(Vec::new())));
            return;
        }
        *self.0.want.borrow_mut() = Some(BodyWant {
            limit,
            cb: Some(Box::new(cb)),
            acc: Vec::new(),
        });
        self.0.wake.notify_one();
    }

    fn wanted(&self) -> bool {
        self.0.want.borrow().is_some()
    }

    fn deliver(&self, data: &[u8]) {
        let cb = {
            let mut w = self.0.want.borrow_mut();
            let Some(w) = w.as_mut() else {
                return;
            };
            if w.cb.is_none() {
                return; // reported already: the rest is discarded
            }
            w.acc.extend_from_slice(data);
            if w.acc.len() > w.limit {
                w.acc = Vec::new();
                w.cb.take().map(|cb| (cb, Err(BodyError::TooLarge)))
            } else {
                None
            }
        };
        if let Some((cb, r)) = cb {
            evloop::run_callback(move || cb(r));
        }
    }

    fn finish(&self) {
        let cb = {
            let mut w = self.0.want.borrow_mut();
            let Some(w) = w.as_mut() else {
                return;
            };
            let acc = std::mem::take(&mut w.acc);
            w.cb.take().map(|cb| (cb, Ok(acc)))
        };
        if let Some((cb, r)) = cb {
            evloop::run_callback(move || cb(r));
        }
    }

    fn abort(&self) {
        let cb = {
            let mut w = self.0.want.borrow_mut();
            w.as_mut()
                .and_then(|w| w.cb.take())
                .map(|cb| (cb, Err(BodyError::Aborted)))
        };
        if let Some((cb, r)) = cb {
            evloop::run_callback(move || cb(r));
        }
    }
}

impl Request {
    /// `req.headers[name]` (name lower-case): the first value of a header Node keeps one of, else all joined with ", ".
    pub fn header(&self, name: &str) -> Option<String> {
        let mut all = self
            .headers
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v);
        let first = all.next()?;
        if FIRST_WINS.contains(&name) {
            return Some(first.clone());
        }
        let mut out = first.clone();
        for v in all {
            out.push_str(", ");
            out.push_str(v);
        }
        Some(out)
    }
}

struct Outgoing {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<Bytes>,
    /// An empty chunked body (`res.end()` after `writeHead` without Content-Length).
    chunked_empty: bool,
}

struct ResInner {
    status: Cell<u16>,
    headers_sent: Cell<bool>,
    outgoing: RefCell<Option<Outgoing>>,
    sent: Notify,
    finished: Cell<bool>,
    closed: Cell<bool>,
    finish_cbs: RefCell<Vec<Box<dyn FnOnce()>>>,
    close_cbs: RefCell<Vec<Box<dyn FnOnce()>>>,
    destroy: Cell<bool>,
    destroy_notify: Notify,
    /// The connection stays open after this response (a `Connection: close` header of the handler clears it).
    keep_alive: Cell<bool>,
    keep_alive_ms: u64,
    /// The request was HTTP/1.1 (a streaming response without `Content-Length` is chunked).
    http11: bool,
    streaming: Cell<bool>,
    stream_wake: Notify,
    st: RefCell<Stream>,
}

/// Write state of a streaming response (see the module documentation).
#[derive(Default)]
struct Stream {
    head: Option<Outgoing>,
    chunked: bool,
    /// `res.writableLength`.
    wlen: usize,
    pending: Vec<Bytes>,
    pending_len: usize,
    /// A write request is on its way to the socket (its bytes count in `wlen` until it is written).
    inflight: bool,
    /// `res.end()` was called.
    ended: bool,
    /// `res[kNeedDrain]`.
    need_drain: bool,
    drain_cbs: Vec<Rc<dyn Fn()>>,
}

thread_local! {
    static LIVE_RESPONSES: Cell<usize> = const { Cell::new(0) };
}

/// Number of response objects alive on this thread (a leak check for tests: a response that has ended must be dropped).
pub fn live_responses() -> usize {
    LIVE_RESPONSES.with(Cell::get)
}

impl Drop for ResInner {
    fn drop(&mut self) {
        LIVE_RESPONSES.with(|n| n.set(n.get() - 1));
    }
}

/// `RE_CONN_CLOSE = /(?:^|\W)close(?:$|\W)/i` over the handler's `Connection` header.
fn connection_close(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("connection"))
        .any(|(_, v)| {
            let l = v.to_ascii_lowercase();
            let b = l.as_bytes();
            let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
            (0..b.len().saturating_sub(4)).any(|i| {
                &b[i..i + 5] == b"close"
                    && (i == 0 || !word(b[i - 1]))
                    && (i + 5 == b.len() || !word(b[i + 5]))
            })
        })
}

/// `ServerResponse` for the handler: `send` is `writeHead` + `end` in one call; `write_head` + `write` + `end` stream.
#[derive(Clone)]
pub struct ResponseHandle(Rc<ResInner>);

/// A reference to a response that does not keep it alive: for a callback that is registered on the response and refers back
/// to it (a strong reference there would be a cycle).
#[derive(Clone)]
pub struct WeakResponse(Weak<ResInner>);

impl WeakResponse {
    pub fn upgrade(&self) -> Option<ResponseHandle> {
        self.0.upgrade().map(ResponseHandle)
    }
}

impl ResponseHandle {
    pub fn downgrade(&self) -> WeakResponse {
        WeakResponse(Rc::downgrade(&self.0))
    }

    fn new(keep_alive: bool, keep_alive_ms: u64, http11: bool) -> ResponseHandle {
        LIVE_RESPONSES.with(|n| n.set(n.get() + 1));
        ResponseHandle(Rc::new(ResInner {
            keep_alive: Cell::new(keep_alive),
            keep_alive_ms,
            http11,
            streaming: Cell::new(false),
            stream_wake: Notify::new(),
            st: RefCell::new(Stream::default()),
            status: Cell::new(200),
            headers_sent: Cell::new(false),
            outgoing: RefCell::new(None),
            sent: Notify::new(),
            finished: Cell::new(false),
            closed: Cell::new(false),
            finish_cbs: RefCell::new(Vec::new()),
            close_cbs: RefCell::new(Vec::new()),
            destroy: Cell::new(false),
            destroy_notify: Notify::new(),
        }))
    }

    /// Sends the response (status, headers, body parts); later calls are ignored. The body parts are written as they
    /// are, without a copy.
    pub fn send(&self, status: u16, headers: Vec<(String, String)>, body: Vec<Bytes>) {
        self.send_inner(Outgoing {
            status,
            headers,
            body,
            chunked_empty: false,
        });
    }

    fn send_inner(&self, o: Outgoing) {
        if self.0.headers_sent.get() {
            return;
        }
        if connection_close(&o.headers) {
            self.0.keep_alive.set(false);
        }
        self.0.status.set(o.status);
        self.0.headers_sent.set(true);
        // `res.end(body)`: `writableEnded` is true from here on
        self.0.st.borrow_mut().ended = true;
        *self.0.outgoing.borrow_mut() = Some(o);
        self.0.sent.notify_one();
    }

    /// `res.writeHead(status, headers)` of a streaming response: nothing is sent until the first `write` or `end`.
    /// The body is chunked (HTTP/1.1; otherwise the connection closes at the end).
    pub fn write_head(&self, status: u16, headers: Vec<(String, String)>) {
        if self.0.headers_sent.get() {
            return;
        }
        if connection_close(&headers) {
            self.0.keep_alive.set(false);
        }
        let chunked = self.0.http11
            && !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        if !chunked {
            self.0.keep_alive.set(false);
        }
        self.0.status.set(status);
        self.0.headers_sent.set(true);
        self.0.streaming.set(true);
        let mut st = self.0.st.borrow_mut();
        st.chunked = chunked;
        st.head = Some(Outgoing {
            status,
            headers,
            body: Vec::new(),
            chunked_empty: chunked,
        });
    }

    fn queue_parts(&self, st: &mut Stream, mut parts: Vec<Bytes>) {
        if let Some(h) = st.head.take() {
            parts.insert(
                0,
                Bytes::from(serialize_head(
                    &h,
                    self.0.keep_alive.get(),
                    self.0.keep_alive_ms,
                )),
            );
        }
        let total: usize = parts.iter().map(Bytes::len).sum();
        st.wlen += total;
        st.pending_len += total;
        st.pending.extend(parts);
    }

    /// `res.write(data)`: queues the chunk (the head goes out with the first one). Returns false when
    /// `writableLength` has reached the high-water mark (wait for `drain`), and when the response cannot be written.
    pub fn write(&self, data: Bytes) -> bool {
        if !self.0.streaming.get() || self.destroyed() {
            return false;
        }
        let ret = {
            let mut st = self.0.st.borrow_mut();
            if st.ended {
                return false;
            }
            if data.is_empty() && st.head.is_none() {
                return true;
            }
            let parts = if data.is_empty() {
                Vec::new()
            } else if st.chunked {
                vec![
                    Bytes::from(format!("{:x}\r\n", data.len())),
                    data,
                    Bytes::from_static(b"\r\n"),
                ]
            } else {
                vec![data]
            };
            self.queue_parts(&mut st, parts);
            let ret = st.wlen < DEFAULT_HIGH_WATER_MARK;
            if !ret {
                st.need_drain = true;
            }
            ret
        };
        self.0.stream_wake.notify_one();
        ret
    }

    /// `res.end()` of a streaming response: the head when nothing was written, the terminating chunk.
    pub fn end(&self) {
        if !self.0.streaming.get() || self.destroyed() {
            return;
        }
        {
            let mut st = self.0.st.borrow_mut();
            if st.ended {
                return;
            }
            let parts = if st.chunked {
                vec![Bytes::from_static(b"0\r\n\r\n")]
            } else {
                Vec::new()
            };
            self.queue_parts(&mut st, parts);
            st.ended = true;
        }
        self.0.stream_wake.notify_one();
    }

    /// Moves the buffered bytes to a write request unless one is in flight.
    fn take_batch(&self) -> Option<(Vec<Bytes>, usize)> {
        let mut st = self.0.st.borrow_mut();
        if st.inflight || st.pending.is_empty() {
            return None;
        }
        st.inflight = true;
        let total = std::mem::take(&mut st.pending_len);
        Some((std::mem::take(&mut st.pending), total))
    }

    /// The write request of `total` bytes is written.
    fn batch_done(&self, total: usize) {
        let drain = {
            let mut st = self.0.st.borrow_mut();
            st.inflight = false;
            st.wlen -= total;
            st.wlen == 0 && st.need_drain && !st.ended
        };
        if drain {
            let me = self.clone();
            evloop::queue_microtask(move || me.emit_drain());
        }
    }

    fn emit_drain(&self) {
        let cbs = {
            let mut st = self.0.st.borrow_mut();
            if self.destroyed() || st.ended || st.wlen != 0 || !st.need_drain {
                return;
            }
            st.need_drain = false;
            st.drain_cbs.clone()
        };
        for f in cbs {
            f();
        }
    }

    /// `end()` was called and everything was written.
    fn stream_done(&self) -> bool {
        let st = self.0.st.borrow();
        st.ended && !st.inflight && st.pending.is_empty()
    }

    /// `res.writableLength` (0 once the response is destroyed).
    pub fn writable_length(&self) -> usize {
        if self.destroyed() {
            return 0;
        }
        self.0.st.borrow().wlen
    }

    /// `res.writableNeedDrain`.
    pub fn writable_need_drain(&self) -> bool {
        !self.destroyed() && !self.0.st.borrow().ended && self.0.st.borrow().need_drain
    }

    /// `res.writableEnded`.
    pub fn writable_ended(&self) -> bool {
        self.0.st.borrow().ended
    }

    /// `res.destroyed`.
    pub fn destroyed(&self) -> bool {
        self.0.destroy.get() || self.0.closed.get()
    }

    /// `res.on("drain", f)`.
    pub fn on_drain(&self, f: impl Fn() + 'static) {
        if self.destroyed() {
            return; // no `drain` follows a destroyed response; the callback would only be kept alive
        }
        self.0.st.borrow_mut().drain_cbs.push(Rc::new(f));
    }

    /// `res.headersSent`.
    pub fn headers_sent(&self) -> bool {
        self.0.headers_sent.get()
    }

    /// `res.statusCode` (200 until a response is sent).
    pub fn status_code(&self) -> u16 {
        self.0.status.get()
    }

    /// `res.once("finish", f)`: the response was handed to the socket. Runs at once when it already was.
    pub fn on_finish(&self, f: impl FnOnce() + 'static) {
        if self.0.finished.get() {
            evloop::run_callback(f);
        } else if !self.0.closed.get() {
            self.0.finish_cbs.borrow_mut().push(Box::new(f));
        } // closed without `finish`: it never fires
    }

    /// `res.once("close", f)`: the response completed or the connection ended before. Runs at once when it already did.
    pub fn on_close(&self, f: impl FnOnce() + 'static) {
        if self.0.closed.get() {
            evloop::run_callback(f);
        } else {
            self.0.close_cbs.borrow_mut().push(Box::new(f));
        }
    }

    /// `res.destroy()`: closes the connection.
    pub fn destroy(&self) {
        self.0.destroy.set(true);
        let drain_cbs = {
            let mut st = self.0.st.borrow_mut();
            st.pending.clear();
            st.pending_len = 0;
            st.wlen = 0;
            std::mem::take(&mut st.drain_cbs)
        };
        drop(drain_cbs); // `drain` cannot follow (`emit_drain` ignores a destroyed response)
        self.0.destroy_notify.notify_one();
    }

    fn fire_finish(&self) {
        if self.0.finished.replace(true) {
            return;
        }
        let cbs = std::mem::take(&mut *self.0.finish_cbs.borrow_mut());
        for f in cbs {
            evloop::run_callback(f);
        }
    }

    /// `close`: the response is over, with or without `finish`. The listeners of an emitter that cannot emit again are
    /// dropped (a callback that holds the response or its owner would otherwise keep it alive for ever): `finish` that did
    /// not happen, `drain`, and the `close` listeners after they ran.
    fn fire_close(&self) {
        if self.0.closed.replace(true) {
            return;
        }
        let close_cbs = std::mem::take(&mut *self.0.close_cbs.borrow_mut());
        let finish_cbs = std::mem::take(&mut *self.0.finish_cbs.borrow_mut());
        let drain_cbs = std::mem::take(&mut self.0.st.borrow_mut().drain_cbs);
        for f in close_cbs {
            evloop::run_callback(f);
        }
        drop((finish_cbs, drain_cbs));
    }
}

/// The request handler (`'request'` event).
pub type Handler = Rc<dyn Fn(Request, ResponseHandle)>;

/// `http.STATUS_CODES[code] || "unknown"` (the reason phrase of Node's `writeHead`). The table is Node's, compiled in from
/// `tests/vectors/status_codes.json` (written by `tools/vectors/gen.mjs`).
pub fn status_text(code: u16) -> &'static str {
    static TABLE: OnceLock<Vec<(u16, String)>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let v: serde_json::Value = serde_json::from_str(STATUS_CODES_JSON)
            .expect("tests/vectors/status_codes.json is valid JSON");
        v["codes"]
            .as_array()
            .expect("codes is an array")
            .iter()
            .map(|e| {
                (
                    e["code"].as_u64().expect("code") as u16,
                    e["reason"].as_str().expect("reason").to_string(),
                )
            })
            .collect()
    });
    table
        .iter()
        .find(|(c, _)| *c == code)
        .map_or("unknown", |(_, r)| r.as_str())
}

const STATUS_CODES_JSON: &str = include_str!("../../tests/vectors/status_codes.json");

/// `utcDate()`: `Fri, 04 Dec 2026 08:14:55 GMT`.
pub fn http_date(ms: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT",
        DAYS[(days + 4).rem_euclid(7) as usize],
        MONTHS[(month - 1) as usize],
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
    )
}

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

// ------------------------------------------------------------------------------------------------ request head parser

#[derive(Debug, PartialEq, Eq)]
enum HeadError {
    /// `HPE_HEADER_OVERFLOW`: 431.
    Overflow,
    /// Every other parse error: 400.
    Bad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    None,
    Length(u64),
    Chunked,
    /// A `Transfer-Encoding` that does not end in `chunked`: read until the client closes.
    UntilEof,
}

struct Head {
    req: Request,
    body: BodyKind,
    /// `llhttp_should_keep_alive`.
    keep_alive: bool,
}

fn is_tchar(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
}

fn is_url_char(c: u8) -> bool {
    (0x21..=0x7e).contains(&c)
}

fn is_value_char(c: u8) -> bool {
    c == b'\t' || (0x20..=0x7e).contains(&c) || c >= 0x80
}

fn tokens(v: &str) -> impl Iterator<Item = String> + '_ {
    v.split(',').map(|t| t.trim().to_ascii_lowercase())
}

/// Position of the first byte of the message (leading CR / LF skipped).
fn message_start(buf: &[u8]) -> Option<usize> {
    buf.iter().position(|&c| c != b'\r' && c != b'\n')
}

/// Parses a request head at the start of `buf`; errors are found in stream order, also in an incomplete head.
/// `Ok(None)`: more bytes are needed.
fn parse_head(buf: &[u8]) -> Result<Option<(Head, usize)>, HeadError> {
    parse_head_runs(buf, &mut Vec::new())
}

/// Removes the byte ranges `runs` (ascending, disjoint) from `buf` in one pass.
fn drop_runs(buf: &mut Vec<u8>, runs: &[(usize, usize)]) {
    if runs.is_empty() {
        return;
    }
    let (mut w, mut r) = (0, 0);
    for &(a, b) in runs {
        buf.copy_within(r..a, w);
        w += a - r;
        r = b;
    }
    let len = buf.len();
    buf.copy_within(r..len, w);
    buf.truncate(w + (len - r));
}

/// `parse_head` that also tells which bytes of `buf` carry no information: CR / LF before the request line, and all but the
/// first byte of every run of spaces after the method, after the URL and after the `:` of a header (llhttp skips them and
/// does not count them toward `maxHeaderSize`, so they are unbounded in Node too; dropping them from the buffer when the head
/// is incomplete keeps the buffer, and the work of parsing it again after every read, bounded by the header size limit).
/// The ranges are in `runs` (ascending) and valid when the result is `Ok(None)`.
fn parse_head_runs(
    buf: &[u8],
    runs: &mut Vec<(usize, usize)>,
) -> Result<Option<(Head, usize)>, HeadError> {
    let n = buf.len();
    let start = message_start(buf).unwrap_or(n);
    if start > 0 {
        runs.push((0, start));
    }
    if start >= n {
        return Ok(None);
    }
    // Skips a run of `ws` bytes at `p` (a run of 2 or more is recorded for dropping).
    let skip = |p: &mut usize, tab: bool, runs: &mut Vec<(usize, usize)>| {
        let from = *p;
        while *p < n && (buf[*p] == b' ' || (tab && buf[*p] == b'\t')) {
            *p += 1;
        }
        if *p - from > 1 {
            runs.push((from + 1, *p));
        }
    };
    let mut nread = 0usize; // URL + header names + header values
    macro_rules! count {
        () => {{
            nread += 1;
            if nread >= MAX_HEADER_SIZE {
                return Err(HeadError::Overflow);
            }
        }};
    }
    let mut p = start;
    // method
    while p >= n || buf[p] != b' ' {
        if p >= n {
            return Ok(None);
        }
        let prefix = &buf[start..=p];
        if !METHODS.iter().any(|m| m.as_bytes().starts_with(prefix)) {
            return Err(HeadError::Bad);
        }
        p += 1;
    }
    let method = String::from_utf8_lossy(&buf[start..p]).to_string();
    if !METHODS.contains(&method.as_str()) {
        return Err(HeadError::Bad);
    }
    skip(&mut p, false, runs);
    if p >= n {
        return Ok(None);
    }
    // URL: `/...`, `*`, or `scheme://...`
    let url_start = p;
    let connect = method == "CONNECT";
    let c0 = buf[p];
    if c0.is_ascii_alphabetic() && !connect {
        let mut q = p;
        while q < n && (buf[q].is_ascii_alphanumeric() || b"+-.".contains(&buf[q])) {
            q += 1;
        }
        for (k, want) in [(0usize, b':'), (1, b'/'), (2, b'/')] {
            if q + k >= n {
                // incomplete: what is there is fine so far
                return Ok(None);
            }
            if buf[q + k] != want {
                return Err(HeadError::Bad);
            }
        }
        if q + 3 >= n {
            return Ok(None);
        }
        if !is_url_char(buf[q + 3]) {
            return Err(HeadError::Bad);
        }
    } else if !(c0 == b'/' || c0 == b'*' || (connect && c0.is_ascii_alphanumeric())) {
        return Err(HeadError::Bad);
    }
    while p < n && is_url_char(buf[p]) {
        count!();
        p += 1;
    }
    if p >= n {
        return Ok(None);
    }
    let url = buf[url_start..p]
        .iter()
        .map(|&b| b as char)
        .collect::<String>();
    // version
    let version: (u8, u8);
    match buf[p] {
        b'\r' => {
            if p + 1 >= n {
                return Ok(None);
            }
            if buf[p + 1] != b'\n' {
                return Err(HeadError::Bad);
            }
            p += 2;
            version = (0, 9);
        }
        b' ' => {
            skip(&mut p, false, runs);
            let want = b"HTTP/d.d\r\n";
            for (k, w) in want.iter().enumerate() {
                if p + k >= n {
                    return Ok(None);
                }
                let c = buf[p + k];
                let ok = match *w {
                    b'd' => c.is_ascii_digit(),
                    w => c == w,
                };
                if !ok {
                    return Err(HeadError::Bad);
                }
            }
            version = (buf[p + 5] - b'0', buf[p + 7] - b'0');
            if !matches!(version, (0, 9) | (1, 0) | (1, 1) | (2, 0)) {
                return Err(HeadError::Bad);
            }
            p += want.len();
        }
        _ => return Err(HeadError::Bad),
    }
    // header fields
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        if p >= n {
            return Ok(None);
        }
        if buf[p] == b'\r' {
            if p + 1 >= n {
                return Ok(None);
            }
            if buf[p + 1] != b'\n' {
                return Err(HeadError::Bad);
            }
            p += 2;
            break;
        }
        // name
        let name_start = p;
        while p >= n || buf[p] != b':' {
            if p >= n {
                return Ok(None);
            }
            if !is_tchar(buf[p]) {
                return Err(HeadError::Bad);
            }
            count!();
            p += 1;
        }
        if p == name_start {
            return Err(HeadError::Bad);
        }
        let name = buf[name_start..p]
            .iter()
            .map(|&b| (b as char).to_ascii_lowercase())
            .collect::<String>();
        p += 1;
        skip(&mut p, true, runs);
        let value_start = p;
        while p >= n || buf[p] != b'\r' {
            if p >= n {
                return Ok(None);
            }
            if !is_value_char(buf[p]) {
                return Err(HeadError::Bad);
            }
            count!();
            p += 1;
        }
        if p + 1 >= n {
            return Ok(None);
        }
        if buf[p + 1] != b'\n' {
            return Err(HeadError::Bad);
        }
        let mut value_end = p;
        while value_end > value_start && (buf[value_end - 1] == b' ' || buf[value_end - 1] == b'\t')
        {
            value_end -= 1;
        }
        let value = buf[value_start..value_end]
            .iter()
            .map(|&b| b as char)
            .collect::<String>();
        p += 2;
        if p >= n {
            return Ok(None);
        }
        if buf[p] == b' ' || buf[p] == b'\t' {
            return Err(HeadError::Bad); // obs-fold
        }
        headers.push((name, value));
        if headers.len() > MAX_HEADER_FIELDS {
            return Err(HeadError::Overflow);
        }
    }
    // message framing
    let mut content_length: Option<u64> = None;
    let mut te: Option<String> = None;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    for (k, v) in &headers {
        match k.as_str() {
            "content-length" => {
                if content_length.is_some()
                    || v.is_empty()
                    || !v.bytes().all(|c| c.is_ascii_digit())
                {
                    return Err(HeadError::Bad);
                }
                content_length = Some(v.parse::<u64>().map_err(|_| HeadError::Bad)?);
            }
            "transfer-encoding" => {
                te = Some(match te {
                    Some(prev) => format!("{prev}, {v}"),
                    None => v.clone(),
                })
            }
            "connection" => {
                for t in tokens(v) {
                    match t.as_str() {
                        "close" => conn_close = true,
                        "keep-alive" => conn_keep_alive = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if content_length.is_some() && te.is_some() {
        return Err(HeadError::Bad);
    }
    let body = match (&te, content_length) {
        (Some(t), _) => {
            if tokens(t).last().as_deref() == Some("chunked") {
                BodyKind::Chunked
            } else {
                BodyKind::UntilEof
            }
        }
        (None, Some(0)) | (None, None) => BodyKind::None,
        (None, Some(l)) => BodyKind::Length(l),
    };
    let keep_alive = if version.0 > 0 && version.1 > 0 {
        !conn_close
    } else {
        conn_keep_alive && !conn_close
    };
    Ok(Some((
        Head {
            req: Request {
                method,
                url,
                version,
                remote_address: String::new(),
                body: ReqBody::new(body != BodyKind::None),
                headers,
            },
            body,
            keep_alive,
        },
        p,
    )))
}

// ------------------------------------------------------------------------------------------------ chunked body skipper

/// Incremental decoder that only validates and skips a chunked body. `Err(())`: malformed.
#[derive(Default)]
struct ChunkSkipper {
    state: ChunkState,
    size: u64,
    digits: usize,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum ChunkState {
    #[default]
    Size,
    Ext,
    SizeLf,
    Data,
    DataCr,
    DataLf,
    TrailerStart,
    TrailerLine,
    TrailerLf,
    EndLf,
    Done,
}

impl ChunkSkipper {
    /// Consumes bytes of `buf`; returns how many were used and whether the body is complete.
    fn feed(&mut self, buf: &[u8], mut out: Option<&mut Vec<u8>>) -> Result<(usize, bool), ()> {
        let mut i = 0;
        while i < buf.len() {
            let c = buf[i];
            match self.state {
                ChunkState::Size => {
                    if let Some(d) = (c as char).to_digit(16) {
                        self.digits += 1;
                        if self.digits > 16 {
                            return Err(());
                        }
                        self.size = self.size * 16 + u64::from(d);
                    } else if self.digits == 0 {
                        return Err(());
                    } else if c == b';' {
                        self.state = ChunkState::Ext;
                    } else if c == b'\r' {
                        self.state = ChunkState::SizeLf;
                    } else {
                        return Err(());
                    }
                    i += 1;
                }
                ChunkState::Ext => {
                    if c == b'\r' {
                        self.state = ChunkState::SizeLf;
                    } else if c == b'\n' || !is_value_char(c) {
                        return Err(());
                    }
                    i += 1;
                }
                ChunkState::SizeLf => {
                    if c != b'\n' {
                        return Err(());
                    }
                    i += 1;
                    self.digits = 0;
                    self.state = if self.size == 0 {
                        ChunkState::TrailerStart
                    } else {
                        ChunkState::Data
                    };
                }
                ChunkState::Data => {
                    let take = ((buf.len() - i) as u64).min(self.size) as usize;
                    if let Some(o) = out.as_deref_mut() {
                        o.extend_from_slice(&buf[i..i + take]);
                    }
                    i += take;
                    self.size -= take as u64;
                    if self.size == 0 {
                        self.state = ChunkState::DataCr;
                    }
                }
                ChunkState::DataCr => {
                    if c != b'\r' {
                        return Err(());
                    }
                    self.state = ChunkState::DataLf;
                    i += 1;
                }
                ChunkState::DataLf => {
                    if c != b'\n' {
                        return Err(());
                    }
                    self.state = ChunkState::Size;
                    i += 1;
                }
                ChunkState::TrailerStart => {
                    if c == b'\r' {
                        self.state = ChunkState::EndLf;
                    } else {
                        self.state = ChunkState::TrailerLine;
                        continue;
                    }
                    i += 1;
                }
                ChunkState::TrailerLine => {
                    if c == b'\r' {
                        self.state = ChunkState::TrailerLf;
                    } else if !is_value_char(c) {
                        return Err(());
                    }
                    i += 1;
                }
                ChunkState::TrailerLf => {
                    if c != b'\n' {
                        return Err(());
                    }
                    self.state = ChunkState::TrailerStart;
                    i += 1;
                }
                ChunkState::EndLf => {
                    if c != b'\n' {
                        return Err(());
                    }
                    self.state = ChunkState::Done;
                    return Ok((i + 1, true));
                }
                ChunkState::Done => return Ok((i, true)),
            }
        }
        Ok((i, self.state == ChunkState::Done))
    }
}

// ------------------------------------------------------------------------------------------------ server

struct Conn {
    /// Completed at least one message, no byte of the next one, no response pending (`closeIdleConnections`).
    idle: Cell<bool>,
    /// Start of the message being received (head and body); a fresh connection counts as one from its creation.
    msg_start: Cell<Option<Instant>>,
    /// The head of that message is complete.
    head_done: Cell<bool>,
    kill: Notify,
    expire: Notify,
    remote: String,
}

/// The listener-independent part of an HTTP server: the connection registry and the per-connection state machine.
pub struct H1Server {
    handler: Handler,
    opts: H1Options,
    conns: RefCell<HashMap<u64, Rc<Conn>>>,
    next_id: Cell<u64>,
    empty: Notify,
}

impl H1Server {
    /// Creates the server and starts its periodic timeout check (inside a `LocalSet`).
    pub fn new(handler: Handler, opts: H1Options) -> Rc<H1Server> {
        let srv = Rc::new(H1Server {
            handler,
            opts,
            conns: RefCell::new(HashMap::new()),
            next_id: Cell::new(0),
            empty: Notify::new(),
        });
        let w = Rc::downgrade(&srv);
        let interval = Duration::from_millis(srv.opts.check_interval_ms);
        let first = interval + Duration::from_millis(CHECK_DRIFT_MS);
        tokio::task::spawn_local(async move {
            let mut at = Instant::now() + first;
            loop {
                tokio::time::sleep_until(at).await;
                let Some(s) = Weak::upgrade(&w) else {
                    return;
                };
                s.check_timeouts();
                at += interval;
            }
        });
        srv
    }

    fn check_timeouts(&self) {
        let now = Instant::now();
        let conns: Vec<Rc<Conn>> = self.conns.borrow().values().cloned().collect();
        for c in conns {
            let Some(start) = c.msg_start.get() else {
                continue;
            };
            let age = now.saturating_duration_since(start).as_millis() as u64;
            let limit = if c.head_done.get() {
                self.opts.request_timeout_ms
            } else {
                self.opts.headers_timeout_ms
            };
            if age > limit || age > self.opts.request_timeout_ms {
                c.expire.notify_one();
            }
        }
    }

    pub fn connection_count(&self) -> usize {
        self.conns.borrow().len()
    }

    /// Resolves when no connection is open.
    pub async fn wait_no_connections(&self) {
        loop {
            let n = self.empty.notified();
            if self.conns.borrow().is_empty() {
                return;
            }
            n.await;
        }
    }

    /// `server.closeIdleConnections()`.
    pub fn close_idle_connections(&self) {
        for c in self.conns.borrow().values() {
            if c.idle.get() {
                c.kill.notify_one();
            }
        }
    }

    /// `server.closeAllConnections()`.
    pub fn close_all_connections(&self) {
        for c in self.conns.borrow().values() {
            c.kill.notify_one();
        }
    }

    /// Serves one accepted (and, for HTTPS, handshaken) connection on a local task.
    pub fn serve<S>(self: &Rc<Self>, io: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + 'static,
    {
        self.serve_from(io, String::new());
    }

    /// As `serve`, with the peer address (`req.socket.remoteAddress`).
    pub fn serve_from<S>(self: &Rc<Self>, io: S, remote: String)
    where
        S: AsyncRead + AsyncWrite + Unpin + 'static,
    {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let conn = Rc::new(Conn {
            idle: Cell::new(false),
            msg_start: Cell::new(Some(Instant::now())),
            head_done: Cell::new(false),
            kill: Notify::new(),
            expire: Notify::new(),
            remote,
        });
        self.conns.borrow_mut().insert(id, Rc::clone(&conn));
        let srv = Rc::clone(self);
        tokio::task::spawn_local(async move {
            run_conn(&srv, &conn, io).await;
            let mut c = srv.conns.borrow_mut();
            c.remove(&id);
            if c.is_empty() {
                srv.empty.notify_waiters();
            }
        });
    }
}

enum End {
    /// Destroy the socket now.
    Destroy,
    /// Flush, send FIN, drain for a while.
    Linger,
}

fn serialize_head(o: &Outgoing, keep_alive: bool, keep_alive_ms: u64) -> Vec<u8> {
    let mut h = Vec::with_capacity(256);
    h.extend_from_slice(format!("HTTP/1.1 {} {}\r\n", o.status, status_text(o.status)).as_bytes());
    let mut has_date = false;
    let mut has_connection = false;
    for (k, v) in &o.headers {
        if k.eq_ignore_ascii_case("date") {
            has_date = true;
        }
        if k.eq_ignore_ascii_case("connection") {
            has_connection = true;
        }
        h.extend_from_slice(k.as_bytes());
        h.extend_from_slice(b": ");
        h.extend_from_slice(v.as_bytes());
        h.extend_from_slice(b"\r\n");
    }
    if !has_date {
        h.extend_from_slice(format!("Date: {}\r\n", http_date(now_epoch_ms())).as_bytes());
    }
    // A `Connection` header set by the handler is kept as it is (Node: `_last` / `_connection` is already known).
    if has_connection {
    } else if keep_alive {
        h.extend_from_slice(b"Connection: keep-alive\r\n");
        h.extend_from_slice(format!("Keep-Alive: timeout={}\r\n", keep_alive_ms / 1000).as_bytes());
    } else {
        h.extend_from_slice(b"Connection: close\r\n");
    }
    if o.chunked_empty {
        h.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    }
    h.extend_from_slice(b"\r\n");
    h
}

/// Writes all slices (vectored, no concatenation).
async fn write_all_vectored<W: AsyncWrite + Unpin>(
    io: &mut W,
    parts: &[Bytes],
) -> std::io::Result<()> {
    let mut slices: Vec<IoSlice> = parts
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| IoSlice::new(p))
        .collect();
    let mut rest: &mut [IoSlice] = &mut slices;
    while !rest.is_empty() {
        let n = io.write_vectored(rest).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        IoSlice::advance_slices(&mut rest, n);
    }
    io.flush().await
}

/// Reason-only response of the parse-error path: `HTTP/1.1 <code> <reason>\r\nConnection: close\r\n\r\n`.
fn bare_error(code: u16) -> Bytes {
    Bytes::from(format!(
        "HTTP/1.1 {code} {}\r\nConnection: close\r\n\r\n",
        status_text(code)
    ))
}

async fn run_conn<S>(srv: &Rc<H1Server>, conn: &Rc<Conn>, mut io: S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let end = conn_loop(srv, conn, &mut io).await;
    if let End::Linger = end {
        let _ = io.shutdown().await;
        let deadline = Instant::now() + LINGER;
        let mut tmp = [0u8; 4096];
        loop {
            tokio::select! {
                biased;
                _ = conn.kill.notified() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                r = io.read(&mut tmp) => match r { Ok(0) | Err(_) => break, Ok(_) => {} },
            }
        }
    }
}

async fn conn_loop<S>(srv: &Rc<H1Server>, conn: &Rc<Conn>, io: &mut S) -> End
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let keep_alive_ms = srv.opts.keep_alive_ms;
    let idle_ms = keep_alive_ms + KEEP_ALIVE_BUFFER_MS;
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = vec![0u8; 32 * 1024];
    let mut served = false; // a message completed on this connection
    let mut ka_armed: Option<Instant> = None; // keep-alive idle deadline, reset by data
    loop {
        // ---------------------------------------------------------------- request head
        conn.idle.set(served && message_start(&buf).is_none());
        // Node parses a socket chunk in one go: a parse error in the data that came with the previous request (same chunk)
        // happens while that request's response is in flight with its head already sent (`_httpMessage._headerSent`), so it
        // is not answered; one in a later chunk finds no response in flight and is answered with 400 / 431.
        let mut same_chunk = served;
        let head = loop {
            let mut runs = Vec::new();
            match parse_head_runs(&buf, &mut runs) {
                Ok(Some((head, used))) => {
                    buf.drain(..used);
                    break head;
                }
                Err(e) => {
                    if same_chunk {
                        return End::Destroy;
                    }
                    let code = if e == HeadError::Overflow { 431 } else { 400 };
                    return reject(io, code).await;
                }
                Ok(None) => {
                    same_chunk = false;
                    // The buffer keeps only what the head needs (CR / LF and runs of blanks are dropped as consumed).
                    drop_runs(&mut buf, &runs);
                }
            }
            let sleep = async {
                match ka_armed {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = conn.kill.notified() => return End::Destroy,
                _ = conn.expire.notified() => return reject(io, 408).await,
                _ = sleep => return End::Destroy,
                r = io.read(&mut tmp) => match r {
                    Ok(0) | Err(_) => return End::Destroy,
                    Ok(k) => {
                        buf.extend_from_slice(&tmp[..k]);
                        if ka_armed.is_some() {
                            ka_armed = Some(Instant::now() + Duration::from_millis(idle_ms));
                        }
                        if message_start(&buf).is_some() {
                            conn.idle.set(false);
                            if conn.msg_start.get().is_none() {
                                conn.msg_start.set(Some(Instant::now()));
                            }
                        }
                    }
                },
            }
        };
        conn.idle.set(false);
        conn.head_done.set(true);
        if head.body == BodyKind::None {
            message_complete(conn); // llhttp: `on_message_complete` ends the request timeout with the head
        }
        let req = head.req;
        let mut keep_alive = head.keep_alive;
        if req.method == "CONNECT" {
            return End::Destroy;
        }
        let is_head = req.method == "HEAD";
        // ---------------------------------------------------------------- Node's own request checks
        let mut builtin: Option<Outgoing> = None;
        if req.version == (1, 1) && req.header("host").is_none() {
            keep_alive = false;
            builtin = Some(Outgoing {
                status: 400,
                headers: vec![("Connection".into(), "close".into())],
                body: Vec::new(),
                chunked_empty: true,
            });
        } else if req.version == (1, 1) {
            if let Some(expect) = req.header("expect") {
                if has_100_continue(&expect) {
                    let r = tokio::select! {
                        biased;
                        _ = conn.kill.notified() => return End::Destroy,
                        r = io.write_all(b"HTTP/1.1 100 Continue\r\n\r\n") => r,
                    };
                    if r.is_err() {
                        return End::Destroy;
                    }
                } else {
                    builtin = Some(Outgoing {
                        status: 417,
                        headers: Vec::new(),
                        body: Vec::new(),
                        chunked_empty: true,
                    });
                }
            }
        }
        // ---------------------------------------------------------------- handler
        let res = ResponseHandle::new(keep_alive, keep_alive_ms, req.version == (1, 1));
        let body = req.body.clone();
        let mut prog = match head.body {
            BodyKind::None => Prog::Done,
            BodyKind::Length(n) => Prog::Length(n),
            BodyKind::Chunked => Prog::Chunked(ChunkSkipper::default()),
            BodyKind::UntilEof => Prog::UntilEof,
        };
        match builtin {
            Some(o) => res.send_inner(o),
            None => {
                let h = Rc::clone(&srv.handler);
                let mut rq = req;
                rq.remote_address = conn.remote.clone();
                let rs = res.clone();
                evloop::run_callback(move || h(rq, rs));
            }
        }
        loop {
            if body.wanted() && feed_body(&mut prog, &mut buf, &body).is_err() {
                body.abort();
                res.fire_close();
                return End::Destroy;
            }
            if matches!(prog, Prog::Done) {
                message_complete(conn);
            }
            if res.0.outgoing.borrow().is_some() || res.0.streaming.get() || res.0.destroy.get() {
                break;
            }
            // Node parses pipelined data while the response is pending (a held request): an error there finds a response
            // in flight whose head is not sent, so it is answered with the bare 400 / 431 and the connection is closed.
            // (Node also starts the handlers of such requests at once; here they start after this response, see the
            // module documentation.)
            if keep_alive && head.body == BodyKind::None && !buf.is_empty() {
                if let Err(e) = parse_head(&buf) {
                    res.fire_close();
                    let code = if e == HeadError::Overflow { 431 } else { 400 };
                    return reject(io, code).await;
                }
            }
            let can_read = buf.len() < MAX_READ_AHEAD;
            tokio::select! {
                biased;
                _ = res.0.sent.notified() => {}
                _ = body.0.wake.notified() => {}
                _ = res.0.stream_wake.notified() => {}
                _ = res.0.destroy_notify.notified() => {}
                _ = conn.kill.notified() => { body.abort(); res.fire_close(); return End::Destroy; }
                // `requestTimeout` while the handler waits (for the request body, or holding the request): no response
                // is in flight yet, so the 408 is sent (Node's `socketOnError` for `ERR_HTTP_REQUEST_TIMEOUT`).
                _ = conn.expire.notified() => { body.abort(); res.fire_close(); return reject(io, 408).await; }
                r = io.read(&mut tmp), if can_read => match r {
                    Ok(0) | Err(_) => { body.abort(); res.fire_close(); return End::Destroy; }
                    Ok(k) => buf.extend_from_slice(&tmp[..k]),
                },
            }
        }
        if res.0.destroy.get() {
            body.abort();
            res.fire_close();
            return End::Destroy;
        }
        // A `Connection: close` header of the handler ends the connection after the response.
        keep_alive = keep_alive && res.0.keep_alive.get();
        if res.0.streaming.get() {
            if let Err(end) = stream_phase(io, conn, &res, &mut buf, &mut tmp).await {
                body.abort();
                return end;
            }
            res.fire_finish();
            res.fire_close();
            if !keep_alive || matches!(prog, Prog::UntilEof) {
                return End::Linger;
            }
        } else {
            // ---------------------------------------------------------------- write the response
            let out = res
                .0
                .outgoing
                .borrow_mut()
                .take()
                .expect("response was sent");
            let mut parts: Vec<Bytes> =
                vec![Bytes::from(serialize_head(&out, keep_alive, keep_alive_ms))];
            if out.chunked_empty {
                parts.push(Bytes::from_static(b"0\r\n\r\n"));
            } else if !is_head {
                parts.extend(out.body.iter().cloned());
            }
            let w = or_end_res(io, &parts, conn, &res).await;
            match w {
                Some(Ok(())) => {}
                _ => {
                    // The client went away (or the connection was killed) before the response was written: `close`
                    // without `finish`, so that the close hooks (metrics) run.
                    body.abort();
                    res.fire_close();
                    return End::Destroy;
                }
            }
            res.fire_finish();
            res.fire_close();
            if !keep_alive || matches!(prog, Prog::UntilEof) {
                return End::Linger;
            }
        }
        // ---------------------------------------------------------------- the rest of the request body
        ka_armed = Some(Instant::now() + Duration::from_millis(idle_ms));
        conn.idle.set(false);
        loop {
            if let Prog::Done = prog {
                break;
            }
            if buf.is_empty() {
                match read_more(io, conn, &mut buf, &mut tmp, &mut ka_armed, idle_ms, srv).await {
                    Ok(()) => {}
                    Err(Stop::Expired) => {
                        // the response is written, the request still incomplete after `requestTimeout`: Node answers 408
                        body.abort();
                        return reject(io, 408).await;
                    }
                    Err(Stop::Closed) => {
                        body.abort();
                        return End::Destroy;
                    }
                }
            }
            if matches!(prog, Prog::UntilEof) {
                body.abort();
                return End::Destroy;
            }
            if feed_body(&mut prog, &mut buf, &body).is_err() {
                body.abort();
                return End::Destroy;
            }
            if matches!(prog, Prog::Done) {
                message_complete(conn);
            }
        }
        served = true;
        conn.head_done.set(false);
        conn.msg_start.set(if message_start(&buf).is_some() {
            Some(Instant::now())
        } else {
            None
        });
    }
}

/// Progress of the request body on the wire.
enum Prog {
    Done,
    Length(u64),
    Chunked(ChunkSkipper),
    UntilEof,
}

/// Moves what `buf` holds of the body to the reader (when there is one). `Err`: malformed.
fn feed_body(prog: &mut Prog, buf: &mut Vec<u8>, body: &ReqBody) -> Result<(), ()> {
    match prog {
        Prog::Done => {}
        Prog::Length(left) => {
            let take = (buf.len() as u64).min(*left) as usize;
            if take > 0 {
                body.deliver(&buf[..take]);
                buf.drain(..take);
                *left -= take as u64;
            }
            if *left == 0 {
                *prog = Prog::Done;
                body.finish();
            }
        }
        Prog::Chunked(sk) => {
            if !buf.is_empty() {
                let mut out = Vec::new();
                let r = sk.feed(buf, Some(&mut out));
                let (used, done) = r?;
                body.deliver(&out);
                buf.drain(..used);
                if done {
                    *prog = Prog::Done;
                    body.finish();
                }
            }
        }
        Prog::UntilEof => {
            body.deliver(buf);
            buf.clear();
        }
    }
    Ok(())
}

/// Why `read_more` stopped.
enum Stop {
    /// The connection ended, was killed, or the keep-alive idle timeout ran out.
    Closed,
    /// The request timeout check expired the request.
    Expired,
}

/// The request (head and body) is complete: it no longer counts toward `headersTimeout` / `requestTimeout`
/// (llhttp's `on_message_complete` resets `last_message_start_`; the response is not part of it).
fn message_complete(conn: &Conn) {
    conn.msg_start.set(None);
    conn.head_done.set(false);
    // A check that fired while nothing was waiting for it must not answer the next request.
    let mut n = std::pin::pin!(conn.expire.notified());
    let _ = n
        .as_mut()
        .poll(&mut Context::from_waker(std::task::Waker::noop()));
}

/// Reads more bytes while skipping a request body (keep-alive idle timeout and the timeout check apply).
async fn read_more<S: AsyncRead + Unpin>(
    io: &mut S,
    conn: &Rc<Conn>,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
    ka_armed: &mut Option<Instant>,
    idle_ms: u64,
    _srv: &Rc<H1Server>,
) -> Result<(), Stop> {
    let sleep = async {
        match *ka_armed {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        _ = conn.kill.notified() => Err(Stop::Closed),
        _ = conn.expire.notified() => Err(Stop::Expired),
        _ = sleep => Err(Stop::Closed),
        r = io.read(tmp) => match r {
            Ok(0) | Err(_) => Err(Stop::Closed),
            Ok(k) => {
                buf.extend_from_slice(&tmp[..k]);
                *ka_armed = Some(Instant::now() + Duration::from_millis(idle_ms));
                Ok(())
            }
        },
    }
}

async fn or_end_res<S: AsyncWrite + Unpin>(
    io: &mut S,
    parts: &[Bytes],
    conn: &Rc<Conn>,
    res: &ResponseHandle,
) -> Option<std::io::Result<()>> {
    tokio::select! {
        biased;
        _ = conn.kill.notified() => { res.fire_close(); None }
        r = write_all_vectored(io, parts) => Some(r),
    }
}

/// Writes a streaming response until it is ended and written. `Err`: the connection ended (the response is closed).
async fn stream_phase<S>(
    io: &mut S,
    conn: &Rc<Conn>,
    res: &ResponseHandle,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
) -> Result<(), End>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        if let Some((parts, total)) = res.take_batch() {
            let w = tokio::select! {
                biased;
                _ = conn.kill.notified() => None,
                _ = res.0.destroy_notify.notified() => None,
                r = write_all_vectored(io, &parts) => Some(r),
            };
            match w {
                Some(Ok(())) => res.batch_done(total),
                _ => {
                    res.fire_close();
                    return Err(End::Destroy);
                }
            }
            continue;
        }
        if res.stream_done() {
            return Ok(());
        }
        let can_read = buf.len() < MAX_READ_AHEAD;
        tokio::select! {
            biased;
            _ = res.0.stream_wake.notified() => {}
            _ = res.0.destroy_notify.notified() => { res.fire_close(); return Err(End::Destroy); }
            _ = conn.kill.notified() => { res.fire_close(); return Err(End::Destroy); }
            r = io.read(tmp), if can_read => match r {
                Ok(0) | Err(_) => { res.fire_close(); return Err(End::Destroy); }
                Ok(k) => buf.extend_from_slice(&tmp[..k]),
            },
        }
    }
}

/// Parse error / timeout with no response in flight: `HTTP/1.1 <code> <reason>\r\nConnection: close\r\n\r\n`, then the
/// connection is closed after a drain (Node's `socketOnError`).
async fn reject<S: AsyncWrite + Unpin>(io: &mut S, code: u16) -> End {
    let b = bare_error(code);
    match write_all_vectored(io, &[b]).await {
        Ok(()) => End::Linger,
        Err(_) => End::Destroy,
    }
}

/// `/(?:^|\W)100-continue(?:$|\W)/i`
fn has_100_continue(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    let b = l.as_bytes();
    let pat = b"100-continue";
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i + pat.len() <= b.len() {
        if &b[i..i + pat.len()] == pat {
            let before = i == 0 || !word(b[i - 1]);
            let after = i + pat.len() == b.len() || !word(b[i + pat.len()]);
            if before && after {
                return true;
            }
        }
        i += 1;
    }
    false
}
