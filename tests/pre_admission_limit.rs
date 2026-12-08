//! Review-closeout R3.1 / D1: until a publish is admitted a connection holds at most
//! `min(65536, rtmp.maxMessageBytes)` bytes of incomplete RTMP messages (a longer message closes it as a protocol
//! error); after admission the existing limits apply (message <= `maxMessageBytes`, incomplete <= 2 x that).

mod helpers;

use helpers::harness::*;
use helpers::rtmp_client::RawRtmpClient;
use helpers::{StubReply, start_stub_hook};
use neolab_media_engine::rtmp::amf0::{Amf0Value as V, encode};
use neolab_media_engine::rtmp::chunk::ChunkWriter;
use neolab_media_engine::rtmp::connection::PRE_ADMISSION_LIMIT;
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::json;

const MEDIA_CSID_A: u8 = 4;
const MEDIA_CSID_B: u8 = 5;

fn s(x: &str) -> V {
    V::String(x.to_string())
}

fn allow_reply() -> StubReply {
    StubReply::json(&json!({ "allow": true, "streamId": "s1" }))
}

async fn engine_with(rtmp: &[(&'static str, u64)]) -> (Engine, helpers::Stub) {
    let hook = start_stub_hook(|_| allow_reply()).await;
    let mut o = EngineOptions {
        hook_url: Some(hook.url.clone()),
        ..Default::default()
    };
    for (k, v) in rtmp {
        o = o.rtmp(k, *v);
    }
    (start_engine(o).await, hook)
}

/// Handshake and connect (no publish yet).
async fn connected(engine: &Engine) -> RawRtmpClient {
    let c = RawRtmpClient::connect(engine.port).await.unwrap();
    c.handshake().await;
    c.connect_app("live");
    wait_until(
        || c.has_status("NetConnection.Connect.Success"),
        10000,
        "connect result",
    )
    .await;
    c
}

/// fmt 0 header of a video message (`csid` < 64, timestamp 0, stream 1).
fn fmt0_header(csid: u8, len: usize, type_id: u8) -> Vec<u8> {
    let l = (len as u32).to_be_bytes();
    vec![csid & 0x3f, 0, 0, 0, l[1], l[2], l[3], type_id, 1, 0, 0, 0]
}

/// The first `sent` bytes of a `len`-byte message split in chunks of `chunk` bytes (the rest is never sent).
fn partial_message(csid: u8, type_id: u8, len: usize, sent: usize, chunk: usize) -> Vec<u8> {
    let mut out = fmt0_header(csid, len, type_id);
    let mut left = sent;
    let mut first = true;
    while left > 0 {
        if !first {
            out.push(0xc0 | (csid & 0x3f));
        }
        first = false;
        let n = left.min(chunk);
        out.extend(std::iter::repeat_n(0xabu8, n));
        left -= n;
    }
    out
}

async fn expect_pre_admission_protocol_error(engine: &Engine, client: &RawRtmpClient) {
    let closed = wait_for(|| engine.first_closed_log(), 10000, "close log").await;
    assert_match_object(&closed, json!({ "reason": "protocol_error" }));
    client.wait_closed().await;
    assert_eq!(engine.closed_logs().len(), 1);
    assert_eq!(engine.sinks.borrow().len(), 0);
}

#[test]
fn the_constant_is_64_kib() {
    assert_eq!(PRE_ADMISSION_LIMIT, 65536);
}

/// (a) a declared length of 65537 closes the connection before publish
#[tokio::test]
async fn before_publish_a_message_of_65537_bytes_closes_as_protocol_error() {
    run(10000, async {
        let (engine, hook) = engine_with(&[]).await;
        let client = connected(&engine).await;
        client.send_raw(&fmt0_header(6, 65537, 9));
        expect_pre_admission_protocol_error(&engine, &client).await;
        client.destroy();
        engine.stop().await;
        hook.close();
    })
    .await;
}

/// (a, boundary) a declared length of 65536 is accepted before publish
#[tokio::test]
async fn before_publish_a_message_of_65536_bytes_is_accepted() {
    run(10000, async {
        let (engine, hook) = engine_with(&[]).await;
        let client = connected(&engine).await;
        client.send_raw(&partial_message(6, 9, 65536, 65536 - 128, 128));
        sleep(200).await;
        assert_eq!(engine.closed_logs().len(), 0);
        assert!(!client.closed());
        client.destroy();
        engine.stop().await;
        hook.close();
    })
    .await;
}

/// (b) incomplete-message bytes across chunk streams never exceed 65536 before publish
#[tokio::test]
async fn before_publish_incomplete_message_bytes_never_exceed_65536() {
    run(10000, async {
        let (engine, hook) = engine_with(&[]).await;
        let client = connected(&engine).await;
        client.set_chunk_size(40000);
        // 40000 incomplete bytes on chunk stream 4: within the limit
        client.send_raw(&partial_message(MEDIA_CSID_A, 9, 50000, 40000, 40000));
        sleep(200).await;
        assert_eq!(engine.closed_logs().len(), 0);
        assert!(!client.closed());
        // another 40000 on chunk stream 5: 80000 > 65536
        client.send_raw(&partial_message(MEDIA_CSID_B, 9, 50000, 40000, 40000));
        expect_pre_admission_protocol_error(&engine, &client).await;
        client.destroy();
        engine.stop().await;
        hook.close();
    })
    .await;
}

/// (c) a publish followed in the same write by a video message above 64 KiB is admitted and the message passes
#[tokio::test]
async fn publish_pipelined_with_a_large_video_message_is_admitted_and_the_message_passes() {
    run(10000, async {
        let hook = start_stub_hook(|_| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                sleep(200).await;
                let _ = tx.send(allow_reply());
            });
            StubReply::Later { rx, on_abort: None }
        })
        .await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            ..Default::default()
        })
        .await;
        let client = connected(&engine).await;
        client.send_command(0, &[s("createStream"), V::Number(2.0), V::Null]);
        let w = ChunkWriter::new();
        let mut buf = w
            .write(
                3,
                20,
                1,
                0,
                &encode(&[s("publish"), V::Number(0.0), V::Null, s("k"), s("live")]).unwrap(),
            )
            .unwrap()
            .to_vec();
        // AVC keyframe tag header (frame type 1, codec 7, NALU packet) + filler: 70000 > 65536 bytes
        let mut video = vec![0x17, 1, 0, 0, 0];
        video.resize(70000, 0x55);
        buf.extend_from_slice(&w.write(6, 9, 1, 777, &video).unwrap());
        client.send_raw(&buf);
        sleep(100).await;
        assert_eq!(engine.sinks.borrow().len(), 0); // still in the hook
        assert_eq!(engine.closed_logs().len(), 0);
        let sink = wait_for(|| engine.sink(0), 10000, "sink").await;
        wait_until(|| sink.video.borrow().len() == 1, 10000, "video").await;
        assert_eq!(sink.video.borrow()[0], frame(777, 70000));
        assert_eq!(engine.closed_logs().len(), 0);
        assert!(!client.closed());
        client.destroy();
        engine.stop().await;
        hook.close();
    })
    .await;
}

/// (d) after admission a message of maxMessageBytes passes and maxMessageBytes + 1 closes
#[tokio::test]
async fn after_admission_max_message_bytes_passes_and_one_more_closes() {
    run(20000, async {
        const MAX: usize = 200_000;
        let (engine, hook) = engine_with(&[("maxMessageBytes", MAX as u64)]).await;
        let client = RawRtmpClient::connect(engine.port).await.unwrap();
        client.handshake().await;
        client.start_publish("k", "live");
        wait_until(
            || client.has_status("NetStream.Publish.Start"),
            10000,
            "publish start",
        )
        .await;
        let sink = engine.sink(0).unwrap();
        client.send_message(6, 9, 1, 10, &vec![0x55; MAX]);
        wait_until(|| sink.video.borrow().len() == 1, 10000, "video").await;
        assert_eq!(sink.video.borrow()[0], frame(10, MAX));
        assert_eq!(engine.closed_logs().len(), 0);
        client.send_message(6, 9, 1, 20, &vec![0x55; MAX + 1]);
        let closed = wait_for(|| engine.first_closed_log(), 10000, "close log").await;
        assert_match_object(
            &closed,
            json!({ "reason": "protocol_error", "streamId": "s1" }),
        );
        client.wait_closed().await;
        assert_eq!(sink.video.borrow().len(), 1);
        assert_eq!(*sink.closes.borrow(), [CloseReason::ProtocolError]);
        client.destroy();
        engine.stop().await;
        hook.close();
    })
    .await;
}

/// (e) with maxMessageBytes below 65536 the pre-admission limit is maxMessageBytes
#[tokio::test]
async fn pre_admission_limit_is_max_message_bytes_when_below_65536() {
    run(20000, async {
        const MAX: usize = 40000;
        let (engine, hook) = engine_with(&[("maxMessageBytes", MAX as u64)]).await;

        // a message of exactly MAX is accepted (incomplete: 39872 bytes committed)
        let a = connected(&engine).await;
        a.send_raw(&partial_message(6, 9, MAX, MAX - 128, 128));
        sleep(200).await;
        assert_eq!(engine.closed_logs().len(), 0);
        assert!(!a.closed());

        // MAX + 1 closes (also below 65536)
        let b = connected(&engine).await;
        b.send_raw(&fmt0_header(6, MAX + 1, 9));
        b.wait_closed().await;
        assert_eq!(engine.closed_logs().len(), 1);
        assert_match_object(
            &engine.first_closed_log().unwrap(),
            json!({ "reason": "protocol_error" }),
        );

        // two incomplete messages of 30000 bytes (60000 < 65536 and < 2 x MAX) exceed MAX
        let c = connected(&engine).await;
        c.set_chunk_size(30000);
        c.send_raw(&partial_message(MEDIA_CSID_A, 9, 35000, 30000, 30000));
        sleep(200).await;
        assert_eq!(engine.closed_logs().len(), 1);
        c.send_raw(&partial_message(MEDIA_CSID_B, 9, 35000, 30000, 30000));
        c.wait_closed().await;
        assert_eq!(engine.closed_logs().len(), 2);
        assert_eq!(engine.sinks.borrow().len(), 0);

        a.destroy();
        b.destroy();
        c.destroy();
        engine.stop().await;
        hook.close();
    })
    .await;
}
