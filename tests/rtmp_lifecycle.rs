//! Translation of `test/rtmp-lifecycle.test.ts` (Node engine v0.1.0): P2 T1 lifecycle observer, snapshots, terminate,
//! draining and shutdown, with ffmpeg publishing (SIGSTOP/SIGCONT/SIGKILL) and raw RTMP clients.

mod helpers;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use helpers::harness::*;
use helpers::hook_server::HookServer;
use helpers::rtmp_client::RawRtmpClient;
use helpers::{StubReply, start_stub_hook};
use neolab_media_engine::rtmp::amf0::Amf0Value as V;
use neolab_media_engine::rtmp::lifecycle::{LifecycleObserver, Snapshot, SnapshotState};
use neolab_media_engine::rtmp::server::RtmpServer;
use neolab_media_engine::rtmp::sink::CloseReason;
use serde_json::json;
use tokio::sync::oneshot;

struct Setup {
    engine: Engine,
    events: Events,
    /// Count read inside the observer's `closed` callback, per connectionId.
    count_at_closed: Rc<RefCell<HashMap<String, usize>>>,
    _hook: Option<HookServer>,
}

/// The `observer` of `setupWith`: records like `recordingObserver`, and reads `connectionCount()` inside `closed`.
struct CountingObserver {
    inner: Rc<RecordingObserver>,
    server: Rc<RefCell<Option<RtmpServer>>>,
    count: Rc<RefCell<HashMap<String, usize>>>,
}

impl LifecycleObserver for CountingObserver {
    fn ready(&self, s: &Snapshot) {
        self.inner.ready(s);
    }
    fn stalled(&self, s: &Snapshot) {
        self.inner.stalled(s);
    }
    fn recovered(&self, s: &Snapshot) {
        self.inner.recovered(s);
    }
    fn closed(&self, s: &Snapshot, r: CloseReason) {
        let n = self.server.borrow().as_ref().unwrap().connection_count();
        self.count.borrow_mut().insert(s.connection_id.clone(), n);
        self.inner.closed(s, r);
    }
}

async fn setup(opts: EngineOptions, ready_on_first_video: bool) -> Setup {
    let hook = HookServer::start(HOOK_SECRET, json!({ STREAM_KEY: "stream-1" })).await;
    let mut s = setup_with(&hook.url(), opts, ready_on_first_video).await;
    s._hook = Some(hook);
    s
}

async fn setup_with(hook_url: &str, mut opts: EngineOptions, ready_on_first_video: bool) -> Setup {
    let (rec, events) = recording_observer();
    let count_at_closed = Rc::new(RefCell::new(HashMap::new()));
    let server_cell: Rc<RefCell<Option<RtmpServer>>> = Rc::new(RefCell::new(None));
    opts.hook_url = Some(hook_url.to_string());
    opts.ready_on_first_video = ready_on_first_video;
    opts.observer = Some(Rc::new(CountingObserver {
        inner: rec,
        server: Rc::clone(&server_cell),
        count: Rc::clone(&count_at_closed),
    }));
    let engine = start_engine(opts).await;
    *server_cell.borrow_mut() = Some(engine.server.clone());
    Setup {
        engine,
        events,
        count_at_closed,
        _hook: None,
    }
}

fn find_event(events: &Events, kind: &str) -> Option<ObservedEvent> {
    events.borrow().iter().find(|e| e.kind == kind).cloned()
}

fn s(x: &str) -> V {
    V::String(x.to_string())
}

/// Performs the RTMP command sequence up to `publish` on a raw client.
async fn raw_publish(port: u16) -> RawRtmpClient {
    let c = RawRtmpClient::connect(port).await.unwrap();
    c.handshake().await;
    c.connect_app("live");
    c.send_command(0, &[s("createStream"), V::Number(2.0), V::Null]);
    c.send_command(
        1,
        &[
            s("publish"),
            V::Number(3.0),
            V::Null,
            s(STREAM_KEY),
            s("live"),
        ],
    );
    c
}

/// `(1) observer sequence ready -> stalled -> recovered -> closed (SIGSTOP/SIGCONT)` (rtmp-lifecycle.test.ts:55)
#[tokio::test]
async fn t1_observer_sequence_ready_stalled_recovered_closed_sigstop_sigcont() {
    run(60000, async {
        let Setup {
            engine,
            events,
            _hook,
            ..
        } = setup(
            EngineOptions::default()
                .rtmp("stallTimeoutMs", 1000)
                .rtmp("noMediaTimeoutMs", 20000),
            true,
        )
        .await;
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        wait_for(|| find_event(&events, "ready"), 20000, "ready").await;
        assert_eq!(event_types(&events), ["ready"]);
        ff.kill("STOP");
        wait_for(|| find_event(&events, "stalled"), 10000, "stalled").await;
        let l = engine.server.list();
        assert_eq!(l[0].state, SnapshotState::Ready);
        assert!(l[0].stalled);
        ff.kill("CONT");
        wait_for(|| find_event(&events, "recovered"), 10000, "recovered").await;
        let l = engine.server.list();
        assert_eq!(l[0].state, SnapshotState::Ready);
        assert!(!l[0].stalled);
        ff.kill("KILL");
        wait_for(|| find_event(&events, "closed"), 10000, "closed").await;
        assert_eq!(
            event_types(&events),
            ["ready", "stalled", "recovered", "closed"]
        );
        let ev = events.borrow().clone();
        let ids: std::collections::HashSet<_> = ev
            .iter()
            .map(|e| e.snapshot.connection_id.clone())
            .collect();
        assert_eq!(ids.len(), 1);
        assert_eq!(ev[3].reason, Some(CloseReason::Disconnected));
        assert_eq!(ev[3].snapshot.stream_id.as_deref(), Some("stream-1"));
        assert_eq!(ev[3].snapshot.state, SnapshotState::Ready);
        assert_eq!(engine.server.connection_count(), 0);
        engine.stop().await;
    })
    .await;
}

/// `(2a) hook denial: closed exactly once, streamId null, not left in the registry` (rtmp-lifecycle.test.ts:75)
#[tokio::test]
async fn t2a_hook_denial_closed_exactly_once_stream_id_null_not_left_in_the_registry() {
    run(30000, async {
        let stub = start_stub_hook(|_| {
            StubReply::status(
                200,
                &[("content-type", "application/json")],
                r#"{"allow":false}"#,
            )
        })
        .await;
        let Setup {
            engine,
            events,
            count_at_closed,
            _hook,
            ..
        } = setup_with(&stub.url, EngineOptions::default(), true).await;
        spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        wait_until(|| !events.borrow().is_empty(), 20000, "closed").await;
        sleep(300).await;
        let ev = events.borrow().clone();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, "closed");
        assert_eq!(ev[0].reason, Some(CloseReason::Rejected));
        assert_eq!(ev[0].snapshot.stream_id, None);
        assert_eq!(ev[0].snapshot.state, SnapshotState::Admitting);
        assert_eq!(ev[0].snapshot.last_media_at, None);
        assert_eq!(count_at_closed.borrow()[&ev[0].snapshot.connection_id], 0);
        assert!(engine.server.list().is_empty());
        assert_eq!(stub.requests.borrow().len(), 1);
        engine.stop().await;
    })
    .await;
}

/// `(2b) draining rejection: zero hook requests, closed once with streamId null, never registered; works again after draining off` (rtmp-lifecycle.test.ts:92)
#[tokio::test]
async fn t2b_draining_rejection_zero_hook_requests_closed_once_with_stream_id_null_never_registered_works_again_after_draining_off()
 {
    run(40000, async {
        let stub = start_stub_hook(|_| {
            StubReply::status(
                200,
                &[("content-type", "application/json")],
                r#"{"allow":true,"streamId":"s-1"}"#,
            )
        })
        .await;
        let Setup {
            engine,
            events,
            count_at_closed,
            _hook,
            ..
        } = setup_with(&stub.url, EngineOptions::default(), true).await;
        engine.server.set_draining(true);
        let c = raw_publish(engine.port).await;
        c.until(|| !events.borrow().is_empty(), "closed event", 10000)
            .await
            .unwrap();
        c.wait_closed().await;
        sleep(300).await;
        {
            let ev = events.borrow().clone();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].kind, "closed");
            assert_eq!(ev[0].reason, Some(CloseReason::Rejected));
            assert_eq!(ev[0].snapshot.stream_id, None);
            assert_eq!(ev[0].snapshot.state, SnapshotState::Admitting);
            assert_eq!(count_at_closed.borrow()[&ev[0].snapshot.connection_id], 0);
        }
        assert_eq!(stub.requests.borrow().len(), 0);
        assert!(engine.server.list().is_empty());
        let closed_log = engine.closed_logs()[0].clone();
        assert_match_object(
            &closed_log,
            json!({ "reason": "rejected", "detail": "draining" }),
        );
        // The peer got NetStream.Publish.BadName.
        assert!(c.has_status("NetStream.Publish.BadName"));

        engine.server.set_draining(false);
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        wait_for(
            || find_event(&events, "ready"),
            20000,
            "ready after draining off",
        )
        .await;
        assert_eq!(stub.requests.borrow().len(), 1);
        assert_eq!(engine.server.connection_count(), 1);
        ff.kill("KILL");
        wait_until(
            || {
                events
                    .borrow()
                    .iter()
                    .filter(|e| e.kind == "closed")
                    .count()
                    == 2
            },
            10000,
            "second closed",
        )
        .await;
        c.destroy();
        engine.stop().await;
    })
    .await;
}

/// `(3a) terminate while admitting: hook aborted, closed once with terminated, registry empty` (rtmp-lifecycle.test.ts:123)
#[tokio::test]
async fn t3a_terminate_while_admitting_hook_aborted_closed_once_with_terminated_registry_empty() {
    run(30000, async {
        // `aborted.push(new Promise(r => req.on("close", r)))`: the reply never comes; the abort flag is set when the
        // request's connection is closed (the service future is dropped).
        let aborted = Rc::new(Cell::new(0usize));
        let held: Rc<RefCell<Vec<oneshot::Sender<StubReply>>>> = Rc::new(RefCell::new(Vec::new()));
        let (ab, hd) = (Rc::clone(&aborted), Rc::clone(&held));
        let stub = start_stub_hook(move |_| {
            let (tx, rx) = oneshot::channel();
            hd.borrow_mut().push(tx);
            let ab = Rc::clone(&ab);
            StubReply::Later {
                rx,
                on_abort: Some(Box::new(move || ab.set(ab.get() + 1))),
            }
        })
        .await;
        let Setup {
            engine,
            events,
            count_at_closed,
            _hook,
            ..
        } = setup_with(&stub.url, EngineOptions::default(), true).await;
        let c = raw_publish(engine.port).await;
        let snap = wait_for(
            || {
                (stub.requests.borrow().len() == 1)
                    .then(|| engine.server.list().into_iter().next())
                    .flatten()
            },
            10000,
            "hook request pending",
        )
        .await;
        assert_eq!(snap.state, SnapshotState::Admitting);
        assert_eq!(snap.stream_id, None);
        assert!(!snap.stalled);
        assert_eq!(snap.last_media_at, None);
        assert!(engine.server.terminate(&snap.connection_id));
        assert_eq!(engine.server.connection_count(), 0);
        assert!(engine.server.get(&snap.connection_id).is_none());
        // `Promise.race([Promise.all(aborted), 5 s -> "hook request not aborted"])`
        wait_until(
            || aborted.get() == stub.requests.borrow().len(),
            5000,
            "hook request not aborted",
        )
        .await;
        c.wait_closed().await;
        sleep(200).await;
        assert_eq!(event_types(&events), ["closed"]);
        {
            let ev = events.borrow().clone();
            assert_eq!(ev[0].reason, Some(CloseReason::Terminated));
            assert_eq!(ev[0].snapshot.connection_id, snap.connection_id);
            assert_eq!(ev[0].snapshot.stream_id, None);
            assert_eq!(ev[0].snapshot.state, SnapshotState::Admitting);
        }
        assert_eq!(count_at_closed.borrow()[&snap.connection_id], 0);
        assert_eq!(engine.closed_logs().len(), 1);
        assert_match_object(&engine.closed_logs()[0], json!({ "reason": "terminated" }));
        assert!(!engine.server.terminate(&snap.connection_id));
        assert_eq!(engine.sinks.borrow().len(), 0);
        c.destroy();
        engine.stop().await;
    })
    .await;
}

/// `(3b) terminate while ready: reason terminated, true then false` (rtmp-lifecycle.test.ts:149)
#[tokio::test]
async fn t3b_terminate_while_ready_reason_terminated_true_then_false() {
    run(40000, async {
        let Setup {
            engine,
            events,
            count_at_closed,
            _hook,
            ..
        } = setup(EngineOptions::default(), true).await;
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        wait_for(|| find_event(&events, "ready"), 20000, "ready").await;
        let id = engine.server.list()[0].connection_id.clone();
        assert!(engine.server.terminate(&id));
        assert!(!engine.server.terminate(&id));
        assert!(!engine.server.terminate("no-such-id"));
        wait_for(|| find_event(&events, "closed"), 10000, "closed").await;
        sleep(300).await;
        assert_eq!(event_types(&events), ["ready", "closed"]);
        {
            let ev = events.borrow().clone();
            assert_eq!(ev[1].reason, Some(CloseReason::Terminated));
            assert_eq!(ev[1].snapshot.connection_id, id);
            assert_eq!(ev[1].snapshot.stream_id.as_deref(), Some("stream-1"));
            assert_eq!(ev[1].snapshot.state, SnapshotState::Ready);
        }
        assert_eq!(count_at_closed.borrow()[&id], 0);
        assert_eq!(
            *engine.sink(0).unwrap().closes.borrow(),
            [CloseReason::Terminated]
        );
        assert!(engine.server.list().is_empty());
        ff.kill("KILL");
        engine.stop().await;
    })
    .await;
}

/// `(4) V7: a short maxConnectionDurationMs closes a live stream with max_duration` (rtmp-lifecycle.test.ts:167)
#[tokio::test]
async fn t4_v7_a_short_max_connection_duration_ms_closes_a_live_stream_with_max_duration() {
    run(40000, async {
        let Setup {
            engine,
            events,
            _hook,
            ..
        } = setup(
            EngineOptions::default().rtmp("maxConnectionDurationMs", 1500),
            true,
        )
        .await;
        let t0 = date_now();
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        wait_for(|| find_event(&events, "ready"), 20000, "ready").await;
        let closed = wait_for(|| find_event(&events, "closed"), 20000, "closed").await;
        assert_eq!(closed.reason, Some(CloseReason::MaxDuration));
        assert!(date_now() - closed.snapshot.started_at >= 1400);
        assert!(date_now() - t0 < 15000);
        assert_match_object(
            &engine.closed_logs()[0],
            json!({ "reason": "max_duration" }),
        );
        assert_eq!(
            *engine.sink(0).unwrap().closes.borrow(),
            [CloseReason::MaxDuration]
        );
        assert_eq!(engine.server.connection_count(), 0);
        ff.kill("KILL");
        engine.stop().await;
    })
    .await;
}

/// `(5) snapshot: list/get fields and states; lastMediaAt advances; connectionCount matches` (rtmp-lifecycle.test.ts:182)
#[tokio::test]
async fn t5_snapshot_list_get_fields_and_states_last_media_at_advances_connection_count_matches() {
    run(40000, async {
        let Setup {
            engine,
            events,
            _hook,
            ..
        } = setup(EngineOptions::default(), true).await;
        assert!(engine.server.list().is_empty());
        assert_eq!(engine.server.connection_count(), 0);
        let before = date_now();
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        wait_for(|| find_event(&events, "ready"), 20000, "ready").await;
        let list = engine.server.list();
        assert_eq!(list.len(), 1);
        assert_eq!(engine.server.connection_count(), 1);
        let a = list[0].clone();
        // Object.keys(a).sort() == ["connectionId", "lastMediaAt", "stalled", "startedAt", "state", "streamId"]:
        // the destructuring lists every field of `Snapshot`, so the set of keys is exactly these six.
        let Snapshot {
            connection_id: _,
            stream_id: _,
            state: _,
            stalled: _,
            started_at: _,
            last_media_at: _,
        } = a.clone();
        assert_eq!(a.stream_id.as_deref(), Some("stream-1"));
        assert_eq!(a.state, SnapshotState::Ready);
        assert!(!a.stalled);
        assert!(a.started_at >= before - 50);
        assert!(a.started_at <= date_now());
        assert!(a.last_media_at.is_some());
        let g = engine.server.get(&a.connection_id).unwrap();
        assert_eq!(g.connection_id, a.connection_id);
        assert_eq!(g.state, SnapshotState::Ready);
        assert!(engine.server.get("nope").is_none());
        let t1 = engine
            .server
            .get(&a.connection_id)
            .unwrap()
            .last_media_at
            .unwrap();
        let b = wait_for(
            || {
                engine
                    .server
                    .get(&a.connection_id)
                    .filter(|s| s.last_media_at.is_some_and(|m| m > t1))
            },
            5000,
            "lastMediaAt to advance",
        )
        .await;
        assert_eq!(b.started_at, a.started_at);
        assert_eq!(events.borrow()[0].snapshot.connection_id, a.connection_id);
        ff.kill("KILL");
        wait_for(|| find_event(&events, "closed"), 10000, "closed").await;
        assert_eq!(engine.server.connection_count(), 0);
        assert!(engine.server.get(&a.connection_id).is_none());
        engine.stop().await;
    })
    .await;
}

/// `(5b) state publishing: admitted but sink not ready` (rtmp-lifecycle.test.ts:213)
#[tokio::test]
async fn t5b_state_publishing_admitted_but_sink_not_ready() {
    run(40000, async {
        let Setup {
            engine,
            events,
            _hook,
            ..
        } = setup(EngineOptions::default(), false).await;
        let ff = spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        let sn = wait_for(
            || {
                engine
                    .server
                    .list()
                    .into_iter()
                    .next()
                    .filter(|x| x.last_media_at.is_some())
            },
            20000,
            "publishing snapshot",
        )
        .await;
        assert_eq!(sn.state, SnapshotState::Publishing);
        assert_eq!(sn.stream_id.as_deref(), Some("stream-1"));
        assert!(!sn.stalled);
        assert!(events.borrow().is_empty());
        ff.kill("KILL");
        wait_for(|| find_event(&events, "closed"), 10000, "closed").await;
        assert_eq!(event_types(&events), ["closed"]);
        engine.stop().await;
    })
    .await;
}

/// `server shutdown closes live connections with reason shutdown` (rtmp-lifecycle.test.ts:227)
#[tokio::test]
async fn server_shutdown_closes_live_connections_with_reason_shutdown() {
    run(40000, async {
        let Setup {
            engine,
            events,
            _hook,
            ..
        } = setup(EngineOptions::default(), true).await;
        spawn_ffmpeg(engine.port, STREAM_KEY, &[]);
        wait_for(|| find_event(&events, "ready"), 20000, "ready").await;
        engine.server.close().await;
        {
            let ev = events.borrow().clone();
            let last = ev.last().unwrap();
            assert_eq!(last.kind, "closed");
            assert_eq!(last.reason, Some(CloseReason::Shutdown));
        }
        assert_eq!(
            *engine.sink(0).unwrap().closes.borrow(),
            [CloseReason::Shutdown]
        );
        assert_eq!(
            events
                .borrow()
                .iter()
                .filter(|e| e.kind == "closed")
                .count(),
            1
        );
        engine.stop().await;
    })
    .await;
}
