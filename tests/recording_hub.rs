//! RT: translation of `test/recording-hub.test.ts` of the Node engine (5 `it` cases, 5 Rust tests): P10 D10 `hub.recording`.
//!
//! Node fakes `setTimeout`, `setInterval` and `Date` (`vi.useFakeTimers`) and writes to a `FakeRes`. Here the clock is tokio's
//! paused clock (`start_paused`, as in `tests/metadata_hub.rs`; `vi.advanceTimersByTime(x)` is `advance(x)` + `settle()`), the store's
//! `now` is bound to it, and the hub is served through `Pipe` (the real `H1Server` over an in-memory connection), which stands in for
//! `FakeRes`. One deviation: `FakeRes` lets a test set `writableNeedDrain` / `writableLength` by hand (case 3). A `Pipe` has
//! no such knob, so the backlog is real: the client does not read (gated `Pipe`) and the first recording message is longer than the
//! threshold; "the client drains" opens the gate. The bytes reach the client only after the gate opens, so the checks of what was
//! delivered are made after it opened (the expected values are Node's); the coalescing state is checked at the Node points.

mod helpers;

use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use helpers::hls::{CID, Producer, SID};
use helpers::in_local;
use helpers::media::hls;
use helpers::metadata::{Pipe, metadata_config, settle, type_of};
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::jsfmt::json_stringify;
use neolab_media_engine::log::{Clock, create_logger};
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::metadata::{MetadataHub, MetadataHubOptions, RecordingMessage, fnv1a32};
use serde_json::{Value, json};

const T: u64 = 5;
const THRESHOLD: u64 = 65536;

fn paused_clock() -> Clock {
    let t0 = tokio::time::Instant::now();
    Rc::new(move || 1_700_000_000_000 + t0.elapsed().as_millis() as i64)
}

fn setup() -> (HlsStore, MetadataHub) {
    let logger = create_logger(Some(Rc::new(|_: &str| {})), None, None);
    let mut cfg = hls();
    cfg.max_segment_duration_sec = 1;
    cfg.window_sec = 3;
    cfg.retention_ms = 1000;
    let store = HlsStore::new(StoreOptions {
        hls: cfg,
        logger: Some(logger.clone()),
        mono: Some(paused_clock()),
    });
    let hub = MetadataHub::new(MetadataHubOptions {
        node_id: "n".into(),
        boot_id: "b".into(),
        metadata: metadata_config(100, T, 30000, 60000),
        store: Rc::new(store.clone()),
        logger,
        backlog_threshold_bytes: Some(THRESHOLD),
        mono: None,
    })
    .unwrap();
    store.set_observer(Rc::new(hub.clone())).unwrap();
    (store, hub)
}

async fn advance(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms)).await;
    settle().await;
}

async fn subscribe(hub: &MetadataHub, body: Value) -> Pipe {
    Pipe::subscribe(hub, &body.to_string()).await
}

fn all(res: &Pipe) -> Vec<Value> {
    res.flat()
}

fn recs(res: &Pipe) -> Vec<Value> {
    all(res)
        .into_iter()
        .filter(|m| type_of(m).starts_with("recording_"))
        .collect()
}

/// The message as it is on the wire (JS number text), parsed back.
fn wire(m: &RecordingMessage) -> Value {
    serde_json::from_str(&json_stringify(&m.to_message(), &|_| false)).unwrap()
}

fn rseqs(v: &[Value]) -> Vec<u64> {
    v.iter().map(|m| m["rseq"].as_u64().unwrap()).collect()
}

fn seg(cid: &str, sid: &str, rseq: u64, status: &'static str) -> RecordingMessage {
    RecordingMessage::Segment {
        connection_id: cid.into(),
        stream_id: sid.into(),
        rseq,
        rendition: "0".into(),
        msn: rseq - 1,
        status,
        key: (status == "uploaded").then(|| format!("p/live/{cid}/seg-{}.m4s", rseq - 1)),
        init_version: 0,
        discontinuity: false,
        program_date_time: 1,
        duration_sec: 2.0,
    }
}

fn producer(store: &HlsStore, cid: &str, sid: &str) -> Producer {
    Producer::new(store.output(cid, sid) as Rc<dyn PipelineOutput>)
}

/// `V5 hub.recording (D10)` / reaches only subscriptions whose filter matches (streamIds and shard), unchanged and without ver (test/recording-hub.test.ts:59)
#[tokio::test(start_paused = true)]
async fn reaches_only_subscriptions_whose_filter_matches_streamids_and_shard_unchanged_and_without_ver()
 {
    in_local(async {
        let (_store, hub) = setup();
        // Two stream ids on different shards of n = 2.
        let a = "stream-a".to_string();
        let mut b = "stream-b".to_string();
        let mut i = 0;
        while fnv1a32(&a) % 2 == fnv1a32(&b) % 2 {
            b = format!("stream-b{i}");
            i += 1;
        }
        let k_a = fnv1a32(&a) % 2;
        let by_id_a = subscribe(&hub, json!({"streamIds": [a]})).await;
        let by_id_b = subscribe(&hub, json!({"streamIds": [b]})).await;
        let by_shard_a = subscribe(&hub, json!({"shard": {"k": k_a, "n": 2}})).await;
        let by_shard_b = subscribe(&hub, json!({"shard": {"k": 1 - k_a, "n": 2}})).await;
        let other = subscribe(&hub, json!({"streamIds": ["unrelated"]})).await;

        let m = seg("c-a", &a, 1, "uploaded");
        hub.recording("c-a", &a, &m);
        advance(T).await;

        assert_eq!(recs(&by_id_a), vec![wire(&m)]);
        assert_eq!(recs(&by_shard_a), vec![wire(&m)]);
        assert!(recs(&by_id_a)[0].get("ver").is_none());
        assert_eq!(recs(&by_id_b), Vec::<Value>::new());
        assert_eq!(recs(&by_shard_b), Vec::<Value>::new());
        assert_eq!(recs(&other), Vec::<Value>::new());

        let mb = RecordingMessage::Init {
            connection_id: "c-b".into(),
            stream_id: b.clone(),
            rseq: 1,
            rendition: "0".into(),
            version: 0,
            key: "p/live/c-b/init-0.mp4".into(),
        };
        hub.recording("c-b", &b, &mb);
        advance(T).await;
        assert_eq!(recs(&by_id_b), vec![wire(&mb)]);
        assert_eq!(recs(&by_shard_b), vec![wire(&mb)]);
        assert_eq!(recs(&by_id_a), vec![wire(&m)]);
        hub.close(100).await;
    })
    .await;
}

/// `V5 hub.recording (D10)` / is batched like other messages and is not part of a new subscription's snapshot (test/recording-hub.test.ts:92)
#[tokio::test(start_paused = true)]
async fn is_batched_like_other_messages_and_is_not_part_of_a_new_subscriptions_snapshot() {
    in_local(async {
        let (store, hub) = setup();
        let p = producer(&store, CID, SID);
        p.init(0);
        p.segment_start(0, Default::default());
        p.part(0, 0);
        let first = subscribe(&hub, json!({"streamIds": [SID]})).await;
        hub.recording(CID, SID, &seg(CID, SID, 1, "uploaded"));
        hub.recording(CID, SID, &seg(CID, SID, 2, "uploaded"));
        assert_eq!(recs(&first), Vec::<Value>::new()); // waits for the batch timer
        advance(T).await;
        let last = first.lines().pop().unwrap();
        assert_eq!(
            last.iter()
                .map(|m| type_of(m).to_string())
                .collect::<Vec<_>>(),
            vec!["recording_segment", "recording_segment"]
        );

        // A subscription opened afterwards sees the stream but none of the recording messages.
        let late = subscribe(&hub, json!({"streamIds": [SID]})).await;
        advance(100).await;
        assert_eq!(
            all(&late)
                .iter()
                .map(|m| type_of(m).to_string())
                .collect::<Vec<_>>(),
            vec!["hello", "stream", "snapshot_end"]
        );
        hub.close(100).await;
    })
    .await;
}

/// `V5 hub.recording (D10)` / is dropped while the subscription coalesces; later messages are delivered after coalescing ended (test/recording-hub.test.ts:112)
#[tokio::test(start_paused = true)]
async fn is_dropped_while_the_subscription_coalesces_later_messages_are_delivered_after_coalescing_ended()
 {
    in_local(async {
        let (_store, hub) = setup();
        // The client does not read (gated Pipe): what the hub writes stays in the response's write queue.
        let res = Pipe::subscribe_gated(&hub, &json!({"streamIds": [SID]}).to_string(), true).await;
        // The first message is written and finds a backlog above the threshold: coalescing starts.
        let mut first = seg(CID, SID, 1, "uploaded");
        if let RecordingMessage::Segment { key, .. } = &mut first {
            *key = Some("k".repeat(THRESHOLD as usize + 1)); // a line longer than the threshold
        }
        hub.recording(CID, SID, &first);
        advance(T).await;
        assert!(hub.stats()[0].coalescing);

        hub.recording(CID, SID, &seg(CID, SID, 2, "uploaded")); // dropped
        hub.recording(CID, SID, &seg(CID, SID, 3, "dropped")); // dropped
        assert_eq!(hub.stats()[0].queued, 0);
        advance(T).await;

        // The client drains: coalescing ends; the dropped messages are not replayed.
        res.set_reading(true);
        advance(T).await;
        assert!(!hub.stats()[0].coalescing);
        assert_eq!(rseqs(&recs(&res)), vec![1]);
        advance(T).await;
        assert_eq!(rseqs(&recs(&res)), vec![1]);

        hub.recording(CID, SID, &seg(CID, SID, 4, "uploaded"));
        advance(T).await;
        assert_eq!(rseqs(&recs(&res)), vec![1, 4]); // the gap 2..3 is for the subscriber to detect
        hub.close(100).await;
    })
    .await;
}

/// `V5 hub.recording (D10)` / is delivered for a connection unknown to the subscription and for one removed from the store (test/recording-hub.test.ts:143)
#[tokio::test(start_paused = true)]
async fn is_delivered_for_a_connection_unknown_to_the_subscription_and_for_one_removed_from_the_store()
 {
    in_local(async {
        let (store, hub) = setup();
        let out = store.output(CID, SID);
        let p = Producer::new(out.clone() as Rc<dyn PipelineOutput>);
        p.init(0);
        p.segment_start(0, Default::default());
        p.part(0, 0);
        out.end();
        let res = subscribe(&hub, json!({"streamIds": [SID]})).await;
        assert!(all(&res).iter().any(|m| type_of(m) == "closed"));

        advance(1000).await; // retention (R5.8) ends: the store removes the connection
        assert!(store.snapshot(CID).is_none());
        assert!(
            res.flat()
                .iter()
                .any(|m| type_of(m) == "stream" && m["connectionId"] == json!(CID))
        );

        hub.recording(CID, SID, &seg(CID, SID, 1, "uploaded")); // removed connection
        hub.recording("never-seen", SID, &seg("never-seen", SID, 1, "uploaded")); // never in the store
        advance(T).await;
        assert_eq!(
            recs(&res)
                .iter()
                .map(|m| m["connectionId"].clone())
                .collect::<Vec<_>>(),
            vec![json!(CID), json!("never-seen")]
        );
        assert_eq!(hub.stats()[0].known, 0);
        hub.close(100).await;
    })
    .await;
}

/// `V5 hub.recording (D10)` / is ignored by an ending subscription and after close (test/recording-hub.test.ts:166)
#[tokio::test(start_paused = true)]
async fn is_ignored_by_an_ending_subscription_and_after_close() {
    in_local(async {
        let (_store, hub) = setup();
        let res = subscribe(&hub, json!({"streamIds": [SID]})).await;
        // Node's `close()` runs synchronously up to its first await; an async fn runs only when polled: poll it once.
        let mut closing = Box::pin(hub.close(100));
        let _ = closing
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
        hub.recording(CID, SID, &seg(CID, SID, 1, "uploaded"));
        closing.await;
        advance(T).await;
        assert_eq!(recs(&res), Vec::<Value>::new());
    })
    .await;
}
