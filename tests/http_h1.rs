//! RT: behaviours of the HTTP layer that `http_node.rs` cannot compare at default timings: the connection timeouts (shortened
//! through `H1Options`; the Node defaults and what Node did were measured: see each doc comment), HTTPS with `setTls`, the TLS
//! handshake timeout, and the close sequence (`closeIdleConnections()` every 50 ms, `closeAllConnections()` after the 1000 ms
//! grace). The Node values quoted were measured by running the Node engine (`dist/http/server.js`) on Node 22.

mod helpers;

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use helpers::harness::run;
use helpers::hls::*;
use helpers::media::scratch_dir;
use helpers::rtmp_client::noverify::NoVerify;
use neolab_media_engine::http::close::{HttpCloseTarget, close_http_server};
use neolab_media_engine::http::h1::H1Options;
use neolab_media_engine::http::server::HttpMetrics;
use neolab_media_engine::tls::{TlsMaterial, TlsPaths, load_tls_material};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PL: &str = "/live/conn-1/llhls.m3u8";

async fn read_until_eof(s: &mut TcpStream, cap: Duration) -> (Vec<u8>, Duration) {
    let t0 = Instant::now();
    let mut raw = Vec::new();
    let mut buf = vec![0u8; 65536];
    loop {
        match tokio::time::timeout(cap.saturating_sub(t0.elapsed()), s.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return (raw, t0.elapsed()),
            Ok(Ok(n)) => raw.extend_from_slice(&buf[..n]),
            Err(_) => panic!(
                "not closed within {cap:?}; got {:?}",
                String::from_utf8_lossy(&raw)
            ),
        }
    }
}

fn h1(
    keep_alive_ms: u64,
    headers_timeout_ms: u64,
    request_timeout_ms: u64,
    check_interval_ms: u64,
) -> Option<H1Options> {
    Some(H1Options {
        keep_alive_ms,
        headers_timeout_ms,
        request_timeout_ms,
        check_interval_ms,
    })
}

async fn started(h1: Option<H1Options>) -> (HlsFixture, Producer) {
    let f = start_hls_with(HlsOptions {
        h1,
        ..Default::default()
    })
    .await;
    let p = Producer::new(f.store.output(CID, SID));
    p.up_to(1);
    (f, p)
}

/// Node (22.x): a connection that sends nothing, or only part of a head, is answered `408 Request Timeout` with
/// `Connection: close` and closed by the first connection check after `headersTimeout` (60000 ms, check every 30000 ms):
/// measured at 60052 ms. Scaled here: headers 400 ms, check every 200 ms. A connection with a completed head and the response
/// written, idle in keep-alive, is closed silently (no 408).
#[tokio::test]
async fn headers_timeout_answers_408_connection_close_at_the_first_check_after_the_timeout() {
    run(10000, async {
        let (f, _p) = started(h1(5000, 400, 3000, 200)).await;
        for (label, first) in [
            ("nothing sent", &b""[..]),
            ("partial head", &b"GET /live/conn-1/ll"[..]),
        ] {
            let mut s = TcpStream::connect(f.base()).await.unwrap();
            if !first.is_empty() {
                s.write_all(first).await.unwrap();
            }
            let (raw, took) = read_until_eof(&mut s, Duration::from_secs(5)).await;
            assert_eq!(
                String::from_utf8_lossy(&raw),
                "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n",
                "{label}"
            );
            assert!(
                took >= Duration::from_millis(400) && took < Duration::from_millis(700),
                "{label}: {took:?}"
            );
        }
        f.stop().await;
    })
    .await;
}

/// Node (22.x): after a response on a keep-alive connection the idle connection is closed after `keepAliveTimeout` + 1000 ms
/// (the buffer of `_http_server.js`): 5 s + 1 s = 6009 ms measured (`http_node.rs` compares the defaults; this one the
/// scaling): `keepAliveTimeout` 300 ms closes after 1300 ms. A request sent before that resets the timer.
#[tokio::test]
async fn keep_alive_idle_timeout_is_the_keep_alive_timeout_plus_one_second_and_data_resets_it() {
    run(10000, async {
        let (f, _p) = started(h1(300, 60000, 300000, 30000)).await;
        let mut s = TcpStream::connect(f.base()).await.unwrap();
        let req = format!("GET {PL} HTTP/1.1\r\nHost: x\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 65536];
        let n = s.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(
            String::from_utf8_lossy(&buf[..n]).contains("Keep-Alive: timeout=0\r\n")
                || String::from_utf8_lossy(&buf[..n]).contains("Keep-Alive: timeout=")
        );
        tokio::time::sleep(Duration::from_millis(800)).await;
        // a second request on the same connection after 800 ms (< 1300 ms) is served, and the timer starts again
        s.write_all(req.as_bytes()).await.unwrap();
        let n = s.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200 OK\r\n"));
        let (rest, took) = read_until_eof(&mut s, Duration::from_secs(5)).await;
        assert!(rest.is_empty());
        assert!(
            took >= Duration::from_millis(1250) && took < Duration::from_millis(1500),
            "{took:?}"
        );
        f.stop().await;
    })
    .await;
}

fn make_cert(name: &str) -> TlsMaterial {
    let dir = scratch_dir("t6-http-tls");
    let (crt, key) = (
        dir.join(format!("{name}-{}.crt", std::process::id())),
        dir.join(format!("{name}-{}.key", std::process::id())),
    );
    let out = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-days",
            "1",
            "-subj",
            &format!("/CN=127.0.0.1-{name}"),
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            crt.to_str().unwrap(),
        ])
        .output()
        .expect("openssl CLI");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    load_tls_material(
        "http",
        &TlsPaths {
            cert_path: crt.to_str().unwrap(),
            key_path: key.to_str().unwrap(),
        },
    )
    .unwrap()
}

#[allow(deprecated)]
async fn tls_connect(port: u16) -> tokio_rustls::client::TlsStream<TcpStream> {
    let s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify(
            provider.signature_verification_algorithms,
        )))
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::IpAddress(rustls::pki_types::IpAddr::from(
        "127.0.0.1".parse::<std::net::Ipv4Addr>().unwrap(),
    ));
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(name, s)
        .await
        .unwrap()
}

async fn https_get(s: &mut tokio_rustls::client::TlsStream<TcpStream>, path: &str) -> String {
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut raw = Vec::new();
    let mut buf = vec![0u8; 65536];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf))
            .await
            .expect("response")
            .unwrap();
        assert!(n > 0, "closed");
        raw.extend_from_slice(&buf[..n]);
        if let Some(he) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..he]).to_lowercase();
            let cl: usize = head
                .split("content-length: ")
                .nth(1)
                .and_then(|x| x.split("\r\n").next())
                .unwrap()
                .parse()
                .unwrap();
            if raw.len() >= he + 4 + cl {
                return String::from_utf8_lossy(&raw).to_string();
            }
        }
    }
}

fn peer_cert(s: &tokio_rustls::client::TlsStream<TcpStream>) -> Vec<u8> {
    s.get_ref().1.peer_certificates().unwrap()[0]
        .as_ref()
        .to_vec()
}

/// `https.createServer` + `setSecureContext` (Node `setTls`, `node:src/http/server.ts:289`): HTTPS serves the same responses;
/// after `set_tls` new handshakes present the new certificate and an open connection keeps its certificate and its
/// connection (P7 design D8); `set_tls` on a cleartext server is an error.
#[tokio::test]
async fn https_serves_and_set_tls_changes_the_certificate_of_later_handshakes_only() {
    run(10000, async {
        let (cert1, key1) = helpers::harness::test_tls_files();
        let m1 = load_tls_material(
            "http",
            &TlsPaths {
                cert_path: &cert1,
                key_path: &key1,
            },
        )
        .unwrap();
        let m2 = make_cert("second");
        let f = start_hls_with(HlsOptions {
            http: vec![("tls", json!({ "certPath": cert1, "keyPath": key1 }))],
            tls: Some(
                load_tls_material(
                    "http",
                    &TlsPaths {
                        cert_path: &cert1,
                        key_path: &key1,
                    },
                )
                .unwrap(),
            ),
            ..Default::default()
        })
        .await;
        let p = Producer::new(f.store.output(CID, SID));
        p.up_to(1);
        let mut a = tls_connect(f.port).await;
        assert_eq!(peer_cert(&a), m1.chain[0].as_ref());
        let r = https_get(&mut a, PL).await;
        assert!(
            r.starts_with("HTTP/1.1 200 OK\r\n") && r.contains("#EXTM3U"),
            "{r}"
        );
        f.http.set_tls(&m2).unwrap();
        let mut b = tls_connect(f.port).await;
        assert_eq!(peer_cert(&b), m2.chain[0].as_ref());
        assert_ne!(m1.chain[0].as_ref() as &[u8], m2.chain[0].as_ref() as &[u8]);
        assert!(https_get(&mut b, PL).await.contains("#EXTM3U"));
        // the connection opened before keeps working (and keeps its certificate)
        assert!(https_get(&mut a, PL).await.contains("#EXTM3U"));
        assert_eq!(peer_cert(&a), m1.chain[0].as_ref());
        f.stop().await;

        let plain = start_hls(&[]).await;
        let e = plain.http.set_tls(&m1).unwrap_err();
        assert_eq!(e, "http.tls is not configured");
        plain.stop().await;
    })
    .await;
}

/// Node: `https.createServer({ handshakeTimeout: rtmp.idleTimeoutMs })` (`node:src/http/server.ts:244`): a connection that does
/// not complete the TLS handshake is destroyed after `rtmp.idleTimeoutMs` (idleTimeoutMs 300: closed at 305 ms).
#[tokio::test]
async fn tls_handshake_timeout_is_rtmp_idle_timeout_ms() {
    run(10000, async {
        let (cert1, key1) = helpers::harness::test_tls_files();
        let m1 = load_tls_material(
            "http",
            &TlsPaths {
                cert_path: &cert1,
                key_path: &key1,
            },
        )
        .unwrap();
        let f = start_hls_with(HlsOptions {
            http: vec![("tls", json!({ "certPath": cert1, "keyPath": key1 }))],
            tls: Some(m1),
            rtmp_idle_timeout_ms: Some(300),
            ..Default::default()
        })
        .await;
        let mut s = TcpStream::connect(f.base()).await.unwrap();
        let (raw, took) = read_until_eof(&mut s, Duration::from_secs(3)).await;
        assert!(raw.is_empty());
        assert!(
            took >= Duration::from_millis(280) && took < Duration::from_millis(600),
            "{took:?}"
        );
        f.stop().await;
    })
    .await;
}

/// Node `closeHttpServer` (`node:src/http/close.ts`), measured with `HttpServer.close()`:
///  - an idle keep-alive (TLS) connection: closed at once (0 ms);
///  - a connection with a partial head: closed by `closeAllConnections()` after the 1000 ms grace (1000 ms);
///  - a connection still in the TLS handshake (`rtmp.idleTimeoutMs` 5000): destroyed by the grace hook (1001 ms).
#[tokio::test]
async fn close_ends_idle_connections_at_once_and_destroys_the_rest_after_the_one_second_grace() {
    run(20000, async {
        let (cert1, key1) = helpers::harness::test_tls_files();
        let mk = || async {
            start_hls_with(HlsOptions {
                http: vec![(
                    "tls",
                    json!({ "certPath": cert1.clone(), "keyPath": key1.clone() }),
                )],
                tls: Some(
                    load_tls_material(
                        "http",
                        &TlsPaths {
                            cert_path: &cert1,
                            key_path: &key1,
                        },
                    )
                    .unwrap(),
                ),
                rtmp_idle_timeout_ms: Some(5000),
                ..Default::default()
            })
            .await
        };
        // idle keep-alive connection
        let f = mk().await;
        let mut a = tls_connect(f.port).await;
        let _ = https_get(&mut a, PL).await;
        let t = Instant::now();
        f.http.close().await;
        assert!(
            t.elapsed() < Duration::from_millis(250),
            "{:?}",
            t.elapsed()
        );
        let mut buf = [0u8; 16];
        assert_eq!(a.read(&mut buf).await.unwrap_or(0), 0);
        f.store.close();
        // partial head over TLS
        let f = mk().await;
        let mut b = tls_connect(f.port).await;
        b.write_all(b"GET /x HTT").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t = Instant::now();
        f.http.close().await;
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(950) && took < Duration::from_millis(1300),
            "{took:?}"
        );
        f.store.close();
        // TLS handshake in progress (a partial record)
        let f = mk().await;
        let mut c = TcpStream::connect(f.base()).await.unwrap();
        c.write_all(&[0x16, 0x03, 0x01, 0x00, 0x05]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t = Instant::now();
        f.http.close().await;
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(950) && took < Duration::from_millis(1300),
            "{took:?}"
        );
        let (raw, _) = read_until_eof(&mut c, Duration::from_secs(2)).await;
        let _ = raw;
        f.store.close();
    })
    .await;
}

/// A held request does not delay `close()`: `waiters.close()` answers it first (the Node `close()` order; outcome "gone" is 404, `node:src/http/server.ts:106`), and the
/// connection is then closed.
#[tokio::test]
async fn close_releases_held_requests_and_does_not_wait_for_the_grace() {
    run(10000, async {
        let f = start_hls(&[("holdTimeoutMs", 20000)]).await;
        let p = Producer::new(f.store.output(CID, SID));
        p.up_to(1);
        let pending = get_task(
            &f.base(),
            &format!("{PL}?_HLS_msn=3&_HLS_part=0"),
            ReqInit::default(),
        );
        helpers::harness::wait_until(|| f.http.held_requests() == 1, 2000, "held").await;
        let t = Instant::now();
        f.http.close().await;
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "{:?}",
            t.elapsed()
        );
        let r = pending.await.unwrap();
        assert_eq!(r.status, 404, "{}", r.text()); // outcome "gone" (`node:src/http/server.ts:106`)
        f.store.close();
    })
    .await;
}

#[derive(Default)]
struct Fake {
    listening: std::cell::Cell<bool>,
    calls: RefCell<Vec<(&'static str, Instant)>>,
}

impl HttpCloseTarget for Fake {
    fn listening(&self) -> bool {
        self.listening.get()
    }
    fn close_idle_connections(&self) {
        self.calls.borrow_mut().push(("idle", Instant::now()));
    }
    fn close_all_connections(&self) {
        self.calls.borrow_mut().push(("all", Instant::now()));
    }
    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        self.listening.set(false);
        self.calls.borrow_mut().push(("close", Instant::now()));
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(230)).await;
        })
    }
}

/// `closeHttpServer(server, graceMs, onGrace)`: a server that is not listening resolves at once, nothing called; otherwise
/// `close()` then `closeIdleConnections()` at once, again every 50 ms, `closeAllConnections()` and `onGrace` once at `graceMs`
/// when the server is still not closed, and no call after it resolved.
#[tokio::test]
async fn close_http_server_polls_idle_connections_every_50_ms_and_destroys_all_at_the_grace() {
    helpers::in_local(async {
        let idle = Rc::new(Fake::default());
        close_http_server(idle.clone(), Some(100), None).await;
        assert!(idle.calls.borrow().is_empty());

        let f = Rc::new(Fake::default());
        f.listening.set(true);
        let graced = Rc::new(std::cell::Cell::new(0));
        let g2 = graced.clone();
        let t0 = Instant::now();
        close_http_server(
            f.clone(),
            Some(120),
            Some(Rc::new(move || g2.set(g2.get() + 1))),
        )
        .await;
        assert_eq!(graced.get(), 1);
        let calls = f.calls.borrow().clone();
        let names: Vec<&str> = calls.iter().map(|c| c.0).collect();
        assert_eq!(names[0], "close");
        assert_eq!(names[1], "idle");
        assert_eq!(names.iter().filter(|n| **n == "all").count(), 1);
        let polls = names.iter().filter(|n| **n == "idle").count();
        assert!((4..=5).contains(&polls), "{names:?}"); // at 0, 50, 100, 150, 200 ms (the close resolves at 230 ms)
        let all_at = calls
            .iter()
            .find(|c| c.0 == "all")
            .unwrap()
            .1
            .duration_since(t0);
        assert!(
            all_at >= Duration::from_millis(115) && all_at < Duration::from_millis(180),
            "{all_at:?}"
        );
        let n = calls.len();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(f.calls.borrow().len(), n); // timers cleared
    })
    .await;
}

/// The metrics trait is optional (`None` = not measured) and an implementation sees every response and the output bytes
/// (`node:src/http/server.ts`: `outputBytes`, `mediaRequest`, `httpResponse`).
#[tokio::test]
async fn metrics_hooks_see_responses_and_output_bytes() {
    run(10000, async {
        use neolab_media_engine::http::server::MediaKind;
        #[derive(Default)]
        struct M {
            bytes: RefCell<Vec<usize>>,
            requests: RefCell<Vec<&'static str>>,
            statuses: RefCell<Vec<u16>>,
        }
        impl HttpMetrics for M {
            fn output_bytes(&self, n: usize) {
                self.bytes.borrow_mut().push(n);
            }
            fn media_request(&self, kind: MediaKind, _secs: f64) {
                self.requests.borrow_mut().push(kind.as_str());
            }
            fn http_response(&self, listener: &str, code: u16) {
                assert_eq!(listener, "media");
                self.statuses.borrow_mut().push(code);
            }
        }
        let m = Rc::new(M::default());
        let f = start_hls_with(HlsOptions {
            metrics: Some(m.clone()),
            ..Default::default()
        })
        .await;
        let p = Producer::new(f.store.output(CID, SID));
        p.up_to(1);
        assert_eq!(get(&f.base(), PL).await.status, 200);
        assert_eq!(
            get(&f.base(), "/live/conn-1/part-0.0.m4s").await.status,
            200
        );
        assert_eq!(get(&f.base(), "/nothing").await.status, 404);
        assert_eq!(*m.statuses.borrow(), [200, 200, 404]);
        assert!(m.bytes.borrow().contains(&8), "{:?}", m.bytes.borrow());
        assert!(
            m.requests.borrow().contains(&"playlist") && m.requests.borrow().contains(&"media"),
            "{:?}",
            m.requests.borrow()
        );
        f.stop().await;
    })
    .await;
}
