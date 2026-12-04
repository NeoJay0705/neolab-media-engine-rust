//! Translation of `test/admission.test.ts` (Node engine v0.1.0, `$NODE_ENGINE_DIR`): the admission flow of the RTMP
//! connection against the stub hook, the example hook server (a Node subprocess) and ffmpeg publishing.
//! Not translated: line 141, "example hook server answers 401 …" (it tests the Node example server, not the engine).
//! The `for (const c of denyCases)` loop at line 53 is expanded into seven functions, one per case.
//! Real time and the Node timeouts are kept; a Node `it(…, timeoutMs)` timeout is the argument of `run`.

mod helpers;

use helpers::harness::*;
use helpers::hook_server::HookServer;
use helpers::rtmp_client::{RawRtmpClient, amf_to_json};
use helpers::{StubReply, closed_port_url, start_stub_hook};
use neolab_media_engine::admission::hook::{HookDenyDetail, HookRequest, HookResult, call_hook};
use neolab_media_engine::config::HookConfig;
use serde_json::json;

fn is_uuid(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    p.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(&p).all(|(n, x)| {
            x.len() == *n
                && x.chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
}

/// `json(res, status, body)` of the Node test.
fn json_reply(status: u16, body: &str) -> StubReply {
    StubReply::status(status, &[("content-type", "application/json")], body)
}

/// One element of `denyCases`: `name -> rejected, publish fails, sink never created`.
async fn deny_case(
    stub: Option<helpers::Stub>,
    url: String,
    timeout_ms: Option<u64>,
    detail: &str,
) {
    let engine = start_engine(EngineOptions {
        hook_url: Some(url),
        hook_timeout_ms: timeout_ms,
        ..Default::default()
    })
    .await;
    let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
    let closed = wait_for(
        || engine.first_closed_log(),
        20000,
        "connection closed line",
    )
    .await;
    assert_match_object(&closed, json!({ "reason": "rejected", "detail": detail }));
    assert!(closed["connectionId"].is_string());
    let exit = ff.exit().await;
    assert!(exit.code != Some(0));
    assert_eq!(engine.sinks.borrow().len(), 0);
    assert_eq!(engine.closed_logs().len(), 1);
    assert!(engine.lines_lack(STREAM_KEY));
    assert!(engine.lines_lack(HOOK_SECRET));
    engine.stop().await;
    drop(stub);
}

async fn stub_case(reply: impl Fn() -> StubReply + 'static) -> (helpers::Stub, String) {
    let stub = start_stub_hook(move |_| reply()).await;
    let url = stub.url.clone();
    (stub, url)
}

/// `allow:false -> rejected, publish fails, sink never created` (admission.test.ts:54, denyCases[0])
#[tokio::test]
async fn allow_false_rejected_publish_fails_sink_never_created() {
    run(30000, async {
        let (stub, url) = stub_case(|| json_reply(200, r#"{"allow":false}"#)).await;
        deny_case(Some(stub), url, None, "hook_denied").await;
    })
    .await;
}

/// `unreachable (closed port) -> rejected, publish fails, sink never created` (admission.test.ts:54, denyCases[1])
#[tokio::test]
async fn unreachable_closed_port_rejected_publish_fails_sink_never_created() {
    run(30000, async {
        deny_case(None, closed_port_url(), None, "hook_unreachable").await;
    })
    .await;
}

/// `timeout (never answers) -> rejected, publish fails, sink never created` (admission.test.ts:54, denyCases[2])
#[tokio::test]
async fn timeout_never_answers_rejected_publish_fails_sink_never_created() {
    run(30000, async {
        let stub = start_stub_hook(|_| StubReply::Hang).await;
        let url = stub.url.clone();
        deny_case(Some(stub), url, Some(300), "hook_timeout").await;
    })
    .await;
}

/// `non-200 -> rejected, publish fails, sink never created` (admission.test.ts:54, denyCases[3])
#[tokio::test]
async fn non_200_rejected_publish_fails_sink_never_created() {
    run(30000, async {
        let (stub, url) = stub_case(|| json_reply(500, r#"{"allow":true,"streamId":"s1"}"#)).await;
        deny_case(Some(stub), url, None, "hook_status").await;
    })
    .await;
}

/// `invalid JSON -> rejected, publish fails, sink never created` (admission.test.ts:54, denyCases[4])
#[tokio::test]
async fn invalid_json_rejected_publish_fails_sink_never_created() {
    run(30000, async {
        let (stub, url) = stub_case(|| json_reply(200, "not json{")).await;
        deny_case(Some(stub), url, None, "hook_invalid").await;
    })
    .await;
}

/// `missing streamId -> rejected, publish fails, sink never created` (admission.test.ts:54, denyCases[5])
#[tokio::test]
async fn missing_stream_id_rejected_publish_fails_sink_never_created() {
    run(30000, async {
        let (stub, url) = stub_case(|| json_reply(200, r#"{"allow":true}"#)).await;
        deny_case(Some(stub), url, None, "hook_invalid").await;
    })
    .await;
}

/// `invalid transcode ladder (P9: fail closed) -> rejected, publish fails, sink never created` (admission.test.ts:54, denyCases[6])
#[tokio::test]
async fn invalid_transcode_ladder_p9_fail_closed_rejected_publish_fails_sink_never_created() {
    run(30000, async {
        let (stub, url) = stub_case(|| {
            json_reply(
                200,
                r#"{"allow":true,"streamId":"s1","transcode":[{"p":1}]}"#,
            )
        })
        .await;
        deny_case(Some(stub), url, None, "hook_invalid").await;
    })
    .await;
}

/// `a denied publish sends onStatus NetStream.Publish.BadName to the client` (admission.test.ts:73)
#[tokio::test]
async fn a_denied_publish_sends_on_status_net_stream_publish_bad_name_to_the_client() {
    run(5000, async {
        let stub = start_stub_hook(|_| json_reply(200, r#"{"allow":false}"#)).await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(stub.url.clone()),
            ..Default::default()
        })
        .await;
        let client = RawRtmpClient::connect(engine.port).await.unwrap();
        client.handshake().await;
        client.connect_app("live");
        use neolab_media_engine::rtmp::amf0::Amf0Value as V;
        let s = |x: &str| V::String(x.to_string());
        client.send_command(0, &[s("createStream"), V::Number(2.0), V::Null]);
        client.send_command(
            1,
            &[
                s("publish"),
                V::Number(0.0),
                V::Null,
                s("somekey"),
                s("live"),
            ],
        );
        let status = wait_for(|| client.on_status(), 10000, "onStatus").await;
        assert_match_object(
            &amf_to_json(&status),
            json!({ "level": "error", "code": "NetStream.Publish.BadName" }),
        );
        client.wait_closed().await;
        assert_match_object(
            &engine.first_closed_log().unwrap(),
            json!({ "reason": "rejected", "detail": "hook_denied" }),
        );
        assert_eq!(engine.sinks.borrow().len(), 0);
        engine.stop().await;
        drop(stub);
    })
    .await;
}

/// `allow path via the example hook server: sink gets audio+video; hook request is complete` (admission.test.ts:102)
#[tokio::test]
async fn allow_path_via_the_example_hook_server_sink_gets_audio_video_hook_request_is_complete() {
    run(40000, async {
        let hook = HookServer::start(HOOK_SECRET, json!({ STREAM_KEY: "stream-42" })).await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(format!("http://127.0.0.1:{}/admit", hook.port)),
            ..Default::default()
        })
        .await;
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);

        let sink = wait_for(|| engine.sink(0), 20000, "sink").await;
        wait_until(
            || sink.audio.borrow().len() > 3 && sink.video.borrow().len() > 3,
            20000,
            "media",
        )
        .await;
        assert_eq!(sink.info.stream_id, "stream-42");
        assert_eq!(sink.info.app, "live");
        assert!(sink.audio.borrow()[0].len > 0);
        // timestamps are absolute and non-decreasing per track
        for t in [&sink.audio, &sink.video] {
            let t = t.borrow();
            for i in 1..t.len() {
                assert!(t[i].ts >= t[i - 1].ts);
            }
        }

        let seen = hook.seen();
        assert_eq!(seen.len(), 1);
        let h = &seen[0]["headers"];
        assert_eq!(h["authorization"], json!(format!("Bearer {HOOK_SECRET}")));
        assert_eq!(h["content-type"], json!("application/json"));
        let b = &seen[0]["body"];
        let mut keys: Vec<&String> = b.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["app", "bootId", "connectionId", "nodeId", "remoteAddress", "streamKey"]
        );
        assert!(is_uuid(b["connectionId"].as_str().unwrap()));
        assert_eq!(b["connectionId"], json!(sink.info.connection_id));
        assert_match_object(
            b,
            json!({ "nodeId": "node-test", "bootId": "boot-test", "app": "live", "streamKey": STREAM_KEY, "remoteAddress": "127.0.0.1" }),
        );

        ff.kill("KILL");
        wait_for(|| engine.first_closed_log(), 20000, "close").await;
        assert!(engine.lines_lack(STREAM_KEY));
        assert!(engine.lines_lack(HOOK_SECRET));
        engine.stop().await;
        drop(hook);
    })
    .await;
}

fn hook_cfg(url: &str) -> HookConfig {
    HookConfig {
        url: url.to_string(),
        secret: "s".into(),
        timeout_ms: 2000,
        max_concurrent: 100,
    }
}

/// `does not follow redirects` (admission.test.ts:156)
#[tokio::test]
async fn does_not_follow_redirects() {
    run(5000, async {
        let target = start_stub_hook(|_| json_reply(200, r#"{"allow":true,"streamId":"x"}"#)).await;
        let target_url = target.url.clone();
        let redirector =
            start_stub_hook(move |_| StubReply::status(302, &[("location", &target_url)], ""))
                .await;
        let r = call_hook(
            &hook_cfg(&redirector.url),
            &HookRequest {
                connection_id: "c".into(),
                node_id: "n".into(),
                boot_id: "b".into(),
                app: "live".into(),
                stream_key: "k".into(),
                remote_address: "127.0.0.1".into(),
            },
            None,
        )
        .await;
        assert_eq!(
            r,
            HookResult::Denied {
                detail: HookDenyDetail::HookStatus
            }
        );
        assert_eq!(target.requests.borrow().len(), 0);
    })
    .await;
}

/// `accepts transcode: []` (admission.test.ts:172)
#[tokio::test]
async fn accepts_transcode_empty() {
    run(5000, async {
        let s =
            start_stub_hook(|_| json_reply(200, r#"{"allow":true,"streamId":"x","transcode":[]}"#))
                .await;
        let r = call_hook(
            &hook_cfg(&s.url),
            &HookRequest {
                connection_id: "c".into(),
                node_id: "n".into(),
                boot_id: "b".into(),
                app: "live".into(),
                stream_key: "k".into(),
                remote_address: "r".into(),
            },
            None,
        )
        .await;
        assert_eq!(
            r,
            HookResult::Allowed {
                stream_id: "x".into(),
                transcode: vec![],
                record: false
            }
        );
    })
    .await;
}
