//! Port of `test/helpers/harness.ts` (the parts the RTMP tests use): `startEngine` with a recording sink, `recordingObserver`,
//! `testTlsFiles`, `spawnFfmpeg` / `killChildren`, `waitFor`, plus `run` (the vitest test body with its timeout) and
//! `to_match_object` (the vitest `toMatchObject` rule for JSON values).
//! `startStubHook` and `closedPortUrl` are in `helpers/mod.rs`, `startHookServer` in `helpers/hook_server.rs`.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use neolab_media_engine::config::{Config, parse_config};
use neolab_media_engine::log::{LogLevel, LogSink, create_logger};
use neolab_media_engine::rtmp::connection::AdmissionCallback;
use neolab_media_engine::rtmp::lifecycle::{LifecycleObserver, Snapshot};
use neolab_media_engine::rtmp::server::{
    CloseReason, IngestInfo, MediaSink, RtmpServer, RtmpServerOptions, SinkControl, SinkFactory,
    create_rtmp_server,
};
use neolab_media_engine::rtmp::sink::SinkError;
use neolab_media_engine::tls::{TlsPaths, load_tls_material};
use neolab_media_engine::transcode::capacity::TranscodeCapacity;
use neolab_media_engine::transcode::create_transcode_capacity;
use serde_json::{Map, Value, json};

pub const STREAM_KEY: &str = "KEY-very-secret-8f3a";
pub const HOOK_SECRET: &str = "HOOKSECRET-d41d8cd9";

/// The P2 sections that every valid config needs (fake values).
pub fn p2_required() -> Value {
    json!({
        "control": { "host": "127.0.0.1", "port": 0, "secret": "CONTROLSECRET-test" },
        "metadata": { "secret": "METADATASECRET-test" },
        "events": { "url": "http://127.0.0.1:1/events" },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
    })
}

/// `Date.now()`.
pub fn date_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

pub async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// `waitFor(fn, timeoutMs, label)`: polls every 20 ms; the closure returns `Some` when the condition holds.
pub async fn wait_for<T>(mut f: impl FnMut() -> Option<T>, timeout_ms: u64, label: &str) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        if start.elapsed().as_millis() as u64 > timeout_ms {
            panic!("timeout waiting for {label}");
        }
        sleep(20).await;
    }
}

/// `waitFor` for a boolean condition.
pub async fn wait_until(mut f: impl FnMut() -> bool, timeout_ms: u64, label: &str) {
    wait_for(|| f().then_some(()), timeout_ms, label).await;
}

/// One test body: runs on a `LocalSet` (the engine thread model) with the vitest timeout of the Node test (default
/// 5000 ms), and kills the ffmpeg children afterwards (`afterEach` → `killChildren`), also when the body panics.
pub async fn run<F: Future>(timeout_ms: u64, f: F) -> F::Output {
    struct KillOnDrop;
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            kill_children();
        }
    }
    tokio::task::LocalSet::new()
        .run_until(async move {
            let _g = KillOnDrop;
            match tokio::time::timeout(Duration::from_millis(timeout_ms), f).await {
                Ok(v) => v,
                Err(_) => panic!("test timed out after {timeout_ms} ms"),
            }
        })
        .await
}

/// vitest `toMatchObject` for JSON values: every property of `expected` must match; objects recursively as subsets,
/// everything else by equality (arrays element-wise with the same length).
pub fn to_match_object(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => e
            .iter()
            .all(|(k, ev)| a.get(k).is_some_and(|av| to_match_object(av, ev))),
        (Value::Number(a), Value::Number(e)) => a.as_f64() == e.as_f64(),
        (Value::Array(a), Value::Array(e)) => {
            a.len() == e.len() && a.iter().zip(e).all(|(x, y)| to_match_object(x, y))
        }
        _ => actual == expected,
    }
}

#[track_caller]
pub fn assert_match_object(actual: &Value, expected: Value) {
    assert!(
        to_match_object(actual, &expected),
        "expected {actual} to match object {expected}"
    );
}

// ---------------------------------------------------------------- recording sink

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub ts: u32,
    pub len: usize,
}

pub fn frame(ts: u32, len: usize) -> Frame {
    Frame { ts, len }
}

pub struct RecordedSink {
    pub info: IngestInfo,
    pub ctl: SinkControl,
    pub audio: RefCell<Vec<Frame>>,
    pub video: RefCell<Vec<Frame>>,
    pub closes: RefCell<Vec<CloseReason>>,
}

struct RecSink {
    rec: Rc<RecordedSink>,
    ready_on_first_video: bool,
}

impl MediaSink for RecSink {
    fn on_audio(&self, ts: u32, p: Bytes) -> Result<(), SinkError> {
        self.rec.audio.borrow_mut().push(frame(ts, p.len()));
        Ok(())
    }

    fn on_video(&self, ts: u32, p: Bytes) -> Result<(), SinkError> {
        let first = {
            let mut v = self.rec.video.borrow_mut();
            v.push(frame(ts, p.len()));
            v.len() == 1
        };
        if self.ready_on_first_video && first {
            self.rec.ctl.ready();
        }
        Ok(())
    }

    fn close(&self, r: CloseReason) {
        self.rec.closes.borrow_mut().push(r);
    }
}

/// A lifecycle observer that records every call in order.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservedEvent {
    /// `ready`, `stalled`, `recovered` or `closed`.
    pub kind: &'static str,
    pub snapshot: Snapshot,
    pub reason: Option<CloseReason>,
}

pub type Events = Rc<RefCell<Vec<ObservedEvent>>>;

pub struct RecordingObserver {
    pub events: Events,
}

impl LifecycleObserver for RecordingObserver {
    fn ready(&self, s: &Snapshot) {
        self.push("ready", s, None);
    }
    fn stalled(&self, s: &Snapshot) {
        self.push("stalled", s, None);
    }
    fn recovered(&self, s: &Snapshot) {
        self.push("recovered", s, None);
    }
    fn closed(&self, s: &Snapshot, reason: CloseReason) {
        self.push("closed", s, Some(reason));
    }
}

impl RecordingObserver {
    fn push(&self, kind: &'static str, s: &Snapshot, reason: Option<CloseReason>) {
        self.events.borrow_mut().push(ObservedEvent {
            kind,
            snapshot: s.clone(),
            reason,
        });
    }
}

/// `recordingObserver()`: the observer and its event list.
pub fn recording_observer() -> (Rc<RecordingObserver>, Events) {
    let events: Events = Rc::new(RefCell::new(Vec::new()));
    (
        Rc::new(RecordingObserver {
            events: Rc::clone(&events),
        }),
        events,
    )
}

pub fn event_types(events: &Events) -> Vec<&'static str> {
    events.borrow().iter().map(|e| e.kind).collect()
}

// ---------------------------------------------------------------- TLS files

static TLS_FILES: OnceLock<(String, String)> = OnceLock::new();

/// `testTlsFiles()`: a self-signed certificate for 127.0.0.1, generated once per test process with the `openssl` CLI.
/// Written under `CARGO_TARGET_TMPDIR` (inside the repository's target directory, so nothing is left in the system temp
/// directory and no exit hook is needed; Node uses `mkdtemp` in `os.tmpdir()` and removes it at exit).
pub fn test_tls_files() -> (String, String) {
    TLS_FILES
        .get_or_init(|| {
            let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("engine-tls-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let cert = dir.join("cert.pem");
            let key = dir.join("key.pem");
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
                    key.to_str().unwrap(),
                    "-out",
                    cert.to_str().unwrap(),
                    "-days",
                    "1",
                    "-subj",
                    "/CN=127.0.0.1",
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
            (
                cert.to_str().unwrap().to_string(),
                key.to_str().unwrap().to_string(),
            )
        })
        .clone()
}

// ---------------------------------------------------------------- engine

pub struct Engine {
    pub server: RtmpServer,
    pub port: u16,
    /// Set with `rtmps` in the options.
    pub tls_port: Option<u16>,
    pub config: Rc<Config>,
    pub lines: Rc<RefCell<Vec<String>>>,
    pub sinks: Rc<RefCell<Vec<Rc<RecordedSink>>>>,
    /// The capacity given to the server (`EngineOptions::with_capacity`).
    pub capacity: Option<Rc<TranscodeCapacity>>,
}

impl Engine {
    pub fn logs(&self) -> Vec<Value> {
        self.lines
            .borrow()
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    pub fn closed_logs(&self) -> Vec<Value> {
        self.logs()
            .into_iter()
            .filter(|l| l["msg"] == "connection closed")
            .collect()
    }

    pub fn first_closed_log(&self) -> Option<Value> {
        self.closed_logs().into_iter().next()
    }

    pub fn sink(&self, i: usize) -> Option<Rc<RecordedSink>> {
        self.sinks.borrow().get(i).cloned()
    }

    pub async fn stop(&self) {
        self.server.close().await;
    }

    /// True when no log line contains `needle` (the redaction checks of the Node tests).
    pub fn lines_lack(&self, needle: &str) -> bool {
        self.lines.borrow().iter().all(|l| !l.contains(needle))
    }
}

#[derive(Default)]
pub struct EngineOptions {
    pub hook_url: Option<String>,
    pub hook_timeout_ms: Option<u64>,
    /// Overrides in the `rtmp` section (numbers and booleans).
    pub rtmp: Vec<(&'static str, Value)>,
    /// Enables the RTMPS listener (ephemeral port, generated certificate).
    pub rtmps: bool,
    /// `rtmps: { proxyProtocol: true }`: enables the RTMPS listener with the PROXY header read.
    pub rtmps_proxy_protocol: bool,
    /// `hook.maxConcurrent`.
    pub hook_max_concurrent: Option<u64>,
    /// Logger level (default: debug).
    pub log_level: Option<LogLevel>,
    /// The `transcode` config section (default: encoder none).
    pub transcode: Option<Value>,
    pub on_tcp_rejected: Option<Rc<dyn Fn()>>,
    pub on_ingest_bytes: Option<Rc<dyn Fn(usize)>>,
    pub on_admission: Option<AdmissionCallback>,
    /// `sink: { readyOnFirstVideo }`.
    pub ready_on_first_video: bool,
    pub sink_factory: Option<SinkFactory>,
    pub observer: Option<Rc<dyn LifecycleObserver>>,
    /// Gives the server `create_transcode_capacity(&config.transcode)` (`createTranscodeRuntime(config.transcode).capacity`).
    pub with_capacity: bool,
    /// Wall clock of the server (`startedAt`, `lastMediaAt`); default: the system clock.
    pub now: Option<neolab_media_engine::log::Clock>,
    /// Monotonic clock of the server (`durationMs`); default: `mono_clock()`.
    pub mono: Option<neolab_media_engine::log::MonoClock>,
}

impl EngineOptions {
    pub fn rtmp(mut self, k: &'static str, v: impl Into<Value>) -> Self {
        self.rtmp.push((k, v.into()));
        self
    }
}

pub async fn start_engine(opts: EngineOptions) -> Engine {
    let mut rtmp = Map::new();
    for (k, v) in [
        ("host", json!("127.0.0.1")),
        ("port", json!(0)),
        ("idleTimeoutMs", json!(20000)),
        ("startupTimeoutMs", json!(20000)),
        ("noMediaTimeoutMs", json!(20000)),
    ] {
        rtmp.insert(k.to_string(), v);
    }
    for (k, v) in &opts.rtmp {
        rtmp.insert((*k).to_string(), v.clone());
    }
    let mut hook = json!({
        "url": opts.hook_url.clone().unwrap_or_else(|| "http://127.0.0.1:1/hook".to_string()),
        "secret": HOOK_SECRET,
        "timeoutMs": opts.hook_timeout_ms.unwrap_or(3000),
    });
    if let Some(m) = opts.hook_max_concurrent {
        hook["maxConcurrent"] = json!(m);
    }
    let mut raw = json!({ "nodeId": "node-test", "rtmp": Value::Object(rtmp), "hook": hook });
    for (k, v) in p2_required().as_object().unwrap() {
        raw[k] = v.clone();
    }
    let tls_files = (opts.rtmps || opts.rtmps_proxy_protocol).then(test_tls_files);
    if let Some((cert, key)) = &tls_files {
        raw["rtmps"] = json!({ "host": "127.0.0.1", "port": 0, "certPath": cert, "keyPath": key });
        if opts.rtmps_proxy_protocol {
            raw["rtmps"]["proxyProtocol"] = json!(true);
        }
    }
    if let Some(t) = &opts.transcode {
        raw["transcode"] = t.clone();
    }
    let config = Rc::new(parse_config(&raw).unwrap_or_else(|e| panic!("config: {e}")));

    let lines: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sink_lines = Rc::clone(&lines);
    let sink: LogSink = Rc::new(move |l: &str| sink_lines.borrow_mut().push(l.to_string()));
    let logger = create_logger(Some(sink), None, opts.log_level);
    let sinks: Rc<RefCell<Vec<Rc<RecordedSink>>>> = Rc::new(RefCell::new(Vec::new()));
    let sink_factory: SinkFactory = match opts.sink_factory {
        Some(f) => f,
        None => {
            let sinks = Rc::clone(&sinks);
            let ready_on_first_video = opts.ready_on_first_video;
            Rc::new(move |info, ctl| {
                let rec = Rc::new(RecordedSink {
                    info,
                    ctl,
                    audio: RefCell::new(Vec::new()),
                    video: RefCell::new(Vec::new()),
                    closes: RefCell::new(Vec::new()),
                });
                sinks.borrow_mut().push(Rc::clone(&rec));
                Ok(Rc::new(RecSink {
                    rec,
                    ready_on_first_video,
                }) as Rc<dyn MediaSink>)
            })
        }
    };
    let mut so = RtmpServerOptions::new(
        Rc::clone(&config),
        "node-test",
        "boot-test",
        logger,
        sink_factory,
    );
    so.observer = opts.observer;
    if let Some((cert, key)) = &tls_files {
        so.tls = Some(
            load_tls_material(
                "rtmps",
                &TlsPaths {
                    cert_path: cert,
                    key_path: key,
                },
            )
            .unwrap_or_else(|e| panic!("{e}")),
        );
    }
    let capacity = opts
        .with_capacity
        .then(|| create_transcode_capacity(&config.transcode));
    so.transcode_capacity = capacity.clone();
    so.on_ingest_bytes = opts.on_ingest_bytes;
    so.on_tcp_rejected = opts.on_tcp_rejected;
    so.on_admission = opts.on_admission;
    so.now = opts.now;
    so.mono = opts.mono;
    let server = create_rtmp_server(so).unwrap_or_else(|e| panic!("{e}"));
    let listening = server
        .listen()
        .await
        .unwrap_or_else(|e| panic!("listen: {e}"));
    Engine {
        server,
        port: listening.port,
        tls_port: listening.tls_port,
        config,
        lines,
        sinks,
        capacity,
    }
}

// ---------------------------------------------------------------- ffmpeg

struct FfState {
    /// The child was reaped (its pid may be reused): no signal may be sent any more.
    reaped: bool,
    exit: Option<FfExit>,
    stderr: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FfExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Clone)]
pub struct Ffmpeg {
    pid: u32,
    state: Arc<Mutex<FfState>>,
}

thread_local! {
    static CHILDREN: RefCell<Vec<Ffmpeg>> = const { RefCell::new(Vec::new()) };
}

#[derive(Default)]
pub struct PublishOptions {
    /// Output options inserted before the codec options (e.g. "-an").
    pub extra: Vec<String>,
    pub size: Option<String>,
    pub gop: Option<u32>,
    pub video_codec: Option<Vec<String>>,
    pub audio_codec: Option<Vec<String>>,
    /// Publish over `rtmps://` (the certificate is not verified).
    pub rtmps: bool,
}

/// `spawnFfmpeg(port, key, extra)`.
pub fn spawn_ffmpeg(port: u16, key: &str, extra: &[&str]) -> Ffmpeg {
    spawn_ffmpeg_with(port, key, extra, PublishOptions::default())
}

pub fn spawn_ffmpeg_with(port: u16, key: &str, extra: &[&str], o: PublishOptions) -> Ffmpeg {
    use std::os::unix::process::ExitStatusExt;
    let s = |x: &str| x.to_string();
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-re",
        "-f",
        "lavfi",
        "-i",
    ]
    .iter()
    .map(|x| s(x))
    .collect();
    args.push(format!(
        "testsrc=size={}:rate=30",
        o.size.as_deref().unwrap_or("320x240")
    ));
    args.extend(["-f", "lavfi", "-i", "sine=frequency=440"].map(s));
    args.extend(extra.iter().map(|x| s(x)));
    args.extend(o.video_codec.unwrap_or_else(|| {
        [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            &o.gop.unwrap_or(60).to_string(),
            "-sc_threshold",
            "0",
        ]
        .map(s)
        .to_vec()
    }));
    args.extend(
        o.audio_codec
            .unwrap_or_else(|| ["-c:a", "aac"].map(s).to_vec()),
    );
    if o.rtmps {
        args.extend(["-tls_verify", "0"].map(s));
    }
    args.extend(["-f", "flv"].map(s));
    args.push(format!(
        "{}://127.0.0.1:{port}/live/{key}",
        if o.rtmps { "rtmps" } else { "rtmp" }
    ));
    let child = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ffmpeg");
    let pid = child.id();
    let child = Arc::new(Mutex::new(child));
    let state = Arc::new(Mutex::new(FfState {
        reaped: false,
        exit: None,
        stderr: String::new(),
    }));
    let mut stderr = child.lock().unwrap().stderr.take().unwrap();
    let st = Arc::clone(&state);
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
            st.lock()
                .unwrap()
                .stderr
                .push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    let st = Arc::clone(&state);
    std::thread::spawn(move || {
        // try_wait under the state lock: `kill` and the reaping never interleave.
        let status = loop {
            {
                let mut g = st.lock().unwrap();
                if let Some(status) = child.lock().unwrap().try_wait().expect("wait for ffmpeg") {
                    g.reaped = true;
                    break status;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let _ = reader.join();
        st.lock().unwrap().exit = Some(FfExit {
            code: status.code(),
            signal: status.signal(),
        });
    });
    let ff = Ffmpeg { pid, state };
    CHILDREN.with(|c| c.borrow_mut().push(ff.clone()));
    ff
}

impl Ffmpeg {
    /// `proc.kill(signal)`; `signal` is a `kill(1)` signal name ("KILL", "STOP", "CONT").
    pub fn kill(&self, signal: &str) {
        let g = self.state.lock().unwrap();
        if !g.reaped {
            // The child is not reaped yet (the waiter thread records the exit under this lock), so the pid is still ours.
            let _ = Command::new("kill")
                .args(["-s", signal, &self.pid.to_string()])
                .status();
        }
    }

    /// `ff.exit`: resolves when the process has exited and its stderr is read.
    pub async fn exit(&self) -> FfExit {
        loop {
            if let Some(e) = self.state.lock().unwrap().exit {
                return e;
            }
            sleep(10).await;
        }
    }

    pub fn stderr(&self) -> String {
        self.state.lock().unwrap().stderr.clone()
    }
}

/// `killChildren()`.
pub fn kill_children() {
    let all: Vec<Ffmpeg> = CHILDREN.with(|c| c.borrow_mut().drain(..).collect());
    for f in all {
        f.kill("KILL");
    }
}

/// Counter used by tests that count callbacks (`let rejected = 0; … rejected++`).
pub fn counter() -> Rc<Cell<u32>> {
    Rc::new(Cell::new(0))
}
