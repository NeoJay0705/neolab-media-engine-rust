//! Port of `test/helpers/hls.ts` (`startHls`, `Producer`, `get`, `lines`, `tick`, `bytesOf`) plus a raw HTTP/1.1 client
//! (`fetch` of the Node tests: one `Connection: close` request per call, response read to EOF).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use neolab_media_engine::config::{Config, parse_config};
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::http::h1::H1Options;
use neolab_media_engine::http::server::{
    HttpMetrics, HttpServer, HttpServerOptions, create_http_server,
};
use neolab_media_engine::log::{Logger, create_logger};
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::pipeline::InitInfo;
use neolab_media_engine::media::rendition::{
    PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
};
use neolab_media_engine::reload::credentials::Credentials;
use neolab_media_engine::tls::TlsMaterial;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

use super::harness::p2_required;

pub const CID: &str = "conn-1";
pub const SID: &str = "stream-1";

pub struct HlsFixture {
    pub config: Rc<Config>,
    pub store: HlsStore,
    pub http: HttpServer,
    pub port: u16,
    /// Fake clock used by the store (epoch ms).
    pub clock: Rc<Cell<i64>>,
    pub lines: Rc<RefCell<Vec<String>>>,
}

#[derive(Default)]
pub struct HlsOptions {
    /// `hls` overrides (`holdTimeoutMs` 0 = absent).
    pub hls: Vec<(&'static str, u64)>,
    /// Extra top-level config sections (`http` is merged key by key).
    pub http: Vec<(&'static str, Value)>,
    pub tls: Option<TlsMaterial>,
    pub credentials: Option<Rc<Credentials>>,
    pub metrics: Option<Rc<dyn HttpMetrics>>,
    pub h1: Option<H1Options>,
    /// `rtmp.idleTimeoutMs` (the HTTPS handshake timeout).
    pub rtmp_idle_timeout_ms: Option<u64>,
}

pub async fn start_hls(hls: &[(&'static str, u64)]) -> HlsFixture {
    start_hls_with(HlsOptions {
        hls: hls.to_vec(),
        ..Default::default()
    })
    .await
}

pub async fn start_hls_with(o: HlsOptions) -> HlsFixture {
    let mut h = serde_json::Map::new();
    for (k, v) in [
        ("partTargetMs", 500u64),
        ("segmentTargetMs", 2000),
        ("maxSegmentDurationSec", 4),
        ("extraWindowSegments", 0),
        ("holdTimeoutMs", 300),
        ("retentionMs", 60000),
    ] {
        h.insert(k.into(), json!(v));
    }
    for (k, v) in &o.hls {
        h.insert((*k).into(), json!(v));
    }
    if h["holdTimeoutMs"] == json!(0) {
        h.remove("holdTimeoutMs"); // 0 = absent: the derived default applies
    }
    let mut http = serde_json::Map::new();
    http.insert("host".into(), json!("127.0.0.1"));
    http.insert("port".into(), json!(0));
    for (k, v) in &o.http {
        http.insert((*k).into(), v.clone());
    }
    let mut raw = json!({
        "nodeId": "node-test",
        "hook": { "url": "http://127.0.0.1:1/hook", "secret": "s" },
        "http": Value::Object(http),
        "hls": Value::Object(h),
    });
    for (k, v) in p2_required().as_object().unwrap() {
        raw[k] = v.clone();
    }
    if let Some(ms) = o.rtmp_idle_timeout_ms {
        raw["rtmp"] = json!({ "host": "127.0.0.1", "port": 0, "idleTimeoutMs": ms });
    }
    let config = Rc::new(parse_config(&raw).unwrap_or_else(|e| panic!("config: {e}")));
    let lines: Rc<RefCell<Vec<String>>> = Rc::default();
    let logger: Logger = {
        let l = lines.clone();
        create_logger(
            Some(Rc::new(move |s: &str| l.borrow_mut().push(s.to_string()))),
            None,
            None,
        )
    };
    let clock = Rc::new(Cell::new(1_000_000i64));
    let store = HlsStore::new(StoreOptions {
        hls: config.hls.clone(),
        logger: Some(logger.clone()),
        mono: Some({
            let c = clock.clone();
            Rc::new(move || c.get())
        }),
    });
    let http = create_http_server(HttpServerOptions {
        config: config.clone(),
        logger,
        store: store.clone(),
        tls: o.tls,
        credentials: o.credentials,
        metrics: o.metrics,
        h1: o.h1,
    })
    .unwrap_or_else(|e| panic!("http server: {e}"));
    let port = http.listen().await.expect("listen").port;
    HlsFixture {
        config,
        store,
        http,
        port,
        clock,
        lines,
    }
}

impl HlsFixture {
    pub fn base(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub async fn stop(&self) {
        self.store.close();
        self.http.close().await;
    }
}

pub fn bytes_of(msn: u64, index: u32) -> Bytes {
    Bytes::from(format!("PART-{msn}.{index}"))
}

/// Drives a `PipelineOutput` in the same order as the real pipeline / cutter.
pub struct Producer {
    pub out: Rc<dyn PipelineOutput>,
    pub part_sec: f64,
    _next_hint: Option<Hint>,
}

#[derive(Default, Clone, Copy)]
pub struct SegOpts {
    pub init_version: Option<u32>,
    pub discontinuity: Option<bool>,
    pub pdt: Option<i64>,
}

#[derive(Default, Clone, Copy)]
pub struct PartOpts {
    pub independent: Option<bool>,
    pub duration_sec: Option<f64>,
}

#[derive(Default, Clone, Copy)]
pub struct CompleteOpts {
    pub duration_sec: Option<f64>,
    pub last: bool,
    pub next: SegOpts,
}

/// `Date.UTC(2026, 0, 1, 0, 0, s)` in ms.
pub fn utc_2026_01_01(seconds: i64) -> i64 {
    1_767_225_600_000 + seconds * 1000
}

impl Producer {
    pub fn new(out: Rc<dyn PipelineOutput>) -> Producer {
        Producer {
            out,
            part_sec: 0.5,
            _next_hint: None,
        }
    }

    pub fn init(&self, version: u32) {
        self.out.init(
            version,
            Bytes::from(format!("INIT-{version}")),
            InitInfo {
                codecs: "avc1.64001f,mp4a.40.2".into(),
                width: 640 + version,
                height: 360,
                channels: 2,
                sample_rate: 48000,
            },
        );
    }

    /// The first segment is announced together with its first part, like the pipeline does.
    pub fn segment_start(&self, msn: u64, o: SegOpts) {
        self.out.segment_start(PipelineSegmentStart {
            msn,
            init_version: o.init_version.unwrap_or(0),
            discontinuity: o.discontinuity.unwrap_or(false),
            program_date_time: o.pdt.unwrap_or_else(|| utc_2026_01_01(msn as i64 * 2)),
            disc_before: None,
        });
    }

    pub fn part(&self, msn: u64, index: u32) {
        self.part_with(msn, index, PartOpts::default());
    }

    pub fn part_with(&self, msn: u64, index: u32, o: PartOpts) {
        self.out.part(PipelinePart {
            msn,
            index,
            duration_sec: o.duration_sec.unwrap_or(self.part_sec),
            independent: o.independent.unwrap_or(index == 0),
            bytes: bytes_of(msn, index),
            gap: false,
        });
    }

    pub fn hint(&self, msn: u64, index: u32) {
        self.out.hint(Hint { msn, index });
    }

    pub fn segment_end(&self, msn: u64, duration_sec: f64) {
        self.segment_end_fr(msn, duration_sec, 0.0);
    }

    pub fn segment_end_fr(&self, msn: u64, duration_sec: f64, frame_rate: f64) {
        self.out.segment_end(PipelineSegmentEnd {
            msn,
            duration_sec,
            frame_rate,
            gap: false,
        });
    }

    /// Produces segment `msn` with `parts` parts (hint after each non-final part), ends it, and starts msn+1 with its hint
    /// unless `last`. Assumes `msn` was already started.
    pub fn complete(&self, msn: u64, parts: u32) {
        self.complete_with(msn, parts, CompleteOpts::default());
    }

    pub fn complete_with(&self, msn: u64, parts: u32, o: CompleteOpts) {
        for i in 0..parts {
            self.part(msn, i);
            if i < parts - 1 {
                self.hint(msn, i + 1);
            }
        }
        self.segment_end(
            msn,
            o.duration_sec.unwrap_or(f64::from(parts) * self.part_sec),
        );
        if !o.last {
            self.segment_start(msn + 1, o.next);
            self.hint(msn + 1, 0);
        }
    }

    /// init + segments 0..n-1 complete, segment n open without parts and hinted (msn n, part 0).
    pub fn up_to(&self, n: u64) {
        self.up_to_parts(n, 4);
    }

    pub fn up_to_parts(&self, n: u64, parts_per_segment: u32) {
        self.init(0);
        self.segment_start(0, SegOpts::default());
        for m in 0..n {
            self.complete(m, parts_per_segment);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Res {
    pub status: u16,
    /// Names lower-cased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Res {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

#[derive(Default, Clone)]
pub struct ReqInit {
    pub method: Option<&'static str>,
    pub headers: Vec<(String, String)>,
}

/// Parses a response read to EOF.
pub fn parse_response(raw: &[u8]) -> Res {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no response head: {:?}", String::from_utf8_lossy(raw)));
    let head = String::from_utf8_lossy(&raw[..end]).to_string();
    let mut it = head.split("\r\n");
    let status_line = it.next().unwrap();
    let status: u16 = status_line.split(' ').nth(1).unwrap().parse().unwrap();
    let headers = it
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.to_ascii_lowercase(), v.trim().to_string())
        })
        .collect();
    Res {
        status,
        headers,
        body: raw[end + 4..].to_vec(),
    }
}

/// `get(base, path, init)` of the Node helper; `base` is `host:port`.
pub async fn get(base: &str, path: &str) -> Res {
    get_with(base, path, ReqInit::default()).await
}

pub async fn get_with(base: &str, path: &str, init: ReqInit) -> Res {
    let mut s = TcpStream::connect(base).await.expect("connect");
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nConnection: close\r\n",
        init.method.unwrap_or("GET"),
        path,
        base
    );
    for (k, v) in &init.headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.expect("read");
    let mut res = parse_response(&raw);
    if init.method == Some("HEAD") {
        res.body.clear();
    }
    res
}

/// Starts a request on a local task; aborting the handle closes the connection (`AbortController`).
pub fn get_task(base: &str, path: &str, init: ReqInit) -> JoinHandle<Res> {
    let (b, p) = (base.to_string(), path.to_string());
    tokio::task::spawn_local(async move { get_with(&b, &p, init).await })
}

pub fn lines(text: &str) -> Vec<String> {
    text.split('\n')
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

pub async fn tick(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}
