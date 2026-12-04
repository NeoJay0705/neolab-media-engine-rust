//! RO (R-07): a TLS handshake that times out or is aborted leaves no timer behind. The handshake timeout of RTMPS
//! (`rtmp.idleTimeoutMs`, `setTimeout`) and of HTTPS (`handshakeTimeout`) is a timer of the engine event loop; it must be gone
//! (`evloop::active_timer_count()` and `evloop::timer_table_len()` back to their values before the connection) once the handshake ended by timeout or by an abort.
//! M2: the same for the timer of the PROXY header read (`rtmp.idleTimeoutMs`): gone after the header is done, rejected, timed out,
//! and after the server is closed during the read (design M2 §3, §4).

mod helpers;

use std::time::Duration;

use helpers::harness::*;
use helpers::hls::*;
use helpers::proxy::v1;
use helpers::rtmp_client::RawRtmpClient;
use neolab_media_engine::evloop::{active_timer_count, timer_table_len};
use neolab_media_engine::tls::{TlsPaths, load_tls_material};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn until_closed(s: &mut TcpStream) {
    let mut buf = [0u8; 64];
    while matches!(
        tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await,
        Ok(Ok(n)) if n > 0
    ) {}
}

/// RTMPS: the handshake timeout fires (the client never speaks): the timer is not kept after it fired.
#[tokio::test]
async fn rtmps_handshake_timeout_leaves_no_timer_behind() {
    run(10000, async {
        let engine = start_engine(
            EngineOptions {
                rtmps: true,
                ..Default::default()
            }
            .rtmp("idleTimeoutMs", 200),
        )
        .await;
        sleep(50).await;
        let baseline = active_timer_count();
        let table = timer_table_len();
        let mut silent = TcpStream::connect(("127.0.0.1", engine.tls_port.unwrap()))
            .await
            .unwrap();
        wait_until(
            || active_timer_count() > baseline,
            2000,
            "the handshake timer is armed",
        )
        .await;
        until_closed(&mut silent).await; // closed by the handshake timeout
        sleep(100).await;
        assert_eq!(
            active_timer_count(),
            baseline,
            "the timer of the timed-out handshake is still pending"
        );
        assert_eq!(
            timer_table_len(),
            table,
            "the record of the timer of the timed-out handshake is kept in the timer table"
        );
        engine.stop().await;
    })
    .await;
}

/// RTMPS: the server is closed while a handshake is in progress (the destroy hook aborts it): its timer goes too.
#[tokio::test]
async fn rtmps_aborted_handshake_leaves_no_timer_behind() {
    run(10000, async {
        let engine = start_engine(EngineOptions {
            rtmps: true,
            ..Default::default()
        })
        .await; // idleTimeoutMs 20000: the timer cannot fire during the test
        sleep(50).await;
        let baseline = active_timer_count();
        let mut parts = Vec::new();
        for _ in 0..3 {
            let mut c = TcpStream::connect(("127.0.0.1", engine.tls_port.unwrap()))
                .await
                .unwrap();
            c.write_all(&[0x16, 0x03, 0x01, 0x00, 0x05]).await.unwrap(); // a partial record
            parts.push(c);
        }
        wait_until(
            || active_timer_count() >= baseline + 3,
            2000,
            "three handshake timers",
        )
        .await;
        engine.stop().await;
        sleep(50).await;
        assert_eq!(
            active_timer_count(),
            baseline,
            "the timers of the aborted handshakes are still in the timer table"
        );
        drop(parts);
    })
    .await;
}

/// HTTPS: `close()` aborts the handshakes still running after the grace (the hook of `closeHttpServer`): their timers go too.
#[tokio::test]
async fn https_aborted_handshake_leaves_no_timer_behind() {
    run(15000, async {
        let (cert, key) = test_tls_files();
        let m = load_tls_material(
            "http",
            &TlsPaths {
                cert_path: &cert,
                key_path: &key,
            },
        )
        .unwrap();
        let f = start_hls_with(HlsOptions {
            http: vec![("tls", json!({ "certPath": cert, "keyPath": key }))],
            tls: Some(m),
            rtmp_idle_timeout_ms: Some(20000),
            ..Default::default()
        })
        .await;
        sleep(50).await;
        let baseline = active_timer_count();
        let mut c = TcpStream::connect(f.base()).await.unwrap();
        c.write_all(&[0x16, 0x03, 0x01, 0x00, 0x05]).await.unwrap();
        wait_until(
            || active_timer_count() > baseline,
            2000,
            "the handshake timer is armed",
        )
        .await;
        f.stop().await; // grace 1 s, then the handshake is aborted
        sleep(50).await;
        assert_eq!(
            active_timer_count(),
            baseline,
            "the timer of the aborted handshake is still in the timer table"
        );
        drop(c);
    })
    .await;
}

/// The timer counts before a connection; `check` asserts that they are back after it.
struct Timers {
    active: usize,
    table: usize,
}

impl Timers {
    async fn baseline() -> Timers {
        sleep(50).await;
        Timers {
            active: active_timer_count(),
            table: timer_table_len(),
        }
    }

    async fn check(&self, what: &str) {
        sleep(100).await;
        assert_eq!(
            active_timer_count(),
            self.active,
            "{what}: a timer is still pending"
        );
        assert_eq!(
            timer_table_len(),
            self.table,
            "{what}: a timer record is kept in the timer table"
        );
    }
}

fn c0c1() -> Vec<u8> {
    let mut b = vec![3u8];
    b.extend(std::iter::repeat_n(7u8, 1536));
    b
}

/// PROXY header read, header done: the header timer is gone (the connection that follows has timers of its own, so the
/// counts are compared after that connection closed; idleTimeoutMs 20000 means a leaked header timer would still be pending).
#[tokio::test]
async fn proxy_header_done_leaves_no_timer_behind() {
    run(10000, async {
        let engine = start_engine(EngineOptions::default().rtmp("proxyProtocol", true)).await;
        let before = Timers::baseline().await;
        let c = RawRtmpClient::connect(engine.port).await.unwrap();
        let mut first = v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2");
        first.extend(c0c1());
        c.send_raw(&first);
        c.wait_handshake(10000).await.unwrap();
        assert!(
            active_timer_count() > before.active,
            "the connection has timers"
        );
        c.destroy();
        wait_until(
            || active_timer_count() == before.active,
            3000,
            "the timers of the closed connection are gone",
        )
        .await;
        before.check("header done").await;
        engine.stop().await;
    })
    .await;
}

/// PROXY header read, header rejected (invalid header; the peer closes during the read).
#[tokio::test]
async fn proxy_header_rejected_leaves_no_timer_behind() {
    run(10000, async {
        let engine = start_engine(EngineOptions::default().rtmp("proxyProtocol", true)).await;
        let before = Timers::baseline().await;
        let mut invalid = TcpStream::connect(("127.0.0.1", engine.port))
            .await
            .unwrap();
        invalid
            .write_all(&v1("PROXY TCP4 999.1.1.1 1.1.1.1 1 2"))
            .await
            .unwrap();
        until_closed(&mut invalid).await;
        let mut gone = TcpStream::connect(("127.0.0.1", engine.port))
            .await
            .unwrap();
        wait_until(
            || active_timer_count() > before.active,
            2000,
            "the header timer is armed",
        )
        .await;
        gone.write_all(b"PROXY TC").await.unwrap();
        drop(gone); // the peer closes in the middle of the header: socket_closed
        before.check("header rejected").await;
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

/// PROXY header read, the header timeout fires: the timer is not kept after it fired.
#[tokio::test]
async fn proxy_header_timeout_leaves_no_timer_behind() {
    run(10000, async {
        let engine = start_engine(
            EngineOptions::default()
                .rtmp("proxyProtocol", true)
                .rtmp("idleTimeoutMs", 200),
        )
        .await;
        let before = Timers::baseline().await;
        let mut silent = TcpStream::connect(("127.0.0.1", engine.port))
            .await
            .unwrap();
        wait_until(
            || active_timer_count() > before.active,
            2000,
            "the header timer is armed",
        )
        .await;
        until_closed(&mut silent).await; // closed by the header timeout
        before.check("header timeout").await;
        engine.stop().await;
    })
    .await;
}

/// RTMPS: the header is done (the header timer goes), the handshake timer takes over and fires: nothing is left.
#[tokio::test]
async fn rtmps_proxy_header_done_then_handshake_timeout_leaves_no_timer_behind() {
    run(10000, async {
        let engine = start_engine(
            EngineOptions {
                rtmps_proxy_protocol: true,
                ..Default::default()
            }
            .rtmp("idleTimeoutMs", 300),
        )
        .await;
        let before = Timers::baseline().await;
        let mut c = TcpStream::connect(("127.0.0.1", engine.tls_port.unwrap()))
            .await
            .unwrap();
        c.write_all(&v1("PROXY TCP4 1.2.3.4 5.6.7.8 1 2"))
            .await
            .unwrap();
        until_closed(&mut c).await; // closed by the handshake timeout, not by the header timeout
        before.check("rtmps header done, handshake timeout").await;
        let timeouts = |detail: &str| {
            engine
                .logs()
                .into_iter()
                .filter(|l| l["detail"] == detail)
                .count()
        };
        assert_eq!(timeouts("timeout"), 0, "the header timer did not fire");
        assert_eq!(timeouts("handshake_timeout"), 1);
        engine.stop().await;
    })
    .await;
}

/// `close()` during the PROXY header read (both listeners): the header timers go with the sockets.
#[tokio::test]
async fn closing_the_server_during_the_proxy_header_read_leaves_no_timer_behind() {
    run(10000, async {
        let engine = start_engine(EngineOptions {
            rtmps_proxy_protocol: true,
            ..EngineOptions::default().rtmp("proxyProtocol", true)
        })
        .await; // idleTimeoutMs 20000: the timers cannot fire during the test
        let before = Timers::baseline().await;
        let mut parts = Vec::new();
        for port in [engine.port, engine.tls_port.unwrap(), engine.port] {
            let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c.write_all(b"PROXY TCP4 1.").await.unwrap(); // a partial header
            parts.push(c);
        }
        wait_until(
            || active_timer_count() >= before.active + 3,
            2000,
            "three header timers",
        )
        .await;
        engine.stop().await;
        before.check("close during the header read").await;
        drop(parts);
    })
    .await;
}

/// The header `PROXY TCP4 203.0.113.7 10.0.0.1 56324 1935` of the Node check script.
fn node_check_header() -> Vec<u8> {
    v1("PROXY TCP4 203.0.113.7 10.0.0.1 56324 1935")
}

const TLS_PARTIAL: [u8; 5] = [0x16, 0x03, 0x01, 0x00, 0xff];

/// The log lines without `ts`, as `<msg> <remoteAddress> <detail>`, sorted (every line must be at level debug).
fn sorted_lines(engine: &Engine) -> Vec<String> {
    let mut l: Vec<String> = engine
        .logs()
        .iter()
        .map(|l| {
            assert_eq!(l["level"], "debug");
            format!(
                "{} {} {}",
                l["msg"].as_str().unwrap(),
                l["remoteAddress"].as_str().unwrap(),
                l["detail"].as_str().unwrap()
            )
        })
        .collect();
    l.sort();
    l
}

/// `close()` with sockets in the PROXY header read or in the TLS handshake (behind the prefixed stream or not) logs what
/// Node logs (`createRtmpServer` of `dist/rtmp/server.js`, debug logger, one socket of each kind, `close()`; scenarios A, A2,
/// B, D and E of the check script; the lines were captured from Node and are given here verbatim):
///   proxy header rejected {"remoteAddress":"127.0.0.1","detail":"socket_closed"}   (A idle, A2 partial header, B RTMPS idle)
///   tls handshake failed {"remoteAddress":"203.0.113.7","detail":"socket_closed"}  (D header only, E header + partial TLS bytes)
#[tokio::test]
async fn close_during_the_header_read_and_the_handshake_logs_what_node_logs_proxy() {
    run(10000, async {
        let engine = start_engine(EngineOptions {
            rtmps_proxy_protocol: true,
            ..EngineOptions::default().rtmp("proxyProtocol", true)
        })
        .await;
        let (rtmp, tls) = (engine.port, engine.tls_port.unwrap());
        let mut socks = Vec::new();
        for (port, send) in [
            (rtmp, Vec::new()),                                          // A
            (rtmp, node_check_header()[..10].to_vec()),                  // A2
            (tls, Vec::new()),                                           // B
            (tls, node_check_header()),                                  // D
            (tls, [node_check_header(), TLS_PARTIAL.to_vec()].concat()), // E
        ] {
            let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            if !send.is_empty() {
                c.write_all(&send).await.unwrap();
            }
            socks.push(c);
        }
        // A, A2, B in the header read (three timers) and D, E in the handshake (two timers): five
        sleep(300).await;
        engine.stop().await;
        let rejected = "proxy header rejected 127.0.0.1 socket_closed";
        let failed = "tls handshake failed 203.0.113.7 socket_closed";
        let lines = sorted_lines(&engine);
        let want: Vec<String> = [rejected, rejected, rejected, failed, failed]
            .map(|l| l.to_string())
            .to_vec();
        assert_eq!(lines, want);
        drop(socks);
    })
    .await;
}

/// Scenarios C (idle) and F (partial TLS bytes) of the Node check script: RTMPS without PROXY, in the handshake:
///   tls handshake failed {"remoteAddress":"127.0.0.1","detail":"socket_closed"}
#[tokio::test]
async fn close_during_the_handshake_logs_what_node_logs_no_proxy() {
    run(10000, async {
        let engine = start_engine(EngineOptions {
            rtmps: true,
            ..Default::default()
        })
        .await;
        let mut socks = Vec::new();
        for send in [Vec::new(), TLS_PARTIAL.to_vec()] {
            let mut c = TcpStream::connect(("127.0.0.1", engine.tls_port.unwrap()))
                .await
                .unwrap();
            if !send.is_empty() {
                c.write_all(&send).await.unwrap();
            }
            socks.push(c);
        }
        sleep(300).await;
        engine.stop().await;
        let failed = "tls handshake failed 127.0.0.1 socket_closed";
        assert_eq!(sorted_lines(&engine), vec![failed.to_string(); 2]);
        drop(socks);
    })
    .await;
}
