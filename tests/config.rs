//! Translation of `test/config.test.ts` of the Node engine (RT): same cases, same inputs, same expected values.
//!
//! The tests call `load_config` (the port of `loadConfig`); there are no start rejections any more (design §1 N6 ended with M4-T3);
//! `config_m1_rejections.rs` keeps the RO checks of the values that used to be rejected.
//! `Object.isFrozen` assertions have no Rust counterpart (a `Config` value has no interior mutability) and are left out.
//! `"x" in obj` checks become `Option::is_none()` on the optional field.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use neolab_media_engine::config::*;
use neolab_media_engine::log::LogLevel;
use serde_json::{Value, json};

/// The temp directory of the Node file (`mkdtempSync` + `afterAll(rmSync)`), one per test here.
struct Ctx {
    dir: PathBuf,
    n: Cell<usize>,
}

impl Ctx {
    fn new() -> Ctx {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cfg-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Ctx {
            dir,
            n: Cell::new(0),
        }
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_str().unwrap().to_string()
    }

    /// `write(obj)`: the config file for `obj`, returns its path.
    fn write(&self, obj: &Value) -> String {
        let p = self.path(&format!("c{}.json", self.n.get()));
        self.n.set(self.n.get() + 1);
        std::fs::write(&p, serde_json::to_string(obj).unwrap()).unwrap();
        p
    }

    /// `loadConfig(write(obj))`
    fn load(&self, obj: &Value) -> Config {
        match load_config(&self.write(obj)) {
            Ok(c) => c,
            Err(e) => panic!("unexpected ConfigError: {e}"),
        }
    }

    /// `problems(obj)`: the message of the ConfigError.
    fn problems(&self, obj: &Value) -> String {
        match load_config(&self.write(obj)) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected ConfigError"),
        }
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `{ ...a, ...b }`: later keys override, a replaced key keeps its position.
fn merge(parts: &[Value]) -> Value {
    let mut out = serde_json::Map::new();
    for p in parts {
        for (k, v) in p.as_object().unwrap() {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

fn without(v: Value, key: &str) -> Value {
    let mut m = v.as_object().unwrap().clone();
    m.shift_remove(key);
    Value::Object(m)
}

fn p2() -> Value {
    json!({
        "control": { "secret": "c" },
        "metadata": { "secret": "m" },
        "events": { "url": "http://127.0.0.1:1/events" },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
    })
}

fn base() -> Value {
    merge(&[
        json!({ "nodeId": "n1", "hook": { "url": "http://h/x", "secret": "s" } }),
        p2(),
    ])
}

/// `{ ...base(), key: value }`
fn with(key: &str, value: Value) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(key.to_string(), value);
    merge(&[base(), Value::Object(m)])
}

/// `expect(m).toContain(s)`
fn contains(m: &str, s: &str) {
    assert!(m.contains(s), "expected {m:?} to contain {s:?}");
}

fn transcode_defaults() -> TranscodeConfig {
    TranscodeConfig {
        encoder: TranscodeEncoder::None,
        ffmpeg_path: "ffmpeg".into(),
        max_encoders: 0,
        compat_bitrate_kbps: 6000,
        audio_bitrate_kbps: 128,
        stall_timeout_ms: 3000,
        max_input_buffer_ms: 2000,
        restart_max_delay_ms: 30000,
        gpu_probe_interval_ms: 30000,
    }
}

fn recording_defaults() -> RecordingConfig {
    RecordingConfig {
        storage: None,
        max_buffer_bytes: 1073741824,
        max_concurrent_uploads: 64,
        retry_timeout_ms: 60000,
        request_timeout_ms: 15000,
        index_interval_ms: 60000,
    }
}

fn s3() -> Value {
    json!({ "type": "s3", "endpoint": "https://s3.example.com", "region": "us-east-1", "bucket": "b", "accessKeyId": "k", "secretAccessKey": "s" })
}

/// `{ ...S3, ...extra }`
fn s3_with(extra: Value) -> Value {
    merge(&[s3(), extra])
}

fn s3_expected(path_style: bool, prefix: &str) -> StorageConfig {
    StorageConfig::S3(S3StorageConfig {
        endpoint: "https://s3.example.com".into(),
        region: "us-east-1".into(),
        bucket: "b".into(),
        access_key_id: "k".into(),
        secret_access_key: "s".into(),
        path_style,
        prefix: prefix.into(),
    })
}

fn dir_expected(path: &str, prefix: &str) -> StorageConfig {
    StorageConfig::Dir(DirStorageConfig {
        path: path.into(),
        prefix: prefix.into(),
    })
}

fn load_example() -> Config {
    load_config("config.example.json").unwrap()
}

// ------------------------------------------------------------------ describe("P10 recording config (design §2)")

fn rec_o(recording: Value) -> Value {
    with("recording", recording)
}

/// Node `test/config.test.ts:52`: "defaults when the section is absent: storage absent, frozen"
#[test]
fn defaults_when_the_section_is_absent_storage_absent_frozen() {
    let ctx = Ctx::new();
    let c = ctx.load(&base());
    assert_eq!(c.recording, recording_defaults());
    assert!(c.recording.storage.is_none());
    assert_eq!(c.shutdown.recording_flush_timeout_ms, 10000);
    assert_eq!(load_example().recording, recording_defaults());
}

/// Node `test/config.test.ts:61`: "s3 storage with defaults (pathStyle false, prefix empty), frozen"
#[test]
fn s3_storage_with_defaults_path_style_false_prefix_empty_frozen() {
    let ctx = Ctx::new();
    let c = ctx.load(&rec_o(json!({ "storage": s3() })));
    assert_eq!(c.recording.storage, Some(s3_expected(false, "")));
}

/// Node `test/config.test.ts:67`: "s3 storage explicit pathStyle; dir storage"
#[test]
fn s3_storage_explicit_path_style_dir_storage() {
    let ctx = Ctx::new();
    let c = ctx.load(&rec_o(
        json!({ "storage": s3_with(json!({ "pathStyle": true, "prefix": "rec" })) }),
    ));
    // toMatchObject({ pathStyle: true, prefix: "rec/" })
    match c.recording.storage {
        Some(StorageConfig::S3(s)) => assert_eq!((s.path_style, s.prefix.as_str()), (true, "rec/")),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        ctx.load(&rec_o(
            json!({ "storage": { "type": "dir", "path": "/tmp/x" } })
        ))
        .recording
        .storage,
        Some(dir_expected("/tmp/x", ""))
    );
    let c = ctx.load(&rec_o(
        json!({ "storage": { "type": "dir", "path": "/tmp/x", "prefix": "a/b/" } }),
    ));
    assert_eq!(c.recording.storage.unwrap().prefix(), "a/b/"); // toMatchObject({ prefix: "a/b/" })
}

/// Node `test/config.test.ts:73`: "numeric keys accept their bounds"
#[test]
fn numeric_keys_accept_their_bounds() {
    let ctx = Ctx::new();
    let lo = json!({ "maxBufferBytes": 16777216, "maxConcurrentUploads": 1, "retryTimeoutMs": 1000, "requestTimeoutMs": 1000, "indexIntervalMs": 1000 });
    let hi = json!({ "maxBufferBytes": 1099511627776u64, "maxConcurrentUploads": 1024, "retryTimeoutMs": 2147483647, "requestTimeoutMs": 2147483647, "indexIntervalMs": 2147483647 });
    let rec = |a, b, c, d, e| RecordingConfig {
        storage: None,
        max_buffer_bytes: a,
        max_concurrent_uploads: b,
        retry_timeout_ms: c,
        request_timeout_ms: d,
        index_interval_ms: e,
    };
    assert_eq!(
        ctx.load(&rec_o(lo)).recording,
        rec(16777216, 1, 1000, 1000, 1000)
    );
    assert_eq!(
        ctx.load(&rec_o(hi)).recording,
        rec(1099511627776, 1024, 2147483647, 2147483647, 2147483647)
    );
    assert_eq!(
        ctx.load(&with("shutdown", json!({ "recordingFlushTimeoutMs": 0 })))
            .shutdown
            .recording_flush_timeout_ms,
        0
    );
    assert_eq!(
        ctx.load(&with(
            "shutdown",
            json!({ "recordingFlushTimeoutMs": 2147483647 })
        ))
        .shutdown
        .recording_flush_timeout_ms,
        2147483647
    );
}

/// Node `test/config.test.ts:82`: "numeric keys reject values outside their bounds and non-integers"
#[test]
fn numeric_keys_reject_values_outside_their_bounds_and_non_integers() {
    let ctx = Ctx::new();
    let bad = [
        ("maxBufferBytes", json!([16777215, 0, 1.5, "1"])),
        ("maxConcurrentUploads", json!([0, 1025, 1.5])),
        ("retryTimeoutMs", json!([999, 2147483648u64, 1.5])),
        ("requestTimeoutMs", json!([999, 2147483648u64, 1.5])),
        ("indexIntervalMs", json!([999, 2147483648u64, 1.5])),
    ];
    for (k, vs) in bad {
        for v in vs.as_array().unwrap() {
            contains(
                &ctx.problems(&rec_o(json!({ k: v }))),
                &format!("recording.{k}: must be an integer"),
            );
        }
    }
    for v in [json!(-1), json!(2147483648u64), json!(1.5)] {
        contains(
            &ctx.problems(&with("shutdown", json!({ "recordingFlushTimeoutMs": v }))),
            "shutdown.recordingFlushTimeoutMs: must be an integer 0..2147483647",
        );
    }
}

/// Node `test/config.test.ts:94`: "normalizes a prefix: a trailing / is appended when missing"
#[test]
fn normalizes_a_prefix_a_trailing_slash_is_appended_when_missing() {
    let ctx = Ctx::new();
    for (given, want) in [
        ("rec", "rec/"),
        ("rec/", "rec/"),
        ("a/b.c_d-e", "a/b.c_d-e/"),
        ("A1", "A1/"),
    ] {
        let c = ctx.load(&rec_o(
            json!({ "storage": s3_with(json!({ "prefix": given })) }),
        ));
        assert_eq!(c.recording.storage.unwrap().prefix(), want);
    }
    let c = ctx.load(&rec_o(
        json!({ "storage": s3_with(json!({ "prefix": "" })) }),
    ));
    assert_eq!(c.recording.storage.unwrap().prefix(), "");
}

/// Node `test/config.test.ts:101`: "rejects invalid prefixes"
#[test]
fn rejects_invalid_prefixes() {
    let ctx = Ctx::new();
    let bad = json!([
        "/rec", "/", "a/../b", "..", ".", "a/./b", "a/.", "a//b", "a b", "a?", "é", "a\\b", 5, null
    ]);
    for prefix in bad.as_array().unwrap() {
        // String(prefix) is the assertion label in Node
        let label = prefix
            .as_str()
            .map_or_else(|| prefix.to_string(), str::to_string);
        let m = ctx.problems(&rec_o(
            json!({ "storage": s3_with(json!({ "prefix": prefix })) }),
        ));
        assert!(m.contains("recording.storage.prefix"), "{label}: {m}");
        let m = ctx.problems(&rec_o(
            json!({ "storage": { "type": "dir", "path": "/x", "prefix": prefix } }),
        ));
        assert!(m.contains("recording.storage.prefix"), "{label}: {m}");
    }
}

/// Node `test/config.test.ts:108`: "rejects an invalid endpoint"
#[test]
fn rejects_an_invalid_endpoint() {
    let ctx = Ctx::new();
    for endpoint in [
        json!("ftp://x"),
        json!("not a url"),
        json!("s3.example.com"),
        json!(5),
    ] {
        contains(
            &ctx.problems(&rec_o(
                json!({ "storage": s3_with(json!({ "endpoint": endpoint })) }),
            )),
            "recording.storage.endpoint",
        );
    }
    let c = ctx.load(&rec_o(
        json!({ "storage": s3_with(json!({ "endpoint": "http://127.0.0.1:9000" })) }),
    ));
    match c.recording.storage {
        Some(StorageConfig::S3(s)) => assert_eq!(s.endpoint, "http://127.0.0.1:9000"),
        other => panic!("{other:?}"),
    }
}

/// Node `test/config.test.ts:113`: "rejects an invalid bucket"
#[test]
fn rejects_an_invalid_bucket() {
    let ctx = Ctx::new();
    for bucket in ["", "a/b", "a b", "a\tb", "/"] {
        contains(
            &ctx.problems(&rec_o(
                json!({ "storage": s3_with(json!({ "bucket": bucket })) }),
            )),
            "recording.storage.bucket",
        );
    }
}

/// Node `test/config.test.ts:117`: "rejects missing and wrong-typed storage fields, unknown types and unknown keys"
#[test]
fn rejects_missing_and_wrong_typed_storage_fields_unknown_types_and_unknown_keys() {
    let ctx = Ctx::new();
    let missing = ctx.problems(&rec_o(json!({ "storage": { "type": "s3" } })));
    for k in [
        "endpoint",
        "region",
        "bucket",
        "accessKeyId",
        "secretAccessKey",
    ] {
        contains(&missing, &format!("recording.storage.{k}: required"));
    }
    contains(
        &ctx.problems(&rec_o(json!({ "storage": { "type": "dir" } }))),
        "recording.storage.path: required",
    );
    contains(
        &ctx.problems(&rec_o(
            json!({ "storage": s3_with(json!({ "pathStyle": "yes" })) }),
        )),
        "recording.storage.pathStyle: must be a boolean",
    );
    contains(
        &ctx.problems(&rec_o(json!({ "storage": { "type": "gcs" } }))),
        "recording.storage.type",
    );
    contains(
        &ctx.problems(&rec_o(json!({ "storage": {} }))),
        "recording.storage.type",
    );
    contains(
        &ctx.problems(&rec_o(json!({ "storage": "s3" }))),
        "recording.storage: must be an object",
    );
    contains(
        &ctx.problems(&rec_o(
            json!({ "storage": s3_with(json!({ "path": "/x" })) }),
        )),
        "recording.storage.path: unknown key",
    );
    contains(
        &ctx.problems(&rec_o(
            json!({ "storage": { "type": "dir", "path": "/x", "bucket": "b" } }),
        )),
        "recording.storage.bucket: unknown key",
    );
    contains(
        &ctx.problems(&rec_o(json!({ "bogus": 1 }))),
        "recording.bogus: unknown key",
    );
    contains(
        &ctx.problems(&rec_o(json!(5))),
        "recording: must be an object",
    );
    contains(
        &ctx.problems(&with("shutdown", json!({ "bogus": 1 }))),
        "shutdown.bogus: unknown key",
    );
}

/// Node `test/config.test.ts:132`: "problem messages never contain the secret key"
#[test]
fn problem_messages_never_contain_the_secret_key() {
    let ctx = Ctx::new();
    let m = ctx.problems(&rec_o(json!({ "storage": s3_with(json!({ "secretAccessKey": "TOPSECRETVALUE", "bucket": "a/b" })) })));
    assert!(!m.contains("TOPSECRETVALUE"));
}

// ------------------------------------------------------------------ describe("V12 transcode config (P9 design §3)")

/// Node `test/config.test.ts:138`: "defaults when the section is absent, frozen"
#[test]
fn v12_defaults_when_the_section_is_absent_frozen() {
    let ctx = Ctx::new();
    let c = ctx.load(&base());
    assert_eq!(c.transcode, transcode_defaults());
}

/// Node `test/config.test.ts:144`: "accepts every key at its bounds and every encoder"
#[test]
fn accepts_every_key_at_its_bounds_and_every_encoder() {
    let ctx = Ctx::new();
    for (encoder, want) in [
        ("none", TranscodeEncoder::None),
        ("cpu", TranscodeEncoder::Cpu),
        ("gpu", TranscodeEncoder::Gpu),
    ] {
        assert_eq!(
            ctx.load(&with("transcode", json!({ "encoder": encoder })))
                .transcode
                .encoder,
            want
        );
    }
    let lo = json!({ "maxEncoders": 0, "compatBitrateKbps": 100, "audioBitrateKbps": 32, "stallTimeoutMs": 500, "maxInputBufferMs": 200, "restartMaxDelayMs": 1000, "gpuProbeIntervalMs": 1000 });
    let hi = json!({ "maxEncoders": 1000, "compatBitrateKbps": 50000, "audioBitrateKbps": 512, "stallTimeoutMs": 60000, "maxInputBufferMs": 10000, "restartMaxDelayMs": 600000, "gpuProbeIntervalMs": 600000 });
    // toMatchObject({ ffmpegPath: "/opt/ffmpeg", ...lo })
    let t = ctx
        .load(&with(
            "transcode",
            merge(&[json!({ "ffmpegPath": "/opt/ffmpeg" }), lo]),
        ))
        .transcode;
    assert_eq!(
        t,
        TranscodeConfig {
            encoder: TranscodeEncoder::None,
            ffmpeg_path: "/opt/ffmpeg".into(),
            max_encoders: 0,
            compat_bitrate_kbps: 100,
            audio_bitrate_kbps: 32,
            stall_timeout_ms: 500,
            max_input_buffer_ms: 200,
            restart_max_delay_ms: 1000,
            gpu_probe_interval_ms: 1000
        }
    );
    let t = ctx.load(&with("transcode", hi)).transcode;
    assert_eq!(
        t,
        TranscodeConfig {
            encoder: TranscodeEncoder::None,
            ffmpeg_path: "ffmpeg".into(),
            max_encoders: 1000,
            compat_bitrate_kbps: 50000,
            audio_bitrate_kbps: 512,
            stall_timeout_ms: 60000,
            max_input_buffer_ms: 10000,
            restart_max_delay_ms: 600000,
            gpu_probe_interval_ms: 600000
        }
    );
}

/// Node `test/config.test.ts:152`: "rejects out-of-bounds, non-integer and invalid values, naming the key"
#[test]
fn rejects_out_of_bounds_non_integer_and_invalid_values_naming_the_key() {
    let ctx = Ctx::new();
    let bad: Vec<(&str, Value)> = vec![
        ("encoder", json!("tpu")),
        ("encoder", json!(1)),
        ("ffmpegPath", json!("")),
        ("ffmpegPath", json!(5)),
        ("maxEncoders", json!(-1)),
        ("maxEncoders", json!(1.5)),
        ("compatBitrateKbps", json!(99)),
        ("compatBitrateKbps", json!(50001)),
        ("audioBitrateKbps", json!(31)),
        ("audioBitrateKbps", json!(513)),
        ("stallTimeoutMs", json!(499)),
        ("stallTimeoutMs", json!(60001)),
        ("maxInputBufferMs", json!(199)),
        ("maxInputBufferMs", json!(10001)),
        ("restartMaxDelayMs", json!(999)),
        ("restartMaxDelayMs", json!(600001)),
        ("gpuProbeIntervalMs", json!(999)),
        ("gpuProbeIntervalMs", json!(600001)),
    ];
    for (k, v) in bad {
        let m = ctx.problems(&with("transcode", json!({ k: v })));
        assert!(m.contains(&format!("transcode.{k}")), "{k}={v}: {m}");
    }
    contains(
        &ctx.problems(&with("transcode", json!({ "bogus": 1 }))),
        "transcode.bogus",
    );
    contains(&ctx.problems(&with("transcode", json!(5))), "transcode");
}

/// Node `test/config.test.ts:168`: "config.example.json carries the section with the defaults"
#[test]
fn config_example_json_carries_the_section_with_the_defaults() {
    assert_eq!(load_example().transcode, transcode_defaults());
}

// ------------------------------------------------------------------ describe("loadConfig")

/// Node `test/config.test.ts:174`: "loads config.example.json with defaults, frozen"
#[test]
fn loads_config_example_json_with_defaults_frozen() {
    let c = load_example();
    assert_eq!(
        c,
        Config {
            node_id: "node-1".into(),
            rtmp: RtmpConfig {
                host: "0.0.0.0".into(),
                port: 1935,
                idle_timeout_ms: 10000,
                startup_timeout_ms: 15000,
                no_media_timeout_ms: 10000,
                stall_timeout_ms: 5000,
                max_connection_duration_ms: 172800000,
                max_message_bytes: 8388608,
                max_connections: 1000,
                max_streams: None,
                max_ingest_bitrate: 20000000,
                ingest_bitrate_window_sec: 10,
                proxy_protocol: false,
                timestamp_tolerance_ms: 100,
                timestamp_jump_ms: 5000,
            },
            rtmps: None,
            hook: HookConfig {
                url: "http://127.0.0.1:3000/hook".into(),
                secret: "change-me".into(),
                timeout_ms: 3000,
                max_concurrent: 100
            },
            http: HttpConfig {
                host: "0.0.0.0".into(),
                port: 8080,
                shield_secret: None,
                tls: None
            },
            hls: HlsConfig {
                part_target_ms: 500,
                segment_target_ms: 2000,
                max_segment_duration_sec: 12,
                window_sec: 36,
                hold_timeout_ms: None,
                retention_ms: 60000
            },
            control: ControlConfig {
                host: "0.0.0.0".into(),
                port: 8090,
                secret: vec!["change-me".into()]
            },
            metadata: MetadataConfig {
                secret: vec!["change-me".into()],
                batch_max_messages: 100,
                batch_max_wait_ms: 1,
                no_progress_timeout_ms: 30000,
                heartbeat_interval_ms: 5000
            },
            events: EventsConfig {
                url: "http://127.0.0.1:3000/events".into(),
                timeout_ms: 3000,
                buffer_size: 10000
            },
            advertise: AdvertiseConfig {
                media_url: "http://127.0.0.1:8080".into(),
                control_url: "http://127.0.0.1:8090".into()
            },
            shutdown: ShutdownConfig {
                max_drain_wait_ms: None,
                flush_timeout_ms: 5000,
                recording_flush_timeout_ms: 10000
            },
            metrics: MetricsConfig {
                enabled: true,
                host: "0.0.0.0".into(),
                port: 9464
            },
            log: LogConfig {
                level: LogLevel::Info
            },
            transcode: transcode_defaults(),
            recording: recording_defaults(),
        }
    );
    // The `"x" in obj` checks: the optional fields are absent.
    assert!(c.recording.storage.is_none());
    assert!(c.rtmp.max_streams.is_none());
    assert!(c.rtmps.is_none());
    assert!(c.http.tls.is_none());
    assert!(c.shutdown.max_drain_wait_ms.is_none());
    assert!(c.hls.hold_timeout_ms.is_none());
}

/// Node `test/config.test.ts:216`: "applies defaults for a minimal config and allows port 0"
#[test]
fn applies_defaults_for_a_minimal_config_and_allows_port_0() {
    let ctx = Ctx::new();
    let c = ctx.load(&merge(&[
        base(),
        json!({ "rtmp": { "port": 0 }, "http": { "port": 0 }, "hls": { "holdTimeoutMs": 1500 } }),
    ]));
    assert_eq!(c.rtmp.port, 0);
    assert_eq!(c.http.port, 0);
    assert_eq!(c.hls.hold_timeout_ms, Some(1500));
    assert_eq!(c.rtmp.idle_timeout_ms, 10000);
}

/// Node `test/config.test.ts:224`: "rejects missing/invalid nodeId"
#[test]
fn rejects_missing_invalid_node_id() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&merge(&[json!({ "hook": base()["hook"] }), p2()])),
        "nodeId",
    );
    contains(&ctx.problems(&with("nodeId", json!("bad id"))), "nodeId");
    contains(
        &ctx.problems(&with("nodeId", json!("a".repeat(65)))),
        "nodeId",
    );
}

/// Node `test/config.test.ts:230`: "rejects missing/invalid hook fields"
#[test]
fn rejects_missing_invalid_hook_fields() {
    let ctx = Ctx::new();
    let with_hook = |hook: Option<Value>| {
        let mut parts = vec![json!({ "nodeId": "n" }), p2()];
        if let Some(h) = hook {
            parts.push(json!({ "hook": h }));
        }
        merge(&parts)
    };
    // toMatch(/hook\.url[^]*hook\.secret|hook\.secret[^]*hook\.url/)
    let m = ctx.problems(&with_hook(None));
    let (u, s) = (m.find("hook.url"), m.find("hook.secret"));
    assert!(u.is_some() && s.is_some(), "{m}");
    contains(
        &ctx.problems(&with_hook(Some(json!({ "url": "ftp://x", "secret": "s" })))),
        "hook.url",
    );
    contains(
        &ctx.problems(&with_hook(Some(
            json!({ "url": "not a url", "secret": "s" }),
        ))),
        "hook.url",
    );
    contains(
        &ctx.problems(&with_hook(Some(json!({ "url": "http://x", "secret": "" })))),
        "hook.secret",
    );
    contains(
        &ctx.problems(&with(
            "hook",
            merge(&[base()["hook"].clone(), json!({ "timeoutMs": 0 })]),
        )),
        "hook.timeoutMs",
    );
}

/// Node `test/config.test.ts:238`: "rejects out-of-range or non-integer ports"
#[test]
fn rejects_out_of_range_or_non_integer_ports() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("rtmp", json!({ "port": 65536 }))),
        "rtmp.port",
    );
    contains(
        &ctx.problems(&with("rtmp", json!({ "port": -1 }))),
        "rtmp.port",
    );
    contains(
        &ctx.problems(&with("http", json!({ "port": 80.5 }))),
        "http.port",
    );
    contains(
        &ctx.problems(&with("http", json!({ "port": "80" }))),
        "http.port",
    );
}

/// Node `test/config.test.ts:245`: "rejects non-positive / non-integer *Ms and maxMessageBytes"
#[test]
fn rejects_non_positive_non_integer_ms_and_max_message_bytes() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("rtmp", json!({ "idleTimeoutMs": 0 }))),
        "rtmp.idleTimeoutMs",
    );
    contains(
        &ctx.problems(&with("rtmp", json!({ "startupTimeoutMs": -5 }))),
        "rtmp.startupTimeoutMs",
    );
    contains(
        &ctx.problems(&with("rtmp", json!({ "noMediaTimeoutMs": 1.5 }))),
        "rtmp.noMediaTimeoutMs",
    );
    contains(
        &ctx.problems(&with("rtmp", json!({ "maxMessageBytes": 0 }))),
        "rtmp.maxMessageBytes",
    );
    contains(
        &ctx.problems(&with("hls", json!({ "partTargetMs": 0 }))),
        "hls.partTargetMs",
    );
    contains(
        &ctx.problems(&with("hls", json!({ "retentionMs": 0 }))),
        "hls.retentionMs",
    );
    contains(
        &ctx.problems(&with("hls", json!({ "holdTimeoutMs": 0 }))),
        "hls.holdTimeoutMs",
    );
}

/// V1 (a): `hls.windowSec` absent resolves to 3 x `maxSegmentDurationSec` (field and `to_node_json`).
#[test]
fn v1_window_sec_absent_resolves_to_3_x_max_segment_duration_sec() {
    let ctx = Ctx::new();
    let c = ctx.load(&base());
    assert_eq!(c.hls.window_sec, 36);
    assert_eq!(c.to_node_json()["hls"]["windowSec"], json!(36));
    let c = ctx.load(&with("hls", json!({ "maxSegmentDurationSec": 4 })));
    assert_eq!(c.hls.window_sec, 12);
    assert_eq!(c.to_node_json()["hls"]["windowSec"], json!(12));
    let c = ctx.load(&with(
        "hls",
        json!({ "maxSegmentDurationSec": 4, "windowSec": 50 }),
    ));
    assert_eq!(c.hls.window_sec, 50);
    assert_eq!(c.to_node_json()["hls"]["windowSec"], json!(50));
    assert!(c.to_node_json()["hls"].get("extraWindowSegments").is_none());
}

/// V1 (b): `hls.windowSec` below 3 x `maxSegmentDurationSec` is rejected with the exact text; 3 x TD is accepted.
#[test]
fn v1_rejects_window_sec_below_3_x_max_segment_duration_sec() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with(
            "hls",
            json!({ "maxSegmentDurationSec": 4, "windowSec": 11 }),
        )),
        "hls.windowSec: must be >= 3 * hls.maxSegmentDurationSec",
    );
    contains(
        &ctx.problems(&with("hls", json!({ "windowSec": 35 }))),
        "hls.windowSec: must be >= 3 * hls.maxSegmentDurationSec",
    );
    let c = ctx.load(&with(
        "hls",
        json!({ "maxSegmentDurationSec": 4, "windowSec": 12 }),
    ));
    assert_eq!(c.hls.window_sec, 12);
}

/// V1 (c): `hls.windowSec` 2147484 is rejected with the range error, 2147483 is accepted; 0 and 1.5 are rejected.
#[test]
fn v1_window_sec_range_up_to_2147483() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("hls", json!({ "windowSec": 2147484 }))),
        "hls.windowSec: must be an integer 1..2147483",
    );
    let c = ctx.load(&with("hls", json!({ "windowSec": 2147483 })));
    assert_eq!(c.hls.window_sec, 2147483);
    contains(
        &ctx.problems(&with("hls", json!({ "windowSec": 0 }))),
        "hls.windowSec: must be an integer 1..2147483",
    );
    contains(
        &ctx.problems(&with("hls", json!({ "windowSec": 1.5 }))),
        "hls.windowSec: must be an integer 1..2147483",
    );
}

/// V1 (d): `hls.extraWindowSegments` is removed: the config fails as an unknown key.
#[test]
fn v1_rejects_extra_window_segments_as_unknown_key() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("hls", json!({ "extraWindowSegments": 0 }))),
        "hls.extraWindowSegments: unknown key",
    );
}

/// V1 (e): a reload that changes only `hls.windowSec` lists `hls.windowSec` as ignored (and nothing else).
#[test]
fn v1_reload_changing_window_sec_lists_it_as_ignored() {
    let ctx = Ctx::new();
    let a = ctx.load(&with("hls", json!({ "windowSec": 60 })));
    let b = ctx.load(&with("hls", json!({ "windowSec": 61 })));
    assert_eq!(
        neolab_media_engine::reload::ignored_keys(&a, &b),
        vec!["hls.windowSec".to_string()]
    );
    assert!(neolab_media_engine::reload::ignored_keys(&a, &a).is_empty());
    // default (36) against an explicit value
    let d = ctx.load(&base());
    assert_eq!(
        neolab_media_engine::reload::ignored_keys(&d, &a),
        vec!["hls.windowSec".to_string()]
    );
}

/// Node `test/config.test.ts:260`: "rejects partTargetMs > segmentTargetMs"
#[test]
fn rejects_part_target_ms_greater_than_segment_target_ms() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with(
            "hls",
            json!({ "partTargetMs": 3000, "segmentTargetMs": 2000 }),
        )),
        "hls.partTargetMs",
    );
}

/// Node `test/config.test.ts:264`: "rejects maxSegmentDurationSec invalid or below the segment target"
#[test]
fn rejects_max_segment_duration_sec_invalid_or_below_the_segment_target() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("hls", json!({ "maxSegmentDurationSec": 0 }))),
        "hls.maxSegmentDurationSec",
    );
    contains(
        &ctx.problems(&with("hls", json!({ "maxSegmentDurationSec": 1.5 }))),
        "hls.maxSegmentDurationSec",
    );
    contains(
        &ctx.problems(&with(
            "hls",
            json!({ "segmentTargetMs": 5000, "maxSegmentDurationSec": 4 }),
        )),
        "hls.maxSegmentDurationSec",
    );
    ctx.load(&with(
        "hls",
        json!({ "segmentTargetMs": 4000, "maxSegmentDurationSec": 4 }),
    )); // not.toThrow()
}

/// Node `test/config.test.ts:271`: "rejects unknown keys (top-level and nested)"
#[test]
fn rejects_unknown_keys_top_level_and_nested() {
    let ctx = Ctx::new();
    contains(&ctx.problems(&with("extra", json!(1))), "extra");
    contains(
        &ctx.problems(&with("rtmp", json!({ "bogus": 1 }))),
        "rtmp.bogus",
    );
}

/// Node `test/config.test.ts:276`: "lists every problem at once"
#[test]
fn lists_every_problem_at_once() {
    let ctx = Ctx::new();
    let m = ctx.problems(&json!({ "nodeId": "!", "rtmp": { "port": -1 }, "hook": {}, "extra": 1 }));
    for f in [
        "nodeId",
        "rtmp.port",
        "hook.url",
        "hook.secret",
        "extra",
        "control: required",
        "metadata: required",
        "events: required",
        "advertise: required",
    ] {
        contains(&m, f);
    }
}

/// Node `test/config.test.ts:281`: "applies P2 defaults for a minimal config"
#[test]
fn applies_p2_defaults_for_a_minimal_config() {
    let ctx = Ctx::new();
    let c = ctx.load(&base());
    assert_eq!(c.rtmp.max_connection_duration_ms, 172800000);
    assert_eq!(c.rtmp.stall_timeout_ms, 5000);
    assert_eq!(
        c.shutdown,
        ShutdownConfig {
            max_drain_wait_ms: None,
            flush_timeout_ms: 5000,
            recording_flush_timeout_ms: 10000
        }
    );
    assert!(c.shutdown.max_drain_wait_ms.is_none());
    assert!(c.rtmps.is_none());
    assert!(c.http.shield_secret.is_none());
    assert!(c.http.tls.is_none());
    assert_eq!(
        c.control,
        ControlConfig {
            host: "0.0.0.0".into(),
            port: 8090,
            secret: vec!["c".into()]
        }
    );
    assert_eq!(
        c.events,
        EventsConfig {
            url: "http://127.0.0.1:1/events".into(),
            timeout_ms: 3000,
            buffer_size: 10000
        }
    );
}

/// Node `test/config.test.ts:294`: "accepts the optional P2 keys"
#[test]
fn accepts_the_optional_p2_keys() {
    let ctx = Ctx::new();
    let c = ctx.load(&merge(&[
        base(),
        json!({
            "rtmps": { "port": 0, "certPath": "/c.pem", "keyPath": "/k.pem" },
            "http": { "shieldSecret": "x", "tls": { "certPath": "/c.pem", "keyPath": "/k.pem" } },
            "shutdown": { "maxDrainWaitMs": 60000, "flushTimeoutMs": 100 },
        }),
    ]));
    assert_eq!(
        c.rtmps,
        Some(RtmpsConfig {
            host: "0.0.0.0".into(),
            port: 0,
            proxy_protocol: false,
            cert_path: "/c.pem".into(),
            key_path: "/k.pem".into()
        })
    );
    assert_eq!(
        c.http.tls,
        Some(TlsConfig {
            cert_path: "/c.pem".into(),
            key_path: "/k.pem".into()
        })
    );
    assert_eq!(c.http.shield_secret, Some(vec!["x".to_string()]));
    assert_eq!(
        c.shutdown,
        ShutdownConfig {
            max_drain_wait_ms: Some(60000),
            flush_timeout_ms: 100,
            recording_flush_timeout_ms: 10000
        }
    );
}

/// Node `test/config.test.ts:309`: "rejects stallTimeoutMs >= noMediaTimeoutMs (explicit and via the default)"
#[test]
fn rejects_stall_timeout_ms_greater_or_equal_no_media_timeout_ms_explicit_and_via_the_default() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("rtmp", json!({ "stallTimeoutMs": 10000 }))),
        "rtmp.stallTimeoutMs",
    );
    contains(
        &ctx.problems(&with(
            "rtmp",
            json!({ "stallTimeoutMs": 3000, "noMediaTimeoutMs": 3000 }),
        )),
        "rtmp.stallTimeoutMs",
    );
    contains(
        &ctx.problems(&with("rtmp", json!({ "noMediaTimeoutMs": 5000 }))),
        "rtmp.stallTimeoutMs",
    );
    ctx.load(&with(
        "rtmp",
        json!({ "stallTimeoutMs": 1000, "noMediaTimeoutMs": 1001 }),
    )); // not.toThrow()
}

/// Node `test/config.test.ts:316`: "rejects timer values above 2147483647 and invalid P2 numbers"
#[test]
fn rejects_timer_values_above_2147483647_and_invalid_p2_numbers() {
    let ctx = Ctx::new();
    let big: u64 = 2147483648;
    contains(
        &ctx.problems(&with(
            "rtmp",
            json!({ "stallTimeoutMs": big, "noMediaTimeoutMs": big + 1 }),
        )),
        "rtmp.stallTimeoutMs",
    );
    contains(
        &ctx.problems(&with("rtmp", json!({ "maxConnectionDurationMs": big }))),
        "rtmp.maxConnectionDurationMs",
    );
    contains(
        &ctx.problems(&with("rtmp", json!({ "maxConnectionDurationMs": 0 }))),
        "rtmp.maxConnectionDurationMs",
    );
    contains(
        &ctx.problems(&with(
            "events",
            merge(&[p2()["events"].clone(), json!({ "timeoutMs": big })]),
        )),
        "events.timeoutMs",
    );
    contains(
        &ctx.problems(&with("shutdown", json!({ "maxDrainWaitMs": big }))),
        "shutdown.maxDrainWaitMs",
    );
    contains(
        &ctx.problems(&with("shutdown", json!({ "maxDrainWaitMs": 0 }))),
        "shutdown.maxDrainWaitMs",
    );
    contains(
        &ctx.problems(&with("shutdown", json!({ "flushTimeoutMs": big }))),
        "shutdown.flushTimeoutMs",
    );
    contains(
        &ctx.problems(&with("control", json!({ "secret": "c", "port": 65536 }))),
        "control.port",
    );
    ctx.load(&with(
        "rtmp",
        json!({ "maxConnectionDurationMs": 2147483647 }),
    )); // not.toThrow()
}

/// Node `test/config.test.ts:329`: "V8: metadata section is required, secret mandatory, defaults applied"
#[test]
fn v8_metadata_section_is_required_secret_mandatory_defaults_applied() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&without(base(), "metadata")),
        "metadata: required",
    );
    contains(
        &ctx.problems(&with("metadata", json!({}))),
        "metadata.secret",
    );
    contains(
        &ctx.problems(&with("metadata", json!({ "secret": "" }))),
        "metadata.secret",
    );
    contains(
        &ctx.problems(&with("metadata", json!({ "secret": "m", "extra": 1 }))),
        "metadata.extra",
    );
    assert_eq!(
        ctx.load(&base()).metadata,
        MetadataConfig {
            secret: vec!["m".into()],
            batch_max_messages: 100,
            batch_max_wait_ms: 1,
            no_progress_timeout_ms: 30000,
            heartbeat_interval_ms: 5000
        }
    );
}

/// Node `test/config.test.ts:338`: "V8: metadata numeric bounds"
#[test]
fn v8_metadata_numeric_bounds() {
    let ctx = Ctx::new();
    let m = |o: Value| with("metadata", merge(&[json!({ "secret": "m" }), o]));
    let accepted = |o: Value| ctx.load(&m(o)).metadata;
    // toMatchObject({ batchMaxMessages: 1, batchMaxWaitMs: 1, noProgressTimeoutMs: 1000 })
    let a = accepted(
        json!({ "batchMaxMessages": 1, "batchMaxWaitMs": 1, "noProgressTimeoutMs": 1000 }),
    );
    assert_eq!(
        (
            a.batch_max_messages,
            a.batch_max_wait_ms,
            a.no_progress_timeout_ms
        ),
        (1, 1, 1000)
    );
    let a = accepted(
        json!({ "batchMaxMessages": 10000, "batchMaxWaitMs": 60000, "noProgressTimeoutMs": 2147483647 }),
    );
    assert_eq!(
        (
            a.batch_max_messages,
            a.batch_max_wait_ms,
            a.no_progress_timeout_ms
        ),
        (10000, 60000, 2147483647)
    );
    let bad = [
        ("batchMaxMessages", json!(0)),
        ("batchMaxMessages", json!(10001)),
        ("batchMaxMessages", json!(1.5)),
        ("batchMaxWaitMs", json!(0)),
        ("batchMaxWaitMs", json!(60001)),
        ("noProgressTimeoutMs", json!(999)),
        ("noProgressTimeoutMs", json!(2147483648u64)),
    ];
    for (k, b) in bad {
        contains(&ctx.problems(&m(json!({ k: b }))), &format!("metadata.{k}"));
    }
}

/// Node `test/config.test.ts:356`: "V1: metrics section is optional with defaults; enabled, host and port are validated; unknown keys are rejected"
#[test]
fn v1_metrics_section_is_optional_with_defaults_enabled_host_and_port_are_validated_unknown_keys_are_rejected()
 {
    let ctx = Ctx::new();
    let m = |o: Value| with("metrics", o);
    let defaults = MetricsConfig {
        enabled: true,
        host: "0.0.0.0".into(),
        port: 9464,
    };
    assert_eq!(ctx.load(&base()).metrics, defaults);
    assert_eq!(ctx.load(&m(json!({}))).metrics, defaults);
    assert_eq!(
        ctx.load(&m(
            json!({ "enabled": false, "host": "127.0.0.1", "port": 0 })
        ))
        .metrics,
        MetricsConfig {
            enabled: false,
            host: "127.0.0.1".into(),
            port: 0
        }
    );
    assert_eq!(ctx.load(&m(json!({ "port": 65535 }))).metrics.port, 65535);
    for bad in [
        json!(-1),
        json!(65536),
        json!(1.5),
        json!("9464"),
        json!(null),
    ] {
        let msg = ctx.problems(&m(json!({ "port": bad })));
        assert!(msg.contains("metrics.port"), "port {bad}: {msg}");
    }
    for bad in [json!(""), json!(1), json!(null)] {
        let msg = ctx.problems(&m(json!({ "host": bad })));
        assert!(msg.contains("metrics.host"), "host {bad}: {msg}");
    }
    for bad in [json!("true"), json!(0), json!(null)] {
        let msg = ctx.problems(&m(json!({ "enabled": bad })));
        assert!(msg.contains("metrics.enabled"), "enabled {bad}: {msg}");
    }
    contains(&ctx.problems(&m(json!({ "extra": 1 }))), "metrics.extra");
    contains(&ctx.problems(&m(json!([]))), "metrics: must be an object");
}

/// Node `test/config.test.ts:371`: "rejects events.bufferSize 0"
#[test]
fn rejects_events_buffer_size_0() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with(
            "events",
            merge(&[p2()["events"].clone(), json!({ "bufferSize": 0 })]),
        )),
        "events.bufferSize",
    );
}

/// Node `test/config.test.ts:375`: "requires control, events and advertise and their mandatory fields"
#[test]
fn requires_control_events_and_advertise_and_their_mandatory_fields() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&without(base(), "control")),
        "control: required",
    );
    contains(
        &ctx.problems(&without(base(), "events")),
        "events: required",
    );
    contains(
        &ctx.problems(&without(base(), "advertise")),
        "advertise: required",
    );
    contains(
        &ctx.problems(&with("control", json!({ "port": 1 }))),
        "control.secret",
    );
    contains(
        &ctx.problems(&with("control", json!({ "secret": "" }))),
        "control.secret",
    );
    contains(
        &ctx.problems(&with("events", json!({ "bufferSize": 5 }))),
        "events.url",
    );
    contains(
        &ctx.problems(&with("advertise", json!({ "mediaUrl": "http://m" }))),
        "advertise.controlUrl",
    );
    contains(
        &ctx.problems(&with("advertise", json!({ "controlUrl": "http://m" }))),
        "advertise.mediaUrl",
    );
}

/// Node `test/config.test.ts:389`: "rejects non-http(s) events.url and advertise URLs"
#[test]
fn rejects_non_http_s_events_url_and_advertise_urls() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("events", json!({ "url": "ftp://x" }))),
        "events.url",
    );
    contains(
        &ctx.problems(&with("events", json!({ "url": "nope" }))),
        "events.url",
    );
    contains(
        &ctx.problems(&with(
            "advertise",
            json!({ "mediaUrl": "rtmp://x", "controlUrl": "http://c" }),
        )),
        "advertise.mediaUrl",
    );
    contains(
        &ctx.problems(&with(
            "advertise",
            json!({ "mediaUrl": "http://m", "controlUrl": "ws://c" }),
        )),
        "advertise.controlUrl",
    );
}

/// Node `test/config.test.ts:396`: "requires certPath and keyPath in every TLS block"
#[test]
fn requires_cert_path_and_key_path_in_every_tls_block() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with("rtmps", json!({ "keyPath": "/k" }))),
        "rtmps.certPath",
    );
    contains(
        &ctx.problems(&with("rtmps", json!({ "certPath": "/c" }))),
        "rtmps.keyPath",
    );
    contains(
        &ctx.problems(&with("rtmps", json!({ "certPath": "", "keyPath": "/k" }))),
        "rtmps.certPath",
    );
    contains(
        &ctx.problems(&with("http", json!({ "tls": { "keyPath": "/k" } }))),
        "http.tls.certPath",
    );
    contains(
        &ctx.problems(&with("http", json!({ "tls": { "certPath": "/c" } }))),
        "http.tls.keyPath",
    );
    contains(
        &ctx.problems(&with("http", json!({ "shieldSecret": "" }))),
        "http.shieldSecret",
    );
    contains(
        &ctx.problems(&with(
            "rtmps",
            json!({ "certPath": "/c", "keyPath": "/k", "port": 70000 }),
        )),
        "rtmps.port",
    );
}

/// Node `test/config.test.ts:406`: "reports unreadable and malformed files as ConfigError"
#[test]
fn reports_unreadable_and_malformed_files_as_config_error() {
    let ctx = Ctx::new();
    assert!(load_config(&ctx.path("nope.json")).is_err());
    let p = ctx.path("bad.json");
    std::fs::write(&p, "{not json").unwrap();
    assert!(load_config(&p).is_err());
}

// ------------------------------------------------------------------ describe("P7 credential lists (V1)")

/// Node `test/config.test.ts:414`: "V1: string and array forms of control.secret, metadata.secret and http.shieldSecret parse to lists"
#[test]
fn v1_string_and_array_forms_of_control_secret_metadata_secret_and_http_shield_secret_parse_to_lists()
 {
    let ctx = Ctx::new();
    let list = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let one = ctx.load(&with("http", json!({ "shieldSecret": "s1" })));
    assert_eq!(one.control.secret, list(&["c"]));
    assert_eq!(one.metadata.secret, list(&["m"]));
    assert_eq!(one.http.shield_secret, Some(list(&["s1"])));
    let many = ctx.load(&merge(&[base(), json!({ "control": { "secret": ["c1", "c2"] }, "metadata": { "secret": ["m1", "m2", "m3"] }, "http": { "shieldSecret": ["a", "b"] } })]));
    assert_eq!(many.control.secret, list(&["c1", "c2"]));
    assert_eq!(many.metadata.secret, list(&["m1", "m2", "m3"]));
    assert_eq!(many.http.shield_secret, Some(list(&["a", "b"])));
    assert_eq!(
        ctx.load(&with("http", json!({ "shieldSecret": ["only"] })))
            .http
            .shield_secret,
        Some(list(&["only"]))
    );
}

/// Node `test/config.test.ts:426`: "V1: [], \"\", an empty-string element and a non-string element are rejected for the three inbound secrets"
#[test]
fn v1_empty_array_empty_string_an_empty_string_element_and_a_non_string_element_are_rejected_for_the_three_inbound_secrets()
 {
    let ctx = Ctx::new();
    type Make = fn(Value) -> Value;
    let cases: [(&str, Make); 3] = [
        ("control.secret", |v| {
            with("control", json!({ "secret": v }))
        }),
        ("metadata.secret", |v| {
            with("metadata", json!({ "secret": v }))
        }),
        ("http.shieldSecret", |v| {
            with("http", json!({ "shieldSecret": v }))
        }),
    ];
    for (name, make) in cases {
        for bad in [
            json!([]),
            json!(""),
            json!(["ok", ""]),
            json!(["ok", 1]),
            json!([null]),
            json!([["nested"]]),
            json!(5),
            json!({}),
        ] {
            let m = ctx.problems(&make(bad.clone()));
            assert!(m.contains(name), "{name} {bad}: {m}");
        }
    }
}

/// Node `test/config.test.ts:439`: "V1: hook.secret stays a single string; an array is rejected"
#[test]
fn v1_hook_secret_stays_a_single_string_an_array_is_rejected() {
    let ctx = Ctx::new();
    assert_eq!(ctx.load(&base()).hook.secret, "s");
    contains(
        &ctx.problems(&with(
            "hook",
            json!({ "url": "http://h/x", "secret": ["s"] }),
        )),
        "hook.secret",
    );
}

/// Node `test/config.test.ts:444`: "V1: invalid JSON gives a ConfigError with the path and without the parser message or any secret next to the syntax error"
#[test]
fn v1_invalid_json_gives_a_config_error_with_the_path_and_without_the_parser_message_or_any_secret_next_to_the_syntax_error()
 {
    let ctx = Ctx::new();
    let p = ctx.path("bad-secret.json");
    std::fs::write(&p, r#"{"control":{"secret":["OLD_SECRET","NEW_SECRET",]}}"#).unwrap();
    let message = match load_config(&p) {
        Err(e) => e.to_string(),
        Ok(_) => String::new(),
    };
    contains(&message, "invalid JSON");
    contains(&message, &p);
    assert!(!message.contains("OLD_SECRET"));
    assert!(!message.contains("NEW_SECRET"));
    assert!(!message.contains("Unexpected token"));
}

/// Node `test/config.test.ts:461`: "an unreadable file keeps the path and the error code"
#[test]
fn an_unreadable_file_keeps_the_path_and_the_error_code() {
    let ctx = Ctx::new();
    let p = ctx.path("nope2.json");
    let e = load_config(&p).unwrap_err();
    // toThrow(/cannot read config file .*nope2\.json: ENOENT/)
    let m = e.to_string();
    let head = "cannot read config file ";
    let i = m.find(head).expect(&m);
    assert!(
        m[i + head.len()..]
            .lines()
            .next()
            .unwrap()
            .contains("nope2.json: ENOENT"),
        "{m}"
    );
}

// ------------------------------------------------------------------ describe("P5 keys")

/// Node `test/config.test.ts:468`: "applies defaults for every new key"
#[test]
fn p5_applies_defaults_for_every_new_key() {
    let ctx = Ctx::new();
    let c = ctx.load(&base());
    assert_eq!(c.rtmp.max_connections, 1000);
    assert!(c.rtmp.max_streams.is_none());
    assert_eq!(c.rtmp.max_ingest_bitrate, 20000000);
    assert_eq!(c.rtmp.ingest_bitrate_window_sec, 10);
    assert!(!c.rtmp.proxy_protocol);
    assert_eq!(c.hook.max_concurrent, 100);
    assert_eq!(c.metadata.heartbeat_interval_ms, 5000);
    assert_eq!(
        c.log,
        LogConfig {
            level: LogLevel::Info
        }
    );
    assert!(c.rtmps.is_none());
}

/// Node `test/config.test.ts:482`: "accepts explicit valid values"
#[test]
fn p5_accepts_explicit_valid_values() {
    let ctx = Ctx::new();
    let c = ctx.load(&merge(&[
        base(),
        json!({
            "rtmp": { "maxConnections": 5, "maxStreams": 2, "maxIngestBitrate": 0, "ingestBitrateWindowSec": 60, "proxyProtocol": true },
            "rtmps": { "certPath": "/c", "keyPath": "/k", "proxyProtocol": true },
            "hook": merge(&[base()["hook"].clone(), json!({ "maxConcurrent": 1 })]),
            "metadata": { "secret": "m", "heartbeatIntervalMs": 100 },
            "log": { "level": "debug" },
        }),
    ]));
    // toMatchObject({ maxConnections: 5, maxStreams: 2, maxIngestBitrate: 0, ingestBitrateWindowSec: 60, proxyProtocol: true })
    assert_eq!(
        (
            c.rtmp.max_connections,
            c.rtmp.max_streams,
            c.rtmp.max_ingest_bitrate,
            c.rtmp.ingest_bitrate_window_sec,
            c.rtmp.proxy_protocol
        ),
        (5, Some(2), 0, 60, true)
    );
    assert_eq!(c.rtmps.as_ref().map(|r| r.proxy_protocol), Some(true));
    assert_eq!(c.hook.max_concurrent, 1);
    assert_eq!(c.metadata.heartbeat_interval_ms, 100);
    assert_eq!(c.log.level, LogLevel::Debug);
    assert_eq!(
        ctx.load(&with(
            "metadata",
            json!({ "secret": "m", "heartbeatIntervalMs": 60000 })
        ))
        .metadata
        .heartbeat_interval_ms,
        60000
    );
    for (l, want) in [
        ("info", LogLevel::Info),
        ("warn", LogLevel::Warn),
        ("error", LogLevel::Error),
    ] {
        assert_eq!(
            ctx.load(&with("log", json!({ "level": l }))).log.level,
            want
        );
    }
}

/// Node `test/config.test.ts:502`: "rejects out-of-range and wrong-type values"
#[test]
fn p5_rejects_out_of_range_and_wrong_type_values() {
    let ctx = Ctx::new();
    let rt = |o: Value| ctx.problems(&with("rtmp", o));
    for v in [json!(0), json!(-1), json!(1.5), json!("1"), json!(null)] {
        contains(&rt(json!({ "maxConnections": v })), "rtmp.maxConnections");
        contains(&rt(json!({ "maxStreams": v })), "rtmp.maxStreams");
        contains(
            &ctx.problems(&with(
                "hook",
                merge(&[base()["hook"].clone(), json!({ "maxConcurrent": v })]),
            )),
            "hook.maxConcurrent",
        );
    }
    for v in [json!(-1), json!(1.5), json!("1"), json!(null)] {
        contains(
            &rt(json!({ "maxIngestBitrate": v })),
            "rtmp.maxIngestBitrate",
        );
    }
    for v in [json!(0), json!(61), json!(1.5), json!("10")] {
        contains(
            &rt(json!({ "ingestBitrateWindowSec": v })),
            "rtmp.ingestBitrateWindowSec",
        );
    }
    for v in [json!("true"), json!(1), json!(null)] {
        contains(&rt(json!({ "proxyProtocol": v })), "rtmp.proxyProtocol");
        contains(
            &ctx.problems(&with(
                "rtmps",
                json!({ "certPath": "/c", "keyPath": "/k", "proxyProtocol": v }),
            )),
            "rtmps.proxyProtocol",
        );
    }
    for v in [json!(99), json!(60001), json!(1.5), json!("5000")] {
        contains(
            &ctx.problems(&with(
                "metadata",
                json!({ "secret": "m", "heartbeatIntervalMs": v }),
            )),
            "metadata.heartbeatIntervalMs",
        );
    }
    for v in [
        json!("trace"),
        json!("INFO"),
        json!(""),
        json!(1),
        json!(null),
    ] {
        contains(
            &ctx.problems(&with("log", json!({ "level": v }))),
            "log.level",
        );
    }
    contains(
        &ctx.problems(&with("log", json!({ "foo": 1 }))),
        "log.foo: unknown key",
    );
    contains(
        &ctx.problems(&with("log", json!("info"))),
        "log: must be an object",
    );
}

/// Node `test/config.test.ts:523`: "rejects http.tls.proxyProtocol as an unknown key"
#[test]
fn p5_rejects_http_tls_proxy_protocol_as_an_unknown_key() {
    let ctx = Ctx::new();
    contains(
        &ctx.problems(&with(
            "http",
            json!({ "tls": { "certPath": "/c", "keyPath": "/k", "proxyProtocol": true } }),
        )),
        "http.tls.proxyProtocol: unknown key",
    );
}

// ------------------------------------------------------------------ describe("rtmp timestamp thresholds (P6 V1)")

fn ts_cfg(ctx: &Ctx, rtmp: Value, hls: Value) -> Config {
    ctx.load(&merge(&[base(), json!({ "rtmp": rtmp, "hls": hls })]))
}

fn ts_bad(ctx: &Ctx, rtmp: Value, hls: Value) -> String {
    ctx.problems(&merge(&[base(), json!({ "rtmp": rtmp, "hls": hls })]))
}

/// Node `test/config.test.ts:533`: "V1 defaults: tolerance 100; jump = min(5000, maxSegmentDurationSec * 500)"
#[test]
fn v1_defaults_tolerance_100_jump_min_5000_max_segment_duration_sec_500() {
    let ctx = Ctx::new();
    let r = ts_cfg(&ctx, json!({}), json!({})).rtmp;
    assert_eq!((r.timestamp_tolerance_ms, r.timestamp_jump_ms), (100, 5000)); // toMatchObject
    assert_eq!(
        ts_cfg(&ctx, json!({}), json!({ "maxSegmentDurationSec": 4 }))
            .rtmp
            .timestamp_jump_ms,
        2000
    );
    assert_eq!(
        ts_cfg(&ctx, json!({}), json!({ "maxSegmentDurationSec": 12 }))
            .rtmp
            .timestamp_jump_ms,
        5000
    );
    assert_eq!(
        ts_cfg(&ctx, json!({}), json!({ "maxSegmentDurationSec": 10 }))
            .rtmp
            .timestamp_jump_ms,
        5000
    );
    assert_eq!(
        ts_cfg(&ctx, json!({}), json!({ "maxSegmentDurationSec": 30 }))
            .rtmp
            .timestamp_jump_ms,
        5000
    );
    assert_eq!(
        ts_cfg(
            &ctx,
            json!({}),
            json!({ "maxSegmentDurationSec": 1, "segmentTargetMs": 500, "partTargetMs": 200 })
        )
        .rtmp
        .timestamp_jump_ms,
        500
    );
}

/// Node `test/config.test.ts:542`: "V1 explicit values are kept"
#[test]
fn v1_explicit_values_are_kept() {
    let ctx = Ctx::new();
    let r = ts_cfg(
        &ctx,
        json!({ "timestampToleranceMs": 0, "timestampJumpMs": 1 }),
        json!({}),
    )
    .rtmp;
    assert_eq!((r.timestamp_tolerance_ms, r.timestamp_jump_ms), (0, 1));
    let r = ts_cfg(
        &ctx,
        json!({ "timestampToleranceMs": 1000, "timestampJumpMs": 1001 }),
        json!({}),
    )
    .rtmp;
    assert_eq!(
        (r.timestamp_tolerance_ms, r.timestamp_jump_ms),
        (1000, 1001)
    );
    assert_eq!(
        ts_cfg(&ctx, json!({ "timestampJumpMs": 11999 }), json!({}))
            .rtmp
            .timestamp_jump_ms,
        11999
    );
}

/// Node `test/config.test.ts:548`: "V1 bounds: tolerance integer 0..1000, jump integer >= 1"
#[test]
fn v1_bounds_tolerance_integer_0_1000_jump_integer_ge_1() {
    let ctx = Ctx::new();
    for v in [json!(-1), json!(1001), json!(1.5), json!("100")] {
        contains(
            &ts_bad(&ctx, json!({ "timestampToleranceMs": v }), json!({})),
            "rtmp.timestampToleranceMs: must be an integer 0..1000",
        );
    }
    for v in [json!(0), json!(-5), json!(1.5), json!("5000")] {
        contains(
            &ts_bad(&ctx, json!({ "timestampJumpMs": v }), json!({})),
            "rtmp.timestampJumpMs: must be an integer >= 1",
        );
    }
}

/// Node `test/config.test.ts:553`: "V1 rejects jump <= tolerance (explicit and via the derived default)"
#[test]
fn v1_rejects_jump_le_tolerance_explicit_and_via_the_derived_default() {
    let ctx = Ctx::new();
    contains(
        &ts_bad(
            &ctx,
            json!({ "timestampToleranceMs": 200, "timestampJumpMs": 200 }),
            json!({}),
        ),
        "rtmp.timestampJumpMs: must be > rtmp.timestampToleranceMs",
    );
    contains(
        &ts_bad(&ctx, json!({ "timestampJumpMs": 100 }), json!({})),
        "rtmp.timestampJumpMs: must be > rtmp.timestampToleranceMs",
    );
    // derived default 500 (maxSegmentDurationSec 1) <= tolerance 600
    contains(
        &ts_bad(
            &ctx,
            json!({ "timestampToleranceMs": 600 }),
            json!({ "maxSegmentDurationSec": 1, "segmentTargetMs": 500, "partTargetMs": 200 }),
        ),
        "rtmp.timestampJumpMs: must be > rtmp.timestampToleranceMs (default 500 <= 600)",
    );
}

/// Node `test/config.test.ts:560`: "V1 rejects jump >= maxSegmentDurationSec * 1000"
#[test]
fn v1_rejects_jump_ge_max_segment_duration_sec_1000() {
    let ctx = Ctx::new();
    contains(
        &ts_bad(&ctx, json!({ "timestampJumpMs": 12000 }), json!({})),
        "rtmp.timestampJumpMs: must be < hls.maxSegmentDurationSec * 1000",
    );
    contains(
        &ts_bad(
            &ctx,
            json!({ "timestampJumpMs": 4000 }),
            json!({ "maxSegmentDurationSec": 4 }),
        ),
        "rtmp.timestampJumpMs: must be < hls.maxSegmentDurationSec * 1000",
    );
    assert_eq!(
        ts_cfg(
            &ctx,
            json!({ "timestampJumpMs": 3999 }),
            json!({ "maxSegmentDurationSec": 4 })
        )
        .rtmp
        .timestamp_jump_ms,
        3999
    );
}

/// Node `test/config.test.ts:566`: "V1 unknown keys in rtmp are still rejected"
#[test]
fn v1_unknown_keys_in_rtmp_are_still_rejected() {
    let ctx = Ctx::new();
    contains(
        &ts_bad(&ctx, json!({ "timestampJump": 5 }), json!({})),
        "rtmp.timestampJump: unknown key",
    );
}
