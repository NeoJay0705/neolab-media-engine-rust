//! Port of `test/helpers/e2e.ts`: `startFull` (an in-process RTMP + HTTP engine wired like `main.ts`, plus the example hook
//! server), `waitAccepted`, `playlistPath`, `waitPlaylist`, `fetchOk`, `writeBuf`. `attr` (a regex helper) and `ffprobe` are
//! not ported: nothing translated so far uses them (`media::ffprobe_streams` is the ffprobe helper).
//!
//! Differences from the Node helper (the Rust port has no transcode runtime beyond the capacity yet, M3-T3 / T4c):
//! - `Full::transcode` is a [`TranscodeRuntime`] of `capacity` and `factory` (no `probe`, no `runner` option).
//! - `FullOptions::factory` defaults to the placeholder factory whatever the encoder (only `encoder: none` parses until M3-T3,
//!   where `createTranscodeRuntime` picks the FFmpeg factory for the others).
//! - `Full::base` is `host:port` (the form `helpers::hls::get` takes), not a URL.
#![allow(dead_code)]

use std::rc::Rc;

use neolab_media_engine::config::{Config, parse_config};
use neolab_media_engine::control::server::DrainMode;
use neolab_media_engine::hls::store::HlsStore;
use neolab_media_engine::http::server::{HttpServer, HttpServerOptions, create_http_server};
use neolab_media_engine::log::{Logger, create_logger};
use neolab_media_engine::media::pipeline::{
    PipelineDeps, PipelineTranscode, create_media_pipeline,
};
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::metrics::engine::{
    EngineMetricSources, EngineMetrics, TranscodeSource, create_engine_metrics,
};
use neolab_media_engine::rtmp::server::{
    IngestInfo, MediaSink, RtmpServer, RtmpServerOptions, SinkControl, SinkFactory,
    create_rtmp_server,
};
use neolab_media_engine::rtmp::sink::SinkError;
use neolab_media_engine::transcode::capacity::TranscodeCapacity;
use neolab_media_engine::transcode::create_transcode_capacity;
use neolab_media_engine::transcode::placeholder_transcoder_factory;
use neolab_media_engine::transcode::types::TranscoderFactory;
use serde_json::{Value, json};

use super::harness::{Events, HOOK_SECRET, STREAM_KEY, p2_required, recording_observer, wait_for};
use super::hls::{Res, get};
use super::hook_server::HookServer;

/// The transcoding state of this engine (`TranscodeRuntime` of `node:src/transcode/index.ts`, without the probe).
pub struct TranscodeRuntime {
    pub config: neolab_media_engine::config::TranscodeConfig,
    pub capacity: Rc<TranscodeCapacity>,
    pub factory: TranscoderFactory,
}

pub struct Full {
    pub config: Rc<Config>,
    pub rtmp_port: u16,
    /// `host:port` of the HTTP server.
    pub base: String,
    pub http: HttpServer,
    pub store: HlsStore,
    pub rtmp: RtmpServer,
    pub transcode: TranscodeRuntime,
    /// Present with `metrics: true`.
    pub metrics: Option<Rc<EngineMetrics>>,
    /// Lifecycle events (ready, closed, ...) in order.
    pub events: Events,
    lines: Rc<std::cell::RefCell<Vec<String>>>,
    hook: HookServer,
}

#[derive(Default)]
pub struct FullOptions {
    /// `rtmp` config overrides (numbers).
    pub rtmp: Vec<(&'static str, u64)>,
    /// `hls` config overrides (numbers); default `{}`.
    pub hls: Vec<(&'static str, u64)>,
    /// Allow-file entries of the example hook server: a stream id, or a stream id with a `transcode` ladder. Default
    /// `{ [STREAM_KEY]: "stream-1" }`.
    pub keys: Option<Value>,
    /// The `transcode` config section (default: encoder none).
    pub transcode: Option<Value>,
    /// The transcoder factory (default: the placeholder).
    pub factory: Option<TranscoderFactory>,
    /// Creates the engine metrics (capacity gauges, admissions, closes).
    pub metrics: bool,
}

/// In-process RTMP + HTTP servers wired like main.ts, plus the example hook server.
pub async fn start_full(o: FullOptions) -> Full {
    let keys = o.keys.unwrap_or_else(|| json!({ STREAM_KEY: "stream-1" }));
    let hook = HookServer::start(HOOK_SECRET, keys).await;
    let mut rtmp = serde_json::Map::new();
    for (k, v) in [
        ("host", json!("127.0.0.1")),
        ("port", json!(0)),
        ("idleTimeoutMs", json!(20000)),
        ("startupTimeoutMs", json!(20000)),
        ("noMediaTimeoutMs", json!(20000)),
    ] {
        rtmp.insert(k.to_string(), v);
    }
    for (k, v) in &o.rtmp {
        rtmp.insert((*k).to_string(), json!(v));
    }
    let mut hls = serde_json::Map::new();
    for (k, v) in &o.hls {
        hls.insert((*k).to_string(), json!(v));
    }
    let mut raw = json!({
        "nodeId": "node-test",
        "rtmp": Value::Object(rtmp),
        "hook": { "url": hook.url(), "secret": HOOK_SECRET, "timeoutMs": 3000 },
        "http": { "host": "127.0.0.1", "port": 0 },
        "hls": Value::Object(hls),
    });
    if let Some(t) = &o.transcode {
        raw["transcode"] = t.clone();
    }
    for (k, v) in p2_required().as_object().unwrap() {
        raw[k] = v.clone();
    }
    let config = Rc::new(parse_config(&raw).unwrap_or_else(|e| panic!("config: {e}")));
    let lines: Rc<std::cell::RefCell<Vec<String>>> = Rc::default();
    let logger: Logger = {
        let l = lines.clone();
        create_logger(
            Some(Rc::new(move |s: &str| l.borrow_mut().push(s.to_string()))),
            None,
            None,
        )
    };
    let store = HlsStore::new(neolab_media_engine::hls::store::StoreOptions {
        hls: config.hls.clone(),
        logger: Some(logger.clone()),
        now: None,
    });
    let http = create_http_server(HttpServerOptions {
        config: config.clone(),
        logger: logger.clone(),
        store: store.clone(),
        tls: None,
        credentials: None,
        metrics: None,
        h1: None,
    })
    .unwrap_or_else(|e| panic!("http server: {e}"));
    let transcode = TranscodeRuntime {
        config: config.transcode.clone(),
        capacity: create_transcode_capacity(&config.transcode),
        factory: o.factory.unwrap_or_else(placeholder_transcoder_factory),
    };
    // `rtmp` is created below: the connection count is read through a cell (Node: the closure refers to the later `const`).
    let rtmp_cell: Rc<std::cell::OnceCell<RtmpServer>> = Rc::default();
    let metrics = o.metrics.then(|| {
        let (c_in, c_limit) = (
            Rc::clone(&transcode.capacity),
            Rc::clone(&transcode.capacity),
        );
        let rc = Rc::clone(&rtmp_cell);
        Rc::new(create_engine_metrics(EngineMetricSources {
            connections: Box::new(move || rc.get().map_or(0.0, |r| r.connection_count() as f64)),
            drain_mode: Box::new(|| DrainMode::None),
            subscriptions: Box::new(Vec::new),
            max_streams: None,
            transcode: Some(TranscodeSource {
                in_use: Box::new(move || c_in.in_use() as f64),
                limit: Box::new(move || c_limit.limit() as f64),
            }),
            recording: None,
        }))
    });
    let (obs, events) = recording_observer();
    let observer: Rc<dyn neolab_media_engine::rtmp::lifecycle::LifecycleObserver> =
        Rc::new(MetricsObserver {
            inner: obs,
            metrics: metrics.clone(),
        });
    let sink_factory: SinkFactory = {
        let (config, logger, store, factory) = (
            config.clone(),
            logger.clone(),
            store.clone(),
            Rc::clone(&transcode.factory),
        );
        Rc::new(
            move |info: IngestInfo, ctl: SinkControl| -> Result<Rc<dyn MediaSink>, SinkError> {
                let output = store.output(&info.connection_id, &info.stream_id);
                // `pipelineTranscode(transcode, info)`
                let t = info.transcode.map(|t| PipelineTranscode {
                    connection_id: info.connection_id.clone(),
                    stream_id: info.stream_id.clone(),
                    config: config.transcode.clone(),
                    ladder: t.ladder,
                    lease: t.lease,
                    factory: Rc::clone(&factory),
                });
                let pipeline = create_media_pipeline(
                    PipelineDeps {
                        hls: config.hls.clone(),
                        timestamp_tolerance_ms: Some(config.rtmp.timestamp_tolerance_ms as i64),
                        timestamp_jump_ms: Some(config.rtmp.timestamp_jump_ms as i64),
                        logger: logger.clone(),
                        add_rendition: Some(output.factory()),
                        output: output as Rc<dyn PipelineOutput>,
                        transcode: t,
                        now: None,
                    },
                    ctl,
                );
                Ok(Rc::new(pipeline) as Rc<dyn MediaSink>)
            },
        )
    };
    let mut so = RtmpServerOptions::new(
        config.clone(),
        "node-test",
        "boot-test",
        logger.clone(),
        sink_factory,
    );
    so.transcode_capacity = Some(Rc::clone(&transcode.capacity));
    if let Some(m) = &metrics {
        let m = Rc::clone(m);
        so.on_admission = Some(Rc::new(move |r, s| m.admission(r, s)));
    }
    so.observer = Some(observer);
    let rtmp = create_rtmp_server(so).unwrap_or_else(|e| panic!("{e}"));
    let _ = rtmp_cell.set(rtmp.clone());
    let h = http.listen().await.expect("http listen");
    let r = rtmp
        .listen()
        .await
        .unwrap_or_else(|e| panic!("listen: {e}"));
    Full {
        config,
        rtmp_port: r.port,
        base: format!("127.0.0.1:{}", h.port),
        http,
        store,
        rtmp,
        transcode,
        metrics,
        events,
        lines,
        hook,
    }
}

/// `observer: { ...obs.observer, closed: (s, reason) => { obs.observer.closed(s, reason); metrics?.connectionClosed(reason); } }`.
struct MetricsObserver {
    inner: Rc<super::harness::RecordingObserver>,
    metrics: Option<Rc<EngineMetrics>>,
}

impl neolab_media_engine::rtmp::lifecycle::LifecycleObserver for MetricsObserver {
    fn ready(&self, s: &neolab_media_engine::rtmp::lifecycle::Snapshot) {
        self.inner.ready(s);
    }
    fn stalled(&self, s: &neolab_media_engine::rtmp::lifecycle::Snapshot) {
        self.inner.stalled(s);
    }
    fn recovered(&self, s: &neolab_media_engine::rtmp::lifecycle::Snapshot) {
        self.inner.recovered(s);
    }
    fn closed(
        &self,
        s: &neolab_media_engine::rtmp::lifecycle::Snapshot,
        reason: neolab_media_engine::rtmp::sink::CloseReason,
    ) {
        self.inner.closed(s, reason);
        if let Some(m) = &self.metrics {
            m.connection_closed(reason);
        }
    }
}

impl Full {
    /// The log lines, parsed.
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

    /// connectionIds from "publish accepted" log lines, in order.
    pub fn accepted(&self) -> Vec<String> {
        self.logs()
            .into_iter()
            .filter(|l| l["msg"] == "publish accepted")
            .map(|l| l["connectionId"].as_str().unwrap().to_string())
            .collect()
    }

    /// The log lines with message `msg`.
    pub fn logs_of(&self, msg: &str) -> Vec<Value> {
        self.logs()
            .into_iter()
            .filter(|l| l["msg"] == msg)
            .collect()
    }

    pub async fn stop(&self) {
        self.rtmp.close().await;
        self.http.close().await;
        self.store.close();
        // the hook server is closed when `Full` is dropped
    }
}

pub fn playlist_path(id: &str, q: &str) -> String {
    format!("/live/{id}/llhls.m3u8{q}")
}

/// Polls the playlist until `pred` accepts it.
pub async fn wait_playlist(
    base: &str,
    id: &str,
    pred: impl Fn(&str) -> bool,
    timeout_ms: u64,
    label: &str,
) -> String {
    let start = std::time::Instant::now();
    loop {
        let r = get(base, &playlist_path(id, "")).await;
        if r.status == 200 && pred(&r.text()) {
            return r.text();
        }
        if start.elapsed().as_millis() as u64 > timeout_ms {
            panic!(
                "timeout waiting for {label}; last status {}\n{}",
                r.status,
                r.text()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

pub async fn wait_accepted(f: &Full, n: usize) -> Vec<String> {
    wait_for(
        || (f.accepted().len() >= n).then(|| f.accepted()),
        20000,
        "publish accepted",
    )
    .await
}

pub async fn fetch_ok(base: &str, path: &str) -> Res {
    let r = get(base, path).await;
    if r.status != 200 {
        panic!("GET {path} -> {}", r.status);
    }
    r
}

pub fn write_buf(path: &std::path::Path, bufs: &[&[u8]]) {
    std::fs::write(path, bufs.concat()).unwrap();
}
