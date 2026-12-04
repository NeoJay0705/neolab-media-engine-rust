//! Translation of two cases of `test/transcode-capacity.test.ts` of the Node engine (v0.1.0, 24 `it` cases): the M1 cases at
//! lines 128 and 140 (`encoder: none`). The other 22 need the transcoder (M3). 2 Rust tests, no templated title.
//!
//! The in-process stack of `startFull` is the RTMP server with the example hook server (a Node subprocess, as in the other RTMP
//! tests), `createTranscodeRuntime(config.transcode).capacity` (`create_transcode_capacity`) and the engine metrics with the
//! transcode source. Not ported: the HTTP server, store and media pipeline of `startFull` (nothing of these two cases reads
//! them), and the `FakeTranscoder` (encoder none never creates one). The `connections` gauge reads 0 (not asserted).

mod helpers;

use std::rc::Rc;

use helpers::harness::{EngineOptions, HOOK_SECRET, start_engine, wait_until};
use helpers::hook_server::HookServer;
use helpers::in_local;
use helpers::prom::parse_prom;
use helpers::rtmp_client::RawRtmpClient;
use neolab_media_engine::control::server::DrainMode;
use neolab_media_engine::metrics::engine::{
    EngineMetricSources, TranscodeSource, create_engine_metrics,
};
use serde_json::{Value, json};

fn e(height: u64) -> Value {
    json!({"height": height, "bitrate": 1_000_000, "maxFrameRate": 30})
}

/// Hook allow file: one stream key per scenario.
fn keys() -> Value {
    json!({
        "plain": "s-plain",
        "ladder2": {"streamId": "s-ladder2", "transcode": [e(480), e(360)]},
        "ladder3": {"streamId": "s-ladder3", "transcode": [e(720), e(480), e(360)]},
    })
}

/// Connects and publishes `key`; resolves when the engine answered the publish (admitted or rejected).
async fn connect(port: u16, key: &str) -> RawRtmpClient {
    let c = RawRtmpClient::connect(port).await.unwrap();
    c.handshake().await;
    c.start_publish(key, "live");
    wait_until(|| c.on_status().is_some(), 5000, "publish status").await;
    c
}

/// `V9 T1 (D20, R4.8)` / encoder none means limit 0: every non-empty ladder is rejected; a stream without a ladder is admitted (test/transcode-capacity.test.ts:128)
#[tokio::test]
async fn encoder_none_means_limit_0_every_non_empty_ladder_is_rejected_a_stream_without_a_ladder_is_admitted()
 {
    in_local(async {
        let hook = HookServer::start(HOOK_SECRET, keys()).await;
        let seen = Rc::new(std::cell::RefCell::new(None));
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url()),
            transcode: Some(json!({})),
            with_capacity: true,
            on_admission: Some({
                // `onAdmission: metrics.admission`: the metrics object is created once the capacity exists
                let seen = Rc::clone(&seen);
                Rc::new(move |r, s| {
                    if let Some(m) = seen.borrow().as_ref() {
                        let m: &neolab_media_engine::metrics::engine::EngineMetrics = m;
                        m.admission(r, s);
                    }
                })
            }),
            ..Default::default()
        })
        .await;
        let capacity = engine.capacity.clone().unwrap();
        let metrics = {
            let c = Rc::clone(&capacity);
            let (c1, c2) = (Rc::clone(&c), c);
            create_engine_metrics(EngineMetricSources {
                connections: Box::new(|| 0.0),
                drain_mode: Box::new(|| DrainMode::None),
                subscriptions: Box::new(Vec::new),
                max_streams: None,
                transcode: Some(TranscodeSource {
                    in_use: Box::new(move || c1.in_use() as f64),
                    limit: Box::new(move || c2.limit() as f64),
                }),
                recording: None,
            })
        };
        *seen.borrow_mut() = Some(metrics);
        let scrape = || {
            let m = seen.borrow();
            parse_prom(&m.as_ref().unwrap().registry.render().unwrap()).unwrap()
        };
        assert_eq!(capacity.limit(), 0);
        assert_eq!(
            scrape().get("engine_transcode_encoders_limit", &[]),
            Some(0.0)
        );
        let c = connect(engine.port, "ladder2").await;
        assert_eq!(
            c.on_status_code().as_deref(),
            Some("NetStream.Publish.BadName")
        );
        assert_eq!(
            scrape().get(
                "engine_admissions_total",
                &[("result", "transcode_capacity")]
            ),
            Some(1.0)
        );
        drop(c);
        let ok = connect(engine.port, "plain").await;
        assert_eq!(
            ok.on_status_code().as_deref(),
            Some("NetStream.Publish.Start")
        );
        drop(ok);
        engine.stop().await;
    })
    .await;
}

/// `V9 T1 (D20, R4.8)` / maxEncoders is ignored for encoder none (limit stays 0) (test/transcode-capacity.test.ts:140)
#[tokio::test]
async fn max_encoders_is_ignored_for_encoder_none_limit_stays_0() {
    in_local(async {
        let hook = HookServer::start(HOOK_SECRET, keys()).await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url()),
            transcode: Some(json!({"encoder": "none", "maxEncoders": 4})),
            with_capacity: true,
            ..Default::default()
        })
        .await;
        assert_eq!(engine.capacity.clone().unwrap().limit(), 0);
        engine.stop().await;
    })
    .await;
}
