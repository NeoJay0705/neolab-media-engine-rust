//! RT: translation of `test/reload.test.ts` (Node engine v0.1.0), P7 V3: `reload` with temporary files, on real in-process
//! listeners (HTTPS, RTMPS, control, hook and event receivers). 18 `it` cases, 18 Rust tests. Every secret and key below is
//! also checked against every captured log line. Certificates are made with the `openssl` CLI; the presented certificate is
//! read with a TLS client that does not verify (`rejectUnauthorized: false`) and compared by its SHA-256 fingerprint.
//!
//! The vitest default timeout (5000 ms) is kept for every test.

mod helpers;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use helpers::harness::{run, wait_for};
use helpers::rtmp_client::{RawRtmpClient, noverify};
use helpers::{Stub, StubReply, StubRequest, start_stub_hook};
use neolab_media_engine::config::{TlsConfig, load_config};
use neolab_media_engine::control::server::{
    ControlRtmp, ControlServer, ControlServerOptions, DrainState, SubscribeHandler,
    create_control_server,
};
use neolab_media_engine::events::{Endpoints, EventSender, EventSenderOptions};
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::http::h1::{Request, ResponseHandle};
use neolab_media_engine::http::server::{HttpServer, HttpServerOptions, create_http_server};
use neolab_media_engine::log::{LogSink, create_logger};
use neolab_media_engine::metrics::engine::{
    EngineMetricSources, EngineMetrics, create_engine_metrics,
};
use neolab_media_engine::reload::credentials::Credentials;
use neolab_media_engine::reload::{ReloadDeps, ReloadResult, Reloader, create_reloader};
use neolab_media_engine::rtmp::server::{
    CloseReason, IngestInfo, MediaSink, RtmpServer, RtmpServerOptions, SinkControl,
    create_rtmp_server,
};
use neolab_media_engine::rtmp::sink::SinkError;
use neolab_media_engine::tls::{TlsPaths, load_tls_material};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TIMEOUT: u64 = 5000;

// ------------------------------------------------------------------ certificates

#[derive(Clone)]
struct Pair {
    cert_path: String,
    key_path: String,
    fingerprint: String,
}

fn dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("engine-reload-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    })
}

static CERT_N: AtomicUsize = AtomicUsize::new(0);

fn next_n() -> usize {
    CERT_N.fetch_add(1, Ordering::SeqCst)
}

fn fingerprint_of_der(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn fingerprint_of_file(cert_path: &str) -> String {
    let bytes = std::fs::read(cert_path).unwrap();
    let cert = CertificateDer::pem_slice_iter(&bytes)
        .next()
        .expect("a certificate")
        .unwrap();
    fingerprint_of_der(&cert)
}

fn make_pair() -> Pair {
    let n = next_n();
    let cert_path = dir().join(format!("{n}-cert.pem"));
    let key_path = dir().join(format!("{n}-key.pem"));
    let out = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            key_path.to_str().unwrap(),
            "-out",
            cert_path.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            &format!("/CN=cert{n}"),
            "-addext",
            "subjectAltName=IP:127.0.0.1",
        ])
        .output()
        .expect("openssl CLI");
    assert!(
        out.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cert_path = cert_path.to_str().unwrap().to_string();
    Pair {
        fingerprint: fingerprint_of_file(&cert_path),
        cert_path,
        key_path: key_path.to_str().unwrap().to_string(),
    }
}

struct Pairs {
    http_a: Pair,
    http_b: Pair,
    rtmps_a: Pair,
    rtmps_b: Pair,
}

/// Made once per test process (`const pairs` of the Node file), with the key-body lines that must never be logged.
fn pairs() -> &'static (Pairs, Vec<String>) {
    static PAIRS: OnceLock<(Pairs, Vec<String>)> = OnceLock::new();
    PAIRS.get_or_init(|| {
        let p = Pairs {
            http_a: make_pair(),
            http_b: make_pair(),
            rtmps_a: make_pair(),
            rtmps_b: make_pair(),
        };
        let _spare = make_pair();
        let mut bodies = Vec::new();
        for pair in [&p.http_a, &p.http_b, &p.rtmps_a, &p.rtmps_b, &_spare] {
            // Any 20+ character line of the PEM body is key material that must never be logged.
            for line in std::fs::read_to_string(&pair.key_path).unwrap().split('\n') {
                if line.len() >= 20 && !line.starts_with("-----") {
                    bodies.push(line.to_string());
                }
            }
        }
        (p, bodies)
    })
}

// ------------------------------------------------------------------ secrets

struct Secrets {
    hook_old: &'static str,
    hook_new: &'static str,
    ctl_old: &'static str,
    ctl_new: &'static str,
    meta_old: &'static str,
    meta_new: &'static str,
    shield_old: &'static str,
    shield_new: &'static str,
}

const S: Secrets = Secrets {
    hook_old: "HOOKSECRET-OLD-7f1a",
    hook_new: "HOOKSECRET-NEW-91bc",
    ctl_old: "CTLSECRET-OLD-33d2",
    ctl_new: "CTLSECRET-NEW-5e0f",
    meta_old: "METASECRET-OLD-a912",
    meta_new: "METASECRET-NEW-c4d8",
    shield_old: "SHIELDSECRET-OLD-0b7e",
    shield_new: "SHIELDSECRET-NEW-d65a",
};

fn all_secrets() -> [&'static str; 8] {
    [
        S.hook_old,
        S.hook_new,
        S.ctl_old,
        S.ctl_new,
        S.meta_old,
        S.meta_new,
        S.shield_old,
        S.shield_new,
    ]
}

// ------------------------------------------------------------------ fixture

struct NopSink;

impl MediaSink for NopSink {
    fn on_audio(&self, _: u32, _: Bytes) -> Result<(), SinkError> {
        Ok(())
    }
    fn on_video(&self, _: u32, _: Bytes) -> Result<(), SinkError> {
        Ok(())
    }
    fn close(&self, _: CloseReason) {}
}

/// A metadata stand-in that keeps the subscription open.
#[derive(Default)]
struct KeepOpen {
    open: RefCell<Vec<ResponseHandle>>,
}

impl SubscribeHandler for KeepOpen {
    fn handle_subscribe(&self, _req: Request, res: ResponseHandle) {
        res.write_head(
            200,
            vec![("Content-Type".into(), "application/x-ndjson".into())],
        );
        res.write(Bytes::from_static(b"{}\n"));
        self.open.borrow_mut().push(res);
    }
}

type Json = Value;

struct Fixture {
    reloader: Reloader,
    credentials: Rc<Credentials>,
    http_port: u16,
    rtmps_port: Option<u16>,
    rtmp_port: u16,
    control_port: u16,
    hook: Stub,
    events_stub: Stub,
    events: EventSender,
    events_ok: Rc<Cell<bool>>,
    config_path: String,
    lines: Rc<RefCell<Vec<String>>>,
    initial: Json,
    metrics: Rc<EngineMetrics>,
    http_server: HttpServer,
    control_server: ControlServer,
    rtmp: RtmpServer,
    store: HlsStore,
}

#[derive(Clone, Copy)]
struct StartOpts {
    tls_http: bool,
    tls_rtmps: bool,
    shield: bool,
}

impl Default for StartOpts {
    fn default() -> Self {
        StartOpts {
            tls_http: true,
            tls_rtmps: true,
            shield: true,
        }
    }
}

async fn start(o: StartOpts) -> Fixture {
    let p = &pairs().0;
    let hook = start_stub_hook(|_| StubReply::json(&json!({ "allow": false }))).await;
    let events_ok = Rc::new(Cell::new(true));
    let ok = Rc::clone(&events_ok);
    let events_stub =
        start_stub_hook(move |_| StubReply::status(if ok.get() { 204 } else { 500 }, &[], ""))
            .await;
    let config_path = dir()
        .join(format!("config-{}.json", next_n()))
        .to_str()
        .unwrap()
        .to_string();
    let mut initial = json!({
        "nodeId": "node-reload",
        "rtmp": { "host": "127.0.0.1", "port": 0, "idleTimeoutMs": 20000 },
        "hook": { "url": hook.url, "secret": S.hook_old },
        "http": { "host": "127.0.0.1", "port": 0 },
        "control": { "host": "127.0.0.1", "port": 0, "secret": S.ctl_old },
        "metadata": { "secret": S.meta_old },
        "events": { "url": events_stub.url, "timeoutMs": 2000 },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
        "log": { "level": "debug" },
    });
    if o.tls_rtmps {
        initial["rtmps"] = json!({ "host": "127.0.0.1", "port": 0, "certPath": p.rtmps_a.cert_path, "keyPath": p.rtmps_a.key_path });
    }
    if o.shield {
        initial["http"]["shieldSecret"] = json!(S.shield_old);
    }
    if o.tls_http {
        initial["http"]["tls"] =
            json!({ "certPath": p.http_a.cert_path, "keyPath": p.http_a.key_path });
    }
    std::fs::write(&config_path, initial.to_string()).unwrap();
    let config = Rc::new(load_config(&config_path).unwrap_or_else(|e| panic!("config: {e}")));

    let lines: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sink_lines = Rc::clone(&lines);
    let sink: LogSink = Rc::new(move |l: &str| sink_lines.borrow_mut().push(l.to_string()));
    let logger = create_logger(Some(sink), None, None);
    let credentials = Rc::new(Credentials::from_config(&config));
    let metrics = Rc::new(create_engine_metrics(EngineMetricSources {
        connections: Box::new(|| 0.0),
        drain_mode: Box::new(|| neolab_media_engine::control::server::DrainMode::None),
        subscriptions: Box::new(Vec::new),
        max_streams: None,
        transcode: None,
        recording: None,
    }));
    let creds = Rc::clone(&credentials);
    let mut eo = EventSenderOptions::new(
        &config.node_id,
        "boot-reload",
        move || creds.current().hook_secret.clone(),
        logger.clone(),
    );
    eo.initial_backoff_ms = Some(30);
    eo.max_backoff_ms = Some(60);
    let events = EventSender::new(config.events.clone(), eo);
    let store = HlsStore::new(StoreOptions {
        hls: config.hls.clone(),
        logger: Some(logger.clone()),
        mono: None,
    });
    let tls_of = |name: &str, c: &TlsConfig| {
        load_tls_material(
            name,
            &TlsPaths {
                cert_path: &c.cert_path,
                key_path: &c.key_path,
            },
        )
        .unwrap()
    };
    let http_server = create_http_server(HttpServerOptions {
        config: Rc::clone(&config),
        logger: logger.clone(),
        store: store.clone(),
        tls: config.http.tls.as_ref().map(|t| tls_of("http.tls", t)),
        credentials: Some(Rc::clone(&credentials)),
        metrics: None,
        h1: None,
    })
    .unwrap();
    let mut ro = RtmpServerOptions::new(
        Rc::clone(&config),
        config.node_id.clone(),
        "boot-reload",
        logger.clone(),
        Rc::new(|_: IngestInfo, _: SinkControl| Ok(Rc::new(NopSink) as Rc<dyn MediaSink>)),
    );
    ro.credentials = Some(Rc::clone(&credentials));
    ro.tls = config.rtmps.as_ref().map(|t| {
        load_tls_material(
            "rtmps",
            &TlsPaths {
                cert_path: &t.cert_path,
                key_path: &t.key_path,
            },
        )
        .unwrap()
    });
    let rtmp = create_rtmp_server(ro).unwrap();
    let control_server = create_control_server(ControlServerOptions {
        config: Rc::clone(&config),
        node_id: config.node_id.clone(),
        boot_id: "boot-reload".into(),
        logger: logger.clone(),
        rtmp: Rc::new(rtmp.clone()) as Rc<dyn ControlRtmp>,
        drain: Rc::new(DrainState::default()),
        metadata: Rc::new(KeepOpen::default()),
        credentials: Some(Rc::clone(&credentials)),
        metrics: None,
        h1: None,
    });
    let h = http_server.listen().await.unwrap();
    let c = control_server.listen().await.unwrap();
    let r = rtmp.listen().await.unwrap();
    let m = Rc::clone(&metrics);
    let reloader = create_reloader(ReloadDeps {
        config: Rc::clone(&config),
        credentials: Rc::clone(&credentials),
        http: http_server.clone(),
        rtmp: rtmp.clone(),
        logger,
        on_result: Some(Box::new(move |ok| m.config_reload(ok))),
    });
    Fixture {
        reloader,
        credentials,
        http_port: h.port,
        rtmps_port: r.tls_port,
        rtmp_port: r.port,
        control_port: c.port,
        hook,
        events_stub,
        events,
        events_ok,
        config_path,
        lines,
        initial,
        metrics,
        http_server,
        control_server,
        rtmp,
        store,
    }
}

impl Fixture {
    fn logs(&self) -> Vec<Value> {
        self.lines
            .borrow()
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Rewrites the config file: `mutate` gets the start config JSON.
    fn write(&self, mutate: impl FnOnce(&mut Json)) {
        let mut c = self.initial.clone();
        mutate(&mut c);
        std::fs::write(&self.config_path, c.to_string()).unwrap();
    }

    fn write_raw(&self, text: &str) {
        std::fs::write(&self.config_path, text).unwrap();
    }

    fn reload(&self) -> ReloadResult {
        self.reloader.reload(&self.config_path)
    }

    fn counter(&self, result: &str) -> i64 {
        let text = self.metrics.registry.render().unwrap();
        let prefix = format!("engine_config_reloads_total{{result=\"{result}\"}} ");
        text.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .map_or(-1, |v| v.parse().unwrap())
    }

    fn rtmps(&self) -> u16 {
        self.rtmps_port.expect("rtmps listener")
    }

    /// The no-secret-in-logs check: no captured line contains a secret value or key material. Then stops the fixture.
    async fn finish(self) {
        let text = self.lines.borrow().join("");
        let bodies = &pairs().1;
        let mut problems = Vec::new();
        for s in all_secrets() {
            if text.contains(s) {
                problems.push(format!("log contains {s}"));
            }
        }
        if bodies.iter().any(|k| text.contains(k.as_str())) {
            problems.push("log contains key material".to_string());
        }
        if text.contains("PRIVATE KEY") {
            problems.push("log contains PRIVATE KEY".to_string());
        }
        self.events.flush(50).await;
        self.http_server.close().await;
        self.control_server.close().await;
        self.rtmp.close().await;
        self.hook.close();
        self.events_stub.close();
        self.store.close();
        assert!(problems.is_empty(), "{problems:?}");
    }
}

fn ok(ignored: &[&str]) -> ReloadResult {
    ReloadResult::Ok {
        ignored: ignored.iter().map(|s| s.to_string()).collect(),
    }
}

// ------------------------------------------------------------------ clients

#[allow(deprecated)] // the ring provider has no post-quantum groups (as in the RTMP client helper)
fn tls_client_config() -> Arc<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(noverify::NoVerify(
            provider.signature_verification_algorithms,
        )))
        .with_no_client_auth();
    Arc::new(cfg)
}

async fn tls_connect(port: u16) -> tokio_rustls::client::TlsStream<TcpStream> {
    let s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let name = rustls::pki_types::ServerName::IpAddress(rustls::pki_types::IpAddr::from(
        "127.0.0.1".parse::<std::net::Ipv4Addr>().unwrap(),
    ));
    tokio_rustls::TlsConnector::from(tls_client_config())
        .connect(name, s)
        .await
        .unwrap()
}

/// `fingerprintOf(port)`: the SHA-256 fingerprint of the certificate a new handshake is given.
async fn fingerprint_of(port: u16) -> String {
    let s = tls_connect(port).await;
    let certs = s.get_ref().1.peer_certificates().expect("a certificate");
    fingerprint_of_der(&certs[0])
}

trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> Io for T {}

/// Reads up to and including the blank line after the response head; returns the head text and the bytes after it.
async fn read_head(s: &mut dyn Io, buf: &mut Vec<u8>) -> String {
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).into_owned();
            buf.drain(..i + 4);
            return head;
        }
        let mut tmp = [0u8; 4096];
        let n = s.read(&mut tmp).await.expect("response");
        assert!(n > 0, "connection closed before the response head");
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn status_of(head: &str) -> u16 {
    head.split(' ').nth(1).unwrap().parse().unwrap()
}

struct Req<'a> {
    port: u16,
    tls: bool,
    method: &'a str,
    path: &'a str,
    auth: Option<&'a str>,
    /// Resolve at the response head and drop the connection.
    early: bool,
}

fn request_text(r: &Req, close: bool) -> String {
    let mut t = format!("{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\n", r.method, r.path);
    if close {
        t += "Connection: close\r\n";
    }
    if let Some(a) = r.auth {
        t += &format!("Authorization: Bearer {a}\r\n");
    }
    if r.method == "POST" {
        t += "Content-Length: 0\r\n";
    }
    t + "\r\n"
}

/// One request over a fresh connection (`agent: false`); the status code.
async fn request(r: Req<'_>) -> u16 {
    let mut s: Box<dyn Io> = if r.tls {
        Box::new(tls_connect(r.port).await)
    } else {
        Box::new(TcpStream::connect(("127.0.0.1", r.port)).await.unwrap())
    };
    s.write_all(request_text(&r, true).as_bytes())
        .await
        .unwrap();
    let mut buf = Vec::new();
    let head = read_head(&mut *s, &mut buf).await;
    let status = status_of(&head);
    if !r.early {
        let mut tmp = [0u8; 4096];
        while matches!(s.read(&mut tmp).await, Ok(n) if n > 0) {}
    }
    status
}

async fn control(f: &Fixture, token: Option<&str>) -> u16 {
    request(Req {
        port: f.control_port,
        tls: false,
        method: "GET",
        path: "/v1/connections",
        auth: token,
        early: false,
    })
    .await
}

async fn subscribe(f: &Fixture, token: Option<&str>) -> u16 {
    request(Req {
        port: f.control_port,
        tls: false,
        method: "POST",
        path: "/v1/metadata/subscribe",
        auth: token,
        early: true,
    })
    .await
}

async fn shield(f: &Fixture, token: Option<&str>, tls_on: bool) -> u16 {
    request(Req {
        port: f.http_port,
        tls: tls_on,
        method: "GET",
        path: "/live/none/llhls.m3u8",
        auth: token,
        early: false,
    })
    .await
}

/// One admission hook call; resolves with the Authorization header the backend received.
async fn hook_call_auth(f: &Fixture) -> Option<String> {
    let before = f.hook.requests.borrow().len();
    let c = RawRtmpClient::connect(f.rtmp_port).await.unwrap();
    c.handshake().await;
    c.start_publish("stream-key", "live");
    let req: StubRequest = wait_for(
        || f.hook.requests.borrow().get(before).cloned(),
        5000,
        "hook call",
    )
    .await;
    c.destroy();
    req.header("authorization").map(str::to_string)
}

/// A keep-alive HTTPS connection (`https.Agent({ keepAlive: true })`).
struct KeepAlive {
    s: tokio_rustls::client::TlsStream<TcpStream>,
    buf: Vec<u8>,
}

impl KeepAlive {
    async fn get(&mut self, path: &str, auth: &str) -> u16 {
        let r = Req {
            port: 0,
            tls: true,
            method: "GET",
            path,
            auth: Some(auth),
            early: false,
        };
        self.s
            .write_all(request_text(&r, false).as_bytes())
            .await
            .unwrap();
        let head = read_head(&mut self.s, &mut self.buf).await;
        let len: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
        while self.buf.len() < len {
            let mut tmp = [0u8; 4096];
            let n = self.s.read(&mut tmp).await.unwrap();
            assert!(n > 0, "connection closed in the body");
            self.buf.extend_from_slice(&tmp[..n]);
        }
        self.buf.drain(..len);
        status_of(&head)
    }
}

// ------------------------------------------------------------------ tests

/// Runs one failing reload and checks that nothing was applied.
async fn expect_failure(f: &Fixture, prepare: impl FnOnce(), expected: &str) -> String {
    let before = f.credentials.current();
    let fp_http = fingerprint_of(f.http_port).await;
    let fp_rtmps = fingerprint_of(f.rtmps()).await;
    prepare();
    let r = f.reload();
    let error = match r {
        ReloadResult::Failed { error } => error,
        other => panic!("expected a failure, got {other:?}"),
    };
    assert!(
        error.contains(expected) || regex_like(&error, expected),
        "error {error:?} does not match {expected:?}"
    );
    assert!(Rc::ptr_eq(&f.credentials.current(), &before)); // the very same snapshot object
    assert_eq!(fingerprint_of(f.http_port).await, fp_http);
    assert_eq!(fingerprint_of(f.rtmps()).await, fp_rtmps);
    // old secrets still accepted, new ones still refused
    assert_eq!(control(f, Some(S.ctl_old)).await, 200);
    assert_eq!(control(f, Some(S.ctl_new)).await, 401);
    assert_eq!(f.counter("failure"), 1);
    assert_eq!(f.counter("success"), 0);
    let logs = f.logs();
    let warn: Vec<&Value> = logs
        .iter()
        .filter(|l| l["msg"] == "config reload failed")
        .collect();
    assert_eq!(warn.len(), 1);
    assert_eq!(warn[0]["level"], "warn");
    assert_eq!(warn[0]["error"], json!(error));
    assert!(!logs.iter().any(|l| l["msg"] == "config reloaded"));
    error
}

/// The expected texts of the Node cases are regular expressions of the form `a.*b` (in order, anything between) or a plain
/// text with `\.` escapes; this is the check for that small language.
fn regex_like(text: &str, pattern: &str) -> bool {
    let mut rest = text;
    for part in pattern.split(".*") {
        let part = part.replace("\\.", ".");
        match rest.find(&part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    true
}

fn with_new_secrets(c: &mut Json) {
    c["hook"]["secret"] = json!(S.hook_new);
    c["control"]["secret"] = json!([S.ctl_old, S.ctl_new]);
    c["metadata"] = json!({ "secret": [S.meta_old, S.meta_new] });
}

/// Node `test/reload.test.ts:291`: "invalid JSON with a secret next to the syntax error: failure, the message names the path and quotes no content"
#[tokio::test]
async fn invalid_json_with_a_secret_next_to_the_syntax_error_failure_the_message_names_the_path_and_quotes_no_content()
 {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let text = format!(
            "{{\"control\":{{\"secret\":[\"{}\",\"{}\",]}}}}",
            S.ctl_old, S.ctl_new
        );
        let error = expect_failure(&f, || f.write_raw(&text), "invalid JSON").await;
        assert!(error.contains(&f.config_path));
        assert!(!error.contains(S.ctl_new));
        assert!(!error.contains("Unexpected token"));
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:299`: "an unreadable config file: failure with path and error code"
#[tokio::test]
async fn an_unreadable_config_file_failure_with_path_and_error_code() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let error = expect_failure(
            &f,
            || std::fs::remove_file(&f.config_path).unwrap(),
            "cannot read config file .*ENOENT",
        )
        .await;
        assert!(error.contains(&f.config_path));
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:305`: "an invalid value (an empty control.secret list next to a new hook.secret): failure"
#[tokio::test]
async fn an_invalid_value_an_empty_control_secret_list_next_to_a_new_hook_secret_failure() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        expect_failure(
            &f,
            || {
                f.write(|c| {
                    with_new_secrets(c);
                    c["control"] = json!({ "host": "127.0.0.1", "port": 0, "secret": [] });
                })
            },
            "control.secret",
        )
        .await;
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:310`: "an unreadable certificate (missing file) in http.tls or rtmps: failure with path and code, new secrets not applied"
#[tokio::test]
async fn an_unreadable_certificate_missing_file_in_http_tls_or_rtmps_failure_with_path_and_code_new_secrets_not_applied()
 {
    run(TIMEOUT, async {
        for block in ["http.tls", "rtmps"] {
            let f = start(StartOpts::default()).await;
            let missing = dir()
                .join(format!("missing-{}.pem", next_n()))
                .to_str()
                .unwrap()
                .to_string();
            let p = &pairs().0;
            let error = expect_failure(
                &f,
                || {
                    f.write(|c| {
                        with_new_secrets(c);
                        if block == "rtmps" {
                            c["rtmps"]["certPath"] = json!(missing);
                        } else {
                            c["http"]["tls"] =
                                json!({ "certPath": missing, "keyPath": p.http_a.key_path });
                        }
                    })
                },
                "cannot read certPath file",
            )
            .await;
            assert!(error.contains(&missing));
            assert!(error.contains("ENOENT"));
            assert!(error.contains(block));
            f.finish().await; // one fixture per iteration; counters are per fixture
        }
    })
    .await;
}

/// Node `test/reload.test.ts:331`: "a corrupt certificate file: failure"
#[tokio::test]
async fn a_corrupt_certificate_file_failure() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let bad = dir().join(format!("garbage-{}.pem", next_n()));
        std::fs::write(&bad, "not a certificate\n").unwrap();
        expect_failure(
            &f,
            || {
                f.write(|c| {
                    with_new_secrets(c);
                    c["rtmps"]["certPath"] = json!(bad.to_str().unwrap());
                })
            },
            "is not a valid certificate",
        )
        .await;
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:338`: "a key that does not match the certificate: failure"
#[tokio::test]
async fn a_key_that_does_not_match_the_certificate_failure() {
    run(TIMEOUT, async {
        for block in ["http.tls", "rtmps"] {
            let f = start(StartOpts::default()).await;
            let p = &pairs().0;
            let error = expect_failure(
                &f,
                || {
                    f.write(|c| {
                        with_new_secrets(c);
                        if block == "rtmps" {
                            c["rtmps"]["certPath"] = json!(p.rtmps_b.cert_path);
                            c["rtmps"]["keyPath"] = json!(p.rtmps_a.key_path);
                        } else {
                            c["http"]["tls"] = json!({ "certPath": p.http_b.cert_path, "keyPath": p.http_a.key_path });
                        }
                    })
                },
                "does not match certPath",
            )
            .await;
            assert!(error.contains(block));
            f.finish().await;
        }
    })
    .await;
}

/// Node `test/reload.test.ts:358`: "changed certPath / keyPath pointing to new files: new handshakes present the new certificates, open TLS connections stay open"
#[tokio::test]
async fn changed_cert_path_key_path_pointing_to_new_files_new_handshakes_present_the_new_certificates_open_tls_connections_stay_open()
 {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let p = &pairs().0;
        assert_eq!(fingerprint_of(f.http_port).await, p.http_a.fingerprint);
        assert_eq!(fingerprint_of(f.rtmps()).await, p.rtmps_a.fingerprint);

        // Open before the reload: an RTMPS socket (RTMP handshake not yet done) and an HTTPS keep-alive connection.
        let old_rtmps = RawRtmpClient::connect_tls(f.rtmps()).await.unwrap(); // a TLS socket
        let mut agent = KeepAlive {
            s: tls_connect(f.http_port).await,
            buf: Vec::new(),
        };
        // the first request on a connection is never a reused one
        assert_eq!(agent.get("/live/none/llhls.m3u8", S.shield_old).await, 404);

        f.write(|c| {
            c["rtmps"]["certPath"] = json!(p.rtmps_b.cert_path);
            c["rtmps"]["keyPath"] = json!(p.rtmps_b.key_path);
            c["http"]["tls"] =
                json!({ "certPath": p.http_b.cert_path, "keyPath": p.http_b.key_path });
        });
        assert_eq!(f.reload(), ok(&[]));

        assert_eq!(fingerprint_of(f.http_port).await, p.http_b.fingerprint);
        assert_eq!(fingerprint_of(f.rtmps()).await, p.rtmps_b.fingerprint);
        // The open connections keep working with their old session (the request is served on the same connection).
        assert_eq!(agent.get("/live/none/llhls.m3u8", S.shield_old).await, 404);
        assert!(!old_rtmps.closed());
        old_rtmps.handshake().await;
        assert!(old_rtmps.hs_reply().is_some());
        old_rtmps.destroy();
        drop(agent);

        assert_eq!(f.counter("success"), 1);
        assert_eq!(f.counter("failure"), 0);
        let logs = f.logs();
        let line = logs.iter().find(|l| l["msg"] == "config reloaded").unwrap();
        helpers::harness::assert_match_object(
            line,
            json!({ "level": "info", "result": "success", "ignored": [] }),
        );
        let running = f.reloader.running();
        assert_eq!(
            running.http.tls,
            Some(TlsConfig {
                cert_path: p.http_b.cert_path.clone(),
                key_path: p.http_b.key_path.clone()
            })
        );
        let rs = running.rtmps.as_ref().unwrap();
        assert_eq!(rs.cert_path, p.rtmps_b.cert_path);
        assert_eq!(rs.key_path, p.rtmps_b.key_path);
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:397`: "files are re-read when the paths are unchanged"
#[tokio::test]
async fn files_are_re_read_when_the_paths_are_unchanged() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let mine = make_pair();
        let other = make_pair();
        // Point the running config's files at a pair of our own, then overwrite the files in place.
        f.write(|c| {
            c["http"]["tls"] = json!({ "certPath": mine.cert_path, "keyPath": mine.key_path });
        });
        assert!(matches!(f.reload(), ReloadResult::Ok { .. }));
        assert_eq!(fingerprint_of(f.http_port).await, mine.fingerprint);
        std::fs::write(&mine.cert_path, std::fs::read(&other.cert_path).unwrap()).unwrap();
        std::fs::write(&mine.key_path, std::fs::read(&other.key_path).unwrap()).unwrap();
        assert_eq!(f.reload(), ok(&[]));
        assert_eq!(fingerprint_of(f.http_port).await, other.fingerprint);
        assert_eq!(f.counter("success"), 2);
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:412`: "per-use reading: old and new inbound values are both accepted after a reload; then only the new value after the old is removed"
#[tokio::test]
async fn per_use_reading_old_and_new_inbound_values_are_both_accepted_after_a_reload_then_only_the_new_value_after_the_old_is_removed()
 {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let mut sub = TcpStream::connect(("127.0.0.1", f.control_port))
            .await
            .unwrap();
        let r = Req {
            port: f.control_port,
            tls: false,
            method: "POST",
            path: "/v1/metadata/subscribe",
            auth: Some(S.meta_old),
            early: true,
        };
        sub.write_all(request_text(&r, false).as_bytes())
            .await
            .unwrap();
        let mut buf = Vec::new();
        let head = read_head(&mut sub, &mut buf).await;
        assert_eq!(status_of(&head), 200);
        let sub_closed = Rc::new(Cell::new(false));
        let sc = Rc::clone(&sub_closed);
        let reader = tokio::task::spawn_local(async move {
            let mut tmp = [0u8; 4096];
            while matches!(sub.read(&mut tmp).await, Ok(n) if n > 0) {}
            sc.set(true);
        });

        assert_eq!(
            [
                control(&f, Some(S.ctl_old)).await,
                control(&f, Some(S.ctl_new)).await
            ],
            [200, 401]
        );
        assert_eq!(
            [
                subscribe(&f, Some(S.meta_old)).await,
                subscribe(&f, Some(S.meta_new)).await
            ],
            [200, 401]
        );
        assert_eq!(
            [
                shield(&f, Some(S.shield_old), true).await,
                shield(&f, Some(S.shield_new), true).await
            ],
            [404, 401]
        );

        f.write(|c| {
            c["control"]["secret"] = json!([S.ctl_old, S.ctl_new]);
            c["metadata"] = json!({ "secret": [S.meta_old, S.meta_new] });
            c["http"]["shieldSecret"] = json!([S.shield_old, S.shield_new]);
        });
        assert_eq!(f.reload(), ok(&[]));
        assert_eq!(
            [
                control(&f, Some(S.ctl_old)).await,
                control(&f, Some(S.ctl_new)).await,
                control(&f, Some("x")).await,
                control(&f, None).await
            ],
            [200, 200, 401, 401]
        );
        assert_eq!(
            [
                subscribe(&f, Some(S.meta_old)).await,
                subscribe(&f, Some(S.meta_new)).await,
                subscribe(&f, Some("x")).await
            ],
            [200, 200, 401]
        );
        assert_eq!(
            [
                shield(&f, Some(S.shield_old), true).await,
                shield(&f, Some(S.shield_new), true).await,
                shield(&f, Some("x"), true).await,
                shield(&f, None, true).await
            ],
            [404, 404, 401, 401]
        );
        // The control secret does not open the metadata route and vice versa.
        assert_eq!(
            [
                subscribe(&f, Some(S.ctl_new)).await,
                control(&f, Some(S.meta_new)).await
            ],
            [401, 401]
        );

        f.write(|c| {
            c["control"]["secret"] = json!(S.ctl_new);
            c["metadata"] = json!({ "secret": S.meta_new });
            c["http"]["shieldSecret"] = json!(S.shield_new);
        });
        assert!(matches!(f.reload(), ReloadResult::Ok { .. }));
        assert_eq!(
            [
                control(&f, Some(S.ctl_old)).await,
                control(&f, Some(S.ctl_new)).await
            ],
            [401, 200]
        );
        assert_eq!(
            [
                subscribe(&f, Some(S.meta_old)).await,
                subscribe(&f, Some(S.meta_new)).await
            ],
            [401, 200]
        );
        assert_eq!(
            [
                shield(&f, Some(S.shield_old), true).await,
                shield(&f, Some(S.shield_new), true).await
            ],
            [401, 404]
        );
        assert_eq!(
            f.reloader.running().http.shield_secret,
            Some(vec![S.shield_new.to_string()])
        );

        assert!(!sub_closed.get()); // the open metadata subscription was not touched
        reader.abort();
        assert_eq!(f.counter("success"), 2);
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:458`: "per-use reading: the next admission hook call sends the new hook.secret"
#[tokio::test]
async fn per_use_reading_the_next_admission_hook_call_sends_the_new_hook_secret() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        assert_eq!(
            hook_call_auth(&f).await,
            Some(format!("Bearer {}", S.hook_old))
        );
        f.write(|c| c["hook"]["secret"] = json!(S.hook_new));
        assert!(matches!(f.reload(), ReloadResult::Ok { .. }));
        assert_eq!(
            hook_call_auth(&f).await,
            Some(format!("Bearer {}", S.hook_new))
        );
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:466`: "per-use reading: a retried event delivery attempt sends the new hook.secret"
#[tokio::test]
async fn per_use_reading_a_retried_event_delivery_attempt_sends_the_new_hook_secret() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        f.events_ok.set(false);
        f.events.node_up(&Endpoints {
            media: "http://m".into(),
            control: "http://c".into(),
            metadata: "http://md".into(),
        });
        f.events.start();
        let first = wait_for(
            || f.events_stub.requests.borrow().first().cloned(),
            5000,
            "first delivery attempt",
        )
        .await;
        assert_eq!(
            first.header("authorization"),
            Some(format!("Bearer {}", S.hook_old).as_str())
        );

        f.write(|c| c["hook"]["secret"] = json!(S.hook_new));
        assert!(matches!(f.reload(), ReloadResult::Ok { .. }));
        f.events_ok.set(true);
        let want = format!("Bearer {}", S.hook_new);
        let retried = wait_for(
            || {
                f.events_stub
                    .requests
                    .borrow()
                    .iter()
                    .find(|r| r.header("authorization") == Some(want.as_str()))
                    .cloned()
            },
            5000,
            "retry with the new secret",
        )
        .await;
        assert!(retried.body.contains("node_up"));
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:483`: "rtmp.port (and log.level) changes: key paths in the warning, running values kept, reloadable keys applied, success counted; the running config is what runs"
#[tokio::test]
async fn rtmp_port_and_log_level_changes_key_paths_in_the_warning_running_values_kept_reloadable_keys_applied_success_counted_the_running_config_is_what_runs()
 {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let running_port = f.reloader.running().rtmp.port;
        f.write(|c| {
            c["rtmp"]["port"] = json!(31935);
            c["log"] = json!({ "level": "warn" });
            c["control"]["secret"] = json!(S.ctl_new);
        });
        let r = f.reload();
        assert_eq!(r, ok(&["log.level", "rtmp.port"]));
        let logs = f.logs();
        let line = logs.iter().find(|l| l["msg"] == "config reloaded").unwrap();
        helpers::harness::assert_match_object(
            line,
            json!({ "level": "warn", "result": "success", "ignored": ["log.level", "rtmp.port"] }),
        );
        let running = f.reloader.running();
        assert_eq!(running.rtmp.port, running_port);
        assert_eq!(running.log.level.as_str(), "debug");
        assert_eq!(running.control.secret, vec![S.ctl_new.to_string()]); // reloadable key applied
        assert_eq!(control(&f, Some(S.ctl_new)).await, 200);
        assert_eq!(control(&f, Some(S.ctl_old)).await, 401);
        assert_eq!(f.counter("success"), 1);
        assert_eq!(f.counter("failure"), 0);

        // Later comparisons use what is running: the same file warns again; reverting the keys is silent.
        assert_eq!(f.reload(), ok(&["log.level", "rtmp.port"]));
        f.write(|c| c["control"]["secret"] = json!(S.ctl_new));
        assert_eq!(f.reload(), ok(&[]));
        assert_eq!(f.counter("success"), 3);
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:511`: "P9 V12: transcode.* changes need a restart: listed by key path, running values kept"
#[tokio::test]
async fn p9_v12_transcode_changes_need_a_restart_listed_by_key_path_running_values_kept() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        f.write(|c| {
            c["transcode"] =
                json!({ "encoder": "cpu", "maxEncoders": 3, "ffmpegPath": "/usr/bin/ffmpeg" });
        });
        let want = [
            "transcode.encoder",
            "transcode.ffmpegPath",
            "transcode.maxEncoders",
        ];
        assert_eq!(f.reload(), ok(&want));
        let running = f.reloader.running();
        assert_eq!(running.transcode.encoder.as_str(), "none");
        assert_eq!(running.transcode.max_encoders, 0);
        assert_eq!(running.transcode.ffmpeg_path, "ffmpeg");
        let logs = f.logs();
        let line = logs.iter().find(|l| l["msg"] == "config reloaded").unwrap();
        helpers::harness::assert_match_object(line, json!({ "level": "warn", "ignored": want }));
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:519`: "adding http.tls and rtmps (not running with them): listed by name only, their files are not read, listeners stay cleartext / absent"
#[tokio::test]
async fn adding_http_tls_and_rtmps_not_running_with_them_listed_by_name_only_their_files_are_not_read_listeners_stay_cleartext_absent()
 {
    run(TIMEOUT, async {
        let f = start(StartOpts {
            tls_http: false,
            tls_rtmps: false,
            ..Default::default()
        })
        .await;
        assert!(f.rtmps_port.is_none());
        let missing = dir()
            .join(format!("never-read-{}.pem", next_n()))
            .to_str()
            .unwrap()
            .to_string();
        f.write(|c| {
            c["rtmps"] =
                json!({ "host": "127.0.0.1", "port": 0, "certPath": missing, "keyPath": missing });
            c["http"]["tls"] = json!({ "certPath": missing, "keyPath": missing });
            c["control"]["secret"] = json!(S.ctl_new);
        });
        assert_eq!(f.reload(), ok(&["http.tls", "rtmps"]));
        assert!(f.reloader.running().rtmps.is_none());
        assert!(f.reloader.running().http.tls.is_none());
        assert_eq!(shield(&f, Some(S.shield_old), false).await, 404); // still cleartext HTTP
        assert_eq!(control(&f, Some(S.ctl_new)).await, 200);
        assert_eq!(f.counter("success"), 1);
        let logs = f.logs();
        let line = logs.iter().find(|l| l["msg"] == "config reloaded").unwrap();
        assert_eq!(line["level"], "warn");
        assert!(!f.lines.borrow().join("").contains(&missing)); // never read, never named
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:540`: "removing http.tls and rtmps: listed by name only, the listeners keep serving their certificates"
#[tokio::test]
async fn removing_http_tls_and_rtmps_listed_by_name_only_the_listeners_keep_serving_their_certificates()
 {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        let p = &pairs().0;
        f.write(|c| {
            c.as_object_mut().unwrap().remove("rtmps");
            c["http"].as_object_mut().unwrap().remove("tls");
            c["hook"]["secret"] = json!(S.hook_new);
        });
        assert_eq!(f.reload(), ok(&["http.tls", "rtmps"]));
        assert_eq!(fingerprint_of(f.http_port).await, p.http_a.fingerprint);
        assert_eq!(fingerprint_of(f.rtmps()).await, p.rtmps_a.fingerprint);
        assert!(f.reloader.running().rtmps.is_some());
        assert!(f.reloader.running().http.tls.is_some());
        assert_eq!(f.credentials.current().hook_secret, S.hook_new); // reloadable key applied
        assert_eq!(f.counter("success"), 1);
        // A later reload with the blocks back replaces the certificates again.
        f.write(|c| {
            c["http"]["tls"] =
                json!({ "certPath": p.http_b.cert_path, "keyPath": p.http_b.key_path });
        });
        assert_eq!(f.reload(), ok(&[]));
        assert_eq!(fingerprint_of(f.http_port).await, p.http_b.fingerprint);
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:560`: "adding http.shieldSecret: listed by name only, the Shield check stays off"
#[tokio::test]
async fn adding_http_shield_secret_listed_by_name_only_the_shield_check_stays_off() {
    run(TIMEOUT, async {
        let f = start(StartOpts {
            shield: false,
            ..Default::default()
        })
        .await;
        assert_eq!(shield(&f, None, true).await, 404);
        f.write(|c| c["http"]["shieldSecret"] = json!([S.shield_new]));
        assert_eq!(f.reload(), ok(&["http.shieldSecret"]));
        assert!(f.credentials.current().shield_secrets.is_none());
        assert!(f.reloader.running().http.shield_secret.is_none());
        assert_eq!(shield(&f, None, true).await, 404); // no credential needed
        assert_eq!(shield(&f, Some(S.shield_new), true).await, 404);
        assert_eq!(f.counter("success"), 1);
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:572`: "removing http.shieldSecret: listed by name only, the Shield check stays on with the running values"
#[tokio::test]
async fn removing_http_shield_secret_listed_by_name_only_the_shield_check_stays_on_with_the_running_values()
 {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        f.write(|c| {
            c["http"].as_object_mut().unwrap().remove("shieldSecret");
        });
        assert_eq!(f.reload(), ok(&["http.shieldSecret"]));
        assert_eq!(
            f.credentials.current().shield_secrets,
            Some(vec![S.shield_old.to_string()])
        );
        assert_eq!(shield(&f, None, true).await, 401);
        assert_eq!(shield(&f, Some(S.shield_old), true).await, 404);
        assert_eq!(f.counter("success"), 1);
        let logs = f.logs();
        let line = logs.iter().find(|l| l["msg"] == "config reloaded").unwrap();
        assert_eq!(line["level"], "warn");
        f.finish().await;
    })
    .await;
}

/// Node `test/reload.test.ts:588`: "engine_config_reloads_total starts at 0 for both results and counts each reload"
#[tokio::test]
async fn engine_config_reloads_total_starts_at_0_for_both_results_and_counts_each_reload() {
    run(TIMEOUT, async {
        let f = start(StartOpts::default()).await;
        assert_eq!([f.counter("success"), f.counter("failure")], [0, 0]);
        assert!(matches!(f.reload(), ReloadResult::Ok { .. }));
        f.write_raw("{");
        assert!(matches!(f.reload(), ReloadResult::Failed { .. }));
        assert_eq!([f.counter("success"), f.counter("failure")], [1, 1]);
        f.finish().await;
    })
    .await;
}

// ------------------------------------------------------------------ Rust-only cases

/// A certificate and key made with the given `openssl req -newkey` arguments.
fn make_pair_with(newkey: &[&str]) -> Pair {
    let n = next_n();
    let cert_path = dir().join(format!("{n}-cert.pem"));
    let key_path = dir().join(format!("{n}-key.pem"));
    let out = Command::new("openssl")
        .args(["req", "-x509", "-newkey"])
        .args(newkey)
        .args(["-nodes", "-keyout", key_path.to_str().unwrap()])
        .args(["-out", cert_path.to_str().unwrap(), "-days", "1"])
        .args(["-subj", &format!("/CN=cert{n}")])
        .args(["-addext", "subjectAltName=IP:127.0.0.1"])
        .output()
        .expect("openssl CLI");
    assert!(
        out.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cert_path = cert_path.to_str().unwrap().to_string();
    Pair {
        fingerprint: fingerprint_of_file(&cert_path),
        cert_path,
        key_path: key_path.to_str().unwrap().to_string(),
    }
}

/// Rust-only (review finding R2-01, no Node test): a DER certificate passes `load_tls_material` (as in Node) but Node's
/// `tls.createSecureContext` / `https.createServer` reject it ("no start line"), so the reload fails all-or-nothing with the
/// "could not be loaded into a TLS context" text, keeping the old certificate and secrets.
#[tokio::test]
async fn r2_01_a_der_certificate_fails_the_reload_with_could_not_be_loaded_into_a_tls_context() {
    run(TIMEOUT, async {
        for block in ["http.tls", "rtmps"] {
            let f = start(StartOpts::default()).await;
            let p = &pairs().0;
            let (new, name) = if block == "rtmps" {
                (&p.rtmps_b, "rtmps-b")
            } else {
                (&p.http_b, "http-b")
            };
            let der = dir().join(format!("{}-{name}-cert.der", next_n()));
            let out = Command::new("openssl")
                .args(["x509", "-in", &new.cert_path, "-outform", "DER", "-out"])
                .arg(&der)
                .output()
                .expect("openssl CLI");
            assert!(out.status.success());
            let der = der.to_str().unwrap().to_string();
            let error = expect_failure(
                &f,
                || {
                    f.write(|c| {
                        with_new_secrets(c);
                        if block == "rtmps" {
                            c["rtmps"]["certPath"] = json!(der);
                            c["rtmps"]["keyPath"] = json!(new.key_path);
                        } else {
                            c["http"]["tls"] = json!({ "certPath": der, "keyPath": new.key_path });
                        }
                    })
                },
                &format!("{block}: certificate and key could not be loaded into a TLS context"),
            )
            .await;
            assert!(error.starts_with(&format!("{block}: ")), "{error}");
            f.finish().await;
        }
    })
    .await;
}

/// Rust-only (approved deviation M2-N1): rustls cannot use RSA keys below 2048 bits or EC P-521 keys, so a reload to such a
/// key fails all-or-nothing with "keyPath <p> is not a valid private key", keeping the old certificate and secrets.
#[tokio::test]
async fn m2_n1_an_unusable_key_p521_or_rsa_1024_fails_the_reload_as_not_a_valid_private_key() {
    run(TIMEOUT, async {
        let cases: [(&str, &[&str]); 2] = [
            ("p521", &["ec", "-pkeyopt", "ec_paramgen_curve:secp521r1"]),
            ("rsa1024", &["rsa:1024"]),
        ];
        for (kind, newkey) in cases {
            let bad = make_pair_with(newkey);
            for block in ["http.tls", "rtmps"] {
                let f = start(StartOpts::default()).await;
                let error = expect_failure(
                    &f,
                    || {
                        f.write(|c| {
                            with_new_secrets(c);
                            if block == "rtmps" {
                                c["rtmps"]["certPath"] = json!(bad.cert_path);
                                c["rtmps"]["keyPath"] = json!(bad.key_path);
                            } else {
                                c["http"]["tls"] =
                                    json!({ "certPath": bad.cert_path, "keyPath": bad.key_path });
                            }
                        })
                    },
                    &format!(
                        "{block}: keyPath {} is not a valid private key",
                        bad.key_path
                    ),
                )
                .await;
                assert!(
                    error.starts_with(&format!("{block}: ")),
                    "{kind} {block}: {error}"
                );
                f.finish().await;
            }
        }
    })
    .await;
}
