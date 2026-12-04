//! RO (R-07): a TLS handshake that times out or is aborted leaves no timer behind. The handshake timeout of RTMPS
//! (`rtmp.idleTimeoutMs`, `setTimeout`) and of HTTPS (`handshakeTimeout`) is a timer of the engine event loop; it must be gone
//! (`evloop::active_timer_count()` and `evloop::timer_table_len()` back to their values before the connection) once the handshake ended by timeout or by an abort.

mod helpers;

use std::time::Duration;

use helpers::harness::*;
use helpers::hls::*;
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
