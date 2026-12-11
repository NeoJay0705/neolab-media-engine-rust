//! Port of `test/helpers/metadata.ts` (`sleep`, `until`, `startHubServer`, `Subscriber`, `FakeRes`/`fakeReq`) plus the bridge to the
//! reference playlist builder (`$NODE_ENGINE_DIR/tools/port/builder-bridge.mjs`; Node's helper imports `state.mjs` directly).
//!
//! Deviations from the Node helper:
//!  - the reducer (`apply`) runs in the bridge subprocess; the `Subscriber` applies its messages lazily (when `state` is
//!    read), in order, and stops at the first error (`error`), which is what the Node `feed` does;
//!  - `HubFixture::sockets` counts the bytes the kernel accepted from the server socket (`CountingIo`); Node tests read
//!    `res.socket.bytesWritten`, which also counts the bytes still in Node's buffer (`kernelAccepted = bytesWritten - writableLength`);
//!  - `FakeRes` (a response stand-in with synchronous writes) has no Rust counterpart: `Pipe` serves the hub through an in-memory
//!    connection with the real `H1Server`, the written bytes are parsed back into lines.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io::{BufRead, BufReader, Write};
use std::pin::Pin;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use neolab_media_engine::config::{HlsConfig, MetadataConfig};
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::http::h1::{H1Options, H1Server, Handler, ResponseHandle};
use neolab_media_engine::log::{Logger, create_logger};
use neolab_media_engine::metadata::{MetadataHub, MetadataHubOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::media::hls;
use super::node::node_dir;

pub async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// `await Promise.resolve()` ×n and more: lets every ready task and microtask run (the clock does not move).
pub async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// `until(pred, ms, what)`: polls every 5 ms.
pub async fn until(pred: impl Fn() -> bool, ms: u64, what: &str) {
    let end = Instant::now() + Duration::from_millis(ms);
    while !pred() {
        assert!(Instant::now() <= end, "timeout waiting for {what}");
        sleep(5).await;
    }
}

// ---------------------------------------------------------------- the builder bridge

/// One `builder-bridge.mjs` process (JSON lines; blocking round trips, each a fraction of a millisecond).
pub struct Bridge {
    child: RefCell<Child>,
    stdin: RefCell<ChildStdin>,
    stdout: RefCell<BufReader<ChildStdout>>,
}

impl Bridge {
    pub fn start() -> Rc<Bridge> {
        let mut child = Command::new("node")
            .arg(format!("{}/tools/port/builder-bridge.mjs", node_dir()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("node builder-bridge");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Rc::new(Bridge {
            child: RefCell::new(child),
            stdin: RefCell::new(stdin),
            stdout: RefCell::new(stdout),
        })
    }

    fn request(&self, req: &Value) -> Value {
        let mut line = serde_json::to_string(req).unwrap();
        line.push('\n');
        self.stdin.borrow_mut().write_all(line.as_bytes()).unwrap();
        self.stdin.borrow_mut().flush().unwrap();
        let mut out = String::new();
        self.stdout.borrow_mut().read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bridge answer {out:?}: {e}"))
    }

    fn ok(r: Value) -> Result<Value, String> {
        if r["ok"] == json!(true) {
            Ok(r)
        } else {
            Err(format!("{}: {}", r["error"]["name"], r["error"]["message"]))
        }
    }

    /// `createState()`: the handle of a new state.
    pub fn new_state(&self) -> i64 {
        Self::ok(self.request(&json!({"op": "new"}))).unwrap()["state"]
            .as_i64()
            .unwrap()
    }

    /// `apply(state, message)`; the result replaces the state. Returns `changed`, or the error text (the state is unchanged).
    pub fn apply(&self, state: i64, message: &Value) -> Result<bool, String> {
        let r =
            Self::ok(self.request(&json!({"op": "apply", "state": state, "message": message})))?;
        Ok(r["changed"].as_bool().unwrap())
    }

    /// `render(rendition, uriPrefix)`; `None` when the connection or the rendition is missing.
    pub fn render(&self, state: i64, cid: &str, rendition: &str, prefix: &str) -> Option<String> {
        let r = Self::ok(self.request(&json!({"op": "render", "state": state, "connectionId": cid, "rendition": rendition, "uriPrefix": prefix}))).unwrap();
        r["text"].as_str().map(str::to_string)
    }

    /// `renderMaster(connection, uriPrefix)`; `None` when the connection is missing or the master is empty.
    pub fn render_master(&self, state: i64, cid: &str) -> Option<String> {
        let r = Self::ok(self.request(
            &json!({"op": "renderMaster", "state": state, "connectionId": cid, "uriPrefix": ""}),
        ))
        .unwrap();
        r["text"].as_str().map(str::to_string)
    }

    /// The state as plain JSON (Maps → objects, keys in insertion order).
    pub fn inspect(&self, state: i64) -> Value {
        Self::ok(self.request(&json!({"op": "inspect", "state": state}))).unwrap()["value"].clone()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.borrow_mut().kill();
        let _ = self.child.borrow_mut().wait();
    }
}

// ---------------------------------------------------------------- HTTP response decoding

/// Incremental decoder of a chunked body.
#[derive(Default)]
pub struct ChunkedDecoder {
    buf: Vec<u8>,
    /// Bytes left of the current chunk's data (0: reading a size line).
    left: usize,
    /// CRLF after the data is still to come.
    crlf: bool,
    pub done: bool,
}

impl ChunkedDecoder {
    pub fn feed(&mut self, input: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(input);
        let mut out = Vec::new();
        let mut pos = 0;
        loop {
            if self.done {
                break;
            }
            if self.left > 0 {
                let n = self.left.min(self.buf.len() - pos);
                out.extend_from_slice(&self.buf[pos..pos + n]);
                pos += n;
                self.left -= n;
                if self.left > 0 {
                    break;
                }
                self.crlf = true;
            }
            if self.crlf {
                if self.buf.len() - pos < 2 {
                    break;
                }
                pos += 2;
                self.crlf = false;
            }
            let Some(i) = self.buf[pos..].windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let line = std::str::from_utf8(&self.buf[pos..pos + i]).unwrap();
            let size = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16)
                .expect("chunk size");
            pos += i + 2;
            if size == 0 {
                self.done = true;
            } else {
                self.left = size;
            }
        }
        self.buf.drain(..pos);
        out
    }
}

/// Head + chunked body of one response.
#[derive(Default)]
pub struct RespParser {
    head: Vec<u8>,
    pub head_done: bool,
    pub status: u16,
    /// Header names lower-case.
    pub headers: Vec<(String, String)>,
    dec: ChunkedDecoder,
    /// The non-chunked body (a response with `Content-Length`).
    plain: bool,
}

impl RespParser {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn ended(&self) -> bool {
        self.head_done && !self.plain && self.dec.done
    }

    /// Feeds bytes; returns the body bytes decoded from them.
    pub fn feed(&mut self, input: &[u8]) -> Vec<u8> {
        if self.head_done {
            return if self.plain {
                input.to_vec()
            } else {
                self.dec.feed(input)
            };
        }
        self.head.extend_from_slice(input);
        let Some(i) = self.head.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Vec::new();
        };
        let rest = self.head.split_off(i + 4);
        let text = String::from_utf8_lossy(&self.head[..i]).into_owned();
        let mut lines = text.split("\r\n");
        self.status = lines
            .next()
            .unwrap()
            .split(' ')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        for l in lines {
            let (k, v) = l.split_once(':').unwrap();
            self.headers
                .push((k.to_ascii_lowercase(), v.trim().to_string()));
        }
        self.head_done = true;
        self.plain = self.header("transfer-encoding").is_none();
        self.head.clear();
        if self.plain {
            rest
        } else {
            self.dec.feed(&rest)
        }
    }
}

/// Splits NDJSON text into lines of messages (`JSON.parse(line)` of each non-empty line).
pub fn parse_lines(text: &str) -> Vec<Vec<Value>> {
    text.split('\n')
        .filter(|l| !l.is_empty())
        .map(|l| {
            serde_json::from_str::<Vec<Value>>(l).unwrap_or_else(|e| panic!("line {l:?}: {e}"))
        })
        .collect()
}

pub fn type_of(m: &Value) -> &str {
    m["type"].as_str().unwrap_or("")
}

// ---------------------------------------------------------------- the hub fixture

/// Counts the bytes the kernel accepted.
pub struct CountingIo {
    inner: TcpStream,
    written: Rc<Cell<u64>>,
}

impl AsyncRead for CountingIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for CountingIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            self.written.set(self.written.get() + *n as u64);
        }
        r
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = &r {
            self.written.set(self.written.get() + *n as u64);
        }
        r
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub struct HubFixture {
    pub store: HlsStore,
    pub hub: MetadataHub,
    pub port: u16,
    pub logs: Rc<RefCell<Vec<String>>>,
    /// Server-side responses of every request.
    pub server_res: Rc<RefCell<Vec<ResponseHandle>>>,
    /// Bytes the kernel accepted per accepted connection, in the order of `server_res`.
    pub sockets: Rc<RefCell<Vec<Rc<Cell<u64>>>>>,
    pub bridge: Rc<Bridge>,
    h1: Rc<H1Server>,
    accept: JoinHandle<()>,
}

impl HubFixture {
    pub fn logs_contain(&self, f: impl Fn(&str) -> bool) -> bool {
        self.logs.borrow().iter().any(|l| f(l))
    }

    pub fn res(&self, i: usize) -> ResponseHandle {
        self.server_res.borrow()[i].clone()
    }

    /// `serverRes[i].socket.bytesWritten` (see the module comment).
    pub fn bytes_written(&self, i: usize) -> u64 {
        self.sockets.borrow()[i].get()
    }

    pub async fn stop(&self) {
        self.store.close();
        self.hub.close(100).await;
        self.h1.close_all_connections();
        self.accept.abort();
    }
}

/// Overrides of the `hls` configuration.
pub type HlsOverride = Box<dyn Fn(&mut HlsConfig)>;

pub struct HubFixtureOptions {
    /// Overrides of the `hls` configuration (after `maxSegmentDurationSec: 1`).
    pub hls: Option<HlsOverride>,
    pub n: u64,
    pub t: u64,
    pub no_progress_timeout_ms: u64,
    /// Default 60000: no heartbeat unless a test asks for it.
    pub heartbeat_interval_ms: u64,
    pub backlog_threshold_bytes: Option<u64>,
    /// Monotonic clock of the hub (no-progress watchdog, `durationMs`); default: `mono_clock()`.
    pub mono: Option<neolab_media_engine::log::MonoClock>,
}

impl Default for HubFixtureOptions {
    fn default() -> Self {
        HubFixtureOptions {
            hls: None,
            n: 100,
            t: 5,
            no_progress_timeout_ms: 30000,
            heartbeat_interval_ms: 60000,
            backlog_threshold_bytes: None,
            mono: None,
        }
    }
}

pub fn logger_to(logs: &Rc<RefCell<Vec<String>>>) -> Logger {
    let l = Rc::clone(logs);
    create_logger(
        Some(Rc::new(move |s: &str| l.borrow_mut().push(s.to_string()))),
        None,
        None,
    )
}

pub fn metadata_config(n: u64, t: u64, no_progress: u64, heartbeat: u64) -> MetadataConfig {
    MetadataConfig {
        secret: vec!["unused".into()],
        batch_max_messages: n,
        batch_max_wait_ms: t,
        no_progress_timeout_ms: no_progress,
        heartbeat_interval_ms: heartbeat,
    }
}

/// A store, a hub (set as the store's observer) and a local HTTP server that hands every request to the hub.
pub async fn start_hub_server(o: HubFixtureOptions) -> HubFixture {
    let logs: Rc<RefCell<Vec<String>>> = Rc::default();
    let logger = logger_to(&logs);
    let mut cfg = hls();
    cfg.max_segment_duration_sec = 1;
    cfg.window_sec = 3;
    if let Some(f) = &o.hls {
        f(&mut cfg);
    }
    let store = HlsStore::new(StoreOptions {
        hls: cfg,
        logger: Some(logger.clone()),
        mono: None,
    });
    let hub = MetadataHub::new(MetadataHubOptions {
        node_id: "node-test".into(),
        boot_id: "boot-test".into(),
        metadata: metadata_config(o.n, o.t, o.no_progress_timeout_ms, o.heartbeat_interval_ms),
        store: Rc::new(store.clone()),
        logger,
        backlog_threshold_bytes: o.backlog_threshold_bytes,
        mono: o.mono.clone(),
    })
    .expect("hub");
    store.set_observer(Rc::new(hub.clone())).unwrap();
    let server_res: Rc<RefCell<Vec<ResponseHandle>>> = Rc::default();
    let handler: Handler = {
        let (sr, hub) = (Rc::clone(&server_res), hub.clone());
        Rc::new(move |req, res| {
            sr.borrow_mut().push(res.clone());
            hub.handle_subscribe(req, res);
        })
    };
    let h1 = H1Server::new(handler, H1Options::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sockets: Rc<RefCell<Vec<Rc<Cell<u64>>>>> = Rc::default();
    let accept = {
        let (h1, sockets) = (Rc::clone(&h1), Rc::clone(&sockets));
        tokio::task::spawn_local(async move {
            while let Ok((s, peer)) = listener.accept().await {
                let written = Rc::new(Cell::new(0));
                sockets.borrow_mut().push(Rc::clone(&written));
                h1.serve_from(CountingIo { inner: s, written }, peer.ip().to_string());
            }
        })
    };
    HubFixture {
        store,
        hub,
        port,
        logs,
        server_res,
        sockets,
        bridge: Bridge::start(),
        h1,
        accept,
    }
}

// ---------------------------------------------------------------- the subscriber

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Flow,
    Paused,
    Manual,
}

pub struct SubOpts {
    pub mode: Mode,
    pub token: Option<String>,
    pub method: String,
    pub path: String,
}

impl Default for SubOpts {
    fn default() -> Self {
        SubOpts {
            mode: Mode::Flow,
            token: None,
            method: "POST".into(),
            path: "/v1/metadata/subscribe".into(),
        }
    }
}

impl SubOpts {
    pub fn mode(mode: Mode) -> SubOpts {
        SubOpts {
            mode,
            ..Default::default()
        }
    }
}

struct SubInner {
    bridge: Rc<Bridge>,
    state_handle: i64,
    mode: Mode,
    stream: RefCell<Option<Rc<TcpStream>>>,
    /// Body bytes decoded together with the head and held back (paused / manual mode).
    held: RefCell<Vec<u8>>,
    parser: RefCell<RespParser>,
    /// Bytes read from the socket and not consumed yet (paused / manual).
    buffer: RefCell<Vec<u8>>,
    paused: Cell<bool>,
    resume: tokio::sync::Notify,
    partial: RefCell<Vec<u8>>,
    batches: RefCell<Vec<Vec<Value>>>,
    messages: RefCell<Vec<Value>>,
    applied: Cell<usize>,
    error: RefCell<Option<String>>,
    body_text: RefCell<String>,
    ended: Cell<bool>,
    closed: Cell<bool>,
}

/// A real HTTP client of the subscribe route that parses the NDJSON lines and feeds them to the reducer.
pub struct Subscriber {
    i: Rc<SubInner>,
    reader: RefCell<Option<JoinHandle<()>>>,
}

impl SubInner {
    fn sock(&self) -> Option<Rc<TcpStream>> {
        self.stream.borrow().clone()
    }

    fn consume(&self, chunk: &[u8]) {
        let body = self.parser.borrow_mut().feed(chunk);
        if self.parser.borrow().status != 200 {
            self.body_text
                .borrow_mut()
                .push_str(&String::from_utf8_lossy(&body));
        } else {
            self.feed_body(&body);
        }
        if self.parser.borrow().ended() {
            self.ended.set(true);
        }
    }

    /// `feed`: complete lines are parsed into batches and messages.
    fn feed_body(&self, body: &[u8]) {
        let mut partial = self.partial.borrow_mut();
        partial.extend_from_slice(body);
        while let Some(i) = partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = partial.drain(..=i).collect();
            let batch: Vec<Value> =
                serde_json::from_slice(&line[..line.len() - 1]).expect("NDJSON line");
            self.messages.borrow_mut().extend(batch.iter().cloned());
            self.batches.borrow_mut().push(batch);
        }
    }

    /// Applies the messages not yet applied; stops at the first error (kept in `error`).
    fn sync(&self) {
        if self.error.borrow().is_some() {
            return;
        }
        let msgs = self.messages.borrow();
        while self.applied.get() < msgs.len() {
            let m = &msgs[self.applied.get()];
            self.applied.set(self.applied.get() + 1);
            if let Err(e) = self.bridge.apply(self.state_handle, m) {
                *self.error.borrow_mut() = Some(e);
                return;
            }
        }
    }
}

impl Subscriber {
    pub async fn open(f: &HubFixture, body: &Value, opts: SubOpts) -> Subscriber {
        Subscriber::open_text(f, &body.to_string(), opts).await
    }

    pub async fn open_text(f: &HubFixture, text: &str, opts: SubOpts) -> Subscriber {
        let stream = TcpStream::connect(("127.0.0.1", f.port)).await.unwrap();
        let mut req = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
            opts.method,
            opts.path,
            text.len()
        );
        if let Some(t) = &opts.token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(text);
        let mut sent = 0;
        while sent < req.len() {
            stream.writable().await.unwrap();
            match stream.try_write(&req.as_bytes()[sent..]) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        }
        let i = Rc::new(SubInner {
            bridge: Rc::clone(&f.bridge),
            state_handle: f.bridge.new_state(),
            mode: opts.mode,
            stream: RefCell::new(Some(Rc::new(stream))),
            held: RefCell::default(),
            parser: RefCell::default(),
            buffer: RefCell::default(),
            paused: Cell::new(opts.mode == Mode::Paused),
            resume: tokio::sync::Notify::new(),
            partial: RefCell::default(),
            batches: RefCell::default(),
            messages: RefCell::default(),
            applied: Cell::new(0),
            error: RefCell::default(),
            body_text: RefCell::default(),
            ended: Cell::new(false),
            closed: Cell::new(false),
        });
        // Until the response head is complete everything is read; what follows the head is held back in paused/manual mode.
        let mut tmp = vec![0u8; 65536];
        let sock = i.sock().unwrap();
        while !i.parser.borrow().head_done {
            sock.readable().await.unwrap();
            match sock.try_read(&mut tmp) {
                Ok(0) => {
                    i.closed.set(true);
                    panic!("closed before the response head");
                }
                Ok(n) => {
                    let mut p = i.parser.borrow_mut();
                    let body = p.feed(&tmp[..n]);
                    drop(p);
                    if i.parser.borrow().head_done {
                        // the body bytes the head chunk carried: raw chunked bytes cannot be re-split, so they are decoded
                        // here and kept as already-decoded body.
                        if i.parser.borrow().status != 200 {
                            i.body_text
                                .borrow_mut()
                                .push_str(&String::from_utf8_lossy(&body));
                        } else if opts.mode == Mode::Flow {
                            i.feed_body(&body);
                        } else {
                            i.held.borrow_mut().extend_from_slice(&body); // consumed on resume / readSome
                        }
                        if i.parser.borrow().ended() {
                            i.ended.set(true);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        }
        let s = Subscriber {
            i: Rc::clone(&i),
            reader: RefCell::new(None),
        };
        if opts.mode != Mode::Manual || i.parser.borrow().status != 200 {
            let r = tokio::task::spawn_local(Subscriber::reader(Rc::clone(&i)));
            *s.reader.borrow_mut() = Some(r);
        }
        s
    }

    async fn reader(i: Rc<SubInner>) {
        let mut tmp = vec![0u8; 65536];
        loop {
            while i.paused.get() {
                i.resume.notified().await;
            }
            let Some(sock) = i.sock() else { break };
            if sock.readable().await.is_err() {
                break;
            }
            if i.paused.get() {
                continue;
            }
            match sock.try_read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => i.consume(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            tokio::task::yield_now().await;
        }
        i.closed.set(true);
    }

    pub fn status(&self) -> u16 {
        self.i.parser.borrow().status
    }
    pub fn header(&self, name: &str) -> Option<String> {
        self.i.parser.borrow().header(name).map(str::to_string)
    }
    pub fn body_text(&self) -> String {
        self.i.body_text.borrow().clone()
    }
    pub fn ended(&self) -> bool {
        self.i.ended.get()
    }
    pub fn closed(&self) -> bool {
        self.i.closed.get()
    }
    /// The first reducer error.
    pub fn error(&self) -> Option<String> {
        self.i.sync();
        self.i.error.borrow().clone()
    }
    pub fn batches(&self) -> Vec<Vec<Value>> {
        self.i.batches.borrow().clone()
    }
    pub fn messages(&self) -> Vec<Value> {
        self.i.messages.borrow().clone()
    }
    pub fn types(&self) -> Vec<String> {
        self.i
            .messages
            .borrow()
            .iter()
            .map(|m| type_of(m).to_string())
            .collect()
    }

    pub fn pause(&self) {
        self.i.paused.set(true);
    }

    pub fn resume(&self) {
        self.i.paused.set(false);
        // what was held back
        if self.i.mode == Mode::Paused {
            let held = std::mem::take(&mut *self.i.held.borrow_mut());
            self.i.feed_body(&held);
        }
        self.i.resume.notify_one();
    }

    /// Manual mode: takes what the socket holds, at most `max_bytes`. Returns the byte count.
    pub fn read_some(&self, max_bytes: Option<usize>) -> usize {
        let i = &self.i;
        // `res.read()` hands over the whole readable buffer of Node's client (the response stream plus the socket's own, ~140 KB
        // measured with the Node test); a read without a limit takes what the socket holds, up to 128 KiB here.
        let mut tmp = vec![0u8; 128 * 1024];
        let mut got = 0;
        // decoded body bytes held back since the head
        let held = {
            let mut p = i.held.borrow_mut();
            let take = max_bytes.map_or(p.len(), |m| m.min(p.len()));
            p.drain(..take).collect::<Vec<u8>>()
        };
        if !held.is_empty() {
            got += held.len();
            i.feed_body(&held);
            return got;
        }
        let want = max_bytes.unwrap_or(tmp.len()).min(tmp.len());
        let Some(sock) = i.sock() else { return got };
        match sock.try_read(&mut tmp[..want]) {
            Ok(0) => i.closed.set(true),
            Ok(n) => {
                got += n;
                i.consume(&tmp[..n]);
            }
            Err(_) => {}
        }
        got
    }

    /// `req.destroy()`: the socket is dropped (closed) once the reader task is gone.
    pub fn destroy(&self) {
        if let Some(r) = self.reader.borrow_mut().take() {
            r.abort();
        }
        self.i.stream.borrow_mut().take();
        self.i.closed.set(true);
    }

    pub async fn wait_for(&self, pred: impl Fn() -> bool, ms: u64, what: &str) {
        until(pred, ms, what).await;
    }

    pub fn snapshot_ended(&self) -> bool {
        self.i
            .messages
            .borrow()
            .iter()
            .any(|m| type_of(m) == "snapshot_end")
    }
    pub fn of_type(&self, t: &str) -> Vec<Value> {
        self.i
            .messages
            .borrow()
            .iter()
            .filter(|m| type_of(m) == t)
            .cloned()
            .collect()
    }
    pub fn of(&self, cid: &str) -> Vec<Value> {
        self.i
            .messages
            .borrow()
            .iter()
            .filter(|m| m["connectionId"] == json!(cid))
            .cloned()
            .collect()
    }

    // ---- the reduced state (`state.connections...`)

    /// `state.connections.get(cid)?.lastVer`.
    pub fn last_ver(&self, cid: &str) -> Option<u64> {
        self.i.sync();
        self.state_json()["connections"][cid]["lastVer"].as_u64()
    }
    /// The whole reduced state as plain JSON.
    pub fn state_json(&self) -> Value {
        self.i.sync();
        self.i.bridge.inspect(self.i.state_handle)
    }
    /// `state.connections.get(cid)`.
    pub fn conn(&self, cid: &str) -> Value {
        self.state_json()["connections"][cid].clone()
    }
    pub fn connection_ids(&self) -> Vec<String> {
        self.state_json()["connections"]
            .as_object()
            .map_or(vec![], |o| o.keys().cloned().collect())
    }
    /// `render(state.connections.get(cid).renditions.get(rendition), "")`.
    pub fn render(&self, cid: &str, rendition: &str) -> String {
        self.i.sync();
        self.i
            .bridge
            .render(self.i.state_handle, cid, rendition, "")
            .unwrap_or_else(|| panic!("no rendition {rendition} of {cid}"))
    }
    /// `builderMaster(state.connections.get(cid))`.
    pub fn render_master(&self, cid: &str) -> Option<String> {
        self.i.sync();
        self.i.bridge.render_master(self.i.state_handle, cid)
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        if let Some(r) = self.reader.borrow_mut().take() {
            r.abort();
        }
    }
}

// ---------------------------------------------------------------- Pipe (FakeRes)

/// Serves the hub through an in-memory connection (the real `H1Server`) and records the bytes written to the client. Stands in for
/// `FakeRes` + `fakeReq`: `subscribe` sends the request, `lines()` parses what the hub wrote so far.
/// The server end of a `Pipe` with a gate: while closed, writes are not accepted at all (the client "does not read"; every byte
/// stays in the response's write queue, as with a `FakeRes` that returns false).
pub struct Gate {
    blocked: Cell<bool>,
    waker: RefCell<Option<std::task::Waker>>,
}

struct Gated {
    inner: DuplexStream,
    gate: Rc<Gate>,
}

impl tokio::io::AsyncRead for Gated {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Gated {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.gate.blocked.get() {
            *self.gate.waker.borrow_mut() = Some(cx.waker().clone());
            return std::task::Poll::Pending;
        }
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub struct Pipe {
    gate: Option<Rc<Gate>>,
    raw: Rc<RefCell<RespParser>>,
    body: Rc<RefCell<Vec<u8>>>,
    pub res: Rc<RefCell<Option<ResponseHandle>>>,
    /// Number of `write` calls that reached the client as a chunk is not observable; `ended`/`closed` are.
    closed: Rc<Cell<bool>>,
    reading: Rc<Cell<bool>>,
    read_wake: Rc<tokio::sync::Notify>,
    keep: Vec<JoinHandle<()>>,
    _client: Rc<RefCell<Option<DuplexStream>>>,
}

impl Pipe {
    /// Sends `POST` with `body` to `hub` and waits until the head was seen (the paused clock keeps running tests).
    pub async fn subscribe(hub: &MetadataHub, body: &str) -> Pipe {
        Pipe::subscribe_with(hub, body, 8 << 20, true).await
    }

    /// As `subscribe`, with the capacity of the in-memory connection (the kernel buffers) and whether the client reads at all:
    /// a client that does not read (`set_reading(false)`) makes the response back up behind `capacity` bytes.
    pub async fn subscribe_with(
        hub: &MetadataHub,
        body: &str,
        capacity: usize,
        reading: bool,
    ) -> Pipe {
        Pipe::open(hub, body, capacity, reading, false).await
    }

    /// As `subscribe`, but the server end has a gate (`set_reading(false)` = closed: nothing is accepted by the transport).
    /// `blocked`: the gate starts closed.
    pub async fn subscribe_gated(hub: &MetadataHub, body: &str, blocked: bool) -> Pipe {
        Pipe::open(hub, body, 8 << 20, true, true)
            .await
            .gated_state(blocked)
    }

    fn gated_state(self, blocked: bool) -> Pipe {
        self.set_reading(!blocked);
        self
    }

    async fn open(
        hub: &MetadataHub,
        body: &str,
        capacity: usize,
        reading: bool,
        gated: bool,
    ) -> Pipe {
        let res: Rc<RefCell<Option<ResponseHandle>>> = Rc::default();
        let handler: Handler = {
            let (res, hub) = (Rc::clone(&res), hub.clone());
            Rc::new(move |req, r| {
                *res.borrow_mut() = Some(r.clone());
                hub.handle_subscribe(req, r);
            })
        };
        let server = H1Server::new(handler, H1Options::default());
        let (client, srv) = tokio::io::duplex(capacity);
        let gate = gated.then(|| {
            Rc::new(Gate {
                blocked: Cell::new(false),
                waker: RefCell::new(None),
            })
        });
        match &gate {
            Some(g) => server.serve_from(
                Gated {
                    inner: srv,
                    gate: Rc::clone(g),
                },
                "127.0.0.1".into(),
            ),
            None => server.serve_from(srv, "127.0.0.1".into()),
        }
        let (mut rd, mut wr) = tokio::io::split(client);
        let req = format!(
            "POST /v1/metadata/subscribe HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        wr.write_all(req.as_bytes()).await.unwrap();
        let raw: Rc<RefCell<RespParser>> = Rc::default();
        let bodyv: Rc<RefCell<Vec<u8>>> = Rc::default();
        let closed = Rc::new(Cell::new(false));
        let reading = Rc::new(Cell::new(reading));
        let read_wake = Rc::new(tokio::sync::Notify::new());
        let reader = {
            let (raw, bodyv, closed) = (Rc::clone(&raw), Rc::clone(&bodyv), Rc::clone(&closed));
            let (reading, read_wake) = (Rc::clone(&reading), Rc::clone(&read_wake));
            tokio::task::spawn_local(async move {
                let mut tmp = vec![0u8; 65536];
                loop {
                    while !reading.get() {
                        read_wake.notified().await;
                    }
                    match rd.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let b = raw.borrow_mut().feed(&tmp[..n]);
                            bodyv.borrow_mut().extend_from_slice(&b);
                        }
                    }
                }
                closed.set(true);
            })
        };
        // keep the write half alive: dropping it would half-close the connection
        let hold = tokio::task::spawn_local(async move {
            let _wr = wr;
            std::future::pending::<()>().await;
        });
        let p = Pipe {
            gate,
            raw,
            body: bodyv,
            res,
            closed,
            reading,
            read_wake,
            keep: vec![reader, hold],
            _client: Rc::default(),
        };
        settle().await;
        p
    }

    /// Starts or stops the client's reading.
    pub fn set_reading(&self, on: bool) {
        if let Some(g) = &self.gate {
            g.blocked.set(!on);
            if on && let Some(w) = g.waker.borrow_mut().take() {
                w.wake();
            }
            return;
        }
        self.reading.set(on);
        self.read_wake.notify_one();
    }
    pub fn status(&self) -> u16 {
        self.raw.borrow().status
    }
    pub fn header(&self, name: &str) -> Option<String> {
        self.raw
            .borrow()
            .header(&name.to_ascii_lowercase())
            .map(str::to_string)
    }
    pub fn closed(&self) -> bool {
        self.closed.get()
    }
    /// Bytes of the body received so far (`res.writes.length` of the Node tests changes exactly when this does).
    pub fn body_len(&self) -> usize {
        self.body.borrow().len()
    }
    /// The body bytes received so far.
    pub fn raw_body(&self) -> Vec<u8> {
        self.body.borrow().clone()
    }
    /// The lines written so far, parsed (the head excluded).
    pub fn lines(&self) -> Vec<Vec<Value>> {
        // a line the client has not fully received yet (`\n` missing) is not a line
        let text = String::from_utf8_lossy(&self.body.borrow()).into_owned();
        let done = text.rfind('\n').map_or(0, |i| i + 1);
        parse_lines(&text[..done])
    }
    pub fn flat(&self) -> Vec<Value> {
        self.lines().into_iter().flatten().collect()
    }
    /// `res.destroy()`.
    pub fn destroy(&self) {
        self.res.borrow().as_ref().expect("response").destroy();
    }
    pub fn response(&self) -> ResponseHandle {
        self.res.borrow().clone().expect("response")
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        for k in &self.keep {
            k.abort();
        }
    }
}

pub fn run<F: Future>(f: F) -> impl Future<Output = F::Output> {
    super::in_local(f)
}
