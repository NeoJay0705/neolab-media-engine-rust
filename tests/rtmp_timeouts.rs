//! Translation of `test/rtmp-timeouts.test.ts` (Node engine v0.1.0): V6 timeouts (idle, startup, no-media). Real time and
//! the Node timeout values are kept.

mod helpers;

use std::time::{Duration, Instant};

use helpers::harness::*;
use helpers::hook_server::HookServer;
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

async fn setup(rtmp: &[(&'static str, u64)], ready_on_first_video: bool) -> (Engine, HookServer) {
    let hook = HookServer::start(HOOK_SECRET, json!({ STREAM_KEY: "stream-1" })).await;
    let mut o = EngineOptions {
        hook_url: Some(hook.url()),
        ready_on_first_video,
        ..Default::default()
    };
    for (k, v) in rtmp {
        o = o.rtmp(k, *v);
    }
    (start_engine(o).await, hook)
}

/// `(a) idle before publish: silent close, no connectionId` (rtmp-timeouts.test.ts:21)
#[tokio::test]
async fn a_idle_before_publish_silent_close_no_connection_id() {
    run(5000, async {
        let (engine, _hook) = setup(&[("idleTimeoutMs", 300)], false).await;
        let mut sock = TcpStream::connect(("127.0.0.1", engine.port))
            .await
            .unwrap();
        let t0 = Instant::now();
        // `sock.on("close")`: the server closes the connection (EOF or reset)
        let mut buf = [0u8; 64];
        while matches!(sock.read(&mut buf).await, Ok(n) if n > 0) {}
        assert!(t0.elapsed() >= Duration::from_millis(250));
        wait_until(|| !engine.closed_logs().is_empty(), 5000, "close log").await;
        for l in engine.closed_logs() {
            assert!(l.get("connectionId").is_none());
        }
        assert_match_object(
            &engine.first_closed_log().unwrap(),
            json!({ "reason": "timeout", "detail": "idle" }),
        );
        assert_eq!(engine.sinks.borrow().len(), 0);
        engine.stop().await;
    })
    .await;
}

/// `(b) startup timeout: sink never calls ready -> timeout` (rtmp-timeouts.test.ts:34)
#[tokio::test]
async fn b_startup_timeout_sink_never_calls_ready_timeout() {
    run(30000, async {
        let (engine, _hook) = setup(&[("startupTimeoutMs", 600)], false).await;
        let _ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let closed = wait_for(|| engine.first_closed_log(), 20000, "close log").await;
        assert_match_object(
            &closed,
            json!({ "reason": "timeout", "detail": "startup", "streamId": "stream-1" }),
        );
        assert!(closed["connectionId"].is_string());
        assert_eq!(engine.sinks.borrow().len(), 1);
        assert_eq!(
            *engine.sink(0).unwrap().closes.borrow(),
            [CloseReason::Timeout]
        );
        assert!(!engine.sink(0).unwrap().video.borrow().is_empty());
        engine.stop().await;
    })
    .await;
}

/// `(c) no-media timeout: ready on first video, then SIGSTOP the publisher -> timeout` (rtmp-timeouts.test.ts:45)
#[tokio::test]
async fn c_no_media_timeout_ready_on_first_video_then_sigstop_the_publisher_timeout() {
    run(40000, async {
        let (engine, _hook) = setup(
            &[
                ("noMediaTimeoutMs", 1500),
                ("stallTimeoutMs", 700),
                ("startupTimeoutMs", 500),
            ],
            true,
        )
        .await;
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let sink = wait_for(|| engine.sink(0), 20000, "sink").await;
        wait_until(
            || !sink.video.borrow().is_empty(),
            20000,
            "first video (ready)",
        )
        .await;
        let ready_at = Instant::now();
        // Keep streaming well past startupTimeoutMs: only a cancelled startup timer lets the connection survive.
        wait_until(
            || ready_at.elapsed() > Duration::from_millis(700),
            5000,
            "stream past the startup timeout",
        )
        .await;
        assert_eq!(engine.closed_logs().len(), 0);
        assert!(sink.closes.borrow().is_empty());
        assert!(sink.video.borrow().len() > 5);
        ff.kill("STOP");
        let closed = wait_for(|| engine.first_closed_log(), 20000, "close log").await;
        assert_match_object(
            &closed,
            json!({ "reason": "timeout", "detail": "no_media" }),
        );
        assert_eq!(*sink.closes.borrow(), [CloseReason::Timeout]);
        ff.kill("KILL");
        engine.stop().await;
    })
    .await;
}
