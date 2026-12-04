//! Port of `node:src/config/index.ts`: JSON config file, defaults, validation.
//!
//! Every problem is collected and reported at once, in the order of the Node code, with the same texts.
//! JS semantics (design P2): numbers are `f64` checked with `Number.isInteger`; `new URL` is the WHATWG parser
//! (the `url` crate); the regexes are reproduced by hand; object keys are visited in JS property order.
//!
//! Numbers that Node keeps as JS Numbers are stored as `u64` (ports as `u16`) after validation; a value
//! above `u64::MAX` (accepted by Node where the key has no upper bound) saturates.
//!
//! The Node file has no start rejections: [`check_supported`] / [`load_config_for_start`] add the M1 ones (design §1 N6).

use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use std::sync::LazyLock;

use serde_json::{Map, Value};

use crate::jsfmt::{js_key_order, number_to_f64, number_to_string};
use crate::log::LogLevel;
use crate::nodeerr;

#[derive(Clone, Debug, PartialEq)]
pub struct RtmpConfig {
    pub host: String,
    pub port: u16,
    pub idle_timeout_ms: u64,
    pub startup_timeout_ms: u64,
    pub no_media_timeout_ms: u64,
    pub stall_timeout_ms: u64,
    pub max_connection_duration_ms: u64,
    pub max_message_bytes: u64,
    /// Open TCP sockets across both listeners.
    pub max_connections: u64,
    /// Absent means unlimited.
    pub max_streams: Option<u64>,
    /// Bits per second; 0 disables the cap.
    pub max_ingest_bitrate: u64,
    pub ingest_bitrate_window_sec: u64,
    pub proxy_protocol: bool,
    /// A backward step up to this size is corrected (R3.12).
    pub timestamp_tolerance_ms: u64,
    /// A forward step beyond this (or a backward one beyond the tolerance) starts a new discontinuity range (R3.13).
    pub timestamp_jump_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TlsConfig {
    pub cert_path: String,
    pub key_path: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RtmpsConfig {
    pub cert_path: String,
    pub key_path: String,
    pub host: String,
    pub port: u16,
    pub proxy_protocol: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ControlConfig {
    pub host: String,
    pub port: u16,
    /// One or more accepted bearer values (R9.7: several during a rotation).
    pub secret: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetadataConfig {
    /// One or more accepted bearer values (R9.7).
    pub secret: Vec<String>,
    /// Batch is written when it holds this many messages (N).
    pub batch_max_messages: u64,
    /// ... or this long after the first queued message (T).
    pub batch_max_wait_ms: u64,
    pub no_progress_timeout_ms: u64,
    pub heartbeat_interval_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EventsConfig {
    pub url: String,
    pub timeout_ms: u64,
    pub buffer_size: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AdvertiseConfig {
    pub media_url: String,
    pub control_url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShutdownConfig {
    /// Absent means unlimited.
    pub max_drain_wait_ms: Option<u64>,
    pub flush_timeout_ms: u64,
    /// P10 D11: time the recorder gets to upload what is left; 0 abandons at once.
    pub recording_flush_timeout_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HookConfig {
    pub url: String,
    pub secret: String,
    pub timeout_ms: u64,
    pub max_concurrent: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HttpConfig {
    pub host: String,
    pub port: u16,
    /// One or more accepted bearer values (R9.7). Absent: Shield credential check disabled.
    pub shield_secret: Option<Vec<String>>,
    /// Absent: cleartext.
    pub tls: Option<TlsConfig>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HlsConfig {
    pub part_target_ms: u64,
    pub segment_target_ms: u64,
    pub max_segment_duration_sec: u64,
    pub extra_window_segments: u64,
    /// Absent means "derived later".
    pub hold_timeout_ms: Option<u64>,
    pub retention_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetricsConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LogConfig {
    pub level: LogLevel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscodeEncoder {
    None,
    Cpu,
    Gpu,
}

impl TranscodeEncoder {
    pub fn as_str(self) -> &'static str {
        match self {
            TranscodeEncoder::None => "none",
            TranscodeEncoder::Cpu => "cpu",
            TranscodeEncoder::Gpu => "gpu",
        }
    }
}

/// P9 design §3.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscodeConfig {
    pub encoder: TranscodeEncoder,
    pub ffmpeg_path: String,
    /// Capacity in encoders (D20); `encoder: none` means an effective limit of 0.
    pub max_encoders: u64,
    pub compat_bitrate_kbps: u64,
    pub audio_bitrate_kbps: u64,
    pub stall_timeout_ms: u64,
    pub max_input_buffer_ms: u64,
    pub restart_max_delay_ms: u64,
    pub gpu_probe_interval_ms: u64,
}

/// P10 design §2. `prefix` is normalized: "" or ends with "/".
#[derive(Clone, Debug, PartialEq)]
pub struct S3StorageConfig {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
    pub prefix: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DirStorageConfig {
    pub path: String,
    pub prefix: String,
}

/// `type: "s3"` or `type: "dir"`.
#[derive(Clone, Debug, PartialEq)]
pub enum StorageConfig {
    S3(S3StorageConfig),
    Dir(DirStorageConfig),
}

impl StorageConfig {
    pub fn prefix(&self) -> &str {
        match self {
            StorageConfig::S3(s) => &s.prefix,
            StorageConfig::Dir(d) => &d.prefix,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordingConfig {
    /// Absent: recording disabled.
    pub storage: Option<StorageConfig>,
    pub max_buffer_bytes: u64,
    pub max_concurrent_uploads: u64,
    pub retry_timeout_ms: u64,
    pub request_timeout_ms: u64,
    pub index_interval_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub node_id: String,
    pub rtmp: RtmpConfig,
    /// Absent: RTMPS disabled.
    pub rtmps: Option<RtmpsConfig>,
    pub hook: HookConfig,
    pub http: HttpConfig,
    pub hls: HlsConfig,
    pub control: ControlConfig,
    pub metadata: MetadataConfig,
    pub events: EventsConfig,
    pub advertise: AdvertiseConfig,
    pub shutdown: ShutdownConfig,
    pub metrics: MetricsConfig,
    pub log: LogConfig,
    pub transcode: TranscodeConfig,
    pub recording: RecordingConfig,
}

/// `invalid config:\n  - <problem>\n  - <problem>…` (the `Display` text is the Node `message`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub problems: Vec<String>,
    message: String,
}

impl ConfigError {
    pub fn new(problems: Vec<String>) -> ConfigError {
        let list: Vec<String> = problems.iter().map(|p| format!("  - {p}")).collect();
        let message = format!("invalid config:\n{}", list.join("\n"));
        ConfigError { problems, message }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

type Obj = Map<String, Value>;

static EMPTY: LazyLock<Obj> = LazyLock::new(Map::new);

/// Node.js setTimeout turns larger delays into 1 ms.
const MAX_TIMER_MS: f64 = 2147483647.0;

/// `PREFIX_RE = /^[A-Za-z0-9._/-]+$/` (P10 design §2: no leading "/", no ".." and no "//" are checked separately).
fn matches_prefix_re(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

/// `NODE_ID_RE = /^[A-Za-z0-9._-]{1,64}$/` (ASCII only, so bytes are UTF-16 code units).
fn matches_node_id_re(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A character of the JS regex class `\s`.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `Number.isInteger`.
fn is_integer(v: f64) -> bool {
    v.is_finite() && v.trunc() == v
}

/// Validated JS integer to the stored type (above `u64::MAX` saturates).
fn to_u64(v: f64) -> u64 {
    v as u64
}

fn to_u16(v: f64) -> u16 {
    v as u16
}

/// `ConfigError` for a file that cannot be read or parsed; reads a JSON config file, applies defaults and validates.
pub fn load_config(path: &str) -> Result<Config, ConfigError> {
    let bytes = match std::fs::read(Path::new(path)) {
        Ok(b) => b,
        Err(e) => {
            let code = nodeerr::io_error_code(&e).unwrap_or_else(|| "read error".to_string());
            return Err(ConfigError::new(vec![format!(
                "cannot read config file {path}: {code}"
            )]));
        }
    };
    // readFileSync(path, "utf8") replaces invalid sequences with U+FFFD.
    let text = String::from_utf8_lossy(&bytes);
    let text = replace_lone_surrogate_escapes(&text);
    let raw: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        // The parser's message quotes the input near the error, which can be a secret (P7 design D7, F4).
        Err(_) => {
            return Err(ConfigError::new(vec![format!(
                "invalid JSON in config file {path}"
            )]));
        }
    };
    parse_config(&raw)
}

/// JSON.parse accepts a `\uD800`-style escape that is not half of a surrogate pair (the JS string then holds a lone
/// surrogate); `serde_json` rejects it. A Rust string cannot hold one, so each such escape inside a string is replaced
/// by U+FFFD (`\uFFFD`), which every check of the config (non-empty, regex, URL parsing) treats the same way.
pub(crate) fn replace_lone_surrogate_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains("\\u") {
        return Cow::Borrowed(text);
    }
    let b = text.as_bytes();
    let hex4 = |i: usize| -> Option<u32> {
        text.get(i..i + 4)
            .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
            .and_then(|h| u32::from_str_radix(h, 16).ok())
    };
    let mut out = String::with_capacity(text.len());
    let (mut i, mut in_string, mut copied) = (0, false, 0);
    while i < b.len() {
        match b[i] {
            b'"' => in_string = !in_string,
            b'\\' if in_string => {
                if b.get(i + 1) == Some(&b'u') {
                    if let Some(u) = hex4(i + 2) {
                        let pair_follows = (0xD800..0xDC00).contains(&u)
                            && b.get(i + 6) == Some(&b'\\')
                            && b.get(i + 7) == Some(&b'u')
                            && hex4(i + 8).is_some_and(|l| (0xDC00..0xE000).contains(&l));
                        if pair_follows {
                            i += 12; // both halves of a valid pair stay as they are
                            continue;
                        }
                        if (0xD800..0xE000).contains(&u) {
                            out.push_str(&text[copied..i]);
                            out.push_str("\\uFFFD");
                            copied = i + 6;
                        }
                        i += 6;
                        continue;
                    }
                }
                i += 2; // any other escape: skip the escaped byte (it may be a quote or a backslash)
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

impl Config {
    /// The config as Node's parsed `Config` object (`node:src/config/index.ts` `parseConfig`): same key names and paths,
    /// defaults filled, absent optional keys absent, numbers as JSON numbers, secret lists as arrays. The `ignored` log
    /// field of a reload is made of these key paths (`reload::ignored_keys` flattens this value).
    pub fn to_node_json(&self) -> Value {
        use serde_json::json;
        let mut o = Map::new();
        o.insert("nodeId".into(), json!(self.node_id));
        let r = &self.rtmp;
        let mut rtmp = Map::new();
        rtmp.insert("host".into(), json!(r.host));
        rtmp.insert("port".into(), json!(r.port));
        rtmp.insert("idleTimeoutMs".into(), json!(r.idle_timeout_ms));
        rtmp.insert("startupTimeoutMs".into(), json!(r.startup_timeout_ms));
        rtmp.insert("noMediaTimeoutMs".into(), json!(r.no_media_timeout_ms));
        rtmp.insert("stallTimeoutMs".into(), json!(r.stall_timeout_ms));
        rtmp.insert(
            "maxConnectionDurationMs".into(),
            json!(r.max_connection_duration_ms),
        );
        rtmp.insert("maxMessageBytes".into(), json!(r.max_message_bytes));
        rtmp.insert("maxConnections".into(), json!(r.max_connections));
        if let Some(n) = r.max_streams {
            rtmp.insert("maxStreams".into(), json!(n));
        }
        rtmp.insert("maxIngestBitrate".into(), json!(r.max_ingest_bitrate));
        rtmp.insert(
            "ingestBitrateWindowSec".into(),
            json!(r.ingest_bitrate_window_sec),
        );
        rtmp.insert("proxyProtocol".into(), json!(r.proxy_protocol));
        rtmp.insert(
            "timestampToleranceMs".into(),
            json!(r.timestamp_tolerance_ms),
        );
        rtmp.insert("timestampJumpMs".into(), json!(r.timestamp_jump_ms));
        o.insert("rtmp".into(), Value::Object(rtmp));
        if let Some(s) = &self.rtmps {
            o.insert(
                "rtmps".into(),
                json!({
                    "host": s.host, "port": s.port, "proxyProtocol": s.proxy_protocol,
                    "certPath": s.cert_path, "keyPath": s.key_path,
                }),
            );
        }
        o.insert(
            "hook".into(),
            json!({
                "url": self.hook.url, "secret": self.hook.secret,
                "timeoutMs": self.hook.timeout_ms, "maxConcurrent": self.hook.max_concurrent,
            }),
        );
        let mut http = Map::new();
        http.insert("host".into(), json!(self.http.host));
        http.insert("port".into(), json!(self.http.port));
        if let Some(s) = &self.http.shield_secret {
            http.insert("shieldSecret".into(), json!(s));
        }
        if let Some(t) = &self.http.tls {
            http.insert(
                "tls".into(),
                json!({ "certPath": t.cert_path, "keyPath": t.key_path }),
            );
        }
        o.insert("http".into(), Value::Object(http));
        let h = &self.hls;
        let mut hls = Map::new();
        hls.insert("partTargetMs".into(), json!(h.part_target_ms));
        hls.insert("segmentTargetMs".into(), json!(h.segment_target_ms));
        hls.insert(
            "maxSegmentDurationSec".into(),
            json!(h.max_segment_duration_sec),
        );
        hls.insert("extraWindowSegments".into(), json!(h.extra_window_segments));
        if let Some(n) = h.hold_timeout_ms {
            hls.insert("holdTimeoutMs".into(), json!(n));
        }
        hls.insert("retentionMs".into(), json!(h.retention_ms));
        o.insert("hls".into(), Value::Object(hls));
        o.insert(
            "control".into(),
            json!({ "host": self.control.host, "port": self.control.port, "secret": self.control.secret }),
        );
        let m = &self.metadata;
        o.insert(
            "metadata".into(),
            json!({
                "secret": m.secret, "batchMaxMessages": m.batch_max_messages,
                "batchMaxWaitMs": m.batch_max_wait_ms, "noProgressTimeoutMs": m.no_progress_timeout_ms,
                "heartbeatIntervalMs": m.heartbeat_interval_ms,
            }),
        );
        o.insert(
            "events".into(),
            json!({
                "url": self.events.url, "timeoutMs": self.events.timeout_ms,
                "bufferSize": self.events.buffer_size,
            }),
        );
        o.insert(
            "advertise".into(),
            json!({ "mediaUrl": self.advertise.media_url, "controlUrl": self.advertise.control_url }),
        );
        let mut shutdown = Map::new();
        if let Some(n) = self.shutdown.max_drain_wait_ms {
            shutdown.insert("maxDrainWaitMs".into(), json!(n));
        }
        shutdown.insert(
            "flushTimeoutMs".into(),
            json!(self.shutdown.flush_timeout_ms),
        );
        shutdown.insert(
            "recordingFlushTimeoutMs".into(),
            json!(self.shutdown.recording_flush_timeout_ms),
        );
        o.insert("shutdown".into(), Value::Object(shutdown));
        o.insert(
            "metrics".into(),
            json!({ "enabled": self.metrics.enabled, "host": self.metrics.host, "port": self.metrics.port }),
        );
        o.insert("log".into(), json!({ "level": self.log.level.as_str() }));
        let t = &self.transcode;
        o.insert(
            "transcode".into(),
            json!({
                "encoder": t.encoder.as_str(), "ffmpegPath": t.ffmpeg_path, "maxEncoders": t.max_encoders,
                "compatBitrateKbps": t.compat_bitrate_kbps, "audioBitrateKbps": t.audio_bitrate_kbps,
                "stallTimeoutMs": t.stall_timeout_ms, "maxInputBufferMs": t.max_input_buffer_ms,
                "restartMaxDelayMs": t.restart_max_delay_ms, "gpuProbeIntervalMs": t.gpu_probe_interval_ms,
            }),
        );
        let rc = &self.recording;
        let mut rec = Map::new();
        match &rc.storage {
            None => {}
            Some(StorageConfig::Dir(d)) => {
                rec.insert(
                    "storage".into(),
                    json!({ "type": "dir", "path": d.path, "prefix": d.prefix }),
                );
            }
            Some(StorageConfig::S3(s)) => {
                rec.insert(
                    "storage".into(),
                    json!({
                        "type": "s3", "endpoint": s.endpoint, "region": s.region, "bucket": s.bucket,
                        "accessKeyId": s.access_key_id, "secretAccessKey": s.secret_access_key,
                        "pathStyle": s.path_style, "prefix": s.prefix,
                    }),
                );
            }
        }
        rec.insert("maxBufferBytes".into(), json!(rc.max_buffer_bytes));
        rec.insert(
            "maxConcurrentUploads".into(),
            json!(rc.max_concurrent_uploads),
        );
        rec.insert("retryTimeoutMs".into(), json!(rc.retry_timeout_ms));
        rec.insert("requestTimeoutMs".into(), json!(rc.request_timeout_ms));
        rec.insert("indexIntervalMs".into(), json!(rc.index_interval_ms));
        o.insert("recording".into(), Value::Object(rec));
        Value::Object(o)
    }
}

/// `load_config` plus the M1 start rejections of design §1 N6. This is what the binary uses.
pub fn load_config_for_start(path: &str) -> Result<Config, ConfigError> {
    let config = load_config(path)?;
    check_supported(&config)?;
    Ok(config)
}

/// Design §1 N6: the full schema is accepted, but a value that enables a feature this build does not have yet
/// fails the start. Each rejection is one problem; all that apply are reported together.
// TODO(M3): the transcode.encoder one; TODO(M4): the recording.storage one.
pub fn check_supported(config: &Config) -> Result<(), ConfigError> {
    let mut problems = Vec::new();
    if config.transcode.encoder != TranscodeEncoder::None {
        problems.push(
            "transcode.encoder: only \"none\" is supported by this build yet (M3)".to_string(),
        );
    }
    if config.recording.storage.is_some() {
        problems.push("recording.storage: not supported by this build yet (M4)".to_string());
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::new(problems))
    }
}

/// The helpers of `parseConfig` that push into the shared problem list.
struct Parser {
    problems: Vec<String>,
}

impl Parser {
    /// Returns the object at `parent[key]` (or {} when absent/invalid). The flag tells whether it was a valid object.
    fn sub<'a>(
        &mut self,
        parent: &'a Obj,
        parent_name: &str,
        key: &str,
        allowed: &[&str],
    ) -> (&'a Obj, bool) {
        let name = if parent_name.is_empty() {
            key.to_string()
        } else {
            format!("{parent_name}.{key}")
        };
        let Some(v) = parent.get(key) else {
            return (&EMPTY, false);
        };
        let Some(o) = v.as_object() else {
            self.problems.push(format!("{name}: must be an object"));
            return (&EMPTY, false);
        };
        for k in js_key_order(o.keys().map(String::as_str)) {
            if !allowed.contains(&k) {
                self.problems.push(format!("{name}.{k}: unknown key"));
            }
        }
        (o, true)
    }

    fn section<'a>(&mut self, raw: &'a Obj, name: &str, allowed: &[&str]) -> &'a Obj {
        self.sub(raw, "", name, allowed).0
    }

    fn required_section<'a>(&mut self, raw: &'a Obj, name: &str, allowed: &[&str]) -> &'a Obj {
        let r = self.sub(raw, "", name, allowed).0;
        if !raw.contains_key(name) {
            self.problems.push(format!("{name}: required"));
        }
        r
    }

    fn http_url(&mut self, o: &Obj, sec: &str, key: &str) -> String {
        let u = self.str(o, sec, key, None);
        if u.is_empty() {
            return u;
        }
        if !is_http_url(&u) {
            self.problems
                .push(format!("{sec}.{key}: must be an http(s) URL"));
        }
        u
    }

    fn str(&mut self, o: &Obj, sec: &str, key: &str, def: Option<&str>) -> String {
        let f = format!("{sec}.{key}");
        match o.get(key) {
            None => {
                if def.is_none() {
                    self.problems.push(format!("{f}: required"));
                }
                def.unwrap_or("").to_string()
            }
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(_) => {
                self.problems
                    .push(format!("{f}: must be a non-empty string"));
                def.unwrap_or("").to_string()
            }
        }
    }

    /// A non-empty string or a non-empty array of non-empty strings (P7 design D2).
    fn secrets(&mut self, o: &Obj, sec: &str, key: &str) -> Vec<String> {
        let f = format!("{sec}.{key}");
        match o.get(key) {
            None => {
                self.problems.push(format!("{f}: required"));
                return Vec::new();
            }
            Some(Value::String(s)) if !s.is_empty() => return vec![s.clone()],
            Some(Value::Array(a))
                if !a.is_empty() && a.iter().all(|x| x.as_str().is_some_and(|s| !s.is_empty())) =>
            {
                return a
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
            }
            Some(_) => {}
        }
        self.problems.push(format!(
            "{f}: must be a non-empty string or a non-empty array of non-empty strings"
        ));
        Vec::new()
    }

    fn int(&mut self, o: &Obj, sec: &str, key: &str, def: f64, min: f64, max: f64) -> f64 {
        let f = format!("{sec}.{key}");
        let Some(v) = o.get(key) else { return def };
        if let Value::Number(n) = v {
            let x = number_to_f64(n);
            if is_integer(x) && x >= min && x <= max {
                return x;
            }
        }
        let range = if max == f64::INFINITY {
            format!(">= {}", number_to_string(min))
        } else {
            format!("{}..{}", number_to_string(min), number_to_string(max))
        };
        self.problems
            .push(format!("{f}: must be an integer {range}"));
        def
    }

    /// `int` without an upper bound.
    fn int_min(&mut self, o: &Obj, sec: &str, key: &str, def: f64, min: f64) -> f64 {
        self.int(o, sec, key, def, min, f64::INFINITY)
    }

    fn bool(&mut self, o: &Obj, sec: &str, key: &str) -> bool {
        match o.get(key) {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                self.problems
                    .push(format!("{sec}.{key}: must be a boolean"));
                false
            }
        }
    }
}

/// `new URL(u).protocol` is `http:` or `https:`.
fn is_http_url(u: &str) -> bool {
    match url::Url::parse(u) {
        Ok(p) => p.scheme() == "http" || p.scheme() == "https",
        Err(_) => false,
    }
}

struct TlsBlock {
    host: String,
    port: f64,
    proxy_protocol: bool,
    cert_path: String,
    key_path: String,
}

fn tls_block(
    p: &mut Parser,
    parent: &Obj,
    parent_name: &str,
    key: &str,
    with_listen: bool,
) -> Option<TlsBlock> {
    let name = if parent_name.is_empty() {
        key.to_string()
    } else {
        format!("{parent_name}.{key}")
    };
    let allowed: &[&str] = if with_listen {
        &["host", "port", "certPath", "keyPath", "proxyProtocol"]
    } else {
        &["certPath", "keyPath"]
    };
    let (o, present) = p.sub(parent, parent_name, key, allowed);
    if !present {
        return None;
    }
    let host = if with_listen {
        p.str(o, &name, "host", Some("0.0.0.0"))
    } else {
        String::new()
    };
    let port = if with_listen {
        p.int(o, &name, "port", 443.0, 0.0, 65535.0)
    } else {
        0.0
    };
    let proxy_protocol = if with_listen {
        p.bool(o, &name, "proxyProtocol")
    } else {
        false
    };
    let cert_path = p.str(o, &name, "certPath", None);
    let key_path = p.str(o, &name, "keyPath", None);
    Some(TlsBlock {
        host,
        port,
        proxy_protocol,
        cert_path,
        key_path,
    })
}

fn prefix_of(p: &mut Parser, o: &Obj, sec: &str) -> String {
    let v = o.get("prefix");
    match v {
        None => return String::new(),
        Some(Value::String(s)) if s.is_empty() => return String::new(),
        _ => {}
    }
    let valid = match v {
        Some(Value::String(s)) => {
            matches_prefix_re(s)
                && !s.starts_with('/')
                && !s.contains("..")
                && !s.contains("//")
                && !s.split('/').any(|seg| seg == ".")
        }
        _ => false,
    };
    if !valid {
        p.problems.push(format!("{sec}.prefix: must be empty or match [A-Za-z0-9._/-]+ without a leading \"/\", \"..\", \"//\" or a \".\" segment"));
        return String::new();
    }
    let s = v.and_then(Value::as_str).unwrap_or_default();
    if s.ends_with('/') {
        s.to_string()
    } else {
        format!("{s}/")
    }
}

fn storage_of(p: &mut Parser, rc: &Obj) -> Option<StorageConfig> {
    let v = rc.get("storage")?;
    let Some(vo) = v.as_object() else {
        p.problems
            .push("recording.storage: must be an object".to_string());
        return None;
    };
    let kind = match vo.get("type").and_then(Value::as_str) {
        Some("s3") => "s3",
        Some("dir") => "dir",
        _ => {
            p.problems
                .push("recording.storage.type: must be \"s3\" or \"dir\"".to_string());
            return None;
        }
    };
    let sec = "recording.storage";
    let allowed: &[&str] = if kind == "s3" {
        &[
            "type",
            "endpoint",
            "region",
            "bucket",
            "accessKeyId",
            "secretAccessKey",
            "pathStyle",
            "prefix",
        ]
    } else {
        &["type", "path", "prefix"]
    };
    let (o, _) = p.sub(rc, "recording", "storage", allowed);
    if kind == "dir" {
        let path = p.str(o, sec, "path", None);
        let prefix = prefix_of(p, o, sec);
        return Some(StorageConfig::Dir(DirStorageConfig { path, prefix }));
    }
    let bucket = p.str(o, sec, "bucket", None);
    if !bucket.is_empty() && bucket.chars().any(|c| c == '/' || is_js_whitespace(c)) {
        p.problems.push(format!(
            "{sec}.bucket: must not contain \"/\" or whitespace"
        ));
    }
    let endpoint = p.http_url(o, sec, "endpoint");
    let region = p.str(o, sec, "region", None);
    let access_key_id = p.str(o, sec, "accessKeyId", None);
    let secret_access_key = p.str(o, sec, "secretAccessKey", None);
    let path_style = p.bool(o, sec, "pathStyle");
    let prefix = prefix_of(p, o, sec);
    Some(StorageConfig::S3(S3StorageConfig {
        endpoint,
        region,
        bucket,
        access_key_id,
        secret_access_key,
        path_style,
        prefix,
    }))
}

pub fn parse_config(raw: &Value) -> Result<Config, ConfigError> {
    let Some(raw) = raw.as_object() else {
        return Err(ConfigError::new(vec![
            "config must be a JSON object".to_string(),
        ]));
    };
    let mut p = Parser {
        problems: Vec::new(),
    };

    let top_keys = [
        "nodeId",
        "rtmp",
        "rtmps",
        "hook",
        "http",
        "hls",
        "control",
        "metadata",
        "events",
        "advertise",
        "shutdown",
        "metrics",
        "log",
        "transcode",
        "recording",
    ];
    for k in js_key_order(raw.keys().map(String::as_str)) {
        if !top_keys.contains(&k) {
            p.problems.push(format!("{k}: unknown key"));
        }
    }

    // nodeId
    let mut node_id = String::new();
    match raw.get("nodeId") {
        None => p.problems.push("nodeId: required".to_string()),
        Some(Value::String(s)) if matches_node_id_re(s) => node_id = s.clone(),
        Some(_) => p
            .problems
            .push("nodeId: must match /^[A-Za-z0-9._-]{1,64}$/".to_string()),
    }

    // rtmp
    let r = p.section(
        raw,
        "rtmp",
        &[
            "host",
            "port",
            "idleTimeoutMs",
            "startupTimeoutMs",
            "noMediaTimeoutMs",
            "stallTimeoutMs",
            "maxConnectionDurationMs",
            "maxMessageBytes",
            "maxConnections",
            "maxStreams",
            "maxIngestBitrate",
            "ingestBitrateWindowSec",
            "proxyProtocol",
            "timestampToleranceMs",
            "timestampJumpMs",
        ],
    );
    let rtmp_host = p.str(r, "rtmp", "host", Some("0.0.0.0"));
    let rtmp_port = p.int(r, "rtmp", "port", 1935.0, 0.0, 65535.0);
    let idle_timeout_ms = p.int_min(r, "rtmp", "idleTimeoutMs", 10000.0, 1.0);
    let startup_timeout_ms = p.int_min(r, "rtmp", "startupTimeoutMs", 15000.0, 1.0);
    let no_media_timeout_ms = p.int_min(r, "rtmp", "noMediaTimeoutMs", 10000.0, 1.0);
    let stall_timeout_ms = p.int(r, "rtmp", "stallTimeoutMs", 5000.0, 1.0, MAX_TIMER_MS);
    let max_connection_duration_ms = p.int(
        r,
        "rtmp",
        "maxConnectionDurationMs",
        172800000.0,
        1.0,
        MAX_TIMER_MS,
    );
    let max_message_bytes = p.int_min(r, "rtmp", "maxMessageBytes", 8388608.0, 1.0);
    let max_connections = p.int_min(r, "rtmp", "maxConnections", 1000.0, 1.0);
    let max_streams = if r.contains_key("maxStreams") {
        Some(p.int_min(r, "rtmp", "maxStreams", 1.0, 1.0))
    } else {
        None
    };
    let max_ingest_bitrate = p.int_min(r, "rtmp", "maxIngestBitrate", 20000000.0, 0.0);
    let ingest_bitrate_window_sec = p.int(r, "rtmp", "ingestBitrateWindowSec", 10.0, 1.0, 60.0);
    let rtmp_proxy_protocol = p.bool(r, "rtmp", "proxyProtocol");
    let timestamp_tolerance_ms = p.int(r, "rtmp", "timestampToleranceMs", 100.0, 0.0, 1000.0);

    if stall_timeout_ms >= no_media_timeout_ms {
        let d = if r.contains_key("stallTimeoutMs") {
            ""
        } else {
            "default "
        };
        p.problems.push(format!(
            "rtmp.stallTimeoutMs: must be < rtmp.noMediaTimeoutMs ({d}{} >= {})",
            number_to_string(stall_timeout_ms),
            number_to_string(no_media_timeout_ms)
        ));
    }

    // rtmps
    let rtmps = tls_block(&mut p, raw, "", "rtmps", true).map(|t| RtmpsConfig {
        cert_path: t.cert_path,
        key_path: t.key_path,
        host: t.host,
        port: to_u16(t.port),
        proxy_protocol: t.proxy_protocol,
    });

    // hook
    let h = p.section(
        raw,
        "hook",
        &["url", "secret", "timeoutMs", "maxConcurrent"],
    );
    let hook_url = p.str(h, "hook", "url", None);
    if !hook_url.is_empty() && !is_http_url(&hook_url) {
        p.problems
            .push("hook.url: must be an http(s) URL".to_string());
    }
    let hook = HookConfig {
        url: hook_url,
        secret: p.str(h, "hook", "secret", None),
        timeout_ms: to_u64(p.int_min(h, "hook", "timeoutMs", 3000.0, 1.0)),
        max_concurrent: to_u64(p.int_min(h, "hook", "maxConcurrent", 100.0, 1.0)),
    };

    // http
    let ht = p.section(raw, "http", &["host", "port", "shieldSecret", "tls"]);
    let http_tls = tls_block(&mut p, ht, "http", "tls", false);
    let http_host = p.str(ht, "http", "host", Some("0.0.0.0"));
    let http_port = p.int(ht, "http", "port", 8080.0, 0.0, 65535.0);
    let shield_secret = if ht.contains_key("shieldSecret") {
        Some(p.secrets(ht, "http", "shieldSecret"))
    } else {
        None
    };
    let http = HttpConfig {
        host: http_host,
        port: to_u16(http_port),
        shield_secret,
        tls: http_tls.map(|t| TlsConfig {
            cert_path: t.cert_path,
            key_path: t.key_path,
        }),
    };

    // hls
    let l = p.section(
        raw,
        "hls",
        &[
            "partTargetMs",
            "segmentTargetMs",
            "maxSegmentDurationSec",
            "extraWindowSegments",
            "holdTimeoutMs",
            "retentionMs",
        ],
    );
    let part_target_ms = p.int_min(l, "hls", "partTargetMs", 500.0, 1.0);
    let segment_target_ms = p.int_min(l, "hls", "segmentTargetMs", 2000.0, 1.0);
    let max_segment_duration_sec = p.int_min(l, "hls", "maxSegmentDurationSec", 12.0, 1.0);
    if part_target_ms > segment_target_ms {
        p.problems
            .push("hls.partTargetMs: must be <= hls.segmentTargetMs".to_string());
    }
    if max_segment_duration_sec < segment_target_ms / 1000.0 {
        p.problems
            .push("hls.maxSegmentDurationSec: must be >= hls.segmentTargetMs / 1000".to_string());
    }
    let hold_timeout_ms = if l.contains_key("holdTimeoutMs") {
        Some(p.int_min(l, "hls", "holdTimeoutMs", 0.0, 1.0))
    } else {
        None
    };
    let hls = HlsConfig {
        part_target_ms: to_u64(part_target_ms),
        segment_target_ms: to_u64(segment_target_ms),
        max_segment_duration_sec: to_u64(max_segment_duration_sec),
        extra_window_segments: to_u64(p.int_min(l, "hls", "extraWindowSegments", 0.0, 0.0)),
        hold_timeout_ms: hold_timeout_ms.map(to_u64),
        retention_ms: to_u64(p.int_min(l, "hls", "retentionMs", 60000.0, 1.0)),
    };

    // rtmp.timestampJumpMs (P6 design §2): the default needs hls.maxSegmentDurationSec
    let timestamp_jump_ms = p.int_min(
        r,
        "rtmp",
        "timestampJumpMs",
        f64::min(5000.0, max_segment_duration_sec * 500.0),
        1.0,
    );
    let jump_default = if r.contains_key("timestampJumpMs") {
        ""
    } else {
        "default "
    };
    if timestamp_jump_ms <= timestamp_tolerance_ms {
        p.problems.push(format!(
            "rtmp.timestampJumpMs: must be > rtmp.timestampToleranceMs ({jump_default}{} <= {})",
            number_to_string(timestamp_jump_ms),
            number_to_string(timestamp_tolerance_ms)
        ));
    }
    if timestamp_jump_ms >= max_segment_duration_sec * 1000.0 {
        p.problems.push(format!(
            "rtmp.timestampJumpMs: must be < hls.maxSegmentDurationSec * 1000 ({jump_default}{} >= {})",
            number_to_string(timestamp_jump_ms),
            number_to_string(max_segment_duration_sec * 1000.0)
        ));
    }
    let rtmp = RtmpConfig {
        host: rtmp_host,
        port: to_u16(rtmp_port),
        idle_timeout_ms: to_u64(idle_timeout_ms),
        startup_timeout_ms: to_u64(startup_timeout_ms),
        no_media_timeout_ms: to_u64(no_media_timeout_ms),
        stall_timeout_ms: to_u64(stall_timeout_ms),
        max_connection_duration_ms: to_u64(max_connection_duration_ms),
        max_message_bytes: to_u64(max_message_bytes),
        max_connections: to_u64(max_connections),
        max_streams: max_streams.map(to_u64),
        max_ingest_bitrate: to_u64(max_ingest_bitrate),
        ingest_bitrate_window_sec: to_u64(ingest_bitrate_window_sec),
        proxy_protocol: rtmp_proxy_protocol,
        timestamp_tolerance_ms: to_u64(timestamp_tolerance_ms),
        timestamp_jump_ms: to_u64(timestamp_jump_ms),
    };

    // control, metadata, events, advertise, shutdown
    let c = p.required_section(raw, "control", &["host", "port", "secret"]);
    let control_host = p.str(c, "control", "host", Some("0.0.0.0"));
    let control_port = p.int(c, "control", "port", 8090.0, 0.0, 65535.0);
    let control_secret = if raw.contains_key("control") {
        p.secrets(c, "control", "secret")
    } else {
        Vec::new()
    };
    let control = ControlConfig {
        host: control_host,
        port: to_u16(control_port),
        secret: control_secret,
    };

    let m = p.required_section(
        raw,
        "metadata",
        &[
            "secret",
            "batchMaxMessages",
            "batchMaxWaitMs",
            "noProgressTimeoutMs",
            "heartbeatIntervalMs",
        ],
    );
    let metadata_secret = if raw.contains_key("metadata") {
        p.secrets(m, "metadata", "secret")
    } else {
        Vec::new()
    };
    let metadata = MetadataConfig {
        secret: metadata_secret,
        batch_max_messages: to_u64(p.int(m, "metadata", "batchMaxMessages", 100.0, 1.0, 10000.0)),
        batch_max_wait_ms: to_u64(p.int(m, "metadata", "batchMaxWaitMs", 1.0, 1.0, 60000.0)),
        no_progress_timeout_ms: to_u64(p.int(
            m,
            "metadata",
            "noProgressTimeoutMs",
            30000.0,
            1000.0,
            MAX_TIMER_MS,
        )),
        heartbeat_interval_ms: to_u64(p.int(
            m,
            "metadata",
            "heartbeatIntervalMs",
            5000.0,
            100.0,
            60000.0,
        )),
    };

    let e = p.required_section(raw, "events", &["url", "timeoutMs", "bufferSize"]);
    let events_url = if raw.contains_key("events") {
        p.http_url(e, "events", "url")
    } else {
        String::new()
    };
    let events = EventsConfig {
        url: events_url,
        timeout_ms: to_u64(p.int(e, "events", "timeoutMs", 3000.0, 1.0, MAX_TIMER_MS)),
        buffer_size: to_u64(p.int_min(e, "events", "bufferSize", 10000.0, 1.0)),
    };

    let a = p.required_section(raw, "advertise", &["mediaUrl", "controlUrl"]);
    let media_url = if raw.contains_key("advertise") {
        p.http_url(a, "advertise", "mediaUrl")
    } else {
        String::new()
    };
    let control_url = if raw.contains_key("advertise") {
        p.http_url(a, "advertise", "controlUrl")
    } else {
        String::new()
    };
    let advertise = AdvertiseConfig {
        media_url,
        control_url,
    };

    let sd = p.section(
        raw,
        "shutdown",
        &[
            "maxDrainWaitMs",
            "flushTimeoutMs",
            "recordingFlushTimeoutMs",
        ],
    );
    let max_drain_wait_ms = if sd.contains_key("maxDrainWaitMs") {
        Some(p.int(sd, "shutdown", "maxDrainWaitMs", 1.0, 1.0, MAX_TIMER_MS))
    } else {
        None
    };
    let shutdown = ShutdownConfig {
        max_drain_wait_ms: max_drain_wait_ms.map(to_u64),
        flush_timeout_ms: to_u64(p.int(
            sd,
            "shutdown",
            "flushTimeoutMs",
            5000.0,
            1.0,
            MAX_TIMER_MS,
        )),
        recording_flush_timeout_ms: to_u64(p.int(
            sd,
            "shutdown",
            "recordingFlushTimeoutMs",
            10000.0,
            0.0,
            MAX_TIMER_MS,
        )),
    };

    // metrics (P4 design §2)
    let mt = p.section(raw, "metrics", &["enabled", "host", "port"]);
    if mt.get("enabled").is_some_and(|v| !v.is_boolean()) {
        p.problems
            .push("metrics.enabled: must be a boolean".to_string());
    }
    let metrics = MetricsConfig {
        enabled: mt.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        host: p.str(mt, "metrics", "host", Some("0.0.0.0")),
        port: to_u16(p.int(mt, "metrics", "port", 9464.0, 0.0, 65535.0)),
    };

    // log (P5 design D8)
    let lg = p.section(raw, "log", &["level"]);
    let mut level = LogLevel::Info;
    if let Some(v) = lg.get("level") {
        match v.as_str() {
            Some("debug") => level = LogLevel::Debug,
            Some("info") => level = LogLevel::Info,
            Some("warn") => level = LogLevel::Warn,
            Some("error") => level = LogLevel::Error,
            _ => p
                .problems
                .push("log.level: must be one of debug, info, warn, error".to_string()),
        }
    }
    let log = LogConfig { level };

    // transcode (P9 design §3)
    let tc = p.section(
        raw,
        "transcode",
        &[
            "encoder",
            "ffmpegPath",
            "maxEncoders",
            "compatBitrateKbps",
            "audioBitrateKbps",
            "stallTimeoutMs",
            "maxInputBufferMs",
            "restartMaxDelayMs",
            "gpuProbeIntervalMs",
        ],
    );
    let mut encoder = TranscodeEncoder::None;
    if let Some(v) = tc.get("encoder") {
        match v.as_str() {
            Some("none") => encoder = TranscodeEncoder::None,
            Some("cpu") => encoder = TranscodeEncoder::Cpu,
            Some("gpu") => encoder = TranscodeEncoder::Gpu,
            _ => p
                .problems
                .push("transcode.encoder: must be one of none, cpu, gpu".to_string()),
        }
    }
    let transcode = TranscodeConfig {
        encoder,
        ffmpeg_path: p.str(tc, "transcode", "ffmpegPath", Some("ffmpeg")),
        max_encoders: to_u64(p.int_min(tc, "transcode", "maxEncoders", 0.0, 0.0)),
        compat_bitrate_kbps: to_u64(p.int(
            tc,
            "transcode",
            "compatBitrateKbps",
            6000.0,
            100.0,
            50000.0,
        )),
        audio_bitrate_kbps: to_u64(p.int(tc, "transcode", "audioBitrateKbps", 128.0, 32.0, 512.0)),
        stall_timeout_ms: to_u64(p.int(tc, "transcode", "stallTimeoutMs", 3000.0, 500.0, 60000.0)),
        max_input_buffer_ms: to_u64(p.int(
            tc,
            "transcode",
            "maxInputBufferMs",
            2000.0,
            200.0,
            10000.0,
        )),
        restart_max_delay_ms: to_u64(p.int(
            tc,
            "transcode",
            "restartMaxDelayMs",
            30000.0,
            1000.0,
            600000.0,
        )),
        gpu_probe_interval_ms: to_u64(p.int(
            tc,
            "transcode",
            "gpuProbeIntervalMs",
            30000.0,
            1000.0,
            600000.0,
        )),
    };

    // recording (P10 design §2)
    let rc = p.section(
        raw,
        "recording",
        &[
            "storage",
            "maxBufferBytes",
            "maxConcurrentUploads",
            "retryTimeoutMs",
            "requestTimeoutMs",
            "indexIntervalMs",
        ],
    );
    let storage = storage_of(&mut p, rc);
    let recording = RecordingConfig {
        storage,
        max_buffer_bytes: to_u64(p.int_min(
            rc,
            "recording",
            "maxBufferBytes",
            1073741824.0,
            16777216.0,
        )),
        max_concurrent_uploads: to_u64(p.int(
            rc,
            "recording",
            "maxConcurrentUploads",
            64.0,
            1.0,
            1024.0,
        )),
        retry_timeout_ms: to_u64(p.int(
            rc,
            "recording",
            "retryTimeoutMs",
            60000.0,
            1000.0,
            MAX_TIMER_MS,
        )),
        request_timeout_ms: to_u64(p.int(
            rc,
            "recording",
            "requestTimeoutMs",
            15000.0,
            1000.0,
            MAX_TIMER_MS,
        )),
        index_interval_ms: to_u64(p.int(
            rc,
            "recording",
            "indexIntervalMs",
            60000.0,
            1000.0,
            MAX_TIMER_MS,
        )),
    };

    if !p.problems.is_empty() {
        return Err(ConfigError::new(p.problems));
    }

    Ok(Config {
        node_id,
        rtmp,
        rtmps,
        hook,
        http,
        hls,
        control,
        metadata,
        events,
        advertise,
        shutdown,
        metrics,
        log,
        transcode,
        recording,
    })
}
