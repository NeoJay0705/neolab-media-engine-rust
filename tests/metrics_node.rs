//! RO: `src/metrics/{registry,engine}.rs` against the Node engine (`$NODE_ENGINE_DIR/dist/metrics/{registry,engine}.js`). One
//! `node` subprocess drives the Node `createEngineMetrics` + `Registry`; the Rust metrics get the same scripted calls and the
//! same source values; after every step both render the exposition text and the texts are compared LINE BY LINE.
//!
//! Scenarios (each a fresh metrics object; sources are read at scrape time from the step's `set`):
//!  - `fresh`: nothing called, maxStreams function absent, transcode and recording absent (both gauges 0), drain mode none (null);
//!  - `every_method`: every counter / histogram method (`ingestBytes`, `outputBytes`, `mediaRequest` of all four kinds,
//!    `controlRequest`, `admission` of every result with and without seconds, `tcpRejected`, `eventsDropped`,
//!    `eventDeliveryFailed`, `connectionClosed` of every reason, `httpResponse` for both listeners and several codes,
//!    `configReload` both results, `transcoderFailure`, `transcoderRestart`, `recordingSegmentDropped`,
//!    `recordingUploadFailure`), with observations on every bucket edge, just above and below, 0, tiny and huge values, a
//!    source with connections, subscriptions (an id needing label escaping, true/false coalescing, fractional ages), drain mode
//!    `api`, `maxStreams` set, transcode and recording present;
//!  - `sources_change`: the same metrics object scraped again after the sources changed (drain `signal`, maxStreams 0, no
//!    subscriptions, negative / fractional gauge values, more calls);
//!  - `max_streams_undefined`: maxStreams function present but returning undefined (no sample), then a value;
//!  - `transcode_only` / `recording_only`: one of the two optional sources present.
//!
//! D1 (requirements): the families `engine_event_loop_active_seconds_total` and `engine_event_loop_idle_seconds_total` are
//! removed from the Node text (HELP, TYPE and samples), the Rust-only `engine_log_lines_dropped_total` (R1.1) from both texts, and the `engine_memory_bytes` samples other than `type="rss"`; the
//! VALUES of `engine_memory_bytes{type="rss"}` and `engine_process_cpu_seconds_total` (process-dependent) are replaced by `X` on
//! both sides (names, labels, HELP and TYPE are compared). Every other line, values included, must be equal.
//!
//! The test prints the number of lines compared.

mod helpers;

use std::cell::RefCell;
use std::rc::Rc;

use helpers::node::run_node;
use neolab_media_engine::control::server::DrainMode;
use neolab_media_engine::http::server::{HttpMetrics, MediaKind};
use neolab_media_engine::metrics::engine::{
    EngineMetricSources, EngineMetrics, RecordingSource, SubscriptionMetrics, TranscodeSource,
    create_engine_metrics,
};
use neolab_media_engine::rtmp::connection::AdmissionResult;
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::{Value, json};

const ADMISSIONS: [(AdmissionResult, &str); 7] = [
    (AdmissionResult::Allowed, "allowed"),
    (AdmissionResult::Denied, "denied"),
    (AdmissionResult::HookError, "hook_error"),
    (AdmissionResult::HookTimeout, "hook_timeout"),
    (AdmissionResult::Capacity, "capacity"),
    (AdmissionResult::Draining, "draining"),
    (AdmissionResult::TranscodeCapacity, "transcode_capacity"),
];
const REASONS: [(CloseReason, &str); 9] = [
    (CloseReason::Unpublished, "unpublished"),
    (CloseReason::Disconnected, "disconnected"),
    (CloseReason::Timeout, "timeout"),
    (CloseReason::Rejected, "rejected"),
    (CloseReason::ProtocolError, "protocol_error"),
    (CloseReason::Terminated, "terminated"),
    (CloseReason::MaxDuration, "max_duration"),
    (CloseReason::Shutdown, "shutdown"),
    (CloseReason::LimitExceeded, "limit_exceeded"),
];
const KINDS: [(MediaKind, &str); 4] = [
    (MediaKind::Playlist, "playlist"),
    (MediaKind::BlockingPlaylist, "blocking_playlist"),
    (MediaKind::Media, "media"),
    (MediaKind::Other, "other"),
];

/// Observation values: bucket edges, just below / above, zero, tiny, huge, a sum that is not exact in binary.
const SECONDS: [f64; 24] = [
    0.0,
    1e-9,
    0.0009999,
    0.001,
    0.0010000001,
    0.005,
    0.01,
    0.025,
    0.05,
    0.1,
    0.1 + 0.2,
    0.25,
    0.5,
    1.0,
    2.5,
    5.0,
    9.999999,
    10.0,
    10.0000001,
    123456.789,
    1e21,
    0.7000000000000001,
    3.0,
    -0.5,
];

fn call(name: &str, args: Vec<Value>) -> Value {
    let mut v = vec![json!(name)];
    v.extend(args);
    Value::Array(v)
}

fn every_method_calls(round: usize) -> Vec<Value> {
    let mut c = vec![];
    for (i, n) in [0u64, 1, 1500, 9007199254740992].iter().enumerate() {
        c.push(call("ingestBytes", vec![json!(n)]));
        c.push(call(
            "outputBytes",
            vec![json!(n + i as u64 + round as u64)],
        ));
    }
    for (_, kind) in KINDS {
        for (i, s) in SECONDS.iter().enumerate() {
            if (i + round) % 3 == 0 || kind == "playlist" {
                c.push(call("mediaRequest", vec![json!(kind), json!(s)]));
            }
        }
    }
    for s in SECONDS {
        c.push(call("controlRequest", vec![json!(s)]));
    }
    for (_, r) in ADMISSIONS {
        c.push(call("admission", vec![json!(r)]));
        for s in &SECONDS[..8] {
            c.push(call("admission", vec![json!(r), json!(s)]));
        }
    }
    for _ in 0..3 + round {
        c.push(call("tcpRejected", vec![]));
        c.push(call("eventDeliveryFailed", vec![]));
        c.push(call("transcoderFailure", vec![]));
        c.push(call("recordingSegmentDropped", vec![]));
    }
    for n in [0u64, 5, 100] {
        c.push(call("eventsDropped", vec![json!(n)]));
    }
    c.push(call("transcoderRestart", vec![]));
    c.push(call("recordingUploadFailure", vec![]));
    c.push(call("recordingUploadFailure", vec![]));
    for (i, (_, r)) in REASONS.iter().enumerate() {
        for _ in 0..=(i % 3) {
            c.push(call("connectionClosed", vec![json!(r)]));
        }
    }
    for (l, code) in [
        ("media", 200),
        ("media", 404),
        ("control", 200),
        ("control", 401),
        ("media", 200),
        ("control", 503),
        ("media", 206),
        ("media", 416),
    ] {
        c.push(call("httpResponse", vec![json!(l), json!(code)]));
    }
    c.push(call("configReload", vec![json!("failure")]));
    c.push(call("configReload", vec![json!("success")]));
    c.push(call("configReload", vec![json!("success")]));
    c
}

fn subs(list: &[(&str, f64, f64, bool, f64)]) -> Value {
    json!(list.iter().map(|(id, b, q, c, a)| json!({"id": id, "backlogBytes": b, "queuedMessages": q, "coalescing": c, "pendingAgeSeconds": a})).collect::<Vec<_>>())
}

fn scenarios() -> Vec<Value> {
    let full_sources = |drain: Value, conns: u64, max: Value, subs: Value| {
        json!({
            "connections": conns, "drainMode": drain, "subscriptions": subs, "maxStreams": max,
            "transcode": {"inUse": 3, "limit": 8}, "recording": {"bufferBytes": 1048576.5, "limitBytes": 268435456},
        })
    };
    vec![
        json!({"name": "fresh", "transcode": false, "recording": false, "maxStreams": "absent", "steps": [
            {"set": {"connections": 0, "drainMode": null, "subscriptions": []}, "calls": []},
        ]}),
        json!({"name": "every_method", "transcode": true, "recording": true, "maxStreams": "value", "steps": [
            {"set": full_sources(json!("api"), 5, json!(10), subs(&[
                ("s1", 0.0, 0.0, false, 0.0), ("s2", 70000.0, 12.0, true, 1.5), ("a\"b\\c\nd", 1e21, 3.0, true, 0.1 + 0.2),
            ])), "calls": every_method_calls(0)},
            {"set": full_sources(json!("api"), 5, json!(10), subs(&[("s1", 1.0, 2.0, false, 0.0)])), "calls": every_method_calls(1)},
        ]}),
        json!({"name": "sources_change", "transcode": true, "recording": true, "maxStreams": "value", "steps": [
            {"set": full_sources(json!(null), 1, json!(1), subs(&[("only", 3.0, 4.0, false, 0.5)])), "calls": [call("ingestBytes", vec![json!(10)])]},
            {"set": full_sources(json!("signal"), 0, json!(0), subs(&[])), "calls": every_method_calls(2)},
            {"set": {"connections": 123456789012345u64, "drainMode": "none", "subscriptions": subs(&[("x", -1.5, 0.0, true, 1e-7)]), "maxStreams": 4294967296u64,
                     "transcode": {"inUse": 0, "limit": 0}, "recording": {"bufferBytes": 0, "limitBytes": 0}}, "calls": [call("mediaRequest", vec![json!("media"), json!(0.3)])]},
        ]}),
        json!({"name": "max_streams_undefined", "transcode": false, "recording": false, "maxStreams": "undefined", "steps": [
            {"set": {"connections": 2, "drainMode": "signal", "subscriptions": [], "maxStreams": null}, "calls": [call("tcpRejected", vec![])]},
            {"set": {"connections": 2, "drainMode": "signal", "subscriptions": [], "maxStreams": 7}, "calls": []},
            {"set": {"connections": 2, "drainMode": "api", "subscriptions": [], "maxStreams": null}, "calls": []},
        ]}),
        json!({"name": "transcode_only", "transcode": true, "recording": false, "maxStreams": "absent", "steps": [
            {"set": {"connections": 0, "drainMode": null, "subscriptions": [], "transcode": {"inUse": 2, "limit": 4}}, "calls": every_method_calls(3)},
        ]}),
        json!({"name": "recording_only", "transcode": false, "recording": true, "maxStreams": "absent", "steps": [
            {"set": {"connections": 0, "drainMode": null, "subscriptions": [], "recording": {"bufferBytes": 12345, "limitBytes": 67108864}}, "calls": every_method_calls(4)},
        ]}),
    ]
}

const NODE_BODY: &str = r#"
const { createEngineMetrics } = await import(dir + "/dist/metrics/engine.js");
const out = [];
for (const sc of input.scenarios) {
  const cur = {};
  const src = {
    connections: () => cur.connections,
    drainMode: () => cur.drainMode,
    subscriptions: () => cur.subscriptions,
  };
  if (sc.maxStreams === "undefined") src.maxStreams = () => cur.maxStreams ?? undefined;
  else if (sc.maxStreams === "value") src.maxStreams = () => cur.maxStreams;
  if (sc.transcode) src.transcode = { inUse: () => cur.transcode.inUse, limit: () => cur.transcode.limit };
  if (sc.recording) src.recording = { bufferBytes: () => cur.recording.bufferBytes, limitBytes: () => cur.recording.limitBytes };
  const m = createEngineMetrics(src);
  const texts = [];
  for (const step of sc.steps) {
    Object.assign(cur, step.set);
    for (const [name, ...args] of step.calls) m[name](...args);
    texts.push(m.registry.render());
  }
  out.push({ name: sc.name, texts });
}
process.stdout.write(JSON.stringify(out));
"#;

struct State {
    connections: f64,
    drain: DrainMode,
    subs: Vec<SubscriptionMetrics>,
    max_streams: Option<f64>,
    transcode: (f64, f64),
    recording: (f64, f64),
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or_else(|| panic!("{v}"))
}

fn apply_set(st: &mut State, set: &Value) {
    st.connections = num(&set["connections"]);
    st.drain = match set["drainMode"].as_str() {
        None => DrainMode::None,
        Some("none") => DrainMode::None,
        Some("api") => DrainMode::Api,
        Some("signal") => DrainMode::Signal,
        Some(o) => panic!("{o}"),
    };
    st.subs = set["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| SubscriptionMetrics {
            id: s["id"].as_str().unwrap().into(),
            backlog_bytes: num(&s["backlogBytes"]),
            queued_messages: num(&s["queuedMessages"]),
            coalescing: s["coalescing"].as_bool().unwrap(),
            pending_age_seconds: num(&s["pendingAgeSeconds"]),
        })
        .collect();
    st.max_streams = set.get("maxStreams").and_then(Value::as_f64);
    if let Some(t) = set.get("transcode") {
        st.transcode = (num(&t["inUse"]), num(&t["limit"]));
    }
    if let Some(r) = set.get("recording") {
        st.recording = (num(&r["bufferBytes"]), num(&r["limitBytes"]));
    }
}

fn run_call(m: &EngineMetrics, c: &[Value]) {
    let name = c[0].as_str().unwrap();
    let a = |i: usize| &c[i];
    match name {
        "ingestBytes" => m.ingest_bytes(a(1).as_u64().unwrap() as usize),
        "outputBytes" => m.output_bytes(a(1).as_u64().unwrap() as usize),
        "mediaRequest" => {
            let kind = KINDS
                .iter()
                .find(|k| k.1 == a(1).as_str().unwrap())
                .unwrap()
                .0;
            m.media_request(kind, num(a(2)));
        }
        "controlRequest" => m.control_request(num(a(1))),
        "admission" => {
            let r = ADMISSIONS
                .iter()
                .find(|k| k.1 == a(1).as_str().unwrap())
                .unwrap()
                .0;
            m.admission(r, c.get(2).map(num));
        }
        "tcpRejected" => m.tcp_rejected(),
        "eventsDropped" => m.events_dropped(a(1).as_u64().unwrap() as usize),
        "eventDeliveryFailed" => m.event_delivery_failed(),
        "connectionClosed" => {
            let r = REASONS
                .iter()
                .find(|k| k.1 == a(1).as_str().unwrap())
                .unwrap()
                .0;
            m.connection_closed(r);
        }
        "httpResponse" => m.http_response(a(1).as_str().unwrap(), a(2).as_u64().unwrap() as u16),
        "configReload" => m.config_reload(a(1).as_str().unwrap() == "success"),
        "transcoderFailure" => m.transcoder_failure(),
        "transcoderRestart" => m.transcoder_restart(),
        "recordingSegmentDropped" => m.recording_segment_dropped(),
        "recordingUploadFailure" => m.recording_upload_failure(),
        o => panic!("{o}"),
    }
}

fn run_rust(sc: &Value) -> Vec<String> {
    let st = Rc::new(RefCell::new(State {
        connections: 0.0,
        drain: DrainMode::None,
        subs: vec![],
        max_streams: None,
        transcode: (0.0, 0.0),
        recording: (0.0, 0.0),
    }));
    let mode = sc["maxStreams"].as_str().unwrap();
    let s = |f: fn(&State) -> f64| {
        let st = Rc::clone(&st);
        Box::new(move || f(&st.borrow())) as Box<dyn Fn() -> f64>
    };
    let max_streams: Option<Box<dyn Fn() -> Option<f64>>> = match mode {
        "absent" => None,
        // a function that returns undefined, and one that returns the current value
        _ => {
            let st = Rc::clone(&st);
            Some(Box::new(move || st.borrow().max_streams))
        }
    };
    let m = create_engine_metrics(EngineMetricSources {
        connections: s(|s| s.connections),
        drain_mode: {
            let st = Rc::clone(&st);
            Box::new(move || st.borrow().drain)
        },
        subscriptions: {
            let st = Rc::clone(&st);
            Box::new(move || st.borrow().subs.clone())
        },
        max_streams,
        transcode: sc["transcode"].as_bool().unwrap().then(|| TranscodeSource {
            in_use: s(|s| s.transcode.0),
            limit: s(|s| s.transcode.1),
        }),
        recording: sc["recording"].as_bool().unwrap().then(|| RecordingSource {
            buffer_bytes: s(|s| s.recording.0),
            limit_bytes: s(|s| s.recording.1),
        }),
    });
    sc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            apply_set(&mut st.borrow_mut(), &step["set"]);
            for c in step["calls"].as_array().unwrap() {
                run_call(&m, c.as_array().unwrap());
            }
            m.registry.render().unwrap()
        })
        .collect()
}

/// D1 and the process-dependent values (see the module comment): the lines to compare.
fn normalize(text: &str) -> Vec<String> {
    let dropped = [
        "engine_event_loop_active_seconds_total",
        "engine_event_loop_idle_seconds_total",
        // R1.1: Rust-only family (log queue drop counter)
        "engine_log_lines_dropped_total",
    ];
    let mut out = vec![];
    for line in text.split('\n') {
        let name = line
            .strip_prefix("# HELP ")
            .or_else(|| line.strip_prefix("# TYPE "))
            .unwrap_or(line);
        let name = name.split([' ', '{']).next().unwrap();
        if dropped.contains(&name) {
            continue;
        }
        if line.starts_with("engine_memory_bytes{")
            && !line.starts_with("engine_memory_bytes{type=\"rss\"}")
        {
            continue;
        }
        if line.starts_with("engine_memory_bytes{type=\"rss\"}")
            || line.starts_with("engine_process_cpu_seconds_total ")
        {
            let (head, _) = line.rsplit_once(' ').unwrap();
            out.push(format!("{head} X"));
            continue;
        }
        out.push(line.to_string());
    }
    out
}

/// RO: the exposition text of Rust and of Node is the same line by line, for every scripted scenario and step.
#[test]
fn engine_metrics_match_node() {
    let scenarios = scenarios();
    let node = run_node(NODE_BODY, &json!({ "scenarios": scenarios }));
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), scenarios.len());
    let (mut lines, mut texts) = (0usize, 0usize);
    let mut diffs = vec![];
    for (sc, n) in scenarios.iter().zip(node) {
        assert_eq!(n["name"], sc["name"]);
        let rust = run_rust(sc);
        let node_texts = n["texts"].as_array().unwrap();
        assert_eq!(rust.len(), node_texts.len());
        for (step, (r, nt)) in rust.iter().zip(node_texts).enumerate() {
            let (r, nt) = (normalize(r), normalize(nt.as_str().unwrap()));
            texts += 1;
            if r.len() != nt.len() {
                diffs.push(format!(
                    "{} step {step}: {} lines in Rust, {} in Node",
                    sc["name"],
                    r.len(),
                    nt.len()
                ));
            }
            for (i, (a, b)) in nt.iter().zip(&r).enumerate() {
                lines += 1;
                if a != b {
                    diffs.push(format!(
                        "{} step {step} line {i}:\n  node: {a}\n  rust: {b}",
                        sc["name"]
                    ));
                }
            }
        }
    }
    println!(
        "metrics_node: {lines} lines compared in {texts} expositions of {} scenarios",
        scenarios.len()
    );
    assert!(lines > 1000);
    assert!(
        diffs.is_empty(),
        "{} differences:\n{}",
        diffs.len(),
        diffs
            .iter()
            .take(15)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
