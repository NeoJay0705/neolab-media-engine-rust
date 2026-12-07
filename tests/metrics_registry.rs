//! RT: translation of `test/metrics-registry.test.ts` of the Node engine (6 `it` cases; 5 are translated).
//!
//! Skipped (NA): line 62 "the strict parser rejects malformed text" tests the Node helper `parseProm` (`test/helpers/prom.ts`),
//! not the engine; its Rust port is `tests/helpers/prom.rs`.
//!
//! D1 (requirements): the engine metric set test drops the families `engine_event_loop_active_seconds_total` and
//! `engine_event_loop_idle_seconds_total` from the expected family list, and expects the `engine_memory_bytes` types `["rss"]`
//! instead of `["rss", "heap_used", "heap_total", "external", "array_buffers"]` (two dropped assertions: the family list entries
//! and the type list).

mod helpers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use helpers::prom::parse_prom;
use neolab_media_engine::control::server::DrainMode;
use neolab_media_engine::http::server::{HttpMetrics, MediaKind};
use neolab_media_engine::metrics::engine::{
    DURATION_BUCKETS, EngineMetricSources, SubscriptionMetrics, create_engine_metrics,
};
use neolab_media_engine::metrics::registry::{MetricType, Registry, Sample, escape_label_value};
use neolab_media_engine::rtmp::connection::AdmissionResult;
use neolab_media_engine::rtmp::sink::CloseReason;

/// `V2: exposition` / counter and gauge: HELP/TYPE lines, values, collected samples at scrape time (test/metrics-registry.test.ts:7)
#[test]
fn counter_and_gauge_help_type_lines_values_collected_samples_at_scrape_time() {
    let r = Registry::new();
    let c = r.counter("things_total", "Things.").unwrap();
    let g = Rc::new(Cell::new(1.0));
    let g2 = Rc::clone(&g);
    r.collected(
        MetricType::Gauge,
        "level",
        "Level\nwith \\ newline.",
        move || vec![Sample::new(g2.get())],
    )
    .unwrap();
    r.collected(MetricType::Gauge, "none", "No samples.", Vec::new)
        .unwrap();
    c.inc(1.0);
    c.inc(41.0);
    assert_eq!(
        r.render().unwrap(),
        [
            "# HELP things_total Things.",
            "# TYPE things_total counter",
            "things_total 42",
            "# HELP level Level\\nwith \\\\ newline.",
            "# TYPE level gauge",
            "level 1",
            "# HELP none No samples.",
            "# TYPE none gauge",
            ""
        ]
        .join("\n")
    );
    g.set(2.5);
    let p = parse_prom(&r.render().unwrap()).unwrap();
    assert_eq!(p.get("level", &[]), Some(2.5));
    let f = p.family("things_total").unwrap();
    assert_eq!(f.kind, "counter");
    assert_eq!(f.samples.len(), 1);
    assert_eq!(f.samples[0].value, 42.0);
    assert!(p.family("none").unwrap().samples.is_empty());
}

/// `V2: exposition` / histogram: cumulative buckets, +Inf, _sum, _count; values on a bucket edge belong to that bucket (test/metrics-registry.test.ts:25)
#[test]
fn histogram_cumulative_buckets_inf_sum_count_values_on_a_bucket_edge_belong_to_that_bucket() {
    let r = Registry::new();
    let h = r
        .histogram("lat_seconds", "Latency.", &["kind"], &[0.1, 1.0, 10.0])
        .unwrap();
    let a = h.labels(&[("kind", "a")]);
    for v in [0.05, 0.1, 0.5, 1.0, 1.0000001, 10.0, 11.0, 100.0] {
        a.observe(v);
    }
    h.labels(&[("kind", "b")]).observe(0.2);
    // Node: `expect(h.labels({kind:"a"})).not.toBe(a)` (a new handle, the same series): identity of a JS object; the Rust
    // handle is a value, the observation below goes to the same series through the new handle.
    h.labels(&[("kind", "a")]).observe(0.0);
    let p = parse_prom(&r.render().unwrap()).unwrap();
    let b = |kind: &str, le: &str| p.get("lat_seconds_bucket", &[("kind", kind), ("le", le)]);
    let les = ["0.1", "1", "10", "+Inf"];
    assert_eq!(
        les.map(|le| b("a", le)),
        [Some(3.0), Some(5.0), Some(7.0), Some(9.0)]
    ); // 0, 0.05, 0.1 | +0.5, 1 | +1.0000001, 10 | +11, 100
    assert_eq!(p.get("lat_seconds_count", &[("kind", "a")]), Some(9.0));
    let want = 0.05 + 0.1 + 0.5 + 1.0 + 1.0000001 + 10.0 + 11.0 + 100.0;
    let got = p.get("lat_seconds_sum", &[("kind", "a")]).unwrap();
    assert!((got - want).abs() < 0.5e-6, "{got} vs {want}"); // toBeCloseTo(.., 6)
    assert_eq!(
        les.map(|le| b("b", le)),
        [Some(0.0), Some(1.0), Some(1.0), Some(1.0)]
    );
    assert_eq!(p.get("lat_seconds_count", &[("kind", "b")]), Some(1.0));
    assert_eq!(p.family("lat_seconds").unwrap().kind, "histogram");
}

/// `V2: exposition` / label value escaping: backslash, quote, newline; the parser reads the original back (test/metrics-registry.test.ts:43)
#[test]
fn label_value_escaping_backslash_quote_newline_the_parser_reads_the_original_back() {
    assert_eq!(escape_label_value("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    let r = Registry::new();
    let nasty = "x\\y\"z\nw {},=#";
    r.collected(MetricType::Gauge, "esc", "Escaping.", move || {
        vec![Sample::labelled(&[("v", nasty), ("w", "")], 1.0)]
    })
    .unwrap();
    let text = r.render().unwrap();
    assert!(
        text.contains("esc{v=\"x\\\\y\\\"z\\nw {},=#\",w=\"\"} 1\n"),
        "{text}"
    );
    let p = parse_prom(&text).unwrap();
    let s = p.select("esc", &[]);
    assert_eq!(s[0].labels.get("v").unwrap(), nasty);
    assert_eq!(s[0].labels.get("w").unwrap(), "");
    assert_eq!(s[0].labels.len(), 2);
}

/// `V2: exposition` / rejects invalid, duplicate names and bad buckets (test/metrics-registry.test.ts:53)
#[test]
fn rejects_invalid_duplicate_names_and_bad_buckets() {
    let r = Registry::new();
    assert!(r.counter("1bad", "x").is_err());
    r.counter("ok_total", "x").unwrap();
    assert!(r.counter("ok_total", "x").is_err());
    assert!(r.histogram("h", "x", &[], &[1.0, 1.0]).is_err());
    assert!(r.histogram("h2", "x", &[], &[f64::INFINITY]).is_err());
}

fn sub(id: &str) -> SubscriptionMetrics {
    SubscriptionMetrics {
        id: id.into(),
        backlog_bytes: 10.0,
        queued_messages: 3.0,
        coalescing: true,
        pending_age_seconds: 1.5,
    }
}

/// `V2: exposition` / engine metric set: names, types and labels (§3), parsed strictly (test/metrics-registry.test.ts:68)
///
/// D1: no `engine_event_loop_*` families, memory types `["rss"]` only (see the module comment).
#[test]
fn engine_metric_set_names_types_and_labels_parsed_strictly() {
    let mode = Rc::new(Cell::new(DrainMode::None));
    let subs = Rc::new(RefCell::new(vec![sub("s1")]));
    let (m2, s2) = (Rc::clone(&mode), Rc::clone(&subs));
    let m = create_engine_metrics(EngineMetricSources {
        connections: Box::new(|| 2.0),
        drain_mode: Box::new(move || m2.get()),
        subscriptions: Box::new(move || s2.borrow().clone()),
        max_streams: Some(Box::new(|| Some(4.0))),
        transcode: None,
        recording: None,
    });
    m.ingest_bytes(100);
    m.ingest_bytes(23);
    m.output_bytes(7);
    m.media_request(MediaKind::Playlist, 0.003);
    m.media_request(MediaKind::Other, 20.0);
    m.control_request(0.5);
    m.admission(AdmissionResult::Allowed, Some(0.003));
    m.admission(AdmissionResult::Allowed, Some(0.2));
    m.admission(AdmissionResult::Capacity, None);
    m.tcp_rejected();
    m.events_dropped(3);
    m.event_delivery_failed();
    m.connection_closed(CloseReason::Disconnected);
    m.connection_closed(CloseReason::Disconnected);
    m.http_response("media", 503);
    m.http_response("control", 401);
    m.http_response("control", 401);
    m.config_reload(false);
    let p = parse_prom(&m.registry.render().unwrap()).unwrap();
    let got: Vec<String> = p
        .families
        .iter()
        .map(|f| format!("{}:{}", f.name, f.kind))
        .collect();
    assert_eq!(
        got,
        [
            "engine_rtmp_connections:gauge",
            "engine_ingest_bytes_total:counter",
            "engine_output_bytes_total:counter",
            "engine_http_request_duration_seconds:histogram",
            "engine_admissions_total:counter",
            "engine_hook_duration_seconds:histogram",
            "engine_rtmp_max_streams:gauge",
            "engine_rtmp_tcp_rejected_total:counter",
            "engine_events_dropped_total:counter",
            "engine_event_delivery_failures_total:counter",
            "engine_connections_closed_total:counter",
            "engine_http_responses_total:counter",
            "engine_config_reloads_total:counter",
            "engine_transcode_encoders_in_use:gauge",
            "engine_transcode_encoders_limit:gauge",
            "engine_transcoder_failures_total:counter",
            "engine_transcoder_restarts_total:counter",
            "engine_recording_segments_dropped_total:counter",
            "engine_recording_upload_failures_total:counter",
            "engine_recording_buffer_bytes:gauge",
            "engine_recording_buffer_limit_bytes:gauge",
            // R1.1: Rust-only family, no counterpart in Node
            "engine_log_lines_dropped_total:counter",
            // D1: engine_event_loop_active_seconds_total, engine_event_loop_idle_seconds_total dropped
            "engine_process_cpu_seconds_total:counter",
            "engine_memory_bytes:gauge",
            "engine_draining:gauge",
            "engine_metadata_subscription_backlog_bytes:gauge",
            "engine_metadata_subscription_queued_messages:gauge",
            "engine_metadata_subscription_coalescing:gauge",
            "engine_metadata_subscription_pending_age_seconds:gauge",
        ]
    );
    let n = |name: &str, l: &[(&str, &str)]| p.get(name, l);
    assert_eq!(n("engine_rtmp_connections", &[]), Some(2.0));
    assert_eq!(
        n("engine_admissions_total", &[("result", "allowed")]),
        Some(2.0)
    );
    assert_eq!(
        n("engine_admissions_total", &[("result", "capacity")]),
        Some(1.0)
    );
    assert_eq!(n("engine_hook_duration_seconds_count", &[]), Some(2.0)); // the pre-hook rejection has no duration
    let le_list: Vec<String> = DURATION_BUCKETS
        .iter()
        .map(|b| neolab_media_engine::jsfmt::number_to_string(*b))
        .chain(["+Inf".to_string()])
        .collect();
    let les = |name: &str, l: &[(&str, &str)]| -> Vec<String> {
        p.select(name, l)
            .iter()
            .map(|s| s.labels["le"].clone())
            .collect()
    };
    assert_eq!(les("engine_hook_duration_seconds_bucket", &[]), le_list);
    assert_eq!(n("engine_rtmp_max_streams", &[]), Some(4.0));
    assert_eq!(n("engine_rtmp_tcp_rejected_total", &[]), Some(1.0));
    assert_eq!(n("engine_events_dropped_total", &[]), Some(3.0));
    assert_eq!(n("engine_event_delivery_failures_total", &[]), Some(1.0));
    assert_eq!(
        n(
            "engine_connections_closed_total",
            &[("reason", "disconnected")]
        ),
        Some(2.0)
    );
    assert_eq!(
        n(
            "engine_http_responses_total",
            &[("listener", "media"), ("code", "503")]
        ),
        Some(1.0)
    );
    assert_eq!(
        n(
            "engine_http_responses_total",
            &[("listener", "control"), ("code", "401")]
        ),
        Some(2.0)
    );
    assert_eq!(
        n("engine_config_reloads_total", &[("result", "failure")]),
        Some(1.0)
    );
    assert_eq!(
        n("engine_config_reloads_total", &[("result", "success")]),
        Some(0.0)
    );
    let bare = create_engine_metrics(EngineMetricSources {
        connections: Box::new(|| 0.0),
        drain_mode: Box::new(|| DrainMode::None),
        subscriptions: Box::new(Vec::new),
        max_streams: None,
        transcode: None,
        recording: None,
    });
    assert!(
        parse_prom(&bare.registry.render().unwrap())
            .unwrap()
            .select("engine_rtmp_max_streams", &[])
            .is_empty()
    );
    assert_eq!(n("engine_ingest_bytes_total", &[]), Some(123.0));
    assert_eq!(n("engine_output_bytes_total", &[]), Some(7.0));
    let d = "engine_http_request_duration_seconds";
    let (cnt, bkt) = (format!("{d}_count"), format!("{d}_bucket"));
    let pl = [("listener", "media"), ("kind", "playlist")];
    assert_eq!(n(&cnt, &pl), Some(1.0));
    assert_eq!(
        n(
            &bkt,
            &[("listener", "media"), ("kind", "playlist"), ("le", "0.005")]
        ),
        Some(1.0)
    );
    assert_eq!(
        n(
            &bkt,
            &[("listener", "media"), ("kind", "playlist"), ("le", "0.001")]
        ),
        Some(0.0)
    );
    assert_eq!(
        n(
            &bkt,
            &[("listener", "media"), ("kind", "other"), ("le", "10")]
        ),
        Some(0.0)
    );
    assert_eq!(
        n(
            &bkt,
            &[("listener", "media"), ("kind", "other"), ("le", "+Inf")]
        ),
        Some(1.0)
    );
    assert_eq!(
        n(&cnt, &[("listener", "control"), ("kind", "api")]),
        Some(1.0)
    );
    assert_eq!(
        les(&bkt, &[("listener", "control"), ("kind", "api")]),
        le_list
    );
    let mut kinds: Vec<String> = p
        .select(&cnt, &[])
        .iter()
        .map(|s| format!("{}/{}", s.labels["listener"], s.labels["kind"]))
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            "control/api",
            "media/blocking_playlist",
            "media/media",
            "media/other",
            "media/playlist"
        ]
    );
    let types: Vec<&String> = p
        .select("engine_memory_bytes", &[])
        .iter()
        .map(|s| &s.labels["type"])
        .collect();
    assert_eq!(types, ["rss"]); // D1
    let draining = |p: &helpers::prom::Prom| -> Vec<String> {
        p.select("engine_draining", &[])
            .iter()
            .map(|s| format!("{}={}", s.labels["mode"], s.value))
            .collect()
    };
    assert_eq!(draining(&p), ["none=1", "api=0", "signal=0"]);
    mode.set(DrainMode::Signal);
    let p2 = parse_prom(&m.registry.render().unwrap()).unwrap();
    assert_eq!(draining(&p2), ["none=0", "api=0", "signal=1"]);
    let s1 = [("subscription", "s1")];
    assert_eq!(
        n("engine_metadata_subscription_backlog_bytes", &s1),
        Some(10.0)
    );
    assert_eq!(
        n("engine_metadata_subscription_queued_messages", &s1),
        Some(3.0)
    );
    assert_eq!(n("engine_metadata_subscription_coalescing", &s1), Some(1.0));
    assert_eq!(
        n("engine_metadata_subscription_pending_age_seconds", &s1),
        Some(1.5)
    );
    subs.borrow_mut().clear();
    assert!(
        parse_prom(&m.registry.render().unwrap())
            .unwrap()
            .select("engine_metadata_subscription_coalescing", &[])
            .is_empty()
    );
}
