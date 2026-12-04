//! Translation of `test/rtmp-close.test.ts` (Node engine v0.1.0): V7 close classification, with ffmpeg publishing to an
//! engine whose admission hook is the example hook server (a Node subprocess).

mod helpers;

use helpers::harness::*;
use helpers::hook_server::HookServer;
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::json;

/// `setup()` of the Node test; the hook server is returned so that it lives as long as the engine.
async fn setup() -> (Engine, HookServer) {
    let hook = HookServer::start(HOOK_SECRET, json!({ STREAM_KEY: "stream-1" })).await;
    let engine = start_engine(EngineOptions {
        hook_url: Some(hook.url()),
        ready_on_first_video: true,
        ..Default::default()
    })
    .await;
    (engine, hook)
}

/// `graceful end of the publisher -> unpublished` (rtmp-close.test.ts:20)
#[tokio::test]
async fn graceful_end_of_the_publisher_unpublished() {
    run(40000, async {
        let (engine, _hook) = setup().await;
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &["-t", "3"]);
        let closed = wait_for(|| engine.first_closed_log(), 30000, "close log").await;
        assert_match_object(
            &closed,
            json!({ "reason": "unpublished", "streamId": "stream-1" }),
        );
        assert_eq!(ff.exit().await.code, Some(0));
        let sink = engine.sink(0).unwrap();
        assert_eq!(*sink.closes.borrow(), [CloseReason::Unpublished]);
        assert!(sink.video.borrow().len() > 30);
        // Evidence: the commands ffmpeg sent after publish (debug log, names only).
        let cmds: Vec<serde_json::Value> = engine
            .logs()
            .iter()
            .filter(|l| l["msg"] == "rtmp command")
            .map(|l| l["command"].clone())
            .collect();
        assert!(cmds.contains(&json!("FCUnpublish")));
        assert_eq!(engine.closed_logs().len(), 1);
        engine.stop().await;
    })
    .await;
}

/// `kill -9 of the publisher -> disconnected` (rtmp-close.test.ts:35)
#[tokio::test]
async fn kill_9_of_the_publisher_disconnected() {
    run(40000, async {
        let (engine, _hook) = setup().await;
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let sink = wait_for(|| engine.sink(0), 20000, "sink").await;
        wait_until(|| sink.video.borrow().len() >= 5, 20000, "video").await;
        ff.kill("KILL");
        let closed = wait_for(|| engine.first_closed_log(), 20000, "close log").await;
        assert_match_object(&closed, json!({ "reason": "disconnected" }));
        assert_eq!(*sink.closes.borrow(), [CloseReason::Disconnected]);
        assert_eq!(engine.closed_logs().len(), 1);
        engine.stop().await;
    })
    .await;
}
