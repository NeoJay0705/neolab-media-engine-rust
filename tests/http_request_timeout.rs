//! RO (R-06): the request timeout of `src/http/h1.rs` as Node's `http` module (timeouts shortened on both servers, see
//! `helpers/nodehttp.rs`; the Node engine itself cannot be given other timeouts than Node's defaults of 300 s).
//!
//! Measured on Node 22.23: `requestTimeout` covers receiving the request (head and body), not the response. The check
//! (every `connectionsCheckingInterval`) answers a request whose body is still incomplete after `requestTimeout` with
//! `HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n` and closes the connection: while a handler waits for the body,
//! and also when the handler answered without reading it and the response is written. A request that is complete stops
//! counting at once: a response that takes longer than `requestTimeout` leaves no 408 for the next request on the connection.

mod helpers;

use std::time::{Duration, Instant};

use helpers::in_local;
use helpers::nodehttp::{Client, NodeHttp, RustHttp};
use neolab_media_engine::http::h1::H1Options;

fn opts() -> H1Options {
    H1Options {
        keep_alive_ms: 5000,
        headers_timeout_ms: 1000,
        request_timeout_ms: 2000,
        check_interval_ms: 500,
    }
}

const PUT_PARTIAL: &[u8] = b"PUT /x HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n12345";

struct Seen {
    lines: Vec<String>,
    text: String,
    closed_after: Option<Duration>,
}

async fn seen(c: &Client, cap: Duration) -> Seen {
    let closed_after = c.wait_closed(cap).await;
    Seen {
        lines: c.status_lines(),
        text: c.text(),
        closed_after,
    }
}

/// Runs `scenario` against the Node and the Rust server; the observations must be alike.
async fn compare<F, Fut>(name: &str, scenario: F) -> (Seen, Seen)
where
    F: Fn(u16) -> Fut,
    Fut: std::future::Future<Output = Seen>,
{
    let node = NodeHttp::start(&opts());
    let n = scenario(node.port).await;
    let rust = RustHttp::start(opts()).await;
    let r = scenario(rust.port).await;
    println!(
        "{name}: node {:?} closed {:?} | rust {:?} closed {:?}",
        n.text, n.closed_after, r.text, r.closed_after
    );
    (n, r)
}

fn strip(s: &str) -> String {
    // Date differs; compare the response with the Date line removed
    s.split("\r\n")
        .filter(|l| !l.starts_with("Date: "))
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// A client that withholds the rest of the body, the handler reads the body: 408 + close after `requestTimeout`.
#[tokio::test]
async fn withheld_body_while_the_handler_reads_it_is_answered_408_like_node() {
    in_local(async {
        let (n, r) = compare("body withheld", |port| async move {
            let mut c = Client::open(port).await;
            assert!(c.send(PUT_PARTIAL).await);
            seen(&c, Duration::from_secs(8)).await
        })
        .await;
        assert_eq!(
            n.text, "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n",
            "what Node sends"
        );
        assert_eq!(r.text, n.text);
        let (a, b) = (
            n.closed_after.unwrap(),
            r.closed_after.expect("rust closed the connection"),
        );
        assert!(
            a > Duration::from_millis(1900) && a < Duration::from_millis(3000),
            "{a:?}"
        );
        assert!(
            a.abs_diff(b) < Duration::from_millis(700),
            "node {a:?}, rust {b:?}"
        );
    })
    .await;
}

/// The head is complete, the body never starts: the same.
#[tokio::test]
async fn body_that_never_starts_is_answered_408_like_node() {
    in_local(async {
        let (n, r) = compare("no body at all", |port| async move {
            let mut c = Client::open(port).await;
            assert!(
                c.send(b"POST /x HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n")
                    .await
            );
            seen(&c, Duration::from_secs(8)).await
        })
        .await;
        assert_eq!(
            n.text,
            "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(r.text, n.text);
        assert!(
            n.closed_after.unwrap().abs_diff(r.closed_after.unwrap()) < Duration::from_millis(700)
        );
    })
    .await;
}

/// The handler answered without reading the body and the body is withheld: the response is sent, then Node answers 408
/// after `requestTimeout` and closes the connection.
#[tokio::test]
async fn withheld_body_after_an_early_response_is_answered_408_like_node() {
    in_local(async {
        let (n, r) = compare("early response, body withheld", |port| async move {
            let mut c = Client::open(port).await;
            assert!(
                c.send(b"PUT /nb HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n12345")
                    .await
            );
            seen(&c, Duration::from_secs(8)).await
        })
        .await;
        assert_eq!(n.lines, ["HTTP/1.1 200 OK", "HTTP/1.1 408 Request Timeout"]);
        assert_eq!(r.lines, n.lines);
        assert!(n.text.contains("\r\n\r\nearlyHTTP/1.1 408"), "{:?}", n.text);
        assert!(
            r.text
                .ends_with("HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n")
        );
        assert!(
            n.closed_after.unwrap().abs_diff(r.closed_after.unwrap()) < Duration::from_millis(700)
        );
    })
    .await;
}

/// A body that is sent in time is answered normally (the timeout is not armed after the request is complete).
#[tokio::test]
async fn a_body_sent_in_time_is_answered_normally() {
    in_local(async {
        let (n, r) = compare("body in time", |port| async move {
            let mut c = Client::open(port).await;
            assert!(c.send(PUT_PARTIAL).await);
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(c.send(b"67890").await);
            tokio::time::sleep(Duration::from_millis(3500)).await; // longer than the request timeout
            Seen {
                lines: c.status_lines(),
                text: strip(&c.text()),
                closed_after: c.closed_at.get().map(|t| t.duration_since(c.opened)),
            }
        })
        .await;
        assert_eq!(n.lines, ["HTTP/1.1 200 OK"]);
        assert_eq!(r.lines, n.lines);
        assert!(n.closed_after.is_none() && r.closed_after.is_none());
        assert!(r.text.ends_with("body 10"), "{:?}", r.text);
    })
    .await;
}

/// A response that takes longer than `requestTimeout`, then a keep-alive request: no 408 (Node: the request was complete).
#[tokio::test]
async fn a_response_longer_than_the_request_timeout_does_not_expire_the_next_request() {
    in_local(async {
        let (n, r) = compare("long response, next request", |port| async move {
            let mut c = Client::open(port).await;
            assert!(
                c.send(b"GET /slow?ms=3200 HTTP/1.1\r\nHost: x\r\n\r\n")
                    .await
            );
            let t0 = Instant::now();
            while !c.text().contains("1\r\nb\r\n0\r\n\r\n") {
                assert!(
                    t0.elapsed() < Duration::from_secs(8),
                    "slow response: {:?}",
                    c.text()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(c.send(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await);
            tokio::time::sleep(Duration::from_millis(1200)).await; // two checks pass
            Seen {
                lines: c.status_lines(),
                text: String::new(),
                closed_after: c.closed_at.get().map(|t| t.duration_since(c.opened)),
            }
        })
        .await;
        assert_eq!(
            n.lines,
            ["HTTP/1.1 200 OK", "HTTP/1.1 200 OK"],
            "what Node does"
        );
        assert_eq!(r.lines, n.lines);
        assert!(n.closed_after.is_none() && r.closed_after.is_none());
    })
    .await;
}
