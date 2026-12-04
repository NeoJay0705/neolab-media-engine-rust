//! Translation of `test/rtmp-protocol.test.ts` (Node engine v0.1.0): V10 protocol errors and V5 RTMP compatibility (R3.16),
//! with raw RTMP clients against the engine.
//! Expanded `for` loops (as in T4a): `for (const size of [0, 65537])` (line 106) into two functions, `for (const scheme of
//! [772, 8])` (line 217) into two functions, `for (const [name, payload] of cases)` (line 302) into seven functions. The
//! `for (const [type, payload] of [...])` loop at line 117 is inside one test and stays one test (three engines in turn).

mod helpers;

use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::harness::*;
use helpers::hook_server::HookServer;
use helpers::rtmp_client::{
    DEFAULT_C1_VERSION, FlvTag, RawRtmpClient, build_aggregate_payload, build_digest_c1, c1_digest,
};
use helpers::{StubReply, start_stub_hook};
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value as V, encode};
use neolab_media_engine::rtmp::chunk::ChunkWriter;
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::json;

fn s(x: &str) -> V {
    V::String(x.to_string())
}

fn n(x: f64) -> V {
    V::Number(x)
}

async fn engine_and_client(rtmp: &[(&'static str, u64)]) -> (Engine, RawRtmpClient) {
    let mut o = EngineOptions {
        hook_url: Some("http://127.0.0.1:1/hook".into()),
        ..Default::default()
    };
    for (k, v) in rtmp {
        o = o.rtmp(k, *v);
    }
    let engine = start_engine(o).await;
    let client = RawRtmpClient::connect(engine.port).await.unwrap();
    (engine, client)
}

async fn expect_protocol_error(engine: &Engine, client: &RawRtmpClient) {
    let closed = wait_for(|| engine.first_closed_log(), 10000, "close log").await;
    assert_match_object(&closed, json!({ "reason": "protocol_error" }));
    client.wait_closed().await;
    assert_eq!(engine.closed_logs().len(), 1);
    assert_eq!(engine.sinks.borrow().len(), 0);
}

fn publish_cmd(client: &RawRtmpClient, key: &str) {
    client.send_command(1, &[s("publish"), n(0.0), V::Null, s(key), s("live")]);
}

fn create_stream_cmd(client: &RawRtmpClient) {
    client.send_command(0, &[s("createStream"), n(2.0), V::Null]);
}

// ---------------------------------------------------------------- V10 protocol errors

/// `C0 version != 3` (rtmp-protocol.test.ts:30)
#[tokio::test]
async fn c0_version_3() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.send_c0c1(6, None);
        expect_protocol_error(&engine, &client).await;
        engine.stop().await;
    })
    .await;
}

/// `publish before connect` (rtmp-protocol.test.ts:36)
#[tokio::test]
async fn publish_before_connect() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        publish_cmd(&client, "somekey");
        expect_protocol_error(&engine, &client).await;
        engine.stop().await;
    })
    .await;
}

/// `publish before createStream` (rtmp-protocol.test.ts:43)
#[tokio::test]
async fn publish_before_create_stream() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        client.connect_app("live");
        publish_cmd(&client, "somekey");
        expect_protocol_error(&engine, &client).await;
        engine.stop().await;
    })
    .await;
}

/// `second publish` (rtmp-protocol.test.ts:51)
#[tokio::test]
async fn second_publish() {
    run(5000, async {
        let hook = HookServer::start(HOOK_SECRET, json!({ "k1": "id1" })).await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url()),
            ..Default::default()
        })
        .await;
        let client = RawRtmpClient::connect(engine.port).await.unwrap();
        client.handshake().await;
        client.connect_app("live");
        create_stream_cmd(&client);
        publish_cmd(&client, "k1");
        wait_until(
            || client.has_status("NetStream.Publish.Start"),
            10000,
            "publish start",
        )
        .await;
        publish_cmd(&client, "k1");
        let closed = wait_for(|| engine.first_closed_log(), 10000, "close log").await;
        assert_match_object(
            &closed,
            json!({ "reason": "protocol_error", "streamId": "id1" }),
        );
        assert_eq!(
            *engine.sink(0).unwrap().closes.borrow(),
            [CloseReason::ProtocolError]
        );
        client.wait_closed().await;
        engine.stop().await;
    })
    .await;
}

/// `media pipelined right behind publish is held until admission, then delivered` (rtmp-protocol.test.ts:70)
#[tokio::test]
async fn media_pipelined_right_behind_publish_is_held_until_admission_then_delivered() {
    run(5000, async {
        let hook = start_stub_hook(|_| {
            // `setTimeout(() => { res.writeHead(200, …); res.end('{"allow":true,"streamId":"id9"}') }, 300)`
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                sleep(300).await;
                let _ = tx.send(StubReply::json(
                    &json!({ "allow": true, "streamId": "id9" }),
                ));
            });
            StubReply::Later { rx, on_abort: None }
        })
        .await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            ..Default::default()
        })
        .await;
        let client = RawRtmpClient::connect(engine.port).await.unwrap();
        client.handshake().await;
        client.connect_app("live");
        create_stream_cmd(&client);
        // publish and a video message in ONE write
        let w = ChunkWriter::new();
        let mut buf = w
            .write(
                3,
                20,
                1,
                0,
                &encode(&[s("publish"), n(0.0), V::Null, s("k"), s("live")]).unwrap(),
            )
            .unwrap()
            .to_vec();
        buf.extend_from_slice(&w.write(6, 9, 1, 777, &[1, 2, 3]).unwrap());
        client.send_raw(&buf);
        sleep(100).await;
        assert_eq!(engine.sinks.borrow().len(), 0);
        assert_eq!(engine.closed_logs().len(), 0);
        let sink = wait_for(|| engine.sink(0), 10000, "sink").await;
        wait_until(|| sink.video.borrow().len() == 1, 10000, "video").await;
        assert_eq!(sink.video.borrow()[0], frame(777, 3));
        assert_eq!(sink.info.stream_id, "id9");
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `message length > maxMessageBytes` (rtmp-protocol.test.ts:97)
#[tokio::test]
async fn message_length_max_message_bytes() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[("maxMessageBytes", 1024)]).await;
        client.handshake().await;
        client.connect_app("live");
        // fmt 0 header announcing a 2000-byte video message
        client.send_raw(&[0x06, 0, 0, 0, 0, 0x07, 0xd0, 9, 1, 0, 0, 0]);
        expect_protocol_error(&engine, &client).await;
        engine.stop().await;
    })
    .await;
}

async fn peer_set_chunk_size(size: u32) {
    let (engine, client) = engine_and_client(&[]).await;
    client.handshake().await;
    client.set_chunk_size(size);
    expect_protocol_error(&engine, &client).await;
    engine.stop().await;
}

/// `peer Set Chunk Size 0` (rtmp-protocol.test.ts:107, size = 0)
#[tokio::test]
async fn peer_set_chunk_size_0() {
    run(5000, peer_set_chunk_size(0)).await;
}

/// `peer Set Chunk Size 65537` (rtmp-protocol.test.ts:107, size = 65537)
#[tokio::test]
async fn peer_set_chunk_size_65537() {
    run(5000, peer_set_chunk_size(65537)).await;
}

/// `aggregate message and media before admission` (rtmp-protocol.test.ts:115)
#[tokio::test]
async fn aggregate_message_and_media_before_admission() {
    run(5000, async {
        // an aggregate is no longer rejected as such (V5): a truncated one, and one whose media sub-message precedes admission, are
        let cases: [(u8, Vec<u8>); 3] = [
            (22, vec![0; 4]),
            (
                22,
                build_aggregate_payload(&[FlvTag {
                    type_id: 9,
                    ts: 0,
                    payload: vec![0; 4],
                }]),
            ),
            (9, vec![0; 4]),
        ];
        for (type_id, payload) in cases {
            let (engine, client) = engine_and_client(&[]).await;
            client.handshake().await;
            if type_id == 9 {
                client.connect_app("live");
            }
            client.send_message(4, type_id, 1, 0, &payload);
            expect_protocol_error(&engine, &client).await;
            client.destroy();
            engine.stop().await;
        }
    })
    .await;
}

/// `answers connect/createStream and PingRequest` (rtmp-protocol.test.ts:132)
#[tokio::test]
async fn answers_connect_create_stream_and_ping_request() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        client.connect_app("live");
        wait_until(
            || client.messages().iter().filter(|m| m.type_id == 20).count() >= 1,
            10000,
            "connect result",
        )
        .await;
        let types: Vec<u8> = client.messages().iter().map(|m| m.type_id).collect();
        assert_eq!(types[..3], [5, 6, 20]); // Set Chunk Size is consumed by the client's parser
        let result = client
            .messages()
            .iter()
            .find(|m| m.type_id == 20)
            .unwrap()
            .payload
            .clone();
        let includes = |p: &[u8], x: &str| p.windows(x.len()).any(|w| w == x.as_bytes());
        assert!(includes(&result, "NetConnection.Connect.Success"));
        assert!(includes(&result, "FMS/3,0,1,123"));
        client.send_command(0, &[s("releaseStream"), n(2.0), V::Null, s("k")]);
        client.send_command(0, &[s("FCPublish"), n(0.0), V::Null, s("k")]); // txn 0: no reply
        client.send_command(0, &[s("createStream"), n(3.0), V::Null]);
        let mut ping = [0u8; 6];
        ping[0..2].copy_from_slice(&6u16.to_be_bytes());
        ping[2..6].copy_from_slice(&1234u32.to_be_bytes());
        client.send_message(2, 4, 0, 0, &ping);
        wait_until(
            || client.messages().iter().any(|m| m.type_id == 4),
            10000,
            "ping response",
        )
        .await;
        let pong = client
            .messages()
            .iter()
            .find(|m| m.type_id == 4)
            .unwrap()
            .payload
            .clone();
        assert_eq!(
            [
                u32::from(u16::from_be_bytes([pong[0], pong[1]])),
                u32::from_be_bytes([pong[2], pong[3], pong[4], pong[5]])
            ],
            [7, 1234]
        );
        let cmd_results = client.messages().iter().filter(|m| m.type_id == 20).count();
        assert_eq!(cmd_results, 3); // connect, releaseStream, createStream
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `closes a peer that never reads once the write backlog exceeds 256 KiB` (rtmp-protocol.test.ts:156)
#[tokio::test]
async fn closes_a_peer_that_never_reads_once_the_write_backlog_exceeds_256_kib() {
    run(40000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        client.pause(); // never read the replies
        let mut ping = [0u8; 6];
        ping[0..2].copy_from_slice(&6u16.to_be_bytes());
        let w = ChunkWriter::new();
        let one = w.write(2, 4, 0, 0, &ping).unwrap();
        let batch = Bytes::from(one.repeat(5000));
        let deadline = Instant::now() + Duration::from_millis(20000);
        while engine.closed_logs().is_empty() && Instant::now() < deadline {
            if client.destroyed() {
                break;
            }
            if !client.write(batch.clone()) {
                client.drain().await;
            }
            tokio::task::yield_now().await; // `await new Promise((r) => setImmediate(r))`
            sleep(0).await;
        }
        let closed = wait_for(|| engine.first_closed_log(), 10000, "close log").await;
        assert_match_object(
            &closed,
            json!({ "reason": "disconnected", "detail": "write_backpressure" }),
        );
        assert_eq!(engine.closed_logs().len(), 1);
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `sends Acknowledgement when the peer window is crossed` (rtmp-protocol.test.ts:176)
#[tokio::test]
async fn sends_acknowledgement_when_the_peer_window_is_crossed() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        client.send_message(2, 5, 0, 0, &200u32.to_be_bytes());
        client.connect_app("live");
        wait_until(
            || client.messages().iter().any(|m| m.type_id == 3),
            10000,
            "ack",
        )
        .await;
        let m = client
            .messages()
            .into_iter()
            .find(|m| m.type_id == 3)
            .unwrap();
        assert!(
            u32::from_be_bytes([m.payload[0], m.payload[1], m.payload[2], m.payload[3]]) >= 200
        );
        client.destroy();
        engine.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V5 (R3.16)

struct Admitted {
    engine: Engine,
    client: RawRtmpClient,
    _hook: HookServer,
}

async fn admitted(amf3: bool) -> Admitted {
    let hook = HookServer::start(HOOK_SECRET, json!({ "k1": "id1" })).await;
    let engine = start_engine(EngineOptions {
        hook_url: Some(hook.url()),
        ..Default::default()
    })
    .await;
    let client = RawRtmpClient::connect(engine.port).await.unwrap();
    client.handshake().await;
    client.amf3_commands.set(amf3);
    client.start_publish("k1", "live");
    wait_until(
        || client.has_status("NetStream.Publish.Start"),
        10000,
        "publish start",
    )
    .await;
    client.amf3_commands.set(false);
    Admitted {
        engine,
        client,
        _hook: hook,
    }
}

async fn expect_admitted_protocol_error(engine: &Engine, client: &RawRtmpClient) {
    let closed = wait_for(|| engine.first_closed_log(), 10000, "close log").await;
    assert_match_object(
        &closed,
        json!({ "reason": "protocol_error", "streamId": "id1" }),
    );
    client.wait_closed().await;
    assert_eq!(
        *engine.sink(0).unwrap().closes.borrow(),
        [CloseReason::ProtocolError]
    );
}

fn tag(type_id: u8, ts: u32, len: usize) -> FlvTag {
    FlvTag {
        type_id,
        ts,
        payload: vec![1; len],
    }
}

async fn digest_handshake(scheme: usize) {
    let (engine, client) = engine_and_client(&[]).await;
    let r = client.handshake_digest(scheme).await;
    assert!(r.s1);
    assert!(r.s2);
    assert_ne!(r.s1_version, 0);
    client.connect_app("live");
    wait_until(
        || client.has_status("NetConnection.Connect.Success"),
        10000,
        "connect result",
    )
    .await;
    client.destroy();
    engine.stop().await;
}

/// `digest handshake, scheme 772: S1 and S2 digests verify, then connect works` (rtmp-protocol.test.ts:218, scheme = 772)
#[tokio::test]
async fn digest_handshake_scheme_772_s1_and_s2_digests_verify_then_connect_works() {
    run(5000, digest_handshake(772)).await;
}

/// `digest handshake, scheme 8: S1 and S2 digests verify, then connect works` (rtmp-protocol.test.ts:218, scheme = 8)
#[tokio::test]
async fn digest_handshake_scheme_8_s1_and_s2_digests_verify_then_connect_works() {
    run(5000, digest_handshake(8)).await;
}

/// `C1 with version 0 (even with a valid digest) gets the simple echo` (rtmp-protocol.test.ts:229)
#[tokio::test]
async fn c1_with_version_0_even_with_a_valid_digest_gets_the_simple_echo() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        let c1 = build_digest_c1(772, 0);
        assert_eq!(c1[4..8], [0, 0, 0, 0]);
        assert!(c1_digest(&c1, 772).is_some()); // the digest is valid: only the version-0 guard can produce the simple echo
        client.send_c0c1(3, Some(c1.clone()));
        client.wait_handshake(10000).await.unwrap();
        let r = client.hs_reply().unwrap();
        assert_eq!(r[1 + 4..1 + 8], [0, 0, 0, 0]);
        assert_eq!(r[1 + 1536..], c1[..]);
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `C1 with a non-zero version but no valid digest gets the simple echo` (rtmp-protocol.test.ts:241)
#[tokio::test]
async fn c1_with_a_non_zero_version_but_no_valid_digest_gets_the_simple_echo() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        let mut c1 = vec![7u8; 1536];
        c1[4..8].copy_from_slice(&0x8000_0702u32.to_be_bytes());
        client.send_c0c1(3, Some(c1.clone()));
        client.wait_handshake(10000).await.unwrap();
        let r = client.hs_reply().unwrap();
        assert_eq!(r[1 + 4..1 + 8], [0, 0, 0, 0]);
        assert_eq!(r[1 + 1536..], c1[..]);
        client.connect_app("live");
        wait_until(
            || client.has_status("NetConnection.Connect.Success"),
            10000,
            "connect result",
        )
        .await;
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `aggregate sub-messages reach the sink with D15 timestamps (data is ignored)` (rtmp-protocol.test.ts:254)
#[tokio::test]
async fn aggregate_sub_messages_reach_the_sink_with_d15_timestamps_data_is_ignored() {
    run(5000, async {
        let Admitted {
            engine,
            client,
            _hook,
        } = admitted(false).await;
        // first sub-message at 5000: output = aggregateTs + subTs - 5000
        client.send_aggregate(
            1,
            100,
            &[
                tag(9, 5000, 3),
                tag(8, 5010, 4),
                tag(18, 5015, 5),
                tag(15, 5016, 2),
                tag(9, 5040, 6),
            ],
        );
        let sink = engine.sink(0).unwrap();
        wait_until(
            || sink.video.borrow().len() == 2 && sink.audio.borrow().len() == 1,
            10000,
            "aggregate media",
        )
        .await;
        assert_eq!(*sink.video.borrow(), [frame(100, 3), frame(140, 6)]);
        assert_eq!(*sink.audio.borrow(), [frame(110, 4)]);
        assert_eq!(engine.closed_logs().len(), 0);
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `aggregate timestamps: sub-timestamp extension byte, and wrap across 2^32` (rtmp-protocol.test.ts:268)
#[tokio::test]
async fn aggregate_timestamps_sub_timestamp_extension_byte_and_wrap_across_2_32() {
    run(5000, async {
        let Admitted {
            engine,
            client,
            _hook,
        } = admitted(false).await;
        // first sub ts 0x01000000 (extension byte 1): offsets 0 and 30 relative to the aggregate ts
        client.send_aggregate(
            1,
            0xffff_fff0,
            &[
                tag(8, 0x0100_0000, 2),
                tag(8, 0x0100_001e, 2),
                tag(9, 0x0100_0100, 2),
            ],
        );
        // first sub-message later than a following one: negative delta wraps (>>> 0)
        client.send_aggregate(1, 50, &[tag(9, 1000, 1), tag(9, 990, 1)]);
        let sink = engine.sink(0).unwrap();
        wait_until(
            || sink.video.borrow().len() == 3 && sink.audio.borrow().len() == 2,
            10000,
            "aggregates",
        )
        .await;
        let two32 = 1i64 << 32;
        let audio: Vec<i64> = sink
            .audio
            .borrow()
            .iter()
            .map(|a| i64::from(a.ts))
            .collect();
        assert_eq!(audio, [0xffff_fff0, 0xffff_fff0 + 30 - two32]);
        let video: Vec<i64> = sink
            .video
            .borrow()
            .iter()
            .map(|v| i64::from(v.ts))
            .collect();
        assert_eq!(video, [(0xffff_fff0 + 256) % two32, 50, 40]);
        assert_eq!(engine.closed_logs().len(), 0);
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `aggregate: an empty payload is accepted, an empty tag (size 0) is dispatched` (rtmp-protocol.test.ts:281)
#[tokio::test]
async fn aggregate_an_empty_payload_is_accepted_an_empty_tag_size_0_is_dispatched() {
    run(5000, async {
        let Admitted {
            engine,
            client,
            _hook,
        } = admitted(false).await;
        client.send_message(6, 22, 1, 0, &[]);
        client.send_aggregate(1, 7, &[tag(9, 0, 0)]);
        let sink = engine.sink(0).unwrap();
        wait_until(|| sink.video.borrow().len() == 1, 10000, "empty tag").await;
        assert_eq!(sink.video.borrow()[0], frame(7, 0));
        assert_eq!(engine.closed_logs().len(), 0);
        client.destroy();
        engine.stop().await;
    })
    .await;
}

// describe("malformed aggregates -> protocol_error")

fn full_aggregate() -> Vec<u8> {
    build_aggregate_payload(&[tag(9, 0, 8)])
}

async fn malformed_aggregate(payload: Vec<u8>) {
    let Admitted {
        engine,
        client,
        _hook,
    } = admitted(false).await;
    client.send_message(6, 22, 1, 0, &payload);
    expect_admitted_protocol_error(&engine, &client).await;
    client.destroy();
    engine.stop().await;
}

/// `tag header cut short` (rtmp-protocol.test.ts:303, cases[0])
#[tokio::test]
async fn tag_header_cut_short() {
    run(5000, malformed_aggregate(full_aggregate()[..7].to_vec())).await;
}

/// `tag data cut short` (rtmp-protocol.test.ts:303, cases[1])
#[tokio::test]
async fn tag_data_cut_short() {
    run(5000, malformed_aggregate(full_aggregate()[..15].to_vec())).await;
}

/// `previous-tag-size missing` (rtmp-protocol.test.ts:303, cases[2])
#[tokio::test]
async fn previous_tag_size_missing() {
    let full = full_aggregate();
    run(5000, malformed_aggregate(full[..full.len() - 4].to_vec())).await;
}

/// `trailing bytes shorter than a tag header` (rtmp-protocol.test.ts:303, cases[3])
#[tokio::test]
async fn trailing_bytes_shorter_than_a_tag_header() {
    let mut p = full_aggregate();
    p.extend_from_slice(&[0; 5]);
    run(5000, malformed_aggregate(p)).await;
}

/// `nested aggregate` (rtmp-protocol.test.ts:303, cases[4])
#[tokio::test]
async fn nested_aggregate() {
    let p = build_aggregate_payload(&[FlvTag {
        type_id: 22,
        ts: 0,
        payload: build_aggregate_payload(&[tag(9, 0, 2)]),
    }]);
    run(5000, malformed_aggregate(p)).await;
}

/// `command sub-message` (rtmp-protocol.test.ts:303, cases[5])
#[tokio::test]
async fn command_sub_message() {
    let p = build_aggregate_payload(&[FlvTag {
        type_id: 20,
        ts: 0,
        payload: encode(&[s("x"), n(0.0)]).unwrap(),
    }]);
    run(5000, malformed_aggregate(p)).await;
}

/// `unknown sub-message type` (rtmp-protocol.test.ts:303, cases[6])
#[tokio::test]
async fn unknown_sub_message_type() {
    let p = build_aggregate_payload(&[tag(9, 0, 2), tag(1, 0, 4)]);
    run(5000, malformed_aggregate(p)).await;
}

/// `sub-messages before the malformed tag are still delivered, none after` (rtmp-protocol.test.ts:310)
#[tokio::test]
async fn sub_messages_before_the_malformed_tag_are_still_delivered_none_after() {
    run(5000, async {
        let Admitted {
            engine,
            client,
            _hook,
        } = admitted(false).await;
        let mut p = build_aggregate_payload(&[tag(9, 0, 2)]);
        p.extend(build_aggregate_payload(&[tag(22, 0, 1), tag(9, 0, 3)]));
        client.send_message(6, 22, 1, 0, &p);
        expect_admitted_protocol_error(&engine, &client).await;
        assert_eq!(*engine.sink(0).unwrap().video.borrow(), [frame(0, 2)]);
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `AMF3 command (type 17, leading 0): connect, createStream and publish are admitted` (rtmp-protocol.test.ts:318)
#[tokio::test]
async fn amf3_command_type_17_leading_0_connect_create_stream_and_publish_are_admitted() {
    run(5000, async {
        let Admitted {
            engine,
            client,
            _hook,
        } = admitted(true).await;
        assert_eq!(engine.sink(0).unwrap().info.stream_id, "id1");
        assert!(client.has_status("NetConnection.Connect.Success"));
        assert!(client.messages().iter().filter(|m| m.type_id == 20).count() >= 3); // connect, createStream, onStatus
        assert_eq!(engine.closed_logs().len(), 0);
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `type 17 with a non-zero first byte -> protocol_error` (rtmp-protocol.test.ts:326)
#[tokio::test]
async fn type_17_with_a_non_zero_first_byte_protocol_error() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        let mut o = Amf0Object::new();
        o.insert("app", s("live"));
        let mut p = vec![3u8];
        p.extend(encode(&[s("connect"), n(1.0), V::Object(o)]).unwrap());
        client.send_message(3, 17, 0, 0, &p);
        expect_protocol_error(&engine, &client).await;
        client.destroy();
        engine.stop().await;
    })
    .await;
}

/// `type 17 with an empty payload -> protocol_error` (rtmp-protocol.test.ts:333)
#[tokio::test]
async fn type_17_with_an_empty_payload_protocol_error() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        client.send_message(3, 17, 0, 0, &[]);
        expect_protocol_error(&engine, &client).await;
        client.destroy();
        engine.stop().await;
    })
    .await;
}

fn meta() -> [V; 3] {
    let mut o = Amf0Object::new();
    o.insert("width", n(1.0));
    [s("@setDataFrame"), s("onMetaData"), V::Object(o)]
}

/// `type 15 (AMF3 data) is ignored, also before admission` (rtmp-protocol.test.ts:340)
#[tokio::test]
async fn type_15_amf3_data_is_ignored_also_before_admission() {
    run(5000, async {
        let (engine, client) = engine_and_client(&[]).await;
        client.handshake().await;
        client.send_data3(0, &meta());
        client.connect_app("live");
        wait_until(
            || client.has_status("NetConnection.Connect.Success"),
            10000,
            "connect result",
        )
        .await;
        assert_eq!(engine.closed_logs().len(), 0);
        let adm = admitted(false).await;
        adm.client.send_data3(1, &meta());
        adm.client.send_message(6, 9, 1, 5, &[0; 3]);
        wait_until(
            || adm.engine.sink(0).unwrap().video.borrow().len() == 1,
            10000,
            "video after type 15",
        )
        .await;
        assert_eq!(adm.engine.closed_logs().len(), 0);
        assert_eq!(adm.engine.sink(0).unwrap().video.borrow()[0], frame(5, 3));
        client.destroy();
        adm.client.destroy();
        adm.engine.stop().await;
        engine.stop().await;
    })
    .await;
}

#[allow(dead_code)]
const _: u32 = DEFAULT_C1_VERSION;
