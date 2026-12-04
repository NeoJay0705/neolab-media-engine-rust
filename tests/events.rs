//! Translation of `test/events.test.ts` of the Node engine (v0.1.0): the lifecycle event sender. 13 `it` cases, 13 Rust tests,
//! no templated title. The receiver is a `crate::http::h1::H1Server` on a loopback port (Node: `node:http`), driven the same
//! way: handlers answer, delay, hang or redirect; "down" is a bound port whose connections are dropped.
//!
//! Deviation: the throwing metric callback of the P5 test is a panicking closure (the sender catches it and logs
//! `events_callback_failed`, see `src/events.rs`).

mod helpers;

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use helpers::in_local;
use helpers::metadata::{sleep, until as until_ms};
use neolab_media_engine::config::EventsConfig;
use neolab_media_engine::events::{Endpoints, EventSender, EventSenderOptions};
use neolab_media_engine::http::h1::{H1Options, H1Server, Handler, ResponseHandle};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::rtmp::lifecycle::{Snapshot, SnapshotState};
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const SECRET: &str = "s3cr3t-hook-value-xyz";

struct Received {
    authorization: Option<String>,
    content_type: Option<String>,
    events: Vec<Value>,
}

type Reply = Rc<dyn Fn(&ResponseHandle, usize)>;

struct Receiver {
    port: u16,
    url: String,
    requests: Rc<RefCell<Vec<Received>>>,
    max_concurrent: Rc<Cell<usize>>,
    closed_sockets: Rc<Cell<usize>>,
    /// Connections are dropped before any request is read while true.
    down: Rc<Cell<bool>>,
    h1: Rc<H1Server>,
    accept: RefCell<Option<JoinHandle<()>>>,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if let Some(a) = self.accept.borrow_mut().take() {
            a.abort();
        }
        self.h1.close_all_connections();
    }
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn ok_reply() -> Reply {
    Rc::new(|res, _| res.send(200, vec![], vec![]))
}

/// A receiver on a fixed port; call `listen()` (possibly later) to bring it up.
fn receiver(reply: Reply) -> Receiver {
    let port = free_port();
    let requests: Rc<RefCell<Vec<Received>>> = Rc::default();
    let (max_concurrent, closed_sockets) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let inflight = Rc::new(Cell::new(0usize));
    let handler: Handler = {
        let (requests, max_concurrent, closed_sockets, inflight) = (
            Rc::clone(&requests),
            Rc::clone(&max_concurrent),
            Rc::clone(&closed_sockets),
            Rc::clone(&inflight),
        );
        Rc::new(move |req, res| {
            inflight.set(inflight.get() + 1);
            max_concurrent.set(max_concurrent.get().max(inflight.get()));
            let done = Rc::new(Cell::new(false));
            {
                let (inflight, done, closed_sockets, res2) = (
                    Rc::clone(&inflight),
                    Rc::clone(&done),
                    Rc::clone(&closed_sockets),
                    res.clone(),
                );
                res.on_close(move || {
                    if !done.get() {
                        done.set(true);
                        inflight.set(inflight.get() - 1);
                    }
                    if !res2.writable_ended() {
                        closed_sockets.set(closed_sockets.get() + 1);
                    }
                });
            }
            let (requests, reply, res) = (Rc::clone(&requests), Rc::clone(&reply), res.clone());
            let (authorization, content_type) =
                (req.header("authorization"), req.header("content-type"));
            req.body.read_all(10 << 20, move |b| {
                let body: Value =
                    serde_json::from_slice(&b.expect("request body")).expect("JSON body");
                let events = body["events"].as_array().expect("events").clone();
                requests.borrow_mut().push(Received {
                    authorization,
                    content_type,
                    events,
                });
                let n = requests.borrow().len();
                reply(&res, n);
            });
        })
    };
    Receiver {
        port,
        url: format!("http://127.0.0.1:{port}/events"),
        requests,
        max_concurrent,
        closed_sockets,
        down: Rc::new(Cell::new(false)),
        h1: H1Server::new(handler, H1Options::default()),
        accept: RefCell::new(None),
    }
}

impl Receiver {
    async fn listen(&self) {
        // The port was reserved by free_port() and released; bounded retry in case something grabbed it meanwhile.
        let mut attempt = 1;
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", self.port)).await {
                Ok(l) => break l,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < 5 => {
                    attempt += 1;
                    sleep(100).await;
                }
                Err(e) => panic!("{e}"),
            }
        };
        let (h1, down) = (Rc::clone(&self.h1), Rc::clone(&self.down));
        *self.accept.borrow_mut() = Some(tokio::task::spawn_local(async move {
            while let Ok((s, peer)) = listener.accept().await {
                if down.get() {
                    drop(s);
                } else {
                    h1.serve_from(s, peer.ip().to_string());
                }
            }
        }));
    }

    fn seqs(&self) -> Vec<u64> {
        self.requests
            .borrow()
            .iter()
            .flat_map(|q| q.events.iter().map(|e| e["seq"].as_u64().unwrap()))
            .collect()
    }

    fn count(&self) -> usize {
        self.requests.borrow().len()
    }

    fn batch_seqs(&self, i: usize) -> Vec<u64> {
        self.requests.borrow()[i]
            .events
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect()
    }
}

struct Made {
    sender: EventSender,
    lines: Rc<RefCell<Vec<String>>>,
}

fn make_sender(
    url: &str,
    over: impl FnOnce(&mut EventSenderOptions),
    timeout_ms: u64,
    buffer_size: u64,
) -> Made {
    let lines: Rc<RefCell<Vec<String>>> = Rc::default();
    let l = Rc::clone(&lines);
    let logger = create_logger(
        Some(Rc::new(move |s: &str| l.borrow_mut().push(s.to_string()))),
        None,
        None,
    );
    let mut opts = EventSenderOptions::new("node-1", "boot-1", || SECRET.to_string(), logger);
    opts.initial_backoff_ms = Some(20);
    opts.max_backoff_ms = Some(80);
    over(&mut opts);
    let sender = EventSender::new(
        EventsConfig {
            url: url.to_string(),
            timeout_ms,
            buffer_size,
        },
        opts,
    );
    Made { sender, lines }
}

fn plain(url: &str) -> Made {
    make_sender(url, |_| {}, 2000, 10000)
}

fn snap(n: u64, stream_id: Option<String>) -> Snapshot {
    Snapshot {
        connection_id: format!("conn-{n}"),
        stream_id,
        state: SnapshotState::Ready,
        stalled: false,
        started_at: 1,
        last_media_at: None,
    }
}

fn s(n: u64) -> Snapshot {
    snap(n, Some(format!("stream-{n}")))
}

fn ep() -> Endpoints {
    Endpoints {
        media: "m".into(),
        control: "c".into(),
        metadata: "x".into(),
    }
}

async fn until(cond: impl Fn() -> bool) {
    until_ms(cond, 5000, "condition").await;
}

async fn until_in(cond: impl Fn() -> bool, ms: u64) {
    until_ms(cond, ms, "condition").await;
}

fn warnings(lines: &Rc<RefCell<Vec<String>>>, msg: &str) -> Vec<Value> {
    lines
        .borrow()
        .iter()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|o| o["level"] == json!("warn") && o["msg"] == json!(msg))
        .collect()
}

fn keys_sorted(e: &Value) -> Vec<String> {
    let mut k: Vec<String> = e.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn with(common: &[&str], extra: &[&str]) -> Vec<String> {
    let mut k: Vec<String> = common
        .iter()
        .chain(extra.iter())
        .map(|s| s.to_string())
        .collect();
    k.sort();
    k
}

// ---------------------------------------------------------------- events: order, seq, wire format

/// `events: order, seq, wire format` / delivers N>100 events in order, batches <= 100, one in flight, bearer + content-type, exact fields (test/events.test.ts:140)
#[tokio::test]
async fn delivers_n_100_events_in_order_batches_100_one_in_flight_bearer_content_type_exact_fields()
{
    in_local(async {
        let r = receiver(Rc::new(|res, _| {
            let res = res.clone();
            tokio::task::spawn_local(async move {
                sleep(5).await;
                res.send(204, vec![], vec![]);
            });
        }));
        r.listen().await;
        let Made { sender, .. } = plain(&r.url);
        sender.node_up(&Endpoints { media: "https://m.example".into(), control: "http://c.example".into(), metadata: "http://c.example/v1/metadata/subscribe".into() });
        let total: u64 = 345;
        for i in 1..total {
            match i % 4 {
                0 => sender.ready(&s(i)),
                1 => sender.stalled(&s(i)),
                2 => sender.recovered(&s(i)),
                _ => sender.closed(&snap(i, if i % 8 == 3 { None } else { Some(format!("stream-{i}")) }), CloseReason::Unpublished),
            }
        }
        sender.start();
        until(|| r.seqs().len() as u64 >= total).await;
        sender.flush(1000).await;

        assert_eq!(r.seqs(), (1..=total).collect::<Vec<_>>());
        assert_eq!(r.requests.borrow().iter().map(|q| q.events.len()).max().unwrap(), 100);
        assert!(r.requests.borrow().iter().all(|q| q.events.len() <= 100));
        assert_eq!(r.max_concurrent.get(), 1);
        for q in r.requests.borrow().iter() {
            assert_eq!(q.authorization.as_deref(), Some(format!("Bearer {SECRET}").as_str()));
            assert_eq!(q.content_type.as_deref(), Some("application/json"));
        }
        let all: Vec<Value> = r.requests.borrow().iter().flat_map(|q| q.events.clone()).collect();
        let common = ["bootId", "nodeId", "seq", "ts", "type"];
        for e in &all {
            assert_eq!(e["nodeId"], json!("node-1"));
            assert_eq!(e["bootId"], json!("boot-1"));
            assert!(e["ts"].is_i64() || e["ts"].is_u64(), "{}", e["ts"]);
            let keys = keys_sorted(e);
            match e["type"].as_str().unwrap() {
                "node_up" => {
                    assert_eq!(keys, with(&common, &["endpoints"]));
                    assert_eq!(e["endpoints"], json!({"media": "https://m.example", "control": "http://c.example", "metadata": "http://c.example/v1/metadata/subscribe"}));
                }
                "closed" => {
                    assert_eq!(keys, with(&common, &["connectionId", "reason", "streamId"]));
                    assert_eq!(e["reason"], json!("unpublished"));
                    assert!(e["streamId"].is_null() || e["streamId"].is_string());
                }
                _ => {
                    assert_eq!(keys, with(&common, &["connectionId", "streamId"]));
                    assert!(e["streamId"].is_string());
                }
            }
        }
        assert!(all.iter().any(|e| e["type"] == json!("closed") && e["streamId"].is_null()));
        let types: BTreeSet<&str> = all.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(types, BTreeSet::from(["node_up", "ready", "stalled", "recovered", "closed"]));
    })
    .await;
}

/// `events: order, seq, wire format` / sends nothing before start(); node_up is seq 1 afterwards (test/events.test.ts:188)
#[tokio::test]
async fn sends_nothing_before_start_node_up_is_seq_1_afterwards() {
    in_local(async {
        let r = receiver(ok_reply());
        r.listen().await;
        let Made { sender, .. } = plain(&r.url);
        sender.node_up(&Endpoints {
            media: "m".into(),
            control: "c".into(),
            metadata: "x".into(),
        });
        sender.ready(&s(1));
        sender.closed(&s(1), CloseReason::Disconnected);
        sleep(300).await;
        assert_eq!(r.count(), 0);
        sender.start();
        until(|| r.seqs().len() >= 3).await;
        assert_eq!(r.seqs(), [1, 2, 3]);
        assert_eq!(r.requests.borrow()[0].events[0]["type"], json!("node_up"));
        sender.flush(500).await;
    })
    .await;
}

// ---------------------------------------------------------------- events: retry

/// `events: retry` / retries the same batch after 500 responses (test/events.test.ts:206)
#[tokio::test]
async fn retries_the_same_batch_after_500_responses() {
    in_local(async {
        let r = receiver(Rc::new(|res, n| {
            res.send(if n <= 2 { 500 } else { 200 }, vec![], vec![])
        }));
        r.listen().await;
        let Made { sender, .. } = plain(&r.url);
        sender.node_up(&ep());
        sender.ready(&s(1));
        sender.start();
        until(|| r.count() >= 3).await;
        assert_eq!(
            (0..3).map(|i| r.batch_seqs(i)).collect::<Vec<_>>(),
            vec![vec![1, 2], vec![1, 2], vec![1, 2]]
        );
        assert_eq!(r.requests.borrow()[0].events, r.requests.borrow()[2].events);
        // an event emitted during the retry loop is a later batch, never merged into the failed one
        sender.stalled(&s(1));
        until(|| r.seqs().len() >= 7).await;
        assert_eq!(r.batch_seqs(3), [3]);
        sender.flush(500).await;
    })
    .await;
}

/// `events: retry` / retries after connection refused and delivers once the receiver is up (test/events.test.ts:223)
#[tokio::test]
async fn retries_after_connection_refused_and_delivers_once_the_receiver_is_up() {
    in_local(async {
        let r = receiver(ok_reply());
        let Made { sender, lines } = plain(&r.url);
        sender.node_up(&ep());
        sender.ready(&s(1));
        sender.start();
        until(|| warnings(&lines, "events_delivery_failed").len() > 1).await;
        r.listen().await;
        until(|| r.seqs().len() >= 2).await;
        assert_eq!(r.seqs(), [1, 2]);
        sender.flush(500).await;
    })
    .await;
}

/// `events: retry` / treats 3xx as failure, never follows the redirect, retries at the original URL (test/events.test.ts:236)
#[tokio::test]
async fn treats_3xx_as_failure_never_follows_the_redirect_retries_at_the_original_url() {
    in_local(async {
        let target = receiver(ok_reply());
        target.listen().await;
        let ok = Rc::new(Cell::new(false));
        let r = {
            let (ok, location) = (Rc::clone(&ok), target.url.clone());
            receiver(Rc::new(move |res, _| {
                if ok.get() {
                    res.send(200, vec![], vec![]);
                } else {
                    res.send(302, vec![("Location".into(), location.clone())], vec![]);
                }
            }))
        };
        r.listen().await;
        let Made { sender, .. } = plain(&r.url);
        sender.node_up(&ep());
        sender.start();
        until(|| r.count() >= 3).await;
        ok.set(true);
        until(|| r.count() >= 4).await;
        sender.flush(500).await;
        assert_eq!(target.count(), 0);
        assert!(
            r.requests
                .borrow()
                .iter()
                .all(|q| q.events.len() == 1 && q.events[0]["seq"] == json!(1))
        );
        assert_eq!(r.count(), 4);
    })
    .await;
}

// ---------------------------------------------------------------- events: bounded buffer

/// `events: bounded buffer` / drops the oldest waiting events, leaves a seq gap, logs the count once per attempt (no per-event warn) (test/events.test.ts:259)
#[tokio::test]
async fn drops_the_oldest_waiting_events_leaves_a_seq_gap_logs_the_count_once_per_attempt_no_per_event_warn()
 {
    in_local(async {
        let r = receiver(ok_reply());
        let Made { sender, lines } = make_sender(&r.url, |_| {}, 2000, 5);
        sender.start();
        sender.ready(&s(1)); // seq 1 becomes the in-flight batch (receiver down)
        until(|| !warnings(&lines, "events_delivery_failed").is_empty()).await;
        for i in 2..=20 {
            sender.ready(&s(i));
        }
        let failed_before = warnings(&lines, "events_delivery_failed").len();
        until(|| warnings(&lines, "events_delivery_failed").len() >= failed_before + 2).await; // several failed attempts
        r.listen().await;
        until(|| r.seqs().len() >= 6).await;
        sender.flush(1000).await;
        assert_eq!(r.batch_seqs(0), [1]);
        assert_eq!(r.seqs(), [1, 16, 17, 18, 19, 20]);
        let drops = warnings(&lines, "events_dropped");
        // 14 events were dropped (seq 2..15) in one synchronous burst; the report is per attempt, so exactly one line
        assert_eq!(drops.len(), 1);
        assert_eq!(
            drops
                .iter()
                .map(|o| o["dropped"].as_u64().unwrap())
                .sum::<u64>(),
            14
        );
        assert!(drops.iter().all(|o| o["dropped"].as_u64().unwrap() > 0));
    })
    .await;
}

/// `events: bounded buffer` / events queued before start() are bounded too (test/events.test.ts:280)
#[tokio::test]
async fn events_queued_before_start_are_bounded_too() {
    in_local(async {
        let r = receiver(ok_reply());
        r.listen().await;
        let Made { sender, lines } = make_sender(&r.url, |_| {}, 2000, 5);
        for i in 1..=20 {
            sender.ready(&s(i));
        }
        sender.start();
        until(|| r.seqs().len() >= 5).await;
        sender.flush(500).await;
        assert_eq!(r.seqs(), [16, 17, 18, 19, 20]);
        let drops = warnings(&lines, "events_dropped");
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0]["dropped"], json!(15));
    })
    .await;
}

// ---------------------------------------------------------------- events: flush

/// `events: flush` / is bounded with a receiver that never answers, aborts the request, and the sender stays stopped (test/events.test.ts:296)
#[tokio::test]
async fn is_bounded_with_a_receiver_that_never_answers_aborts_the_request_and_the_sender_stays_stopped()
 {
    in_local(async {
        let r = receiver(Rc::new(|_, _| {})); // hang
        r.listen().await;
        let Made { sender, .. } = make_sender(&r.url, |_| {}, 30000, 10000);
        sender.node_up(&ep());
        sender.start();
        until(|| r.count() >= 1).await;
        let t0 = Instant::now();
        sender.flush(1000).await;
        let dt = t0.elapsed();
        assert!(dt >= Duration::from_millis(900), "{dt:?}");
        assert!(dt < Duration::from_millis(2000), "{dt:?}");
        until_in(|| r.closed_sockets.get() >= 1, 1000).await;
        let n = r.count();
        sender.ready(&s(1));
        sleep(300).await;
        assert_eq!(r.count(), n);
    })
    .await;
}

/// `events: flush` / is bounded with the receiver down (test/events.test.ts:315)
#[tokio::test]
async fn is_bounded_with_the_receiver_down() {
    in_local(async {
        let r = receiver(ok_reply());
        // "Down" = the port is bound (so it cannot be taken by someone else meanwhile) but every connection is dropped before
        // any HTTP request is read; "up" later = the same server starts serving, without re-binding a released port.
        r.down.set(true);
        r.listen().await;
        let Made { sender, lines } = make_sender(
            &r.url,
            |o| {
                o.initial_backoff_ms = Some(500);
                o.max_backoff_ms = Some(10000);
            },
            2000,
            10000,
        );
        sender.node_up(&ep());
        sender.start();
        until(|| !warnings(&lines, "events_delivery_failed").is_empty()).await;
        assert_eq!(r.count(), 0);
        let t0 = Instant::now();
        sender.flush(1000).await;
        assert!(t0.elapsed() < Duration::from_millis(2000));
        r.down.set(false); // the receiver comes up after the flush
        sender.ready(&s(1));
        sleep(300).await;
        assert_eq!(r.count(), 0);
    })
    .await;
}

/// `events: flush` / wakes a sleeping backoff and delivers well before it would have elapsed (test/events.test.ts:338)
#[tokio::test]
async fn wakes_a_sleeping_backoff_and_delivers_well_before_it_would_have_elapsed() {
    in_local(async {
        let r = receiver(Rc::new(|res, n| {
            res.send(if n == 1 { 500 } else { 200 }, vec![], vec![])
        }));
        r.listen().await;
        let Made { sender, .. } = make_sender(
            &r.url,
            |o| {
                o.initial_backoff_ms = Some(5000);
                o.max_backoff_ms = Some(5000);
            },
            2000,
            10000,
        );
        sender.node_up(&ep());
        sender.ready(&s(1));
        sender.start();
        until(|| r.count() >= 1).await;
        sleep(100).await; // now sleeping a 5 s backoff
        sender.stalled(&s(1)); // new events do not cut the backoff short
        sleep(100).await;
        assert_eq!(r.count(), 1);
        let t0 = Instant::now();
        sender.flush(3000).await;
        assert!(t0.elapsed() < Duration::from_millis(1000));
        let seqs = r.seqs();
        assert_eq!(seqs[seqs.len() - 3..], [1, 2, 3]);
    })
    .await;
}

/// `events: flush` / resolves at once when never started or nothing is pending (test/events.test.ts:356)
#[tokio::test]
async fn resolves_at_once_when_never_started_or_nothing_is_pending() {
    in_local(async {
        let r = receiver(ok_reply());
        r.listen().await;
        let a = plain(&r.url).sender;
        a.node_up(&ep());
        a.flush(1000).await;
        let b = plain(&r.url).sender;
        b.start();
        let t0 = Instant::now();
        b.flush(1000).await;
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert_eq!(r.count(), 0);
    })
    .await;
}

// ---------------------------------------------------------------- events: metric callbacks (P5)

/// `events: metric callbacks (P5)` / onDropped gets the count of events dropped by an overflow; onDeliveryFailed fires once per failed attempt; a throwing callback does not break the sender (test/events.test.ts:372)
#[tokio::test]
async fn on_dropped_gets_the_count_of_events_dropped_by_an_overflow_on_delivery_failed_fires_once_per_failed_attempt_a_throwing_callback_does_not_break_the_sender()
 {
    in_local(async {
        let r = receiver(ok_reply());
        let (dropped, failed) = (Rc::new(Cell::new(0usize)), Rc::new(Cell::new(0usize)));
        let Made { sender, lines } = {
            let (d, f) = (Rc::clone(&dropped), Rc::clone(&failed));
            make_sender(
                &r.url,
                move |o| {
                    o.on_dropped = Some(Box::new(move |n| {
                        d.set(d.get() + n);
                        panic!("boom");
                    }));
                    o.on_delivery_failed = Some(Box::new(move || f.set(f.get() + 1)));
                },
                2000,
                5,
            )
        };
        sender.start();
        sender.ready(&s(1)); // in flight, receiver down
        until(|| failed.get() >= 1).await;
        for i in 2..=20 {
            sender.ready(&s(i));
        }
        assert_eq!(dropped.get(), 14);
        let failed_before = failed.get();
        assert!(failed_before >= 1);
        assert!(warnings(&lines, "events_delivery_failed").len() >= failed_before);
        r.listen().await;
        until(|| r.seqs().len() >= 6).await;
        let failed_after = failed.get();
        sender.flush(1000).await;
        assert_eq!(failed.get(), failed_after); // successful deliveries are not failures
        assert_eq!(r.seqs(), [1, 16, 17, 18, 19, 20]);
    })
    .await;
}

// ---------------------------------------------------------------- events: secrets

/// `events: secrets` / never logs the secret, even through failures, drops and flush (test/events.test.ts:405)
#[tokio::test]
async fn never_logs_the_secret_even_through_failures_drops_and_flush() {
    in_local(async {
        let r = receiver(Rc::new(|res, n| {
            res.send(if n < 3 { 500 } else { 200 }, vec![], vec![])
        }));
        let Made { sender, lines } = make_sender(&r.url, |_| {}, 2000, 2);
        sender.start();
        for i in 1..=8 {
            sender.ready(&s(i));
        }
        sleep(100).await;
        r.listen().await;
        sender.flush(1000).await;
        assert!(!lines.borrow().is_empty());
        assert!(!lines.borrow().join("").contains(SECRET));
    })
    .await;
}
