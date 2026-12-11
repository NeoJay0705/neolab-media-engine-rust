//! RT: translation of `test/metadata-hub.test.ts` of the Node engine (12 `it` cases; `it.each([1, 2, 3])` at line 323 is
//! expanded to three functions, so 14 Rust functions).
//!
//! The reducer `examples/playlist-builder/state.mjs` runs in the bridge (`$NODE_ENGINE_DIR/tools/port/builder-bridge.mjs`).
//! The "V4: batching (fake timers)" group used `vi.useFakeTimers` and `FakeRes`; here it runs on tokio's paused clock
//! (`start_paused`) and a `Pipe` (the hub behind the real `H1Server` over an in-memory connection); `vi.advanceTimersByTime(x)` is
//! `advance(x)` + `settle()`, `await Promise.resolve()` is `settle()`, `vi.getTimerCount()` is `evloop::active_timer_count()`.

mod helpers;

use std::future::Future;
use std::time::Duration;

use helpers::hls::{CID, CompleteOpts, PartOpts, Producer, SID, SegOpts};
use helpers::in_local;
use helpers::metadata::{
    HubFixture, HubFixtureOptions, Pipe, SubOpts, Subscriber, metadata_config, settle, sleep,
    start_hub_server, type_of,
};
use neolab_media_engine::evloop;
use neolab_media_engine::hls::playlist::render_playlist;
use neolab_media_engine::hls::store::{ConnectionOutput, HlsStore, StoreOptions};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::metadata::{
    MAX_SUBSCRIBE_BODY_BYTES, MetadataHub, MetadataHubOptions, fnv1a32,
};
use serde_json::{Value, json};
use std::rc::Rc;

fn producer(out: &Rc<ConnectionOutput>) -> Producer {
    Producer::new(out.clone() as Rc<dyn PipelineOutput>)
}

fn opts_t(t: u64) -> HubFixtureOptions {
    HubFixtureOptions {
        t,
        ..Default::default()
    }
}

fn engine(f: &HubFixture, cid: &str) -> String {
    render_playlist(&f.store.get(cid).unwrap().primary().view())
}

fn reduced(s: &Subscriber, cid: &str) -> String {
    s.render(cid, "0")
}

/// Waits until the subscriber applied everything the store has for `cid`, then compares the playlists.
async fn checkpoint(f: &HubFixture, s: &Subscriber, cid: &str) {
    let ver = f.store.snapshot(cid).unwrap().ver;
    s.wait_for(
        || s.last_ver(cid) == Some(ver),
        5000,
        &format!("ver {ver} of {cid}"),
    )
    .await;
    assert_eq!(s.error(), None);
    assert_eq!(reduced(s, cid), engine(f, cid));
}

fn msn_of(v: &Value) -> Vec<u64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s["msn"].as_u64().unwrap())
        .collect()
}

fn find(v: &[Value], pred: impl Fn(&Value) -> bool) -> &Value {
    v.iter().find(|m| pred(m)).expect("message")
}

/// `toMatchObject`: every key of `want` is equal in `got` (recursively for objects).
fn matches_obj(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::Object(g), Value::Object(w)) => w
            .iter()
            .all(|(k, v)| g.get(k).is_some_and(|x| matches_obj(x, v))),
        _ => got == want,
    }
}

macro_rules! assert_match {
    ($got:expr, $want:expr) => {{
        let (g, w) = (&$got, &$want);
        assert!(matches_obj(g, w), "toMatchObject\n got:  {g}\n want: {w}");
    }};
}

// ================================================================ V2: hub + state.mjs converge to the engine's playlist

/// `V2: hub + state.mjs converge to the engine's playlist` / hello/snapshot_end, contiguous ver, checkpoints incl. eviction, codec change, zero duration, close (test/metadata-hub.test.ts:30)
#[tokio::test]
async fn hello_snapshot_end_contiguous_ver_checkpoints_incl_eviction_codec_change_zero_duration_close()
 {
    in_local(async {
        let f = start_hub_server(opts_t(1)).await;
        let out = f.store.output(CID, SID);
        let p = producer(&out);
        let a = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        assert_eq!(a.status(), 200);
        assert_eq!(a.header("content-type").as_deref(), Some("application/x-ndjson"));
        assert_eq!(a.header("cache-control").as_deref(), Some("no-store"));
        assert_eq!(a.header("transfer-encoding").as_deref(), Some("chunked"));
        a.wait_for(|| a.snapshot_ended(), 5000, "snapshot_end").await;
        assert_eq!(
            a.messages(),
            vec![
                json!({"type": "hello", "protocolVersion": 2, "nodeId": "node-test", "bootId": "boot-test", "heartbeatIntervalMs": 60000}),
                json!({"type": "snapshot_end"}),
            ]
        );

        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.hint(0, 0);
        checkpoint(&f, &a, CID).await; // open segment without parts, hint
        p.complete(0, 2);
        checkpoint(&f, &a, CID).await;
        p.complete(1, 2);
        p.complete(2, 2);
        checkpoint(&f, &a, CID).await;
        assert!(!reduced(&a, CID).contains("ENDLIST"));
        p.complete(3, 2); // 4th complete 1 s segment: msn 0 is evicted
        checkpoint(&f, &a, CID).await;
        let r0 = a.conn(CID)["renditions"]["0"].clone();
        assert_eq!(r0["mediaSequence"], json!(1));
        assert_eq!(msn_of(&r0["segments"]), [1, 2, 3, 4]);

        // a subscription opened mid-stream converges the same way
        let b = Subscriber::open(&f, &json!({"shard": {"k": 0, "n": 1}}), SubOpts::default()).await;
        b.wait_for(|| b.snapshot_ended(), 5000, "snapshot_end").await;
        assert_eq!(b.types(), ["hello", "stream", "snapshot_end"]);
        checkpoint(&f, &b, CID).await;

        // codec change: init + segment_start with discontinuity on the new init version
        p.init(1);
        p.complete_with(
            4,
            2,
            CompleteOpts { next: SegOpts { init_version: Some(1), discontinuity: Some(true), ..Default::default() }, ..Default::default() },
        );
        checkpoint(&f, &a, CID).await;
        checkpoint(&f, &b, CID).await;
        let init1 = find(&a.of_type("init"), |m| m["version"] == json!(1)).clone();
        assert_match!(
            init1,
            json!({"connectionId": CID, "uri": "init-1.mp4", "codecs": "avc1.64001f,mp4a.40.2", "width": 641, "height": 360})
        );
        let st5 = find(&a.of_type("segment_start"), |m| m["msn"] == json!(5)).clone();
        assert_match!(st5, json!({"discontinuity": true, "initVersion": 1}));
        assert!(reduced(&a, CID).contains("#EXT-X-DISCONTINUITY\n"));

        for m in [5, 6, 7, 8] {
            p.complete_with(m, 2, CompleteOpts { next: SegOpts { init_version: Some(1), ..Default::default() }, ..Default::default() });
        }
        checkpoint(&f, &a, CID).await;
        checkpoint(&f, &b, CID).await;
        let r0 = a.conn(CID)["renditions"]["0"].clone();
        assert_eq!(r0["discontinuitySequence"], json!(1)); // the discontinuity segment was evicted
        assert_eq!(r0["mediaSequence"], json!(6));
        assert!(a.of_type("segment_end").iter().any(|m| m["discontinuitySequence"] == json!(1)));

        // zero-duration segment: bitrate 0
        p.part_with(9, 0, PartOpts { duration_sec: Some(0.0), ..Default::default() });
        p.segment_end(9, 0.0);
        p.segment_start(10, SegOpts { init_version: Some(1), ..Default::default() });
        p.hint(10, 0);
        p.part(10, 0);
        checkpoint(&f, &a, CID).await;
        checkpoint(&f, &b, CID).await;
        let se9 = find(&a.of_type("segment_end"), |m| m["msn"] == json!(9)).clone();
        assert_match!(se9, json!({"durationSec": 0, "bitrate": 0, "uri": "seg-9.m4s"}));

        // bytes and bitrate: two 8-byte parts in 1 s = 128 bit/s
        assert_match!(
            a.of_type("part")[0],
            json!({"bytes": 8, "uri": "part-0.0.m4s", "index": 0, "independent": true, "durationSec": 0.5})
        );
        assert_match!(
            a.of_type("segment_end")[0],
            json!({"msn": 0, "bitrate": 128, "uri": "seg-0.m4s", "mediaSequence": 0, "discontinuitySequence": 0})
        );
        assert_match!(a.of_type("hint")[0], json!({"msn": 0, "index": 0, "uri": "part-0.0.m4s"}));
        // the stream message of b carries parts' bytes, complete segments' bitrate/uri and the hint with its uri
        let st = b.of_type("stream")[0].clone();
        let rends = st["renditions"].as_array().unwrap();
        assert_eq!(rends.iter().map(|r| r["base"].clone()).collect::<Vec<_>>(), vec![json!(format!("live/{CID}/"))]);
        let segs = rends[0]["segments"].as_array().unwrap();
        assert_eq!(st["base"], json!(format!("live/{CID}/")));
        assert_eq!(st["partTarget"], json!(0.5));
        let seg_re = |u: &Value| {
            let s = u.as_str().unwrap_or("");
            s.strip_prefix("seg-").and_then(|r| r.strip_suffix(".m4s")).is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
        };
        assert!(segs.iter().filter(|s| s["complete"] == json!(true)).all(|s| s["bitrate"] == json!(128) && seg_re(&s["uri"])));
        assert!(segs.iter().filter(|s| s["complete"] != json!(true)).all(|s| s.get("bitrate").is_none() && s.get("uri").is_none()));
        let p0 = &segs[0]["parts"][0];
        assert_eq!(p0["bytes"], json!(8));
        let u = p0["uri"].as_str().unwrap();
        assert!(u.starts_with("part-") && u.ends_with(".m4s") && u[5..u.len() - 4].split('.').count() == 2, "{u}");

        // ver of the connection's messages: the first is a stream, then contiguous
        for (name, s) in [("a", &a), ("b", &b)] {
            let mine = s.of(CID);
            assert_eq!(type_of(&mine[0]), "stream");
            for i in 1..mine.len() {
                assert_eq!(mine[i]["ver"].as_u64().unwrap(), mine[i - 1]["ver"].as_u64().unwrap() + 1, "{name}[{i}] {}", type_of(&mine[i]));
            }
            assert_eq!(s.of_type("hello").len(), 1);
            assert_eq!(s.of_type("snapshot_end").len(), 1);
            assert!(s.messages().iter().filter(|m| matches!(type_of(m), "hello" | "snapshot_end")).all(|m| m.get("ver").is_none()));
        }
        // the init of an unknown connection is dropped: a's first message for the connection is the stream, not init 0
        assert_eq!(
            a.of(CID)[0]["renditions"][0]["inits"],
            json!([{"version": 0, "uri": "init-0.mp4", "codecs": "avc1.64001f,mp4a.40.2", "width": 640, "height": 360, "channels": 2, "sampleRate": 48000}])
        );

        // close: exactly one closed per subscription
        out.end();
        checkpoint(&f, &a, CID).await;
        checkpoint(&f, &b, CID).await;
        assert!(reduced(&a, CID).ends_with("#EXT-X-ENDLIST\n"));
        assert_eq!(a.of_type("closed").len(), 1);
        assert_eq!(b.of_type("closed").len(), 1);
        assert_eq!(a.of_type("closed")[0], json!({"type": "closed", "ver": f.store.snapshot(CID).unwrap().ver, "connectionId": CID}));

        // a connection that ended before subscribing: stream + closed, exactly once
        let c = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        c.wait_for(|| c.snapshot_ended(), 5000, "snapshot_end").await;
        assert_eq!(c.types(), ["hello", "stream", "closed", "snapshot_end"]);
        assert_eq!(c.of_type("stream")[0]["ended"], json!(true));
        checkpoint(&f, &c, CID).await;
        sleep(30).await;
        assert_eq!(c.of_type("closed").len(), 1);
        assert_eq!(a.of_type("closed").len(), 1);
        for s in [&a, &b, &c] {
            s.destroy();
        }
        f.stop().await;
    })
    .await;
}

/// `V2: hub + state.mjs converge to the engine's playlist` / removed deletes the connection from known; a never-visible connection sends nothing (test/metadata-hub.test.ts:141)
#[tokio::test]
async fn removed_deletes_the_connection_from_known_a_never_visible_connection_sends_nothing() {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions {
            t: 1,
            hls: Some(Box::new(|h| h.retention_ms = 50)),
            ..Default::default()
        })
        .await;
        let s = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        let never = f.store.output("never", SID);
        producer(&never).init(0);
        never.end(); // closed before its first segment
        let out = f.store.output(CID, SID);
        let p = producer(&out);
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        checkpoint(&f, &s, CID).await;
        assert_eq!(s.of("never"), Vec::<Value>::new());
        assert_eq!(f.hub.stats()[0].known, 1);
        out.end();
        s.wait_for(|| s.of_type("closed").len() == 1, 5000, "closed")
            .await;
        sleep(150).await; // retention 50 ms: removed
        assert!(f.store.get(CID).is_none());
        assert_eq!(f.hub.stats()[0].known, 0);
        assert_eq!(s.of_type("closed").len(), 1);
        s.destroy();
        f.stop().await;
    })
    .await;
}

// ================================================================ V3: filter over one subscription

fn start(f: &HubFixture, i: usize, sid: Option<&str>) -> (Producer, Rc<ConnectionOutput>) {
    let sid = sid.map_or(format!("s{i}"), str::to_string);
    let out = f.store.output(&format!("c{i}"), &sid);
    let p = producer(&out);
    p.init(0);
    p.segment_start(0, SegOpts::default());
    p.part(0, 0);
    (p, out)
}

/// `V3: filter over one subscription` / streamIds subscription receives exactly the matching streams (snapshot and later appearance) (test/metadata-hub.test.ts:178)
#[tokio::test]
async fn stream_ids_subscription_receives_exactly_the_matching_streams_snapshot_and_later_appearance()
 {
    in_local(async {
        let f = start_hub_server(opts_t(1)).await;
        for i in 0..6 {
            start(&f, i, None);
        }
        let want = ["s1", "s3", "s8", "s10", "missing"];
        let s = Subscriber::open(&f, &json!({"streamIds": want}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        let mut got: Vec<String> = s
            .of_type("stream")
            .iter()
            .map(|m| m["streamId"].as_str().unwrap().to_string())
            .collect();
        got.sort();
        assert_eq!(got, ["s1", "s3"]);
        let later: Vec<_> = (6..12).map(|i| start(&f, i, None)).collect();
        s.wait_for(|| s.of_type("stream").len() == 4, 5000, "4 streams")
            .await;
        for (p, _) in &later {
            p.complete_with(
                0,
                2,
                CompleteOpts {
                    last: true,
                    ..Default::default()
                },
            );
        }
        for i in 0..12 {
            if want.contains(&format!("s{i}").as_str()) {
                checkpoint(&f, &s, &format!("c{i}")).await;
            }
        }
        let mut keys = s.connection_ids();
        keys.sort();
        assert_eq!(keys, ["c1", "c10", "c3", "c8"]);
        assert!(
            s.messages()
                .iter()
                .filter(|m| m.get("connectionId").is_some())
                .all(|m| keys.contains(&m["connectionId"].as_str().unwrap().to_string()))
        );
        s.destroy();
        f.stop().await;
    })
    .await;
}

/// `V3: filter over one subscription` / shard subscription receives exactly the streams with fnv1a32 mod n = k (test/metadata-hub.test.ts:196)
#[tokio::test]
async fn shard_subscription_receives_exactly_the_streams_with_fnv1a32_mod_n_k() {
    in_local(async {
        let f = start_hub_server(opts_t(1)).await;
        for i in 0..6 {
            start(&f, i, None);
        }
        let n = 3u32;
        let mut subs = Vec::new();
        for k in 0..n {
            subs.push(
                Subscriber::open(&f, &json!({"shard": {"k": k, "n": n}}), SubOpts::default()).await,
            );
        }
        for s in &subs {
            s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
                .await;
        }
        for i in 6..12 {
            start(&f, i, None);
        }
        let mut all = std::collections::BTreeSet::new();
        for (k, s) in subs.iter().enumerate() {
            let expected: Vec<String> = (0..12)
                .filter(|i| fnv1a32(&format!("s{i}")) % n == k as u32)
                .map(|i| format!("c{i}"))
                .collect();
            assert!(!expected.is_empty());
            s.wait_for(
                || s.connection_ids().len() == expected.len(),
                5000,
                "connections",
            )
            .await;
            for cid in &expected {
                checkpoint(&f, s, cid).await;
            }
            let mut ids = s.connection_ids();
            ids.sort();
            let mut want = expected.clone();
            want.sort();
            assert_eq!(ids, want);
            assert!(
                s.messages()
                    .iter()
                    .filter(|m| m.get("connectionId").is_some())
                    .all(|m| expected.contains(&m["connectionId"].as_str().unwrap().to_string()))
            );
            all.extend(s.connection_ids());
        }
        assert_eq!(all.len(), 12); // the shards partition the streams
        for s in &subs {
            s.destroy();
        }
        f.stop().await;
    })
    .await;
}

/// `V3: filter over one subscription` / two connections with the same streamId are separate states; closing the older sends closed only for it (test/metadata-hub.test.ts:218)
#[tokio::test]
async fn two_connections_with_the_same_stream_id_are_separate_states_closing_the_older_sends_closed_only_for_it()
 {
    in_local(async {
        let f = start_hub_server(opts_t(1)).await;
        let old = start(&f, 1, Some("dup"));
        let s = Subscriber::open(&f, &json!({"streamIds": ["dup"]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        let fresh = start(&f, 2, Some("dup")); // takeover: the new connection
        checkpoint(&f, &s, "c1").await;
        checkpoint(&f, &s, "c2").await;
        old.0.complete_with(
            0,
            2,
            CompleteOpts {
                last: true,
                ..Default::default()
            },
        );
        fresh.0.part(0, 1);
        old.1.end();
        checkpoint(&f, &s, "c1").await;
        checkpoint(&f, &s, "c2").await;
        assert_eq!(
            s.of("c1").iter().filter(|m| type_of(m) == "closed").count(),
            1
        );
        assert_eq!(
            s.of("c2").iter().filter(|m| type_of(m) == "closed").count(),
            0
        );
        assert_eq!(s.conn("c1")["ended"], json!(true));
        assert_eq!(s.conn("c2")["ended"], json!(false));
        assert!(!reduced(&s, "c2").contains("ENDLIST"));
        assert!(reduced(&s, "c1").contains("ENDLIST"));
        s.destroy();
        f.stop().await;
    })
    .await;
}

// ================================================================ V4: batching (fake timers)

const N: u64 = 3;
const T: u64 = 1000;

struct Rig {
    store: HlsStore,
    hub: MetadataHub,
}

fn setup(n: u64, t: u64) -> Rig {
    let logger = create_logger(Some(Rc::new(|_: &str| {})), None, None);
    let mut cfg = helpers::media::hls();
    cfg.max_segment_duration_sec = 1;
    cfg.window_sec = 3;
    let store = HlsStore::new(StoreOptions {
        hls: cfg,
        logger: Some(logger.clone()),
        mono: None,
    });
    let hub = MetadataHub::new(MetadataHubOptions {
        node_id: "n".into(),
        boot_id: "b".into(),
        metadata: metadata_config(n, t, 30000, 60000),
        store: Rc::new(store.clone()),
        logger,
        backlog_threshold_bytes: None,
        mono: None,
    })
    .unwrap();
    store.set_observer(Rc::new(hub.clone())).unwrap();
    Rig { store, hub }
}

async fn advance(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms)).await;
    settle().await;
}

/// `vi.advanceTimersByTime(ms)` for a step in which no timer is due and nothing else may run before the next statement (Node's
/// fake clock does not yield to the microtask queue): the clock moves, no task runs. `tokio::time::advance` moves the clock on its
/// first poll and then yields; polling it once and dropping it keeps only the clock move.
fn advance_sync(ms: u64) {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut f = std::pin::pin!(tokio::time::advance(Duration::from_millis(ms)));
    assert!(f.as_mut().poll(&mut cx).is_pending());
}

fn types(lines: &[Vec<Value>]) -> Vec<Vec<String>> {
    lines
        .iter()
        .map(|l| l.iter().map(|m| type_of(m).to_string()).collect())
        .collect()
}

fn lt(v: &[&[&str]]) -> Vec<Vec<String>> {
    v.iter()
        .map(|l| l.iter().map(|s| s.to_string()).collect())
        .collect()
}

/// `V4: batching (fake timers)` / the initial snapshot is written at once, in lines of at most N messages, without waiting T (test/metadata-hub.test.ts:261)
#[tokio::test(start_paused = true)]
async fn the_initial_snapshot_is_written_at_once_in_lines_of_at_most_n_messages_without_waiting_t()
{
    in_local(async {
        let Rig { store, hub } = setup(2, T);
        for (i, end) in [(0, false), (1, true), (2, false)] {
            let out = store.output(&format!("c{i}"), SID);
            let p = producer(&out);
            p.init(0);
            p.segment_start(0, SegOpts::default());
            p.part(0, 0);
            if end {
                out.end();
            }
        }
        let pipe = Pipe::subscribe(&hub, &json!({"streamIds": [SID]}).to_string()).await; // no timer advanced
        assert_eq!(pipe.status(), 200);
        assert_eq!(
            pipe.header("Content-Type").as_deref(),
            Some("application/x-ndjson")
        );
        assert_eq!(pipe.header("Cache-Control").as_deref(), Some("no-store"));
        // hello, stream c0, stream c1, closed c1, stream c2, snapshot_end
        assert_eq!(
            types(&pipe.lines()),
            lt(&[
                &["hello", "stream"],
                &["stream", "closed"],
                &["stream", "snapshot_end"]
            ])
        );
        let n = pipe.lines().len();
        advance(T).await; // nothing else pending
        assert_eq!(pipe.lines().len(), n);
        hub.close(100).await;
    })
    .await;
}

/// `V4: batching (fake timers)` / a batch is written at >= N messages at the end of the operation, otherwise T ms after the first message (test/metadata-hub.test.ts:282)
#[tokio::test(start_paused = true)]
async fn a_batch_is_written_at_n_messages_at_the_end_of_the_operation_otherwise_t_ms_after_the_first_message()
 {
    in_local(async {
        let Rig { store, hub } = setup(N, T);
        let p = producer(&store.output(CID, SID));
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        let pipe = Pipe::subscribe(&hub, &json!({"streamIds": [SID]}).to_string()).await;
        let base = pipe.lines().len();
        assert_eq!(base, 1);

        // one message: waits T
        p.hint(0, 1);
        settle().await;
        assert_eq!(pipe.lines().len(), base);
        advance(T - 1).await;
        assert_eq!(pipe.lines().len(), base);
        advance(1).await;
        assert_eq!(types(&pipe.lines())[base..], lt(&[&["hint"]])[..]);

        // two messages (< N): still waits for T from the first one
        p.part(0, 1);
        advance(T / 2).await;
        p.hint(0, 2);
        settle().await;
        assert_eq!(pipe.lines().len(), base + 1);
        advance(T / 2).await;
        assert_eq!(
            types(&pipe.lines())[base + 1..],
            lt(&[&["part", "hint"]])[..]
        );

        // >= N messages queued in one turn: written at the end of the turn, no timer needed; the batch may exceed N
        p.part(0, 2);
        p.hint(0, 3);
        p.part(0, 3);
        p.hint(0, 4);
        assert_eq!(pipe.lines().len(), base + 2); // not yet: the same turn
        settle().await;
        assert_eq!(
            types(&pipe.lines())[base + 2..],
            lt(&[&["part", "hint", "part", "hint"]])[..]
        );
        assert_eq!(evloop::active_timer_count(), 1); // the batch timer was cleared by the write; the heartbeat timer remains
        hub.close(100).await;
    })
    .await;
}

async fn part_and_hint_never_split(n: u64) {
    in_local(async move {
        let Rig { store, hub } = setup(n, 10);
        let p = producer(&store.output(CID, SID));
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        let pipe = Pipe::subscribe(&hub, &json!({"streamIds": [SID]}).to_string()).await;
        let start = pipe.lines().len();
        for m in 0..3u64 {
            for i in 1..4u32 {
                p.hint(m, i);
                p.part(m, i);
                p.hint(m, i + 1);
                if i % 2 == 1 {
                    settle().await;
                } else {
                    advance(10).await;
                }
            }
            p.part(m, 4);
            p.hint(m, 5);
            p.segment_end(m, 2.5);
            p.segment_start(m + 1, SegOpts::default());
            p.hint(m + 1, 0);
            p.part(m + 1, 0);
            advance_sync(n); // no timer is due (n < 10); no yield, as in Node
        }
        advance(20).await;
        let lines: Vec<Vec<Value>> = pipe.lines()[start..].to_vec();
        let flat: Vec<(usize, Value)> = lines
            .iter()
            .enumerate()
            .flat_map(|(li, l)| l.iter().map(move |m| (li, m.clone())))
            .collect();
        let mut pairs = 0;
        for line in &lines {
            for i in 0..line.len() {
                if type_of(&line[i]) == "part" && i + 1 < line.len() {
                    assert!(matches!(type_of(&line[i + 1]), "hint" | "segment_end"));
                }
            }
        }
        // each part of the sequence that is followed by a hint in the message order shares a line with it
        for (i, (li, m)) in flat.iter().enumerate() {
            if type_of(m) == "part" && flat.get(i + 1).is_some_and(|(_, x)| type_of(x) == "hint") {
                pairs += 1;
                assert_eq!(*li, flat[i + 1].0, "part {}.{}", m["msn"], m["index"]);
            }
        }
        assert!(pairs > 5, "{pairs}");
        hub.close(100).await;
    })
    .await;
}

/// `V4: batching (fake timers)` / a part and its hint are never split (N=%i): the `it.each([1, 2, 3])` row N=1 (test/metadata-hub.test.ts:323)
#[tokio::test(start_paused = true)]
async fn a_part_and_its_hint_are_never_split_n_1() {
    part_and_hint_never_split(1).await;
}

/// `V4: batching (fake timers)` / a part and its hint are never split (N=%i): the `it.each([1, 2, 3])` row N=2 (test/metadata-hub.test.ts:323)
#[tokio::test(start_paused = true)]
async fn a_part_and_its_hint_are_never_split_n_2() {
    part_and_hint_never_split(2).await;
}

/// `V4: batching (fake timers)` / a part and its hint are never split (N=%i): the `it.each([1, 2, 3])` row N=3 (test/metadata-hub.test.ts:323)
#[tokio::test(start_paused = true)]
async fn a_part_and_its_hint_are_never_split_n_3() {
    part_and_hint_never_split(3).await;
}

/// `V4: batching (fake timers)` / timers are cleaned up when the response closes; nothing is written afterwards (test/metadata-hub.test.ts:367)
#[tokio::test(start_paused = true)]
async fn timers_are_cleaned_up_when_the_response_closes_nothing_is_written_afterwards() {
    in_local(async {
        let Rig { store, hub } = setup(N, T);
        let p = producer(&store.output(CID, SID));
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        let pipe = Pipe::subscribe(&hub, &json!({"streamIds": [SID]}).to_string()).await;
        p.hint(0, 1); // queued, batch timer pending (+ the heartbeat timer)
        assert_eq!(evloop::active_timer_count(), 2);
        let n = pipe.body_len();
        pipe.destroy();
        settle().await;
        assert_eq!(hub.subscription_count(), 0);
        assert_eq!(evloop::active_timer_count(), 0);
        p.part(0, 1);
        advance(5 * T).await;
        assert_eq!(pipe.body_len(), n);
    })
    .await;
}

// ================================================================ V4: request validation and closing

/// `fetch(POST)`: status, JSON body and `Cache-Control`.
async fn post(f: &HubFixture, body: &str) -> (u16, Value, Option<String>) {
    let s = Subscriber::open_text(f, body, SubOpts::default()).await;
    s.wait_for(|| s.closed(), 5000, "response end").await;
    (
        s.status(),
        serde_json::from_str(&s.body_text()).unwrap(),
        s.header("cache-control"),
    )
}

/// `V4: request validation and closing` / invalid bodies -> 400 invalid_body (test/metadata-hub.test.ts:395)
#[tokio::test]
async fn invalid_bodies_400_invalid_body() {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions::default()).await;
        let many = format!(
            "{{\"streamIds\":[{}]}}",
            (0..1001)
                .map(|i| format!("\"s{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        let bad = [
            "",
            "nope",
            "[]",
            "{}",
            r#"{"streamIds":[]}"#,
            r#"{"streamIds":[""]}"#,
            r#"{"streamIds":[1]}"#,
            r#"{"shard":{"k":2,"n":2}}"#,
            r#"{"shard":{"k":0,"n":0}}"#,
            r#"{"shard":{"k":0,"n":65537}}"#,
            r#"{"shard":{"k":0,"n":1},"streamIds":["a"]}"#,
            many.as_str(),
        ];
        for b in bad {
            let r = post(&f, b).await;
            assert_eq!(
                r,
                (
                    400,
                    json!({"error": "invalid_body"}),
                    Some("no-store".to_string())
                ),
                "{}",
                &b[..b.len().min(50)]
            );
        }
        assert_eq!(f.hub.subscription_count(), 0);
        f.stop().await;
    })
    .await;
}

/// `V4: request validation and closing` / body > 64 KiB -> 413 payload_too_large (test/metadata-hub.test.ts:406)
#[tokio::test]
async fn body_larger_than_64_kib_413_payload_too_large() {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions::default()).await;
        let big = json!({"streamIds": ["x".repeat(MAX_SUBSCRIBE_BODY_BYTES)]}).to_string();
        assert_eq!(MAX_SUBSCRIBE_BODY_BYTES, 65536);
        assert_eq!(
            post(&f, &big).await,
            (
                413,
                json!({"error": "payload_too_large"}),
                Some("no-store".to_string())
            )
        );
        // exactly at the limit still reads (and fails validation, not the limit): 400 for a bad body of 64 KiB
        assert_eq!(post(&f, &" ".repeat(MAX_SUBSCRIBE_BODY_BYTES)).await.0, 400);
        assert_eq!(
            post(&f, &" ".repeat(MAX_SUBSCRIBE_BODY_BYTES + 1)).await.0,
            413
        );
        f.stop().await;
    })
    .await;
}

/// `V4: request validation and closing` / closing -> 503 shutting_down; existing subscriptions end cleanly (test/metadata-hub.test.ts:416)
#[tokio::test]
async fn closing_503_shutting_down_existing_subscriptions_end_cleanly() {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions::default()).await;
        let s = Subscriber::open(&f, &json!({"streamIds": ["a"]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        f.hub.close(1000).await;
        s.wait_for(|| s.ended(), 5000, "end").await;
        let want = (
            503,
            json!({"error": "shutting_down"}),
            Some("no-store".to_string()),
        );
        assert_eq!(post(&f, r#"{"streamIds":["a"]}"#).await, want);
        // the closing check precedes reading and validating the body: an invalid body is 503 as well
        assert_eq!(post(&f, "nope").await, want);
        assert_eq!(post(&f, "").await, want);
        assert_eq!(f.hub.subscription_count(), 0);
        f.stop().await;
    })
    .await;
}

/// `V4: request validation and closing` / backlogThresholdBytes below 64 KiB is rejected (test/metadata-hub.test.ts:429)
///
/// Node: `toThrow(RangeError)`; Rust: `MetadataHub::new` returns the error text of the `RangeError`.
#[tokio::test]
async fn backlog_threshold_bytes_below_64_kib_is_rejected() {
    in_local(async {
        let store = HlsStore::new(StoreOptions {
            hls: helpers::media::hls(),
            logger: None,
            mono: None,
        });
        let mk = |b: u64| {
            MetadataHub::new(MetadataHubOptions {
                node_id: "n".into(),
                boot_id: "b".into(),
                metadata: metadata_config(1, 1, 1000, 60000),
                store: Rc::new(store.clone()),
                logger: create_logger(Some(Rc::new(|_: &str| {})), None, None),
                backlog_threshold_bytes: Some(b),
                mono: None,
            })
        };
        assert_eq!(
            mk(65535).err().as_deref(),
            Some("backlogThresholdBytes must be >= 65536")
        );
        assert!(mk(65536).is_ok());
    })
    .await;
}
