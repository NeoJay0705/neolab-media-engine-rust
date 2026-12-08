//! Port of `test/helpers/rtmp-client.ts`: `RawRtmpClient`, `buildAggregatePayload`, `buildDigestC1`, `c1Digest`,
//! `verifyDigestReply`. `connectTls` has the PROXY-prefix options (`connect_tls_with`).
//!
//! The client runs on the test's `LocalSet`: one reader task (the Node `socket.on("data" | "close")`) and one writer task
//! fed through a channel (the Node socket write queue), so every method is synchronous like its Node counterpart.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use hmac::{Hmac, Mac};
use neolab_media_engine::rtmp::amf0::{Amf0Value, decode_all, encode};
use neolab_media_engine::rtmp::chunk::{ChunkParser, ChunkParserOptions, ChunkWriter, RtmpMessage};
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

// Digest handshake keys (public constants, as in nginx-rtmp-module, BSD-2-Clause); the HMAC code below is the test's own.
const KEY_TAIL: [u8; 32] = [
    0xF0, 0xEE, 0xC2, 0x4A, 0x80, 0x68, 0xBE, 0xE8, 0x2E, 0x00, 0xD0, 0xD1, 0x02, 0x9E, 0x7E, 0x57,
    0x6E, 0xEC, 0x5D, 0x2D, 0x29, 0x80, 0x6F, 0xAB, 0x93, 0xB8, 0xE6, 0x36, 0xCF, 0xEB, 0x31, 0xAE,
];
const CLIENT_KEY: &[u8] = b"Genuine Adobe Flash Player 001"; // 30 bytes: the whole C1 digest key
const SERVER_KEY_PREFIX: &[u8] = b"Genuine Adobe Flash Media Server 001"; // 36 bytes: S1 digest key

fn server_key_full() -> Vec<u8> {
    [SERVER_KEY_PREFIX, &KEY_TAIL].concat() // 68 bytes: S2 key derivation
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap();
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

/// Digest scheme: the digest block starts at byte 772 (default order of the engine) or at byte 8.
pub type DigestScheme = usize;

fn digest_pos(b: &[u8], base: usize) -> usize {
    ((usize::from(b[base])
        + usize::from(b[base + 1])
        + usize::from(b[base + 2])
        + usize::from(b[base + 3]))
        % 728)
        + base
        + 4
}

fn without_digest(b: &[u8], off: usize) -> Vec<u8> {
    [&b[..off], &b[off + 32..]].concat()
}

/// `randomBytes(n)`.
fn random_bytes(n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n + 16);
    while v.len() < n {
        v.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    v.truncate(n);
    v
}

/// A 1536-byte C1 with a valid digest in the given scheme (time 1000, `version` default non-zero; the digest covers the version).
pub fn build_digest_c1(scheme: DigestScheme, version: u32) -> Vec<u8> {
    let mut c1 = random_bytes(1536);
    c1[0..4].copy_from_slice(&1000u32.to_be_bytes());
    c1[4..8].copy_from_slice(&version.to_be_bytes());
    let off = digest_pos(&c1, scheme);
    let d = hmac(CLIENT_KEY, &without_digest(&c1, off));
    c1[off..off + 32].copy_from_slice(&d);
    c1
}

/// The default `version` of `buildDigestC1`.
pub const DEFAULT_C1_VERSION: u32 = 0x8000_0702;

/// The digest of a valid C1, or `None`.
pub fn c1_digest(c1: &[u8], scheme: DigestScheme) -> Option<Vec<u8>> {
    let off = digest_pos(c1, scheme);
    let d = &c1[off..off + 32];
    (hmac(CLIENT_KEY, &without_digest(c1, off)) == d).then(|| d.to_vec())
}

#[derive(Debug, PartialEq, Eq)]
pub struct DigestVerdict {
    pub s1: bool,
    pub s2: bool,
    pub s1_version: u32,
}

/// Verifies S1 (digest by the server key prefix in `scheme`) and S2 (digest keyed from the C1 digest).
pub fn verify_digest_reply(c1: &[u8], s1: &[u8], s2: &[u8], scheme: DigestScheme) -> DigestVerdict {
    let off = digest_pos(s1, scheme);
    let s1_ok = hmac(SERVER_KEY_PREFIX, &without_digest(s1, off)) == s1[off..off + 32];
    let s2_ok = c1_digest(c1, scheme)
        .is_some_and(|cd| hmac(&hmac(&server_key_full(), &cd), &s2[..1504]) == s2[1504..]);
    DigestVerdict {
        s1: s1_ok,
        s2: s2_ok,
        s1_version: u32::from_be_bytes([s1[4], s1[5], s1[6], s1[7]]),
    }
}

pub struct FlvTag {
    pub type_id: u8,
    /// Absolute tag timestamp (uint32); the extension byte carries bits 24..31.
    pub ts: u32,
    pub payload: Vec<u8>,
}

/// FLV-tag sequence of an aggregate message payload (each tag followed by its previous-tag-size).
pub fn build_aggregate_payload(tags: &[FlvTag]) -> Vec<u8> {
    let mut out = Vec::new();
    for t in tags {
        let mut h = [0u8; 11];
        h[0] = t.type_id;
        h[1..4].copy_from_slice(&(t.payload.len() as u32).to_be_bytes()[1..]);
        h[4..7].copy_from_slice(&(t.ts & 0xff_ffff).to_be_bytes()[1..]);
        h[7] = (t.ts >> 24) as u8;
        out.extend_from_slice(&h);
        out.extend_from_slice(&t.payload);
        out.extend_from_slice(&(11 + t.payload.len() as u32).to_be_bytes());
    }
    out
}

trait Io: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> Io for T {}

/// A stream whose first write carries `prefix` in front of the bytes (the PROXY header and the ClientHello in one write).
struct FirstWritePrefix {
    prefix: Option<Vec<u8>>,
    inner: TcpStream,
}

impl AsyncRead for FirstWritePrefix {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for FirstWritePrefix {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use std::task::Poll;
        let this = &mut *self;
        let Some(p) = this.prefix.as_ref() else {
            return std::pin::Pin::new(&mut this.inner).poll_write(cx, buf);
        };
        let plen = p.len();
        let joined = [p.as_slice(), buf].concat();
        match std::pin::Pin::new(&mut this.inner).poll_write(cx, &joined) {
            Poll::Ready(Ok(n)) if n >= plen => {
                this.prefix = None;
                Poll::Ready(Ok(n - plen))
            }
            Poll::Ready(Ok(n)) => {
                // only a part of the prefix went out: send the rest of it with the next attempt
                this.prefix = Some(p[n..].to_vec());
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            other => other,
        }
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

pub mod noverify {
    use rustls::DigitallySignedStruct;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

    /// `rejectUnauthorized: false`.
    #[derive(Debug)]
    pub struct NoVerify(pub rustls::crypto::WebPkiSupportedAlgorithms);

    impl ServerCertVerifier for NoVerify {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(m, c, d, &self.0)
        }

        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(m, c, d, &self.0)
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.supported_schemes()
        }
    }
}

/// Node's default writable high-water mark for a socket (what `socket.write()` compares against).
const WRITE_HWM: usize = 64 * 1024;

struct Shared {
    messages: RefCell<Vec<RtmpMessage>>,
    closed: Cell<bool>,
    paused: Cell<bool>,
    hs_done: Cell<bool>,
    hs_reply: RefCell<Option<Vec<u8>>>,
    /// Bytes handed to `write` and not yet written to the OS.
    pending: Cell<usize>,
    drained: Notify,
}

/// Minimal raw RTMP client for malformed-input tests.
pub struct RawRtmpClient {
    shared: Rc<Shared>,
    tx: mpsc::UnboundedSender<Bytes>,
    tasks: Vec<AbortHandle>,
    writer: ChunkWriter,
    /// Send commands as AMF3 type 17 (leading 0 byte) instead of AMF0 type 20.
    pub amf3_commands: Cell<bool>,
    /// C1 (1536 bytes) of the last C0+C1 sent by this client.
    c1: RefCell<Option<Vec<u8>>>,
}

impl Drop for RawRtmpClient {
    fn drop(&mut self) {
        self.destroy();
    }
}

impl RawRtmpClient {
    pub async fn connect(port: u16) -> std::io::Result<RawRtmpClient> {
        let s = TcpStream::connect(("127.0.0.1", port)).await?;
        Ok(Self::new(Box::new(s)))
    }

    /// TLS client (certificate not verified).
    pub async fn connect_tls(port: u16) -> std::io::Result<RawRtmpClient> {
        Self::connect_tls_with(port, None, false).await
    }

    /// `connectTls(port, { prefix, splitPrefix })`: `prefix` (a PROXY header) is sent in the same write as the first TLS
    /// bytes, or alone first (with a 100 ms pause before the TLS bytes) with `split_prefix`.
    #[allow(deprecated)]
    pub async fn connect_tls_with(
        port: u16,
        prefix: Option<Vec<u8>>,
        split_prefix: bool,
    ) -> std::io::Result<RawRtmpClient> {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await?;
        let mut joined = None;
        if let Some(p) = prefix {
            if split_prefix {
                s.write_all(&p).await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
            } else {
                joined = Some(p);
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(noverify::NoVerify(
                provider.signature_verification_algorithms,
            )))
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::IpAddress(rustls::pki_types::IpAddr::from(
            "127.0.0.1".parse::<std::net::Ipv4Addr>().unwrap(),
        ));
        let t = tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(
                name,
                FirstWritePrefix {
                    prefix: joined,
                    inner: s,
                },
            )
            .await?;
        Ok(Self::new(Box::new(t)))
    }

    fn new(io: Box<dyn Io>) -> RawRtmpClient {
        let (mut rd, mut wr) = tokio::io::split(io);
        let shared = Rc::new(Shared {
            messages: RefCell::new(Vec::new()),
            closed: Cell::new(false),
            paused: Cell::new(false),
            hs_done: Cell::new(false),
            hs_reply: RefCell::new(None),
            pending: Cell::new(0),
            drained: Notify::new(),
        });
        let (tx, mut rx) = mpsc::unbounded_channel::<Bytes>();
        let sh = Rc::clone(&shared);
        let writer_task = tokio::task::spawn_local(async move {
            while let Some(b) = rx.recv().await {
                let n = b.len();
                if wr.write_all(&b).await.is_err() {
                    // a write error destroys a Node socket ('error', then 'close'): `closed` / `destroyed` become true
                    sh.closed.set(true);
                    sh.drained.notify_waiters();
                    break;
                }
                sh.pending.set(sh.pending.get().saturating_sub(n));
                if sh.pending.get() == 0 {
                    sh.drained.notify_waiters();
                }
            }
        });
        let sh = Rc::clone(&shared);
        let tx2 = tx.clone();
        let reader_task = tokio::task::spawn_local(async move {
            let sink = Rc::clone(&sh);
            let parser = ChunkParser::new(ChunkParserOptions {
                max_message_bytes: 1 << 24,
                initial_limit: None,
                on_message: Box::new(move |m| sink.messages.borrow_mut().push(m)),
            });
            let mut hs_buf: Vec<u8> = Vec::new();
            let mut buf = vec![0u8; 65536];
            loop {
                while sh.paused.get() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let n = match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let d = &buf[..n];
                if sh.hs_done.get() {
                    let _ = parser.push(Bytes::copy_from_slice(d));
                    continue;
                }
                hs_buf.extend_from_slice(d);
                if hs_buf.len() > 2 * 1536 {
                    sh.hs_done.set(true);
                    *sh.hs_reply.borrow_mut() = Some(hs_buf[..1 + 2 * 1536].to_vec());
                    // C2 (content ignored)
                    sh.pending.set(sh.pending.get() + 1536);
                    let _ = tx2.send(Bytes::from(vec![0u8; 1536]));
                    let rest = Bytes::copy_from_slice(&hs_buf[1 + 2 * 1536..]);
                    hs_buf.clear();
                    let _ = parser.push(rest);
                }
            }
            sh.closed.set(true);
        });
        RawRtmpClient {
            shared,
            tx,
            tasks: vec![writer_task.abort_handle(), reader_task.abort_handle()],
            writer: ChunkWriter::new(),
            amf3_commands: Cell::new(false),
            c1: RefCell::new(None),
        }
    }

    pub fn messages(&self) -> Vec<RtmpMessage> {
        self.shared.messages.borrow().clone()
    }

    pub fn closed(&self) -> bool {
        self.shared.closed.get()
    }

    /// S0+S1+S2 as received.
    pub fn hs_reply(&self) -> Option<Vec<u8>> {
        self.shared.hs_reply.borrow().clone()
    }

    pub fn c1(&self) -> Option<Vec<u8>> {
        self.c1.borrow().clone()
    }

    /// `socket.write(buf)`: queues; false when the queue is at the high-water mark (then wait for `drain`).
    pub fn write(&self, buf: Bytes) -> bool {
        self.shared
            .pending
            .set(self.shared.pending.get() + buf.len());
        let _ = self.tx.send(buf);
        self.shared.pending.get() < WRITE_HWM
    }

    /// Waits for the `drain` event (the write queue is empty).
    pub async fn drain(&self) {
        while self.shared.pending.get() > 0 && !self.shared.closed.get() {
            let _ = tokio::time::timeout(Duration::from_millis(50), self.shared.drained.notified())
                .await;
        }
    }

    /// `socket.pause()`: stops reading.
    pub fn pause(&self) {
        self.shared.paused.set(true);
    }

    /// `socket.destroyed`.
    pub fn destroyed(&self) -> bool {
        self.shared.closed.get()
    }

    /// Sends C0+C1. `version` defaults to 3, `c1` to 1536 bytes of 7.
    pub fn send_c0c1(&self, version: u8, c1: Option<Vec<u8>>) {
        let c1 = c1.unwrap_or_else(|| vec![7u8; 1536]);
        let mut out = vec![version];
        out.extend_from_slice(&c1);
        *self.c1.borrow_mut() = Some(c1);
        self.write(Bytes::from(out));
    }

    /// Digest handshake: C1 with a valid digest in `scheme`; verifies the S1 and S2 digests and returns the result.
    pub async fn handshake_digest(&self, scheme: DigestScheme) -> DigestVerdict {
        self.send_c0c1(3, Some(build_digest_c1(scheme, DEFAULT_C1_VERSION)));
        self.until(|| self.shared.hs_done.get(), "handshake", 10000)
            .await
            .unwrap();
        let r = self.hs_reply().unwrap();
        verify_digest_reply(&self.c1().unwrap(), &r[1..1537], &r[1537..3073], scheme)
    }

    /// Waits for S0+S1+S2 after the C0+C1 was sent.
    pub async fn wait_handshake(&self, timeout_ms: u64) -> Result<(), String> {
        self.until(|| self.shared.hs_done.get(), "handshake", timeout_ms)
            .await
    }

    /// connect, createStream and publish (the handshake must be done).
    pub fn start_publish(&self, key: &str, app: &str) {
        self.connect_app(app);
        self.send_command(0, &[s("createStream"), n(2.0), Amf0Value::Null]);
        self.send_command(1, &[s("publish"), n(0.0), Amf0Value::Null, s(key), s(app)]);
    }

    /// The `onStatus` info object of the first onStatus command received, if any.
    pub fn on_status(&self) -> Option<Amf0Value> {
        for m in self.shared.messages.borrow().iter() {
            if m.type_id != 20 {
                continue;
            }
            let v = decode_all(&m.payload).unwrap();
            if v.first() == Some(&s("onStatus")) {
                return v.get(3).cloned();
            }
        }
        None
    }

    /// `onStatus()?.code`.
    pub fn on_status_code(&self) -> Option<String> {
        match self.on_status()? {
            Amf0Value::Object(o) => match o.get("code") {
                Some(Amf0Value::String(c)) => Some(c.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    pub async fn handshake(&self) {
        self.send_c0c1(3, None);
        self.until(|| self.shared.hs_done.get(), "handshake", 10000)
            .await
            .unwrap();
    }

    pub fn send_raw(&self, buf: &[u8]) {
        self.write(Bytes::copy_from_slice(buf));
    }

    pub fn send_message(
        &self,
        csid: u32,
        type_id: u8,
        stream_id: u32,
        timestamp: i64,
        payload: &[u8],
    ) {
        let b = self
            .writer
            .write(csid, type_id, stream_id, timestamp, payload)
            .unwrap();
        self.write(b);
    }

    pub fn send_command(&self, stream_id: u32, values: &[Amf0Value]) {
        if self.amf3_commands.get() {
            self.send_command3(stream_id, values);
        } else {
            self.send_message(3, 20, stream_id, 0, &encode(values).unwrap());
        }
    }

    /// AMF3 command (type 17): leading format byte 0, then an AMF0 command.
    pub fn send_command3(&self, stream_id: u32, values: &[Amf0Value]) {
        let mut p = vec![0u8];
        p.extend(encode(values).unwrap());
        self.send_message(3, 17, stream_id, 0, &p);
    }

    /// AMF3 data message (type 15): leading format byte 0, then AMF0 values.
    pub fn send_data3(&self, stream_id: u32, values: &[Amf0Value]) {
        let mut p = vec![0u8];
        p.extend(encode(values).unwrap());
        self.send_message(4, 15, stream_id, 0, &p);
    }

    /// Aggregate message (type 22) wrapping `tags`.
    pub fn send_aggregate(&self, stream_id: u32, timestamp: i64, tags: &[FlvTag]) {
        self.send_message(6, 22, stream_id, timestamp, &build_aggregate_payload(tags));
    }

    pub fn connect_app(&self, app: &str) {
        let mut o = neolab_media_engine::rtmp::amf0::Amf0Object::new();
        o.insert("app", s(app));
        o.insert("tcUrl", s(&format!("rtmp://127.0.0.1/{app}")));
        self.send_command(0, &[s("connect"), n(1.0), Amf0Value::Object(o)]);
    }

    pub fn set_chunk_size(&self, size: u32) {
        self.send_message(2, 1, 0, 0, &size.to_be_bytes());
    }

    pub async fn until(
        &self,
        mut f: impl FnMut() -> bool,
        label: &str,
        timeout_ms: u64,
    ) -> Result<(), String> {
        let start = Instant::now();
        while !f() {
            if start.elapsed().as_millis() as u64 > timeout_ms {
                return Err(format!("client timeout: {label}"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    pub async fn wait_closed(&self) {
        self.until(|| self.shared.closed.get(), "socket close", 10000)
            .await
            .unwrap();
    }

    /// True when a type-20 message payload contains `needle` (`m.payload.includes(Buffer.from(code))`).
    pub fn has_status(&self, code: &str) -> bool {
        self.shared
            .messages
            .borrow()
            .iter()
            .any(|m| m.type_id == 20 && m.payload.windows(code.len()).any(|w| w == code.as_bytes()))
    }

    pub fn destroy(&self) {
        for t in &self.tasks {
            t.abort();
        }
        self.shared.closed.set(true);
    }
}

fn s(v: &str) -> Amf0Value {
    Amf0Value::String(v.to_string())
}

fn n(v: f64) -> Amf0Value {
    Amf0Value::Number(v)
}

/// An AMF0 value as JSON (for `toMatchObject`-style checks): numbers as f64, `undefined` as null.
pub fn amf_to_json(v: &Amf0Value) -> serde_json::Value {
    use serde_json::{Map, Value};
    match v {
        Amf0Value::Number(x) => serde_json::Number::from_f64(*x).map_or(Value::Null, Value::Number),
        Amf0Value::Boolean(b) => Value::Bool(*b),
        Amf0Value::String(t) => Value::String(t.clone()),
        Amf0Value::Null | Amf0Value::Undefined => Value::Null,
        Amf0Value::Object(o) => Value::Object(
            o.entries()
                .into_iter()
                .map(|(k, v)| (k.to_string(), amf_to_json(v)))
                .collect::<Map<_, _>>(),
        ),
        other => Value::String(format!("{other:?}")),
    }
}
