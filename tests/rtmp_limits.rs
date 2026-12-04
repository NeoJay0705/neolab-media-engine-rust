//! Translation of `test/rtmp-limits.test.ts` (Node engine v0.1.0): TCP connection limit (V3), maximum streams (V4), hook
//! concurrency (V5), ingest bitrate cap (V6) and the close log line (V2). Real time and the Node timeouts are kept.

mod helpers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use helpers::harness::*;
use helpers::hook_server::HookServer;
use helpers::rtmp_client::RawRtmpClient;
use helpers::{Stub, StubReply, start_stub_hook};
use neolab_media_engine::log::LogLevel;
use neolab_media_engine::rtmp::connection::AdmissionResult;
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

/// `allow(res, streamId)`.
fn allow(stream_id: &str) -> StubReply {
    StubReply::json(&json!({ "allow": true, "streamId": stream_id }))
}

async fn allowing_hook() -> Stub {
    start_stub_hook(|_| allow("s1")).await
}

async fn plain(engine: &Engine) -> RawRtmpClient {
    RawRtmpClient::connect(engine.port).await.unwrap()
}

async fn secure(engine: &Engine) -> RawRtmpClient {
    RawRtmpClient::connect_tls(engine.tls_port.unwrap())
        .await
        .unwrap()
}

/// How `accepted` / `eventuallyAccepted` open a client (the Node `open: () => Promise<RawRtmpClient>`).
#[derive(Clone, Copy)]
enum Open {
    Plain(u16),
    Tls(u16),
}

impl Open {
    async fn open(self) -> std::io::Result<RawRtmpClient> {
        match self {
            Open::Plain(p) => RawRtmpClient::connect(p).await,
            Open::Tls(p) => RawRtmpClient::connect_tls(p).await,
        }
    }
}

/// True when the server completes the RTMP handshake within `ms` (a closed-at-accept socket never does).
async fn accepted(open: Open, ms: u64) -> Option<RawRtmpClient> {
    let Ok(c) = open.open().await else {
        return None;
    };
    c.send_c0c1(3, None);
    match c.wait_handshake(ms).await {
        Ok(()) => Some(c),
        Err(_) => {
            c.destroy();
            None
        }
    }
}

/// Retries `accepted` until a connection is accepted (a freed slot appears when the server sees the close).
async fn eventually_accepted(open: Open, label: &str) -> RawRtmpClient {
    let deadline = Instant::now() + Duration::from_millis(10000);
    while Instant::now() < deadline {
        if let Some(c) = accepted(open, 500).await {
            return c;
        }
        sleep(50).await;
    }
    panic!("timeout: {label}");
}

fn counter_cb(c: &Rc<Cell<u32>>) -> Rc<dyn Fn()> {
    let c = Rc::clone(c);
    Rc::new(move || c.set(c.get() + 1))
}

type Adm = Rc<RefCell<Vec<(AdmissionResult, Option<f64>)>>>;

fn adm_cb(adm: &Adm) -> Rc<dyn Fn(AdmissionResult, Option<f64>)> {
    let adm = Rc::clone(adm);
    Rc::new(move |r, s| adm.borrow_mut().push((r, s)))
}

fn adm_results(adm: &Adm) -> Vec<AdmissionResult> {
    adm.borrow().iter().map(|x| x.0).collect()
}

fn sorted_keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn s(x: &str) -> neolab_media_engine::rtmp::amf0::Amf0Value {
    neolab_media_engine::rtmp::amf0::Amf0Value::String(x.to_string())
}

fn num(x: f64) -> neolab_media_engine::rtmp::amf0::Amf0Value {
    neolab_media_engine::rtmp::amf0::Amf0Value::Number(x)
}

// ---------------------------------------------------------------- V3 TCP connection limit

/// `maxConnections 2: the third socket is closed at once; a slot is freed when one closes` (rtmp-limits.test.ts:76)
#[tokio::test]
async fn max_connections_2_the_third_socket_is_closed_at_once_a_slot_is_freed_when_one_closes() {
    run(5000, async {
        let rejected = Rc::new(Cell::new(0));
        let engine = start_engine(EngineOptions {
            on_tcp_rejected: Some(counter_cb(&rejected)),
            ..EngineOptions::default().rtmp("maxConnections", 2)
        })
        .await;
        let a = plain(&engine).await;
        let b = plain(&engine).await;
        // both are accepted and stay open
        a.send_c0c1(3, None);
        b.send_c0c1(3, None);
        a.wait_handshake(10000).await.unwrap();
        b.wait_handshake(10000).await.unwrap();
        let t0 = Instant::now();
        let c = plain(&engine).await;
        c.wait_closed().await;
        assert!(t0.elapsed() < Duration::from_millis(1000));
        assert_eq!(rejected.get(), 1);
        assert!(!(a.closed() || b.closed()));
        assert!(
            engine
                .lines
                .borrow()
                .iter()
                .any(|l| l.contains("\"tcp rejected\""))
        );
        // no connectionId, nothing at info or above
        assert!(engine.logs().iter().all(|l| l["level"] == "debug"));

        a.destroy();
        let _n = eventually_accepted(
            Open::Plain(engine.port),
            "a new connection accepted after a slot was freed",
        )
        .await;
        engine.stop().await;
    })
    .await;
}

/// `the count is shared by RTMP and RTMPS; a slot is freed after an RTMPS close` (rtmp-limits.test.ts:100)
#[tokio::test]
async fn the_count_is_shared_by_rtmp_and_rtmps_a_slot_is_freed_after_an_rtmps_close() {
    run(5000, async {
        let rejected = Rc::new(Cell::new(0));
        let engine = start_engine(EngineOptions {
            rtmps: true,
            on_tcp_rejected: Some(counter_cb(&rejected)),
            ..EngineOptions::default().rtmp("maxConnections", 2)
        })
        .await;
        let a = plain(&engine).await;
        let b = secure(&engine).await;
        a.send_c0c1(3, None);
        b.send_c0c1(3, None);
        a.wait_handshake(10000).await.unwrap();
        b.wait_handshake(10000).await.unwrap();
        // third socket on either listener is refused
        assert!(accepted(Open::Plain(engine.port), 1500).await.is_none());
        assert!(
            accepted(Open::Tls(engine.tls_port.unwrap()), 1500)
                .await
                .is_none()
        );
        assert_eq!(rejected.get(), 2);
        // closing the TLS client frees its slot (for either listener)
        b.destroy();
        let _n = eventually_accepted(
            Open::Tls(engine.tls_port.unwrap()),
            "RTMPS accepted after a slot was freed",
        )
        .await;
        engine.stop().await;
    })
    .await;
}

/// `a TCP socket that never starts the TLS handshake is destroyed after idleTimeoutMs and its slot is freed` (rtmp-limits.test.ts:118)
#[tokio::test]
async fn a_tcp_socket_that_never_starts_the_tls_handshake_is_destroyed_after_idle_timeout_ms_and_its_slot_is_freed()
 {
    run(5000, async {
        let engine = start_engine(EngineOptions {
            rtmps: true,
            ..EngineOptions::default()
                .rtmp("maxConnections", 1)
                .rtmp("idleTimeoutMs", 300)
        })
        .await;
        let mut sock = TcpStream::connect(("127.0.0.1", engine.tls_port.unwrap()))
            .await
            .unwrap();
        let t0 = Instant::now();
        // `s.on("close")`: the server closes the connection (EOF or reset)
        let mut buf = [0u8; 64];
        while matches!(tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await, Ok(n) if n > 0) {}
        assert!(t0.elapsed() >= Duration::from_millis(250));
        assert!(
            engine
                .lines
                .borrow()
                .iter()
                .any(|l| l.contains("tls handshake failed"))
        );
        let _n = eventually_accepted(
            Open::Plain(engine.port),
            "accepted after the handshake timeout freed the slot",
        )
        .await;
        engine.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V4 maximum streams (RTMP part)

/// `maxStreams 1: the second publish is rejected max_streams with no hook request; isFull follows the stream` (rtmp-limits.test.ts:132)
#[tokio::test]
async fn max_streams_1_the_second_publish_is_rejected_max_streams_with_no_hook_request_is_full_follows_the_stream()
 {
    run(5000, async {
        let hook = allowing_hook().await;
        let adm: Adm = Rc::new(RefCell::new(Vec::new()));
        let (rec, events) = recording_observer();
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            observer: Some(rec),
            on_admission: Some(adm_cb(&adm)),
            ..EngineOptions::default().rtmp("maxStreams", 1)
        })
        .await;
        assert_eq!(engine.server.max_streams(), Some(1));
        assert!(!engine.server.is_full());

        let a = plain(&engine).await;
        a.handshake().await;
        a.start_publish("k1", "live");
        wait_until(
            || a.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
            10000,
            "publish start",
        )
        .await;
        assert!(engine.server.is_full());
        assert_eq!(hook.requests.borrow().len(), 1);

        let b = plain(&engine).await;
        b.handshake().await;
        b.start_publish("k2", "live");
        wait_until(|| b.on_status().is_some(), 10000, "onStatus").await;
        assert_match_object(
            &helpers::rtmp_client::amf_to_json(&b.on_status().unwrap()),
            json!({ "level": "error", "code": "NetStream.Publish.BadName" }),
        );
        b.wait_closed().await;
        assert_eq!(hook.requests.borrow().len(), 1); // zero requests for the second publish
        let closed = engine
            .closed_logs()
            .into_iter()
            .find(|l| l["reason"] == "rejected")
            .unwrap();
        assert_match_object(
            &closed,
            json!({ "level": "info", "reason": "rejected", "detail": "max_streams" }),
        );
        assert!(closed["connectionId"].is_string());
        let reasons: Vec<_> = events
            .borrow()
            .iter()
            .filter(|e| e.kind == "closed")
            .map(|e| e.reason)
            .collect();
        assert_eq!(reasons, [Some(CloseReason::Rejected)]);
        assert!(engine.server.is_full());
        assert_eq!(engine.server.list().len(), 1);
        assert_eq!(
            adm_results(&adm),
            [AdmissionResult::Allowed, AdmissionResult::Capacity]
        );
        assert!(adm.borrow()[0].1.is_some());
        assert!(adm.borrow()[1].1.is_none());

        a.destroy();
        wait_until(
            || !engine.server.is_full(),
            10000,
            "isFull false after close",
        )
        .await;
        b.destroy();
        engine.stop().await;
    })
    .await;
}

/// `draining takes precedence over full` (rtmp-limits.test.ts:168)
#[tokio::test]
async fn draining_takes_precedence_over_full() {
    run(5000, async {
        let hook = allowing_hook().await;
        let adm: Adm = Rc::new(RefCell::new(Vec::new()));
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            on_admission: Some(adm_cb(&adm)),
            ..EngineOptions::default().rtmp("maxStreams", 1)
        })
        .await;
        let a = plain(&engine).await;
        a.handshake().await;
        a.start_publish("k1", "live");
        wait_until(|| engine.server.is_full(), 10000, "full").await;
        engine.server.set_draining(true);
        let b = plain(&engine).await;
        b.handshake().await;
        b.start_publish("k2", "live");
        b.wait_closed().await;
        let line = engine
            .closed_logs()
            .into_iter()
            .find(|l| l["reason"] == "rejected")
            .unwrap();
        assert_match_object(&line, json!({ "detail": "draining" }));
        assert!(adm_results(&adm).contains(&AdmissionResult::Draining));
        assert!(!adm_results(&adm).contains(&AdmissionResult::Capacity));
        assert!(hook.requests.borrow().len() <= 1);
        a.destroy();
        engine.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V5 hook concurrency

/// `maxConcurrent 1: a second concurrent publish is rejected hook_busy; the slot is released on settle and on disconnect` (rtmp-limits.test.ts:189)
#[tokio::test]
async fn max_concurrent_1_a_second_concurrent_publish_is_rejected_hook_busy_the_slot_is_released_on_settle_and_on_disconnect()
 {
    run(5000, async {
        // `pending.push(res)`: every request stays open until the test answers it.
        let pending: Rc<RefCell<Vec<oneshot::Sender<StubReply>>>> =
            Rc::new(RefCell::new(Vec::new()));
        let p2 = Rc::clone(&pending);
        let hook = start_stub_hook(move |_| {
            let (tx, rx) = oneshot::channel();
            p2.borrow_mut().push(tx);
            StubReply::Later { rx, on_abort: None }
        })
        .await;
        let adm: Adm = Rc::new(RefCell::new(Vec::new()));
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            hook_max_concurrent: Some(1),
            hook_timeout_ms: Some(20000),
            on_admission: Some(adm_cb(&adm)),
            ..Default::default()
        })
        .await;
        let publish = |key: &'static str| {
            let port = engine.port;
            async move {
                let c = RawRtmpClient::connect(port).await.unwrap();
                c.handshake().await;
                c.start_publish(key, "live");
                c
            }
        };
        let answer = |i: usize, id: &str| {
            let tx = pending.borrow_mut().remove(i);
            // `allow(pending[0], "sa")`; the slots after it shift, so the test indexes the original order below
            let _ = tx.send(allow(id));
        };

        // A holds the only slot (hook pending)
        let a = publish("ka").await;
        wait_until(
            || hook.requests.borrow().len() == 1,
            10000,
            "hook request A",
        )
        .await;
        // B is rejected before the hook
        let b = publish("kb").await;
        b.wait_closed().await;
        assert_eq!(hook.requests.borrow().len(), 1);
        let line = engine
            .closed_logs()
            .into_iter()
            .find(|l| l["detail"] == "hook_busy")
            .unwrap();
        assert_match_object(
            &line,
            json!({ "reason": "rejected", "detail": "hook_busy" }),
        );
        assert_eq!(adm_results(&adm), [AdmissionResult::Capacity]);
        assert!(adm.borrow()[0].1.is_none());

        // A settles: the slot is free again
        sleep(100).await;
        answer(0, "sa");
        wait_until(
            || a.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
            10000,
            "A admitted",
        )
        .await;
        assert_eq!(
            adm_results(&adm),
            [AdmissionResult::Capacity, AdmissionResult::Allowed]
        );
        assert!(adm.borrow()[1].1.unwrap() >= 0.1);
        let c = publish("kc").await;
        wait_until(
            || hook.requests.borrow().len() == 2,
            10000,
            "hook request C reached the hook",
        )
        .await;

        // C is still pending and disconnects: its slot is released too
        c.destroy();
        wait_until(
            || {
                engine
                    .closed_logs()
                    .iter()
                    .any(|l| l["reason"] == "disconnected")
            },
            10000,
            "C closed",
        )
        .await;
        let e = publish("ke").await;
        wait_until(
            || hook.requests.borrow().len() == 3,
            10000,
            "hook request E reached the hook after the disconnect",
        )
        .await;
        // `allow(pending[2], "se")`: C's sender is still at index 0 (its request was aborted), E's is at index 1
        answer(1, "se");
        wait_until(
            || e.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
            10000,
            "E admitted",
        )
        .await;
        // the connection that closed while its hook was pending produced no admission outcome
        assert_eq!(
            adm_results(&adm),
            [
                AdmissionResult::Capacity,
                AdmissionResult::Allowed,
                AdmissionResult::Allowed
            ]
        );
        a.destroy();
        e.destroy();
        engine.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V6 ingest bitrate cap

struct FfSetup {
    engine: Engine,
    events: Events,
    _hook: HookServer,
}

async fn ffmpeg_setup(rtmp: &[(&'static str, u64)]) -> FfSetup {
    let hook = HookServer::start(HOOK_SECRET, json!({ STREAM_KEY: "stream-1" })).await;
    let (rec, events) = recording_observer();
    let mut o = EngineOptions {
        hook_url: Some(hook.url()),
        ready_on_first_video: true,
        observer: Some(rec),
        ..Default::default()
    };
    for (k, v) in rtmp {
        o = o.rtmp(k, *v);
    }
    FfSetup {
        engine: start_engine(o).await,
        events,
        _hook: hook,
    }
}

fn closed_event(events: &Events) -> Option<ObservedEvent> {
    events.borrow().iter().find(|e| e.kind == "closed").cloned()
}

fn closed_count(events: &Events) -> usize {
    events
        .borrow()
        .iter()
        .filter(|e| e.kind == "closed")
        .count()
}

/// `a stream above the cap is closed limit_exceeded (observer, sink and warn log)` (rtmp-limits.test.ts:246)
#[tokio::test]
async fn a_stream_above_the_cap_is_closed_limit_exceeded_observer_sink_and_warn_log() {
    run(40000, async {
        let FfSetup { engine, events, _hook } = ffmpeg_setup(&[
            ("maxIngestBitrate", 20000),
            ("ingestBitrateWindowSec", 1),
        ])
        .await;
        spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let closed = wait_for(|| closed_event(&events), 30000, "closed event").await;
        assert_eq!(closed.reason, Some(CloseReason::LimitExceeded));
        let line = wait_for(|| engine.first_closed_log(), 5000, "close log").await;
        assert_match_object(
            &line,
            json!({ "level": "warn", "reason": "limit_exceeded", "detail": "ingest_bitrate", "streamId": "stream-1" }),
        );
        assert!(line["ingestBitrateBps"].as_f64().unwrap() > 20000.0);
        assert_eq!(*engine.sink(0).unwrap().closes.borrow(), [CloseReason::LimitExceeded]);
        engine.stop().await;
    })
    .await;
}

/// `the same stream under the cap stays up past the window` (rtmp-limits.test.ts:257)
#[tokio::test]
async fn the_same_stream_under_the_cap_stays_up_past_the_window() {
    run(60000, async {
        let FfSetup {
            engine,
            events,
            _hook,
        } = ffmpeg_setup(&[
            ("maxIngestBitrate", 50_000_000),
            ("ingestBitrateWindowSec", 1),
        ])
        .await;
        spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let sink = wait_for(|| engine.sink(0), 30000, "sink").await;
        wait_until(|| sink.video.borrow().len() > 3, 30000, "media").await;
        sleep(3500).await; // > 3 windows
        assert_eq!(engine.closed_logs().len(), 0);
        assert_eq!(closed_count(&events), 0);
        assert!(sink.closes.borrow().is_empty());
        engine.stop().await;
    })
    .await;
}

/// `the same stream under a cap ~2.3x its bitrate stays up over a 2 s sliding window, past several windows` (rtmp-limits.test.ts:270)
///
/// The synthetic stream (testsrc 320x240@30 + sine, x264 ultrafast, aac) measures ~210-290 kbit/s per second (~257 kbit/s
/// mean). A 2 s window with a cap ~2.3x that rate runs past several windows, so the incremental bucket eviction (gap < W)
/// is exercised.
#[tokio::test]
async fn the_same_stream_under_a_cap_2_3x_its_bitrate_stays_up_over_a_2_s_sliding_window_past_several_windows()
 {
    run(60000, async {
        let FfSetup {
            engine,
            events,
            _hook,
        } = ffmpeg_setup(&[("maxIngestBitrate", 600_000), ("ingestBitrateWindowSec", 2)]).await;
        spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let sink = wait_for(|| engine.sink(0), 30000, "sink").await;
        wait_until(|| sink.video.borrow().len() > 3, 30000, "media").await;
        sleep(6500).await; // > 3 windows of 2 s
        assert_eq!(engine.closed_logs().len(), 0);
        assert_eq!(closed_count(&events), 0);
        assert!(sink.closes.borrow().is_empty());
        engine.stop().await;
    })
    .await;
}

/// `maxIngestBitrate 0 disables the cap` (rtmp-limits.test.ts:281)
#[tokio::test]
async fn max_ingest_bitrate_0_disables_the_cap() {
    run(60000, async {
        let FfSetup {
            engine,
            events,
            _hook,
        } = ffmpeg_setup(&[("maxIngestBitrate", 0), ("ingestBitrateWindowSec", 1)]).await;
        spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let sink = wait_for(|| engine.sink(0), 30000, "sink").await;
        wait_until(|| sink.video.borrow().len() > 3, 30000, "media").await;
        sleep(3500).await;
        assert_eq!(engine.closed_logs().len(), 0);
        assert_eq!(closed_count(&events), 0);
        engine.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V2 close log line (R10.7)

/// `admitted connection: info line with connectionId, streamId, reason, detail, remoteAddress, durationMs` (rtmp-limits.test.ts:293)
#[tokio::test]
async fn admitted_connection_info_line_with_connection_id_stream_id_reason_detail_remote_address_duration_ms()
 {
    run(5000, async {
        let hook = allowing_hook().await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            ..Default::default()
        })
        .await;
        let a = plain(&engine).await;
        a.handshake().await;
        a.start_publish("k1", "live");
        wait_until(
            || a.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
            10000,
            "publish start",
        )
        .await;
        sleep(50).await;
        a.destroy();
        let line = wait_for(|| engine.first_closed_log(), 10000, "close line").await;
        assert_eq!(line["level"], "info");
        assert_eq!(
            sorted_keys(&line),
            [
                "connectionId",
                "detail",
                "durationMs",
                "level",
                "msg",
                "reason",
                "remoteAddress",
                "streamId",
                "ts"
            ]
        );
        assert_match_object(
            &line,
            json!({ "reason": "disconnected", "streamId": "s1", "remoteAddress": "127.0.0.1" }),
        );
        assert!(line["durationMs"].as_f64().unwrap() >= 40.0);
        engine.stop().await;
    })
    .await;
}

/// `rejected connection: info line with detail and no streamId` (rtmp-limits.test.ts:309)
#[tokio::test]
async fn rejected_connection_info_line_with_detail_and_no_stream_id() {
    run(5000, async {
        let stub = start_stub_hook(|_| StubReply::status(200, &[], r#"{"allow":false}"#)).await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(stub.url.clone()),
            ..Default::default()
        })
        .await;
        let a = plain(&engine).await;
        a.handshake().await;
        a.start_publish("k1", "live");
        let line = wait_for(|| engine.first_closed_log(), 10000, "close line").await;
        assert_match_object(
            &line,
            json!({ "level": "info", "reason": "rejected", "detail": "hook_denied", "remoteAddress": "127.0.0.1" }),
        );
        assert!(line.get("streamId").is_none());
        assert!(line["connectionId"].is_string());
        assert!(line["durationMs"].is_number());
        a.destroy();
        engine.stop().await;
    })
    .await;
}

/// `protocol_error after publish: warn line` (rtmp-limits.test.ts:323)
#[tokio::test]
async fn protocol_error_after_publish_warn_line() {
    run(5000, async {
        let hook = allowing_hook().await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            ..Default::default()
        })
        .await;
        let a = plain(&engine).await;
        a.handshake().await;
        a.start_publish("k1", "live");
        wait_until(
            || a.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
            10000,
            "publish start",
        )
        .await;
        a.send_command(
            1,
            &[
                s("publish"),
                num(0.0),
                neolab_media_engine::rtmp::amf0::Amf0Value::Null,
                s("k1"),
                s("live"),
            ],
        );
        let line = wait_for(|| engine.first_closed_log(), 10000, "close line").await;
        assert_match_object(
            &line,
            json!({ "level": "warn", "reason": "protocol_error", "streamId": "s1" }),
        );
        a.destroy();
        engine.stop().await;
    })
    .await;
}

/// `without a connectionId: debug line with reason, detail and remoteAddress only; absent at level info` (rtmp-limits.test.ts:335)
#[tokio::test]
async fn without_a_connection_id_debug_line_with_reason_detail_and_remote_address_only_absent_at_level_info()
 {
    run(5000, async {
        let engine = start_engine(EngineOptions::default().rtmp("idleTimeoutMs", 200)).await;
        let quiet = start_engine(EngineOptions {
            log_level: Some(LogLevel::Info),
            ..EngineOptions::default().rtmp("idleTimeoutMs", 200)
        })
        .await;
        for e in [&engine, &quiet] {
            let c = plain(e).await;
            c.wait_closed().await;
        }
        let line = wait_for(|| engine.first_closed_log(), 5000, "close line").await;
        assert_eq!(line["level"], "debug");
        assert_eq!(
            sorted_keys(&line),
            ["detail", "level", "msg", "reason", "remoteAddress", "ts"]
        );
        assert_match_object(
            &line,
            json!({ "reason": "timeout", "detail": "idle", "remoteAddress": "127.0.0.1" }),
        );
        sleep(100).await;
        assert!(quiet.lines.borrow().is_empty());
        engine.stop().await;
        quiet.stop().await;
    })
    .await;
}

/// `a protocol error before publish has no connectionId and is not logged above debug` (rtmp-limits.test.ts:350)
#[tokio::test]
async fn a_protocol_error_before_publish_has_no_connection_id_and_is_not_logged_above_debug() {
    run(5000, async {
        let engine = start_engine(EngineOptions::default()).await;
        let a = plain(&engine).await;
        a.send_c0c1(6, None);
        let line = wait_for(|| engine.first_closed_log(), 10000, "close line").await;
        assert_match_object(
            &line,
            json!({ "level": "debug", "reason": "protocol_error" }),
        );
        assert!(line.get("connectionId").is_none());
        assert!(line.get("durationMs").is_none());
        a.destroy();
        engine.stop().await;
    })
    .await;
}
