//! Translation of `test/rtmp-proxy.test.ts` (Node engine v0.1.0): V7 PROXY protocol on the RTMP and RTMPS listeners
//! (R3.9, R4.2). 13 `it` blocks, 25 cases (7 headers x 2 listeners + 11). Real time and the Node timeouts are kept
//! (vitest default 5000 ms per test).

mod helpers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use helpers::harness::*;
use helpers::proxy::{v1, v2_inet_default, v2_inet6, v2_local, v2_raw, v2_unspec};
use helpers::rtmp_client::RawRtmpClient;
use helpers::{Stub, StubReply, start_stub_hook};
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, encode};
use neolab_media_engine::rtmp::chunk::ChunkWriter;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `setup(opts)`: a stub hook that allows every publish, and the engine on it.
async fn setup(opts: EngineOptions) -> (Engine, Stub) {
    let hook =
        start_stub_hook(|_| StubReply::json(&json!({ "allow": true, "streamId": "s1" }))).await;
    let engine = start_engine(EngineOptions {
        hook_url: Some(hook.url.clone()),
        ..opts
    })
    .await;
    (engine, hook)
}

fn rtmp_proxy() -> EngineOptions {
    EngineOptions::default().rtmp("proxyProtocol", true)
}

fn rtmps_proxy() -> EngineOptions {
    EngineOptions {
        rtmps_proxy_protocol: true,
        ..Default::default()
    }
}

/// `Buffer.concat([...])`
fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// `C0C1`: version 3 and a C1 of 1536 bytes of 7.
fn c0c1() -> Vec<u8> {
    let mut b = vec![3u8];
    b.extend(std::iter::repeat_n(7u8, 1536));
    b
}

fn request_count(hook: &Stub) -> usize {
    hook.requests.borrow().len()
}

/// `JSON.parse(hook.requests[0].body).remoteAddress`
fn hook_remote_address(hook: &Stub) -> String {
    let body = hook.requests.borrow()[0].body.clone();
    serde_json::from_str::<Value>(&body).unwrap()["remoteAddress"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn wait_hook_request(hook: &Stub) {
    wait_until(|| request_count(hook) > 0, 10000, "hook request").await;
}

/// The hook's remoteAddress after a publish through a (plain RTMP) client whose header and first RTMP bytes go in ONE write.
async fn plain_publish(engine: &Engine, hook: &Stub, header: &[u8]) -> (RawRtmpClient, String) {
    let c = RawRtmpClient::connect(engine.port).await.unwrap();
    c.send_raw(&concat(&[header, &c0c1()]));
    c.wait_handshake(10000).await.unwrap();
    c.start_publish("k1", "live");
    wait_hook_request(hook).await;
    wait_until(
        || c.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
        10000,
        "publish start",
    )
    .await;
    (c, hook_remote_address(hook))
}

async fn tls_publish(
    engine: &Engine,
    hook: &Stub,
    header: &[u8],
    split_prefix: bool,
) -> (RawRtmpClient, String) {
    let c = RawRtmpClient::connect_tls_with(
        engine.tls_port.unwrap(),
        Some(header.to_vec()),
        split_prefix,
    )
    .await
    .unwrap();
    c.send_c0c1(3, None);
    c.wait_handshake(10000).await.unwrap();
    c.start_publish("k1", "live");
    wait_hook_request(hook).await;
    wait_until(
        || c.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
        10000,
        "publish start",
    )
    .await;
    (c, hook_remote_address(hook))
}

/// The cases of the Node test: `[name, header, expected]`.
fn cases() -> Vec<(&'static str, Vec<u8>, &'static str)> {
    vec![
        (
            "v1 TCP4",
            v1("PROXY TCP4 203.0.113.7 10.0.0.1 56324 1935"),
            "203.0.113.7",
        ),
        (
            "v1 TCP6",
            v1("PROXY TCP6 2001:db8::1 ::1 56324 1935"),
            "2001:db8::1",
        ),
        (
            "v1 UNKNOWN -> peer address",
            v1("PROXY UNKNOWN"),
            "127.0.0.1",
        ),
        (
            "v2 INET + TLV",
            v2_inet_default("198.51.100.9"),
            "198.51.100.9",
        ),
        (
            "v2 INET6 + TLV",
            v2_inet6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x42]),
            "2001:db8::42",
        ),
        (
            "v2 LOCAL + TLV -> peer address",
            v2_local(true),
            "127.0.0.1",
        ),
        ("v2 UNSPEC + TLV -> peer address", v2_unspec(), "127.0.0.1"),
    ]
}

fn case(i: usize) -> (&'static str, Vec<u8>, &'static str) {
    cases().remove(i)
}

/// One case of "V7 PROXY on RTMP".
async fn plain_case(i: usize) {
    let (_name, header, expected) = case(i);
    run(5000, async {
        let (engine, hook) = setup(rtmp_proxy()).await;
        let (c, got) = plain_publish(&engine, &hook, &header).await;
        assert_eq!(got, expected);
        let line = engine
            .logs()
            .into_iter()
            .find(|l| l["msg"] == "publish accepted");
        assert!(line.is_some());
        // the close line carries the same source address
        for s in engine.server.list() {
            engine.server.terminate(&s.connection_id);
        }
        let closed = wait_for(
            || engine.closed_logs().into_iter().next(),
            10000,
            "close line",
        )
        .await;
        assert_eq!(closed["remoteAddress"], expected);
        c.destroy();
        engine.stop().await;
    })
    .await;
}

/// One case of "V7 PROXY on RTMPS".
async fn tls_case(i: usize) {
    let (_name, header, expected) = case(i);
    run(5000, async {
        let (engine, hook) = setup(rtmps_proxy()).await;
        let (c, got) = tls_publish(&engine, &hook, &header, false).await;
        assert_eq!(got, expected);
        for s in engine.server.list() {
            engine.server.terminate(&s.connection_id);
        }
        let closed = wait_for(
            || engine.closed_logs().into_iter().next(),
            10000,
            "close line",
        )
        .await;
        assert_eq!(closed["remoteAddress"], expected);
        c.destroy();
        engine.stop().await;
    })
    .await;
}

macro_rules! plain_cases {
    ($($name:ident, $i:expr, $doc:literal;)*) => {$(
        #[doc = $doc]
        #[tokio::test]
        async fn $name() {
            plain_case($i).await;
        }
    )*};
}

macro_rules! tls_cases {
    ($($name:ident, $i:expr, $doc:literal;)*) => {$(
        #[doc = $doc]
        #[tokio::test]
        async fn $name() {
            tls_case($i).await;
        }
    )*};
}

// ---------------------------------------------------------------- V7 PROXY on RTMP

plain_cases! {
    rtmp_v1_tcp4_the_hook_gets_203_0_113_7_header_and_first_rtmp_bytes_in_one_write, 0,
    "Node `test/rtmp-proxy.test.ts:65`: \"v1 TCP4: the hook gets 203.0.113.7; header and first RTMP bytes in one write\"";
    rtmp_v1_tcp6_the_hook_gets_2001_db8_1_header_and_first_rtmp_bytes_in_one_write, 1,
    "Node `test/rtmp-proxy.test.ts:65`: \"v1 TCP6: the hook gets 2001:db8::1; header and first RTMP bytes in one write\"";
    rtmp_v1_unknown_peer_address_the_hook_gets_127_0_0_1_header_and_first_rtmp_bytes_in_one_write, 2,
    "Node `test/rtmp-proxy.test.ts:65`: \"v1 UNKNOWN -> peer address: the hook gets 127.0.0.1; header and first RTMP bytes in one write\"";
    rtmp_v2_inet_tlv_the_hook_gets_198_51_100_9_header_and_first_rtmp_bytes_in_one_write, 3,
    "Node `test/rtmp-proxy.test.ts:65`: \"v2 INET + TLV: the hook gets 198.51.100.9; header and first RTMP bytes in one write\"";
    rtmp_v2_inet6_tlv_the_hook_gets_2001_db8_42_header_and_first_rtmp_bytes_in_one_write, 4,
    "Node `test/rtmp-proxy.test.ts:65`: \"v2 INET6 + TLV: the hook gets 2001:db8::42; header and first RTMP bytes in one write\"";
    rtmp_v2_local_tlv_peer_address_the_hook_gets_127_0_0_1_header_and_first_rtmp_bytes_in_one_write, 5,
    "Node `test/rtmp-proxy.test.ts:65`: \"v2 LOCAL + TLV -> peer address: the hook gets 127.0.0.1; header and first RTMP bytes in one write\"";
    rtmp_v2_unspec_tlv_peer_address_the_hook_gets_127_0_0_1_header_and_first_rtmp_bytes_in_one_write, 6,
    "Node `test/rtmp-proxy.test.ts:65`: \"v2 UNSPEC + TLV -> peer address: the hook gets 127.0.0.1; header and first RTMP bytes in one write\"";
}

/// Node `test/rtmp-proxy.test.ts:77`: "bytes after the header are reported to onIngestBytes"
#[tokio::test]
async fn bytes_after_the_header_are_reported_to_on_ingest_bytes() {
    run(5000, async {
        let total = Rc::new(Cell::new(0usize));
        let t = Rc::clone(&total);
        let (engine, hook) = setup(EngineOptions {
            on_ingest_bytes: Some(Rc::new(move |n| t.set(t.get() + n))),
            ..rtmp_proxy()
        })
        .await;
        let c = RawRtmpClient::connect(engine.port).await.unwrap();
        c.send_raw(&concat(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2"), &c0c1()]));
        c.wait_handshake(10000).await.unwrap();
        // C0+C1 sent behind the header, then the client's C2 (1536 bytes): all of it counted
        wait_until(
            || total.get() == c0c1().len() + 1536,
            5000,
            "all bytes counted",
        )
        .await;
        assert_eq!(request_count(&hook), 0);
        c.destroy();
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:89`: "bytes pipelined behind the header (through publish) stay unread while the admission hook is pending"
#[tokio::test]
async fn bytes_pipelined_behind_the_header_through_publish_stay_unread_while_the_admission_hook_is_pending()
 {
    run(5000, async {
        let total = Rc::new(Cell::new(0usize));
        let hook = start_stub_hook(|_| {
            // setTimeout(() => release(), 500)
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                sleep(500).await;
                let _ = tx.send(StubReply::json(&json!({ "allow": true, "streamId": "s1" })));
            });
            StubReply::Later { rx, on_abort: None }
        })
        .await;
        let t = Rc::clone(&total);
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            on_ingest_bytes: Some(Rc::new(move |n| t.set(t.get() + n))),
            ..rtmp_proxy()
        })
        .await;

        let w = ChunkWriter::new();
        let cmd = |sid: u32, values: &[Amf0Value]| -> Vec<u8> {
            w.write(3, 20, sid, 0, &encode(values).unwrap())
                .unwrap()
                .to_vec()
        };
        let mut app = Amf0Object::new();
        app.insert("app", Amf0Value::String("live".into()));
        app.insert("tcUrl", Amf0Value::String("rtmp://127.0.0.1/live".into()));
        let s = |x: &str| Amf0Value::String(x.to_string());
        let rtmp = concat(&[
            &c0c1(),
            &[0u8; 1536], // C2, pipelined
            &cmd(
                0,
                &[s("connect"), Amf0Value::Number(1.0), Amf0Value::Object(app)],
            ),
            &cmd(
                0,
                &[s("createStream"), Amf0Value::Number(2.0), Amf0Value::Null],
            ),
            &cmd(
                1,
                &[
                    s("publish"),
                    Amf0Value::Number(0.0),
                    Amf0Value::Null,
                    s("k1"),
                    s("live"),
                ],
            ),
        ]);
        let filler: Vec<u8> = (0..100)
            .flat_map(|_| {
                cmd(
                    1,
                    &[
                        s("noop"),
                        Amf0Value::Number(0.0),
                        Amf0Value::Null,
                        s(&"x".repeat(1000)),
                    ],
                )
            })
            .collect();
        assert!(filler.len() > 100_000);

        let (mut rd, mut wr) = TcpStream::connect(("127.0.0.1", engine.port))
            .await
            .unwrap()
            .into_split();
        let seen: Rc<RefCell<Vec<u8>>> = Rc::new(RefCell::new(Vec::new()));
        let seen_task = Rc::clone(&seen);
        let reader = tokio::task::spawn_local(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok(n) = rd.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                seen_task.borrow_mut().extend_from_slice(&buf[..n]);
            }
        });
        let has_start = |seen: &Rc<RefCell<Vec<u8>>>| {
            let needle = b"NetStream.Publish.Start";
            seen.borrow().windows(needle.len()).any(|w| w == needle)
        };
        // writes never block the test body (Node `socket.write`): a writer task takes the buffers in order
        let (wtx, mut wrx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let writer = tokio::task::spawn_local(async move {
            while let Some(b) = wrx.recv().await {
                if wr.write_all(&b).await.is_err() {
                    break;
                }
            }
            std::future::pending::<()>().await; // the write side stays open
        });
        wtx.send(concat(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2"), &rtmp]))
            .unwrap();
        wait_hook_request(&hook).await;
        sleep(100).await;
        wtx.send(filler.clone()).unwrap();
        sleep(250).await; // the hook is still pending (500 ms)
        assert!(!has_start(&seen));
        assert_eq!(total.get(), rtmp.len());

        wait_until(|| has_start(&seen), 10000, "publish start").await;
        // once admitted, the buffered filler is read
        wait_until(
            || total.get() == rtmp.len() + filler.len(),
            10000,
            "filler ingested after admission",
        )
        .await;
        assert_eq!(engine.server.list().len(), 1);
        writer.abort();
        reader.abort();
        engine.stop().await;
        drop(hook);
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:134`: "the header alone, then the RTMP bytes later, also works"
#[tokio::test]
async fn the_header_alone_then_the_rtmp_bytes_later_also_works() {
    run(5000, async {
        let (engine, hook) = setup(rtmp_proxy()).await;
        let c = RawRtmpClient::connect(engine.port).await.unwrap();
        let h = v2_inet_default("198.51.100.9");
        c.send_raw(&h[..5]);
        sleep(50).await;
        c.send_raw(&h[5..]);
        sleep(50).await;
        c.send_c0c1(3, None);
        c.wait_handshake(10000).await.unwrap();
        c.start_publish("k1", "live");
        wait_hook_request(&hook).await;
        assert_eq!(hook_remote_address(&hook), "198.51.100.9");
        c.destroy();
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:150`: "no header (RTMP bytes first), invalid header and oversized v2 length: closed, no hook request, nothing above debug"
#[tokio::test]
async fn no_header_rtmp_bytes_first_invalid_header_and_oversized_v2_length_closed_no_hook_request_nothing_above_debug()
 {
    run(5000, async {
        let (engine, hook) = setup(rtmp_proxy()).await;
        let mut clients = Vec::new();
        for first in [
            c0c1(),
            v1("PROXY TCP4 999.1.1.1 1.1.1.1 1 2"),
            v2_raw(0x21, 0x11, &[], Some(5000)),
        ] {
            let c = RawRtmpClient::connect(engine.port).await.unwrap();
            c.send_raw(&first);
            c.wait_closed().await;
            clients.push(c);
        }
        assert_eq!(request_count(&hook), 0);
        assert_eq!(engine.sinks.borrow().len(), 0);
        assert_eq!(engine.server.list().len(), 0);
        let above_debug: Vec<Value> = engine
            .logs()
            .into_iter()
            .filter(|l| l["level"] != "debug")
            .collect();
        assert_eq!(above_debug, Vec::<Value>::new());
        assert_eq!(
            engine
                .lines
                .borrow()
                .iter()
                .filter(|l| l.contains("proxy header rejected"))
                .count(),
            3
        );
        drop(clients);
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:165`: "no header within idleTimeoutMs (nothing sent, or a partial header): closed, no hook request"
#[tokio::test]
async fn no_header_within_idle_timeout_ms_nothing_sent_or_a_partial_header_closed_no_hook_request()
{
    run(5000, async {
        let (engine, hook) = setup(rtmp_proxy().rtmp("idleTimeoutMs", 300)).await;
        let partial_header = v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2");
        for partial in [None, Some(&partial_header[..10])] {
            let mut s = TcpStream::connect(("127.0.0.1", engine.port))
                .await
                .unwrap();
            if let Some(p) = partial {
                s.write_all(p).await.unwrap();
            }
            let t0 = Instant::now();
            let mut buf = [0u8; 64];
            while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
            assert!(t0.elapsed() >= Duration::from_millis(250));
        }
        assert_eq!(request_count(&hook), 0);
        assert_eq!(
            engine
                .lines
                .borrow()
                .iter()
                .filter(|l| l.contains("proxy header rejected"))
                .count(),
            2
        );
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:179`: "a PROXY header on a listener where it is disabled is not accepted as RTMP"
#[tokio::test]
async fn a_proxy_header_on_a_listener_where_it_is_disabled_is_not_accepted_as_rtmp() {
    run(5000, async {
        let (engine, _hook) = setup(EngineOptions::default()).await;
        let c = RawRtmpClient::connect(engine.port).await.unwrap();
        c.send_raw(&concat(&[&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2"), &c0c1()]));
        c.wait_closed().await;
        c.destroy();
        engine.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V7 PROXY on RTMPS

tls_cases! {
    rtmps_v1_tcp4_the_hook_gets_203_0_113_7_header_and_tls_client_hello_in_one_write, 0,
    "Node `test/rtmp-proxy.test.ts:190`: \"v1 TCP4: the hook gets 203.0.113.7; header and TLS ClientHello in one write\"";
    rtmps_v1_tcp6_the_hook_gets_2001_db8_1_header_and_tls_client_hello_in_one_write, 1,
    "Node `test/rtmp-proxy.test.ts:190`: \"v1 TCP6: the hook gets 2001:db8::1; header and TLS ClientHello in one write\"";
    rtmps_v1_unknown_peer_address_the_hook_gets_127_0_0_1_header_and_tls_client_hello_in_one_write, 2,
    "Node `test/rtmp-proxy.test.ts:190`: \"v1 UNKNOWN -> peer address: the hook gets 127.0.0.1; header and TLS ClientHello in one write\"";
    rtmps_v2_inet_tlv_the_hook_gets_198_51_100_9_header_and_tls_client_hello_in_one_write, 3,
    "Node `test/rtmp-proxy.test.ts:190`: \"v2 INET + TLV: the hook gets 198.51.100.9; header and TLS ClientHello in one write\"";
    rtmps_v2_inet6_tlv_the_hook_gets_2001_db8_42_header_and_tls_client_hello_in_one_write, 4,
    "Node `test/rtmp-proxy.test.ts:190`: \"v2 INET6 + TLV: the hook gets 2001:db8::42; header and TLS ClientHello in one write\"";
    rtmps_v2_local_tlv_peer_address_the_hook_gets_127_0_0_1_header_and_tls_client_hello_in_one_write, 5,
    "Node `test/rtmp-proxy.test.ts:190`: \"v2 LOCAL + TLV -> peer address: the hook gets 127.0.0.1; header and TLS ClientHello in one write\"";
    rtmps_v2_unspec_tlv_peer_address_the_hook_gets_127_0_0_1_header_and_tls_client_hello_in_one_write, 6,
    "Node `test/rtmp-proxy.test.ts:190`: \"v2 UNSPEC + TLV -> peer address: the hook gets 127.0.0.1; header and TLS ClientHello in one write\"";
}

/// Node `test/rtmp-proxy.test.ts:199`: "header first, TLS bytes later (nothing left over: no wrapper)"
#[tokio::test]
async fn header_first_tls_bytes_later_nothing_left_over_no_wrapper() {
    run(5000, async {
        let (engine, hook) = setup(rtmps_proxy()).await;
        let (c, got) = tls_publish(
            &engine,
            &hook,
            &v1("PROXY TCP4 203.0.113.7 10.0.0.1 56324 1935"),
            true,
        )
        .await;
        assert_eq!(got, "203.0.113.7");
        c.destroy();
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:204`: "closing a connection behind the Duplex wrapper frees the raw socket slot"
#[tokio::test]
async fn closing_a_connection_behind_the_duplex_wrapper_frees_the_raw_socket_slot() {
    run(5000, async {
        let (engine, _hook) = setup(EngineOptions {
            rtmps_proxy_protocol: true,
            ..EngineOptions::default().rtmp("maxConnections", 1)
        })
        .await;
        let header = v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2");
        let c =
            RawRtmpClient::connect_tls_with(engine.tls_port.unwrap(), Some(header.clone()), false)
                .await
                .unwrap();
        c.send_c0c1(3, None);
        c.wait_handshake(10000).await.unwrap();
        c.destroy();
        let mut ok = false;
        let deadline = Instant::now() + Duration::from_millis(10000);
        while !ok && Instant::now() < deadline {
            match RawRtmpClient::connect_tls_with(
                engine.tls_port.unwrap(),
                Some(header.clone()),
                false,
            )
            .await
            {
                Ok(n) => {
                    n.send_c0c1(3, None);
                    if n.wait_handshake(500).await.is_ok() {
                        ok = true;
                    } else {
                        sleep(50).await;
                    }
                    n.destroy();
                }
                Err(_) => sleep(50).await,
            }
        }
        assert!(ok);
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:226`: "no header (TLS bytes first) and an invalid header: closed, no hook request"
#[tokio::test]
async fn no_header_tls_bytes_first_and_an_invalid_header_closed_no_hook_request() {
    run(5000, async {
        let (engine, hook) = setup(rtmps_proxy()).await;
        assert!(
            RawRtmpClient::connect_tls(engine.tls_port.unwrap())
                .await
                .is_err()
        );
        assert!(
            RawRtmpClient::connect_tls_with(
                engine.tls_port.unwrap(),
                Some(v1("PROXY TCP4 999.1.1.1 1.1.1.1 1 2")),
                false
            )
            .await
            .is_err()
        );
        assert_eq!(request_count(&hook), 0);
        let above_debug: Vec<Value> = engine
            .logs()
            .into_iter()
            .filter(|l| l["level"] != "debug")
            .collect();
        assert_eq!(above_debug, Vec::<Value>::new());
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:234`: "no header within idleTimeoutMs: closed, no hook request"
#[tokio::test]
async fn rtmps_no_header_within_idle_timeout_ms_closed_no_hook_request() {
    run(5000, async {
        let (engine, hook) = setup(EngineOptions {
            rtmps_proxy_protocol: true,
            ..EngineOptions::default().rtmp("idleTimeoutMs", 300)
        })
        .await;
        let mut s = TcpStream::connect(("127.0.0.1", engine.tls_port.unwrap()))
            .await
            .unwrap();
        let t0 = Instant::now();
        let mut buf = [0u8; 64];
        while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
        assert!(t0.elapsed() >= Duration::from_millis(250));
        assert_eq!(request_count(&hook), 0);
        engine.stop().await;
    })
    .await;
}

/// Node `test/rtmp-proxy.test.ts:244`: "RTMPS without PROXY still works and reports the peer address"
#[tokio::test]
async fn rtmps_without_proxy_still_works_and_reports_the_peer_address() {
    run(5000, async {
        let (engine, hook) = setup(EngineOptions {
            rtmps: true,
            ..Default::default()
        })
        .await;
        let c = RawRtmpClient::connect_tls(engine.tls_port.unwrap())
            .await
            .unwrap();
        c.send_c0c1(3, None);
        c.wait_handshake(10000).await.unwrap();
        c.start_publish("k1", "live");
        wait_hook_request(&hook).await;
        assert_eq!(hook_remote_address(&hook), "127.0.0.1");
        c.destroy();
        engine.stop().await;
    })
    .await;
}
