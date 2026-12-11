//! RO (R-01): a response that has ended (finished, closed by the client, destroyed) is dropped. The listener lists of a
//! response (`finish`, `close`, `drain`) used to keep callbacks that refer back to the response (the metadata subscription's
//! `drain` listener, the response counter of the HTTP / control servers), an `Rc` cycle that kept every such response (and its
//! connection state) alive for ever. The in-process tests count the live response objects (`h1::live_responses`); the binary
//! test measures the resident memory of the engine over 2000 metadata subscriptions.

mod helpers;

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream as StdStream;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::harness::{p2_required, run, wait_until};
use helpers::hls::*;
use helpers::in_local;
use helpers::media::hls;
use helpers::metadata::{logger_to, metadata_config};
use neolab_media_engine::config::parse_config;
use neolab_media_engine::control::server::{
    ControlRtmp, ControlServerOptions, DrainMode, DrainState, SubscribeHandler,
    create_control_server,
};
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::http::h1::{
    H1Options, H1Server, Handler, Request, ResponseHandle, live_responses,
};
use neolab_media_engine::http::server::{HttpMetrics, MediaKind};
use neolab_media_engine::metadata::{MetadataHub, MetadataHubOptions};
use neolab_media_engine::metrics::engine::{EngineMetricSources, create_engine_metrics};
use neolab_media_engine::reload::credentials::{CredentialSnapshot, Credentials};
use neolab_media_engine::rtmp::lifecycle::Snapshot;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Waits (up to `ms`) until no response object is alive.
async fn all_responses_dropped(ms: u64, what: &str) {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if live_responses() == 0 {
            return;
        }
        assert!(
            Instant::now() < end,
            "{what}: {} response object(s) still alive (a reference cycle keeps them)",
            live_responses()
        );
    }
}

async fn read_some(s: &mut TcpStream) {
    let mut buf = [0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
        .await
        .expect("a response")
        .unwrap();
    assert!(n > 0);
}

const SUBSCRIBE: &[u8] = b"POST /v1/metadata/subscribe HTTP/1.1\r\nHost: x\r\nContent-Length: 20\r\n\r\n{\"streamIds\":[\"s1\"]}";

/// Metadata subscriptions: closed by the client and ended by the hub (`finish`): every response object is dropped.
#[tokio::test]
async fn metadata_subscription_responses_are_dropped_when_they_end() {
    run(30000, async {
        in_local(async {
            let logs: Rc<RefCell<Vec<String>>> = Rc::default();
            let logger = logger_to(&logs);
            let mut cfg = hls();
            cfg.max_segment_duration_sec = 1;
            cfg.window_sec = 3;
            let store = HlsStore::new(StoreOptions {
                hls: cfg,
                logger: Some(logger.clone()),
                mono: None,
            });
            let hub = MetadataHub::new(MetadataHubOptions {
                node_id: "node-test".into(),
                boot_id: "boot-test".into(),
                metadata: metadata_config(100, 5, 30000, 60000),
                store: Rc::new(store.clone()),
                logger,
                backlog_threshold_bytes: None,
                mono: None,
            })
            .unwrap();
            store.set_observer(Rc::new(hub.clone())).unwrap();
            let handler: Handler = {
                let hub = hub.clone();
                Rc::new(move |req, res| hub.handle_subscribe(req, res))
            };
            let h1 = H1Server::new(handler, H1Options::default());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let h1b = Rc::clone(&h1);
            let accept = tokio::task::spawn_local(async move {
                while let Ok((s, peer)) = listener.accept().await {
                    h1b.serve_from(s, peer.ip().to_string());
                }
            });
            assert_eq!(live_responses(), 0);

            // closed by the client
            let mut open = Vec::new();
            for _ in 0..40 {
                let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                s.write_all(SUBSCRIBE).await.unwrap();
                read_some(&mut s).await;
                open.push(s);
            }
            assert_eq!(live_responses(), 40);
            assert_eq!(hub.subscription_count(), 40);
            drop(open);
            wait_until(
                || hub.subscription_count() == 0,
                5000,
                "subscriptions closed",
            )
            .await;
            all_responses_dropped(3000, "subscriptions closed by the client").await;

            // ended by the hub (`res.end()`: `finish`), the clients stay connected
            let mut open = Vec::new();
            for _ in 0..40 {
                let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                s.write_all(SUBSCRIBE).await.unwrap();
                read_some(&mut s).await;
                open.push(s);
            }
            assert_eq!(live_responses(), 40);
            hub.close(2000).await;
            all_responses_dropped(3000, "subscriptions ended by the hub").await;

            drop(open);
            h1.close_all_connections();
            accept.abort();
            store.close();
        })
        .await;
    })
    .await;
}

#[derive(Default)]
struct Rec {
    responses: RefCell<Vec<(String, u16)>>,
}

impl HttpMetrics for Rec {
    fn output_bytes(&self, _n: usize) {}
    fn media_request(&self, _kind: MediaKind, _secs: f64) {}
    fn http_response(&self, listener: &str, code: u16) {
        self.responses
            .borrow_mut()
            .push((listener.to_string(), code));
    }
}

/// Held LL-HLS requests (metrics on) that the client aborts: the response objects are dropped (the request that closes
/// without `finish` leaves its response counter in `finish_cbs`).
#[tokio::test]
async fn held_media_requests_aborted_by_the_client_are_dropped_with_metrics_on() {
    run(30000, async {
        let rec = Rc::new(Rec::default());
        let f = start_hls_with(HlsOptions {
            hls: vec![("holdTimeoutMs", 20000)],
            metrics: Some(rec.clone()),
            ..Default::default()
        })
        .await;
        let p = Producer::new(f.store.output(CID, SID));
        p.up_to(1);
        let before = live_responses();
        let mut open = Vec::new();
        for _ in 0..30 {
            let mut s = TcpStream::connect(f.base()).await.unwrap();
            s.write_all(
                b"GET /live/conn-1/llhls.m3u8?_HLS_msn=3&_HLS_part=0 HTTP/1.1\r\nHost: x\r\n\r\n",
            )
            .await
            .unwrap();
            open.push(s);
        }
        wait_until(|| f.http.held_requests() == 30, 5000, "30 held requests").await;
        assert_eq!(live_responses(), before + 30);
        drop(open);
        wait_until(
            || f.http.held_requests() == 0,
            5000,
            "the held requests are released",
        )
        .await;
        all_responses_dropped(3000, "held requests aborted by the client").await;
        // a request dropped while held is not a response (design §6)
        assert!(
            rec.responses.borrow().is_empty(),
            "{:?}",
            rec.responses.borrow()
        );
        f.stop().await;
    })
    .await;
}

struct NoRtmp;
impl ControlRtmp for NoRtmp {
    fn list(&self) -> Vec<Snapshot> {
        Vec::new()
    }
    fn get(&self, _id: &str) -> Option<Snapshot> {
        None
    }
    fn terminate(&self, _id: &str) -> bool {
        false
    }
    fn is_full(&self) -> bool {
        false
    }
}

/// A subscribe handler whose responses stay open until the client leaves.
struct Hold;
impl SubscribeHandler for Hold {
    fn handle_subscribe(&self, req: Request, res: ResponseHandle) {
        req.body.read_all(usize::MAX, move |_| {
            res.write_head(200, vec![("Content-Type".into(), "text/plain".into())]);
            res.write(Bytes::from_static(b"hello\n"));
        });
    }
}

/// The control server with metrics on: a subscription that the client closes leaves no response object behind.
#[tokio::test]
async fn control_responses_closed_by_the_client_are_dropped_with_metrics_on() {
    run(30000, async {
        in_local(async {
            let mut raw = p2_required();
            raw["nodeId"] = json!("node-test");
            raw["rtmp"] = json!({"host": "127.0.0.1", "port": 0});
            raw["hook"] = json!({"url": "http://127.0.0.1:1/hook", "secret": "h"});
            let config = Rc::new(parse_config(&raw).unwrap());
            let metrics = create_engine_metrics(EngineMetricSources {
                connections: Box::new(|| 0.0),
                drain_mode: Box::new(|| DrainMode::None),
                subscriptions: Box::new(Vec::new),
                max_streams: None,
                transcode: None,
                recording: None,
            });
            let server = create_control_server(ControlServerOptions {
                config,
                node_id: "node-test".into(),
                boot_id: "boot-test".into(),
                logger: neolab_media_engine::log::create_logger(Some(Rc::new(|_: &str| {})), None, None),
                rtmp: Rc::new(NoRtmp),
                drain: Rc::new(DrainState::default()),
                metadata: Rc::new(Hold),
                credentials: Some(Rc::new(Credentials::new(CredentialSnapshot {
                    hook_secret: "h".into(),
                    control_secrets: vec!["ctl".into()],
                    shield_secrets: None,
                    metadata_secrets: vec!["meta".into()],
                }))),
                metrics: Some(Rc::new(metrics)),
                h1: None,
            });
            let port = server.listen().await.unwrap().port;
            assert_eq!(live_responses(), 0);
            let mut open = Vec::new();
            for _ in 0..30 {
                let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                s.write_all(b"POST /v1/metadata/subscribe HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer meta\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                read_some(&mut s).await;
                open.push(s);
            }
            assert_eq!(live_responses(), 30);
            drop(open);
            all_responses_dropped(5000, "control subscriptions closed by the client").await;
            server.close().await;
        })
        .await;
    })
    .await;
}

// ---------------------------------------------------------------- the binary

fn rss_kb(pid: u32) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    s.lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("VmRSS")
}

/// Opens a metadata subscription on the control port (a filter of 500 stream ids, so that a subscription that is kept alive
/// costs real memory), reads the first line and drops the connection.
fn subscribe_and_leave(port: u16, body: &str) {
    let mut s = StdStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        s,
        "POST /v1/metadata/subscribe HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer metadata-secret\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut buf = [0u8; 1024];
    assert!(s.read(&mut buf).unwrap() > 0);
}

/// The engine binary (metrics on): the resident memory is bounded over 2000 metadata subscriptions that the client closes
/// (the leak was ~26 KB per subscription: ~52 MB).
#[test]
fn rss_is_bounded_over_two_thousand_metadata_subscriptions() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let path = dir.join(format!("leaks-{}.json", std::process::id()));
    let config = json!({
        "nodeId": "node-leaks",
        "rtmp": { "host": "127.0.0.1", "port": 0 },
        "hook": { "url": "http://127.0.0.1:1/hook", "secret": "hook-secret" },
        "http": { "host": "127.0.0.1", "port": 0 },
        "control": { "host": "127.0.0.1", "port": 0, "secret": "control-secret" },
        "metadata": { "secret": "metadata-secret" },
        "events": { "url": "http://127.0.0.1:1/events" },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
        "metrics": { "enabled": true, "host": "127.0.0.1", "port": 0 },
    });
    std::fs::write(&path, serde_json::to_string(&config).unwrap()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_neolab-media-engine"))
        .args(["--config", path.to_str().unwrap()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn the engine");
    let out = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines() {
            let Ok(l) = l else { break };
            if tx.send(serde_json::from_str(&l).unwrap()).is_err() {
                // keep draining so that the engine never blocks on its stdout
                continue;
            }
        }
    });
    let mut control = None;
    let start = Instant::now();
    while control.is_none() {
        let l = rx
            .recv_timeout(Duration::from_secs(10).saturating_sub(start.elapsed()))
            .expect("control listening");
        if l["msg"] == "control listening" {
            control = l["port"].as_u64();
        }
    }
    let port = control.unwrap() as u16;
    let pid = child.id();
    let ids: Vec<String> = (0..500).map(|i| format!("stream-{i:04}")).collect();
    let body = json!({ "streamIds": ids }).to_string();
    // warm-up: allocator pools, caches
    for _ in 0..200 {
        subscribe_and_leave(port, &body);
    }
    std::thread::sleep(Duration::from_millis(500));
    let before = rss_kb(pid);
    for _ in 0..2000 {
        subscribe_and_leave(port, &body);
    }
    std::thread::sleep(Duration::from_millis(1000));
    let after = rss_kb(pid);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&path);
    let growth = after.saturating_sub(before);
    println!("rss: {before} kB -> {after} kB over 2000 subscriptions: +{growth} kB");
    assert!(
        growth < 12 * 1024,
        "rss grew by {growth} kB over 2000 subscriptions (leak)"
    );
}
