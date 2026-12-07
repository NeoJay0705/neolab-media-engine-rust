//! Port of `node:src/metrics/engine.ts`: the engine's metric set (P4 design §3). Counters and the histogram are pushed
//! on the hot path, everything else is read at scrape time.
//!
//! Deviations (requirements D1): `engine_event_loop_active_seconds_total`, `engine_event_loop_idle_seconds_total`
//! and the `engine_memory_bytes` types `heap_used`, `heap_total`, `external`, `array_buffers` are not exported (they
//! describe the V8 runtime); `engine_memory_bytes{type="rss"}` is the resident set size (`VmRSS`), and
//! `engine_process_cpu_seconds_total` is user + system CPU time of the process from `getrusage(RUSAGE_SELF)`, as Node's
//! `process.cpuUsage()` (a `/proc/self/stat` read has a 10 ms tick that a short BB scrape interval does not see).

use std::cell::RefCell;
use std::rc::Rc;

use super::registry::{Counter, HistogramSeries, MetricType, Registry, Sample};
use crate::control::server::DrainMode;
use crate::http::server::{HttpMetrics, MediaKind};
use crate::rtmp::connection::AdmissionResult;
use crate::rtmp::sink::CloseReason;

/// Seconds; held requests include the hold time.
pub const DURATION_BUCKETS: [f64; 12] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Live state of one metadata subscription, read at scrape time.
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptionMetrics {
    pub id: String,
    pub backlog_bytes: f64,
    pub queued_messages: f64,
    pub coalescing: bool,
    pub pending_age_seconds: f64,
}

pub struct TranscodeSource {
    pub in_use: Box<dyn Fn() -> f64>,
    pub limit: Box<dyn Fn() -> f64>,
}

pub struct RecordingSource {
    pub buffer_bytes: Box<dyn Fn() -> f64>,
    pub limit_bytes: Box<dyn Fn() -> f64>,
}

pub struct EngineMetricSources {
    pub connections: Box<dyn Fn() -> f64>,
    pub drain_mode: Box<dyn Fn() -> DrainMode>,
    pub subscriptions: Box<dyn Fn() -> Vec<SubscriptionMetrics>>,
    /// `rtmp.maxStreams`; `None` (or absent) when unlimited: the gauge then has no sample.
    pub max_streams: Option<Box<dyn Fn() -> Option<f64>>>,
    /// P9 (R10.6): transcoding capacity in use and its effective limit. Absent: both gauges read 0.
    pub transcode: Option<TranscodeSource>,
    /// P10 (R10.6): recording buffer bytes in use and the configured limit. Absent: both gauges read 0.
    pub recording: Option<RecordingSource>,
}

/// `HttpResponse` counter state: insertion order, as the JS `Map`.
struct Responses(Vec<(String, String, u64)>);

pub struct EngineMetrics {
    pub registry: Rc<Registry>,
    ingest: Counter,
    output: Counter,
    media: [HistogramSeries; 4],
    api: HistogramSeries,
    admissions: Rc<RefCell<Vec<(String, u64)>>>,
    hook_duration: HistogramSeries,
    tcp_rejected: Counter,
    events_dropped: Counter,
    delivery_failures: Counter,
    closed: Rc<RefCell<Vec<(String, u64)>>>,
    responses: Rc<RefCell<Responses>>,
    reloads: Rc<RefCell<Vec<(String, u64)>>>,
    transcoder_failures: Counter,
    transcoder_restarts: Counter,
    recording_dropped: Counter,
    recording_failures: Counter,
}

fn bump(m: &RefCell<Vec<(String, u64)>>, k: &str) {
    let mut m = m.borrow_mut();
    match m.iter_mut().find(|(n, _)| n == k) {
        Some((_, v)) => *v += 1,
        None => m.push((k.to_string(), 1)),
    }
}

/// Resident set size in bytes (`process.memoryUsage().rss`).
fn rss_bytes() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok())
        })
        .map_or(0.0, |kb| kb * 1024.0)
}

/// `(user + system) / 1e6` of `process.cpuUsage()`: `getrusage(RUSAGE_SELF)` (all threads, microsecond resolution).
fn cpu_seconds() -> f64 {
    let mut u = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` only writes a `rusage` through the pointer, which points to a zeroed, properly aligned value.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, u.as_mut_ptr()) } != 0 {
        return 0.0;
    }
    // SAFETY: the call succeeded and filled the structure (it was zero-initialised anyway).
    let u = unsafe { u.assume_init() };
    let micros = |t: libc::timeval| t.tv_sec as f64 * 1e6 + t.tv_usec as f64;
    (micros(u.ru_utime) + micros(u.ru_stime)) / 1e6
}

const DRAIN_MODES: [&str; 3] = ["none", "api", "signal"];

/// `createEngineMetrics`.
pub fn create_engine_metrics(src: EngineMetricSources) -> EngineMetrics {
    let registry = Rc::new(Registry::new());
    let src = Rc::new(src);
    let ok = |r: Result<(), String>| r.expect("fixed metric definitions are valid");
    let one = |v: f64| vec![Sample::new(v)];
    {
        let s = Rc::clone(&src);
        ok(registry.collected(
            MetricType::Gauge,
            "engine_rtmp_connections",
            "Registered RTMP/RTMPS connections.",
            move || vec![Sample::new((s.connections)())],
        ));
    }
    let ingest = registry
        .counter(
            "engine_ingest_bytes_total",
            "Bytes read from RTMP/RTMPS sockets.",
        )
        .expect("valid");
    let output = registry
        .counter(
            "engine_output_bytes_total",
            "Body bytes of successful media responses.",
        )
        .expect("valid");
    let duration = registry
        .histogram(
            "engine_http_request_duration_seconds",
            "HTTP request duration from the request event to the response finish or close.",
            &["listener", "kind"],
            &DURATION_BUCKETS,
        )
        .expect("valid");
    let media = [
        MediaKind::Playlist,
        MediaKind::BlockingPlaylist,
        MediaKind::Media,
        MediaKind::Other,
    ]
    .map(|k| duration.labels(&[("listener", "media"), ("kind", k.as_str())]));
    let api = duration.labels(&[("listener", "control"), ("kind", "api")]);

    let admissions: Rc<RefCell<Vec<(String, u64)>>> = Rc::default();
    {
        let a = Rc::clone(&admissions);
        ok(registry.collected(
            MetricType::Counter,
            "engine_admissions_total",
            "Admission outcomes by result.",
            move || {
                a.borrow()
                    .iter()
                    .map(|(r, v)| Sample::labelled(&[("result", r)], *v as f64))
                    .collect()
            },
        ));
    }
    let hook_duration = registry
        .histogram(
            "engine_hook_duration_seconds",
            "Admission hook call duration, for calls whose outcome was applied.",
            &[],
            &DURATION_BUCKETS,
        )
        .expect("valid")
        .labels(&[]);
    {
        let s = Rc::clone(&src);
        ok(registry.collected(
            MetricType::Gauge,
            "engine_rtmp_max_streams",
            "Configured rtmp.maxStreams (no sample when unlimited).",
            move || match s.max_streams.as_ref().and_then(|f| f()) {
                None => Vec::new(),
                Some(m) => vec![Sample::new(m)],
            },
        ));
    }
    let counter = |n: &str, h: &str| registry.counter(n, h).expect("valid");
    let tcp_rejected = counter(
        "engine_rtmp_tcp_rejected_total",
        "TCP connections closed at accept because of rtmp.maxConnections.",
    );
    let events_dropped = counter(
        "engine_events_dropped_total",
        "Lifecycle events dropped by the sender buffer.",
    );
    let delivery_failures = counter(
        "engine_event_delivery_failures_total",
        "Failed lifecycle event delivery attempts.",
    );
    let closed: Rc<RefCell<Vec<(String, u64)>>> = Rc::default();
    {
        let c = Rc::clone(&closed);
        ok(registry.collected(
            MetricType::Counter,
            "engine_connections_closed_total",
            "Closed RTMP connections that had a connectionId, by close reason.",
            move || {
                c.borrow()
                    .iter()
                    .map(|(r, v)| Sample::labelled(&[("reason", r)], *v as f64))
                    .collect()
            },
        ));
    }
    let responses = Rc::new(RefCell::new(Responses(Vec::new())));
    {
        let r = Rc::clone(&responses);
        ok(registry.collected(
            MetricType::Counter,
            "engine_http_responses_total",
            "HTTP responses by listener and status code (health endpoints excluded).",
            move || {
                r.borrow()
                    .0
                    .iter()
                    .map(|(l, c, v)| Sample::labelled(&[("listener", l), ("code", c)], *v as f64))
                    .collect()
            },
        ));
    }
    let reloads: Rc<RefCell<Vec<(String, u64)>>> = Rc::new(RefCell::new(vec![
        ("success".to_string(), 0),
        ("failure".to_string(), 0),
    ]));
    {
        let r = Rc::clone(&reloads);
        ok(registry.collected(
            MetricType::Counter,
            "engine_config_reloads_total",
            "Configuration reloads (SIGHUP) by result.",
            move || {
                r.borrow()
                    .iter()
                    .map(|(r, v)| Sample::labelled(&[("result", r)], *v as f64))
                    .collect()
            },
        ));
    }
    {
        let s = Rc::clone(&src);
        ok(registry.collected(
            MetricType::Gauge,
            "engine_transcode_encoders_in_use",
            "Transcoding encoders (D20 units) held by connections.",
            move || one(s.transcode.as_ref().map_or(0.0, |t| (t.in_use)())),
        ));
        let s = Rc::clone(&src);
        ok(registry.collected(
            MetricType::Gauge,
            "engine_transcode_encoders_limit",
            "Effective transcoding encoder limit (0 for encoder none or while the encoder probe fails).",
            move || one(s.transcode.as_ref().map_or(0.0, |t| (t.limit)())),
        ));
    }
    let transcoder_failures = counter(
        "engine_transcoder_failures_total",
        "Transcoder session failures.",
    );
    let transcoder_restarts = counter(
        "engine_transcoder_restarts_total",
        "Transcoder session restarts.",
    );
    let recording_dropped = counter(
        "engine_recording_segments_dropped_total",
        "Recorded segments dropped (retry limit, memory limit or shutdown).",
    );
    let recording_failures = counter(
        "engine_recording_upload_failures_total",
        "Failed recording upload attempts (media and index objects).",
    );
    {
        let s = Rc::clone(&src);
        ok(registry.collected(
            MetricType::Gauge,
            "engine_recording_buffer_bytes",
            "Bytes held in memory for recording uploads (0 when recording is disabled).",
            move || one(s.recording.as_ref().map_or(0.0, |r| (r.buffer_bytes)())),
        ));
        let s = Rc::clone(&src);
        ok(registry.collected(
            MetricType::Gauge,
            "engine_recording_buffer_limit_bytes",
            "Configured recording.maxBufferBytes (0 when recording is disabled).",
            move || one(s.recording.as_ref().map_or(0.0, |r| (r.limit_bytes)())),
        ));
    }
    ok(registry.collected(
        MetricType::Counter,
        "engine_log_lines_dropped_total",
        "Log lines dropped because stdout was not accepting output",
        || vec![Sample::new(crate::log::dropped_total() as f64)],
    ));
    // D1: no event-loop active/idle families.
    ok(registry.collected(
        MetricType::Counter,
        "engine_process_cpu_seconds_total",
        "Process user + system CPU time.",
        move || vec![Sample::new(cpu_seconds())],
    ));
    // D1: only the rss type of the memory gauge.
    ok(registry.collected(
        MetricType::Gauge,
        "engine_memory_bytes",
        "Process memory by type.",
        || vec![Sample::labelled(&[("type", "rss")], rss_bytes())],
    ));
    {
        let s = Rc::clone(&src);
        ok(registry.collected(
            MetricType::Gauge,
            "engine_draining",
            "Draining mode (one series is 1).",
            move || {
                let mode = (s.drain_mode)().as_str();
                DRAIN_MODES
                    .iter()
                    .map(|m| Sample::labelled(&[("mode", m)], if *m == mode { 1.0 } else { 0.0 }))
                    .collect()
            },
        ));
    }
    let per_sub = |name: &str, help: &str, value: fn(&SubscriptionMetrics) -> f64| {
        let s = Rc::clone(&src);
        ok(registry.collected(MetricType::Gauge, name, help, move || {
            (s.subscriptions)()
                .iter()
                .map(|m| Sample::labelled(&[("subscription", &m.id)], value(m)))
                .collect()
        }));
    };
    per_sub(
        "engine_metadata_subscription_backlog_bytes",
        "Bytes buffered in the response of a metadata subscription.",
        |s| s.backlog_bytes,
    );
    per_sub(
        "engine_metadata_subscription_queued_messages",
        "Messages queued, dirty or pending close for a metadata subscription.",
        |s| s.queued_messages,
    );
    per_sub(
        "engine_metadata_subscription_coalescing",
        "1 while the metadata subscription coalesces.",
        |s| if s.coalescing { 1.0 } else { 0.0 },
    );
    per_sub(
        "engine_metadata_subscription_pending_age_seconds",
        "Age of the oldest pending update of a metadata subscription.",
        |s| s.pending_age_seconds,
    );
    EngineMetrics {
        registry,
        ingest,
        output,
        media,
        api,
        admissions,
        hook_duration,
        tcp_rejected,
        events_dropped,
        delivery_failures,
        closed,
        responses,
        reloads,
        transcoder_failures,
        transcoder_restarts,
        recording_dropped,
        recording_failures,
    }
}

impl EngineMetrics {
    /// Bytes of one RTMP/RTMPS socket `data` event.
    pub fn ingest_bytes(&self, n: usize) {
        self.ingest.inc(n as f64);
    }
    /// Duration in seconds of one control-listener request (not the subscribe route).
    pub fn control_request(&self, seconds: f64) {
        self.api.observe(seconds);
    }
    /// An admission outcome was applied (P5 design §6); `seconds` is the hook call duration, `None` for pre-hook rejections.
    pub fn admission(&self, result: AdmissionResult, seconds: Option<f64>) {
        bump(&self.admissions, result.as_str());
        if let Some(s) = seconds {
            self.hook_duration.observe(s);
        }
    }
    /// A TCP connection was closed at accept because of `rtmp.maxConnections`.
    pub fn tcp_rejected(&self) {
        self.tcp_rejected.inc(1.0);
    }
    /// `n` lifecycle events were dropped by the sender's buffer.
    pub fn events_dropped(&self, n: usize) {
        self.events_dropped.inc(n as f64);
    }
    /// One failed event delivery attempt.
    pub fn event_delivery_failed(&self) {
        self.delivery_failures.inc(1.0);
    }
    /// A connection that had a connectionId closed.
    pub fn connection_closed(&self, reason: CloseReason) {
        bump(&self.closed, reason.as_str());
    }
    /// One configuration reload finished (P7 design D10).
    pub fn config_reload(&self, success: bool) {
        bump(&self.reloads, if success { "success" } else { "failure" });
    }
    pub fn transcoder_failure(&self) {
        self.transcoder_failures.inc(1.0);
    }
    pub fn transcoder_restart(&self) {
        self.transcoder_restarts.inc(1.0);
    }
    pub fn recording_segment_dropped(&self) {
        self.recording_dropped.inc(1.0);
    }
    pub fn recording_upload_failure(&self) {
        self.recording_failures.inc(1.0);
    }
}

impl HttpMetrics for EngineMetrics {
    fn output_bytes(&self, n: usize) {
        self.output.inc(n as f64);
    }
    fn media_request(&self, kind: MediaKind, seconds: f64) {
        let i = match kind {
            MediaKind::Playlist => 0,
            MediaKind::BlockingPlaylist => 1,
            MediaKind::Media => 2,
            MediaKind::Other => 3,
        };
        self.media[i].observe(seconds);
    }
    fn http_response(&self, listener: &str, code: u16) {
        let mut r = self.responses.borrow_mut();
        let code = code.to_string();
        match r.0.iter_mut().find(|(l, c, _)| l == listener && *c == code) {
            Some((_, _, v)) => *v += 1,
            None => r.0.push((listener.to_string(), code, 1)),
        }
    }
}
