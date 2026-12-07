//! RT: translation of `test/recorder.test.ts` of the Node engine (20 `it` cases, 20 Rust tests) plus the Rust-only (RO)
//! release checks of the M4 addendum §3.
//!
//! Time (M4-D4): Node fakes `setTimeout`, `setInterval` and `Date` and moves them with `vi.advanceTimersByTimeAsync`, which fires
//! each timer at its own time with the promise jobs between. Here every test runs on tokio's paused clock (`start_paused`) inside a
//! `LocalSet`; `advance(ms)` is `tokio::time::sleep(ms)` (the auto-advance visits each timer deadline in order and runs the ready tasks
//! before the clock moves) followed by `settle()`; `flush()` is `advance(0)`. A single `tokio::time::advance` jump is not used (it
//! fires all due timers at the final time). The recorder's `mono` and the rig's `HlsStore` `mono` are bound to the paused clock, so
//! `Date.now()` of the Node tests is `rig.now()`.
//!
//! Helpers translated with the file: `FakeStore` (handler per attempt, `puts`, `attempts`, `attempts_of`), `failing`,
//! `hang_abortable`, `hang_forever`, `holder`. A handler runs synchronously inside `put` (as the Node handler does) and returns the
//! future the attempt awaits; the regular expressions of the Node cases are substring tests (`attempts_of("seg-0")` for `/seg-0/`).
//!
//! RO (Rust-only) checks: `ro_released` at the end of the cases that end with the final index written, with a dropped final index,
//! and after `close()`: the recorder holds no connection state, item, init record or queue entry, and no recorder timer is
//! active (`evloop::active_timer_count()` after `store.close()`, because the store arms its own retention timer).

mod helpers;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use helpers::hls::{CID, CompleteOpts, Producer, SID, SegOpts, utc_2026_01_01};
use helpers::in_local;
use helpers::media::hls;
use helpers::metadata::settle;
use neolab_media_engine::config::RecordingConfig;
use neolab_media_engine::evloop::{self, AbortSignal};
use neolab_media_engine::hls::store::{ConnectionOutput, HlsStore, StoreOptions};
use neolab_media_engine::log::Clock;
use neolab_media_engine::media::rendition::{
    PipelineOutput, PipelinePart, PipelineSegmentEnd, RenditionRole, RenditionSpec,
    as_pipeline_output,
};
use neolab_media_engine::recording::recorder::HeldCounts;
use neolab_media_engine::recording::storage::{ObjectStore, PutFuture, PutOptions, StoreError};
use neolab_media_engine::recording::{Recorder, RecorderOptions, RecordingMessage};
use serde_json::{Value, json};
use tokio::sync::oneshot;

const CACHE: &str = "public, max-age=31536000, immutable";

// ---------------------------------------------------------------- helpers

type HandlerFut = Pin<Box<dyn Future<Output = Result<(), StoreError>>>>;
type Handler = Rc<dyn Fn(&str, usize, Option<AbortSignal>) -> HandlerFut>;

struct Put {
    key: String,
    body: Vec<Bytes>,
    opts: PutOptions,
}

impl Put {
    fn bytes(&self) -> Vec<u8> {
        concat(&self.body)
    }
}

fn concat(parts: &[Bytes]) -> Vec<u8> {
    parts.iter().flat_map(|b| b.iter().copied()).collect()
}

/// Fake object store: `handler` decides the fate of every attempt; successful puts are recorded in `puts`.
struct FakeStore {
    puts: Rc<RefCell<Vec<Put>>>,
    attempts: RefCell<Vec<String>>,
    handler: RefCell<Handler>,
}

fn ok() -> HandlerFut {
    Box::pin(async { Ok(()) })
}

fn boom(msg: &str) -> HandlerFut {
    let e = StoreError::new(msg);
    Box::pin(async move { Err(e) })
}

fn default_handler() -> Handler {
    Rc::new(|_, _, _| ok())
}

impl FakeStore {
    fn new() -> Rc<FakeStore> {
        Rc::new(FakeStore {
            puts: Rc::default(),
            attempts: RefCell::default(),
            handler: RefCell::new(default_handler()),
        })
    }
    fn set_handler(&self, h: Handler) {
        *self.handler.borrow_mut() = h;
    }
    fn put_keys(&self) -> Vec<String> {
        self.puts.borrow().iter().map(|p| p.key.clone()).collect()
    }
    fn attempts(&self) -> Vec<String> {
        self.attempts.borrow().clone()
    }
    fn attempts_len(&self) -> usize {
        self.attempts.borrow().len()
    }
    fn attempts_of(&self, pat: &str) -> usize {
        self.attempts
            .borrow()
            .iter()
            .filter(|k| k.contains(pat))
            .count()
    }
}

impl ObjectStore for FakeStore {
    fn put(&self, key: &str, body: Vec<Bytes>, opts: PutOptions) -> PutFuture {
        let n = {
            let mut a = self.attempts.borrow_mut();
            a.push(key.to_string());
            a.iter().filter(|k| *k == key).count()
        };
        let h = self.handler.borrow().clone();
        let fut = h(key, n, opts.signal.clone()); // synchronous part of the handler
        let puts = Rc::clone(&self.puts);
        let key = key.to_string();
        Box::pin(async move {
            fut.await?;
            puts.borrow_mut().push(Put { key, body, opts });
            Ok(())
        })
    }
}

fn failing(pat: &'static str) -> Handler {
    Rc::new(move |key, _, _| {
        if key.contains(pat) {
            boom("boom")
        } else {
            ok()
        }
    })
}

/// Hangs until aborted (rejects then).
#[allow(dead_code)] // translated with the file; no Node case uses it
fn hang_abortable() -> Handler {
    Rc::new(|_, _, signal| {
        Box::pin(async move {
            match signal {
                Some(s) => {
                    s.aborted().await;
                    Err(StoreError::new("aborted"))
                }
                None => std::future::pending().await,
            }
        })
    })
}

/// Hangs forever, ignoring the signal.
fn hang_forever() -> HandlerFut {
    Box::pin(std::future::pending())
}

struct Held {
    key: String,
    tx: oneshot::Sender<Result<(), StoreError>>,
}

/// Handler whose attempts stay pending until released.
#[derive(Clone, Default)]
struct Holder {
    pending: Rc<RefCell<Vec<Held>>>,
}

impl Holder {
    fn handler(&self) -> Handler {
        let pending = Rc::clone(&self.pending);
        Rc::new(move |key, _, _| {
            let (tx, rx) = oneshot::channel();
            pending.borrow_mut().push(Held {
                key: key.to_string(),
                tx,
            });
            Box::pin(async move {
                rx.await
                    .unwrap_or_else(|_| Err(StoreError::new("held store dropped")))
            })
        })
    }
    fn keys(&self) -> Vec<String> {
        self.pending
            .borrow()
            .iter()
            .map(|p| p.key.clone())
            .collect()
    }
    /// `h.pending[0].resolve(); h.pending.shift()`.
    fn resolve_first(&self) {
        let h = self.pending.borrow_mut().remove(0);
        let _ = h.tx.send(Ok(()));
    }
    /// `h.pending[0].reject(); h.pending.shift()`.
    fn reject_first(&self) {
        let h = self.pending.borrow_mut().remove(0);
        let _ = h.tx.send(Err(StoreError::new("held failure")));
    }
    fn resolve_all(&self) {
        let all: Vec<Held> = self.pending.borrow_mut().drain(..).collect();
        for h in all {
            let _ = h.tx.send(Ok(()));
        }
    }
}

async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    settle().await;
}

async fn flush() {
    advance(0).await;
}

/// `Date.now()` on the paused clock.
fn paused_clock() -> Clock {
    let t0 = tokio::time::Instant::now();
    Rc::new(move || 1_700_000_000_000 + t0.elapsed().as_millis() as i64)
}

#[derive(Default)]
struct Counters {
    dropped: Cell<u32>,
    failures: Cell<u32>,
}

struct Rig {
    store: HlsStore,
    os: Rc<FakeStore>,
    msgs: Rc<RefCell<Vec<RecordingMessage>>>,
    counters: Rc<Counters>,
    rec: Rc<Recorder>,
    out: Rc<ConnectionOutput>,
    p: Producer,
    now: Clock,
}

impl Rig {
    fn now(&self) -> i64 {
        (self.now)()
    }
    fn msgs(&self) -> Vec<RecordingMessage> {
        self.msgs.borrow().clone()
    }
    fn seg_msgs(&self) -> Vec<SegMsg> {
        seg_msgs(&self.msgs.borrow())
    }
    fn index_docs(&self) -> Vec<Value> {
        index_docs(&self.os)
    }
}

fn rig() -> Rig {
    rig_with("pre/", |_| {})
}

fn rig_with(prefix: &str, f: impl FnOnce(&mut RecordingConfig)) -> Rig {
    let mut cfg = hls();
    cfg.max_segment_duration_sec = 12;
    cfg.retention_ms = 600000;
    let now = paused_clock();
    let store = HlsStore::new(StoreOptions {
        hls: cfg,
        logger: None,
        mono: Some(now.clone()),
    });
    let os = FakeStore::new();
    let msgs: Rc<RefCell<Vec<RecordingMessage>>> = Rc::default();
    let counters: Rc<Counters> = Rc::default();
    let mut recording = RecordingConfig {
        storage: None,
        max_buffer_bytes: 1 << 20,
        max_concurrent_uploads: 4,
        retry_timeout_ms: 60000,
        request_timeout_ms: 15000,
        index_interval_ms: 60000,
    };
    f(&mut recording);
    let rec = Recorder::new(RecorderOptions {
        store: Rc::new(store.clone()),
        object_store: os.clone(),
        prefix: prefix.to_string(),
        recording,
        node_id: "node-1".into(),
        boot_id: "boot-1".into(),
        notify: {
            let m = Rc::clone(&msgs);
            Rc::new(move |_c, _s, msg| m.borrow_mut().push(msg))
        },
        on_dropped: Some({
            let c = Rc::clone(&counters);
            Rc::new(move || c.dropped.set(c.dropped.get() + 1))
        }),
        on_upload_failure: Some({
            let c = Rc::clone(&counters);
            Rc::new(move || c.failures.set(c.failures.get() + 1))
        }),
        logger: None,
        mono: Some(now.clone()),
    });
    store.set_observer(rec.clone()).unwrap();
    rec.track(CID, SID);
    let out = store.output(CID, SID);
    let p = Producer::new(out.clone() as Rc<dyn PipelineOutput>);
    Rig {
        store,
        os,
        msgs,
        counters,
        rec,
        out,
        p,
        now,
    }
}

/// The fields of a `recording_segment` message.
#[derive(Clone, Debug, PartialEq)]
struct SegMsg {
    rseq: u64,
    rendition: String,
    msn: u64,
    status: &'static str,
    key: Option<String>,
    init_version: u32,
    discontinuity: bool,
    program_date_time: i64,
    duration_sec: f64,
}

fn seg_msgs(m: &[RecordingMessage]) -> Vec<SegMsg> {
    m.iter()
        .filter_map(|x| match x {
            RecordingMessage::Segment {
                rseq,
                rendition,
                msn,
                status,
                key,
                init_version,
                discontinuity,
                program_date_time,
                duration_sec,
                ..
            } => Some(SegMsg {
                rseq: *rseq,
                rendition: rendition.clone(),
                msn: *msn,
                status,
                key: key.clone(),
                init_version: *init_version,
                discontinuity: *discontinuity,
                program_date_time: *program_date_time,
                duration_sec: *duration_sec,
            }),
            _ => None,
        })
        .collect()
}

/// `(rendition, version, key)` of the `recording_init` messages.
fn init_msgs(m: &[RecordingMessage]) -> Vec<(String, u32, String)> {
    m.iter()
        .filter_map(|x| match x {
            RecordingMessage::Init {
                rendition,
                version,
                key,
                ..
            } => Some((rendition.clone(), *version, key.clone())),
            _ => None,
        })
        .collect()
}

fn rseq_of(m: &RecordingMessage) -> u64 {
    match m {
        RecordingMessage::Init { rseq, .. } | RecordingMessage::Segment { rseq, .. } => *rseq,
    }
}

fn is_init(m: &RecordingMessage) -> bool {
    matches!(m, RecordingMessage::Init { .. })
}

fn msn_status(m: &[SegMsg]) -> Vec<(u64, &'static str)> {
    m.iter().map(|s| (s.msn, s.status)).collect()
}

fn is_index_key(k: &str) -> bool {
    k.contains("/index-") && k.ends_with(".json")
}

/// The index documents written, sorted by `seq`.
fn index_docs(os: &FakeStore) -> Vec<Value> {
    let mut v: Vec<Value> = os
        .puts
        .borrow()
        .iter()
        .filter(|p| is_index_key(&p.key))
        .map(|p| serde_json::from_slice(&p.bytes()).unwrap())
        .collect();
    v.sort_by_key(|d| d["seq"].as_u64().unwrap());
    v
}

fn msns(doc: &Value) -> Vec<u64> {
    doc["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["msn"].as_u64().unwrap())
        .collect()
}

fn seqs(docs: &[Value]) -> Vec<u64> {
    docs.iter().map(|d| d["seq"].as_u64().unwrap()).collect()
}

/// A segment of 2 x 8 byte parts, 1 s. Assumes `msn` was started; starts msn+1 unless `last`.
fn seg(p: &Producer, msn: u64, last: bool) {
    p.complete_with(
        msn,
        2,
        CompleteOpts {
            last,
            ..Default::default()
        },
    );
}

/// A gap segment (no bytes) of a rendition.
fn gap_segment(out: &Rc<dyn PipelineOutput>, msn: u64) {
    out.part(PipelinePart {
        msn,
        index: 0,
        duration_sec: 1.0,
        independent: true,
        bytes: Bytes::new(),
        gap: true,
    });
    out.segment_end(PipelineSegmentEnd {
        msn,
        duration_sec: 1.0,
        frame_rate: 0.0,
        gap: true,
    });
}

fn transcode_rendition(r: &Rig, target_bitrate: Option<u64>) -> Producer {
    Producer::new(as_pipeline_output(r.out.add_rendition(RenditionSpec {
        role: RenditionRole::Transcode,
        track: None,
        target_bitrate,
    })))
}

/// RO (Rust-only, M4 addendum §3): the recorder holds no connection state, item, init record or queue entry, and no timer of
/// the recorder is active. The store is closed first because it arms its own retention timer.
fn ro_released(r: &Rig) {
    r.store.close();
    assert_eq!(
        r.rec.held_counts(),
        HeldCounts {
            conns: 0,
            items: 0,
            inits: 0,
            ready: 0,
            bytes: 0,
            tick_timer: false,
            close_deadline: false,
        },
        "RO: the recorder still holds state"
    );
    assert_eq!(
        evloop::active_timer_count(),
        0,
        "RO: a timer is still active"
    );
}

// ---------------------------------------------------------------- V2

/// `V2: recorder uploads and notifications` / puts every init and complete segment of every rendition once with the D3 key, the store's bytes, headers; gap -> gap entry (test/recorder.test.ts:113)
#[tokio::test(start_paused = true)]
async fn puts_every_init_and_complete_segment_of_every_rendition_once_with_the_d3_key_the_stores_bytes_headers_gap_gap_entry()
 {
    in_local(async {
        let r = rig();
        let p = &r.p;
        p.init(0);
        p.segment_start(
            0,
            SegOpts {
                pdt: Some(1000),
                ..Default::default()
            },
        );
        let r1 = transcode_rendition(&r, Some(500_000));
        r1.init(0);
        r1.segment_start(
            0,
            SegOpts {
                pdt: Some(1000),
                ..Default::default()
            },
        );
        seg(p, 0, false);
        seg(&r1, 0, false);
        // rendition 1, msn 1: a gap segment
        gap_segment(&r1.out, 1);
        r1.segment_start(
            2,
            SegOpts {
                init_version: Some(0),
                discontinuity: Some(true),
                pdt: Some(7000),
            },
        );
        seg(p, 1, false);
        seg(p, 2, true);
        seg(&r1, 2, true);
        p.out.end();
        flush().await;

        let mut media: Vec<String> = r
            .os
            .puts
            .borrow()
            .iter()
            .filter(|x| !x.key.contains("index-"))
            .map(|x| x.key.clone())
            .collect();
        media.sort();
        let mut want: Vec<String> = [
            "pre/live/conn-1/init-0.mp4",
            "pre/live/conn-1/seg-0.m4s",
            "pre/live/conn-1/seg-1.m4s",
            "pre/live/conn-1/seg-2.m4s",
            "pre/live/conn-1/r1/init-0.mp4",
            "pre/live/conn-1/r1/seg-0.m4s",
            "pre/live/conn-1/r1/seg-2.m4s",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        want.sort();
        assert_eq!(media, want);
        let keys = r.os.put_keys();
        let uniq: std::collections::HashSet<&String> = keys.iter().collect();
        assert_eq!(uniq.len(), keys.len()); // each exactly once
        assert_eq!(r.os.attempts_len(), keys.len());
        for (rend, dir) in [("0", ""), ("1", "r1/")] {
            let rs = r.store.get_rendition(CID, rend).unwrap();
            let puts = r.os.puts.borrow();
            let init = puts
                .iter()
                .find(|x| x.key == format!("pre/live/conn-1/{dir}init-0.mp4"))
                .unwrap();
            assert_eq!(init.bytes(), rs.get_init(0).unwrap().to_vec());
            assert_eq!(init.opts.content_type, "video/mp4");
            assert_eq!(init.opts.cache_control, CACHE);
            for msn in if rend == "0" { vec![0, 1, 2] } else { vec![0, 2] } {
                let s = puts
                    .iter()
                    .find(|x| x.key == format!("pre/live/conn-1/{dir}seg-{msn}.m4s"))
                    .unwrap();
                assert_eq!(s.bytes(), concat(&rs.get_segment(msn).unwrap()));
                assert_eq!(s.opts.content_type, "video/iso.segment");
                assert_eq!(s.opts.cache_control, CACHE);
            }
        }
        {
            let puts = r.os.puts.borrow();
            let idx: Vec<&Put> = puts.iter().filter(|x| x.key.contains("index-")).collect();
            assert_eq!(idx.len(), 1);
            assert_eq!(idx[0].opts.content_type, "application/json");
            assert_eq!(idx[0].opts.cache_control, CACHE);
        }

        // notifications
        let msgs = r.msgs();
        assert_eq!(
            msgs.iter().map(rseq_of).collect::<Vec<_>>(),
            (1..=msgs.len() as u64).collect::<Vec<_>>()
        );
        let mut inits = init_msgs(&msgs);
        inits.sort();
        assert_eq!(
            inits,
            vec![
                ("0".to_string(), 0, "pre/live/conn-1/init-0.mp4".to_string()),
                (
                    "1".to_string(),
                    0,
                    "pre/live/conn-1/r1/init-0.mp4".to_string()
                ),
            ]
        );
        match msgs.iter().find(|m| is_init(m)).unwrap() {
            RecordingMessage::Init {
                connection_id,
                stream_id,
                ..
            } => {
                assert_eq!(connection_id, CID);
                assert_eq!(stream_id, SID);
            }
            _ => unreachable!(),
        }
        let segs = r.seg_msgs();
        assert_eq!(segs.len(), 6);
        let gap = segs.iter().find(|m| m.status == "gap").unwrap();
        assert_eq!(
            *gap,
            SegMsg {
                rseq: gap.rseq,
                rendition: "1".into(),
                msn: 1,
                status: "gap",
                key: None,
                init_version: 0,
                discontinuity: false,
                program_date_time: utc_2026_01_01(2),
                duration_sec: 1.0,
            }
        );
        let r1s2 = segs
            .iter()
            .find(|m| m.rendition == "1" && m.msn == 2)
            .unwrap();
        assert_eq!(r1s2.status, "uploaded");
        assert_eq!(r1s2.key.as_deref(), Some("pre/live/conn-1/r1/seg-2.m4s"));
        assert_eq!(
            (
                r1s2.init_version,
                r1s2.discontinuity,
                r1s2.program_date_time,
                r1s2.duration_sec
            ),
            (0, true, 7000, 1.0)
        );
        let s00 = segs
            .iter()
            .find(|m| m.rendition == "0" && m.msn == 0)
            .unwrap();
        assert_eq!(s00.status, "uploaded");
        assert_eq!(s00.key.as_deref(), Some("pre/live/conn-1/seg-0.m4s"));
        assert_eq!((s00.program_date_time, s00.discontinuity), (1000, false));
        assert_eq!(segs.iter().filter(|m| m.status == "uploaded").count(), 5);
        // an init is announced before the segments that use it
        for rend in ["0", "1"] {
            let i = msgs
                .iter()
                .position(|m| matches!(m, RecordingMessage::Init { rendition, .. } if rendition == rend))
                .unwrap();
            let j = msgs
                .iter()
                .position(|m| matches!(m, RecordingMessage::Segment { rendition, status, .. } if rendition == rend && *status == "uploaded"))
                .unwrap();
            assert!(i < j);
        }
        assert_eq!(r.rec.buffer_bytes(), 0);
    })
    .await;
}

/// `V2: recorder uploads and notifications` / untracked connection and a tracked connection closed before any change: no puts, no notifications (test/recorder.test.ts:188)
#[tokio::test(start_paused = true)]
async fn untracked_connection_and_a_tracked_connection_closed_before_any_change_no_puts_no_notifications()
 {
    in_local(async {
        let r = rig();
        // untracked
        let other = Producer::new(r.store.output("other", "s-other") as Rc<dyn PipelineOutput>);
        other.init(0);
        other.segment_start(0, Default::default());
        seg(&other, 0, true);
        other.out.end();
        // tracked but never visible
        r.rec.track("never", "s-never");
        r.rec.closed("never");
        let never = Producer::new(r.store.output("never", "s-never") as Rc<dyn PipelineOutput>);
        never.init(0);
        never.segment_start(0, Default::default());
        seg(&never, 0, true);
        never.out.end();
        flush().await;
        advance(120000).await;
        assert_eq!(r.os.attempts(), Vec::<String>::new());
        assert_eq!(r.msgs(), vec![]);
        assert_eq!(r.rec.buffer_bytes(), 0);
        // the tracked, visible connection is unaffected; closed() of a visible one does not forget it
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        r.rec.closed(CID);
        seg(&r.p, 0, true);
        r.p.out.end();
        flush().await;
        assert!(
            r.os.put_keys()
                .contains(&"pre/live/conn-1/seg-0.m4s".to_string())
        );
        r.rec.close(1000).await;
    })
    .await;
}

/// `V2: recorder uploads and notifications` / an empty prefix gives keys without a prefix (test/recorder.test.ts:220)
#[tokio::test(start_paused = true)]
async fn an_empty_prefix_gives_keys_without_a_prefix() {
    in_local(async {
        let r = rig_with("", |_| {});
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, true);
        flush().await;
        let mut keys = r.os.put_keys();
        keys.sort();
        assert_eq!(
            keys,
            vec!["live/conn-1/init-0.mp4", "live/conn-1/seg-0.m4s"]
        );
    })
    .await;
}

// ---------------------------------------------------------------- V3

/// `V3: recorder failures` / retry (1 s, 2 s) then success; one onUploadFailure per failed attempt (test/recorder.test.ts:231)
#[tokio::test(start_paused = true)]
async fn retry_1_s_2_s_then_success_one_onuploadfailure_per_failed_attempt() {
    in_local(async {
        let r = rig();
        r.os.set_handler(Rc::new(|key, n, _| {
            if key.contains("seg-0") && n <= 2 {
                boom("503")
            } else {
                ok()
            }
        }));
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, true);
        flush().await;
        assert_eq!(r.os.attempts_of("seg-0"), 1);
        assert_eq!(r.counters.failures.get(), 1);
        advance(999).await;
        assert_eq!(r.os.attempts_of("seg-0"), 1);
        advance(1).await;
        assert_eq!(r.os.attempts_of("seg-0"), 2);
        assert_eq!(r.counters.failures.get(), 2);
        advance(1999).await;
        assert_eq!(r.os.attempts_of("seg-0"), 2);
        assert!(r.rec.buffer_bytes() > 0);
        advance(1).await;
        assert_eq!(r.os.attempts_of("seg-0"), 3);
        assert_eq!(r.counters.failures.get(), 2);
        let segs = r.seg_msgs();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].status, "uploaded");
        assert_eq!(segs[0].key.as_deref(), Some("pre/live/conn-1/seg-0.m4s"));
        assert_eq!(r.counters.dropped.get(), 0);
        assert_eq!(r.rec.buffer_bytes(), 0);
    })
    .await;
}

/// `V3: recorder failures` / a request that exceeds requestTimeoutMs is aborted and counts as a failed attempt (test/recorder.test.ts:258)
#[tokio::test(start_paused = true)]
async fn a_request_that_exceeds_requesttimeoutms_is_aborted_and_counts_as_a_failed_attempt() {
    in_local(async {
        let r = rig_with("pre/", |c| c.request_timeout_ms = 1000);
        let aborted = Rc::new(Cell::new(false));
        {
            let aborted = Rc::clone(&aborted);
            r.os.set_handler(Rc::new(move |key, n, signal| {
                if key.contains("seg-0") && n == 1 {
                    let aborted = Rc::clone(&aborted);
                    let s = signal.unwrap();
                    return Box::pin(async move {
                        s.aborted().await;
                        aborted.set(true);
                        Err(StoreError::new("aborted"))
                    });
                }
                ok()
            }));
        }
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, true);
        advance(999).await;
        assert_eq!(r.counters.failures.get(), 0);
        advance(1).await;
        assert!(aborted.get());
        assert_eq!(r.counters.failures.get(), 1);
        advance(1000).await; // backoff
        assert!(
            r.os.put_keys()
                .contains(&"pre/live/conn-1/seg-0.m4s".to_string())
        );
    })
    .await;
}

/// `V3: recorder failures` / retry timeout -> dropped + onDropped; bufferBytes back to 0 (test/recorder.test.ts:284)
#[tokio::test(start_paused = true)]
async fn retry_timeout_dropped_ondropped_bufferbytes_back_to_0() {
    in_local(async {
        let r = rig_with("pre/", |c| c.retry_timeout_ms = 5000);
        r.os.set_handler(failing("seg-0"));
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, true);
        advance(4999).await;
        assert_eq!(r.seg_msgs(), vec![]);
        assert_eq!(r.os.attempts_of("seg-0"), 3); // t = 0, 1000, 3000
        advance(1).await; // t = 5000: the last attempt
        assert_eq!(r.os.attempts_of("seg-0"), 4);
        let segs = r.seg_msgs();
        assert_eq!(segs.len(), 1);
        assert_eq!(
            (segs[0].rendition.as_str(), segs[0].msn, segs[0].status),
            ("0", 0, "dropped")
        );
        assert!(segs[0].key.is_none());
        assert_eq!(
            (r.counters.dropped.get(), r.counters.failures.get()),
            (1, 4)
        );
        advance(60000).await;
        assert_eq!(r.os.attempts_of("seg-0"), 4); // no more attempts
        assert_eq!(r.rec.buffer_bytes(), 0);
    })
    .await;
}

/// `V3: recorder failures` / memory limit: an incoming segment is dropped at once while an init is still admitted; queued items are kept (test/recorder.test.ts:303)
#[tokio::test(start_paused = true)]
async fn memory_limit_an_incoming_segment_is_dropped_at_once_while_an_init_is_still_admitted_queued_items_are_kept()
 {
    in_local(async {
        let h = Holder::default();
        let r = rig_with("pre/", |c| {
            c.max_buffer_bytes = 24;
            c.max_concurrent_uploads = 8;
        });
        r.os.set_handler(h.handler());
        r.p.init(0); // 6 bytes
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false); // init pending: segment waits (16 bytes) -> 22
        assert_eq!(r.rec.buffer_bytes(), 22);
        seg(&r.p, 1, false); // 22 + 16 > 24: dropped at once
        let segs = r.seg_msgs();
        assert_eq!(msn_status(&segs), vec![(1, "dropped")]);
        assert_eq!(r.counters.dropped.get(), 1);
        assert_eq!(r.rec.buffer_bytes(), 22);
        // inits are always admitted, beyond the limit
        r.p.init(1);
        r.p.init(2);
        r.p.init(3);
        assert_eq!(r.rec.buffer_bytes(), 40);
        flush().await;
        let mut attempts = r.os.attempts();
        attempts.sort();
        assert_eq!(
            attempts,
            vec![
                "pre/live/conn-1/init-0.mp4",
                "pre/live/conn-1/init-1.mp4",
                "pre/live/conn-1/init-2.mp4",
                "pre/live/conn-1/init-3.mp4"
            ]
        );
        h.resolve_all();
        flush().await;
        // the waiting segment 0 (kept) is now uploading
        assert!(
            r.os.attempts()
                .contains(&"pre/live/conn-1/seg-0.m4s".to_string())
        );
        h.resolve_all();
        flush().await;
        assert_eq!(
            msn_status(&r.seg_msgs()),
            vec![(1, "dropped"), (0, "uploaded")]
        );
        assert_eq!(r.rec.buffer_bytes(), 0);
        // the drop was not a store failure
        assert_eq!(r.counters.failures.get(), 0);
    })
    .await;
}

/// `V3: recorder failures` / a dropped init drops its waiting segments and every later segment of that init at once; none is put (test/recorder.test.ts:334)
#[tokio::test(start_paused = true)]
async fn a_dropped_init_drops_its_waiting_segments_and_every_later_segment_of_that_init_at_once_none_is_put()
 {
    in_local(async {
        let r = rig_with("pre/", |c| c.retry_timeout_ms = 3000);
        r.os.set_handler(failing("init-0"));
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        seg(&r.p, 1, false);
        flush().await;
        assert_eq!(r.os.attempts_of("seg-"), 0); // waiting for the init
        assert!(r.rec.buffer_bytes() > 0);
        assert_eq!(r.seg_msgs(), vec![]);
        advance(3000).await;
        assert_eq!(
            msn_status(&r.seg_msgs()),
            vec![(0, "dropped"), (1, "dropped")]
        );
        assert_eq!(r.counters.dropped.get(), 2);
        assert_eq!(r.rec.buffer_bytes(), 0);
        seg(&r.p, 2, true); // later segment of the dropped init: dropped at once (synchronously)
        assert_eq!(
            msn_status(&r.seg_msgs()),
            vec![(0, "dropped"), (1, "dropped"), (2, "dropped")]
        );
        assert_eq!(r.counters.dropped.get(), 3);
        assert_eq!(r.os.attempts_of("seg-"), 0);
        assert_eq!(init_msgs(&r.msgs()), vec![]); // a dropped init is not announced
        assert_eq!(
            r.msgs().iter().map(rseq_of).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            r.counters.failures.get() as usize,
            r.os.attempts_of("init-0")
        ); // only the init failed
        assert_eq!(r.rec.buffer_bytes(), 0);
    })
    .await;
}

/// `V3: recorder failures` / a segment waits outside the FIFO for a pending init and is queued when the init is uploaded (test/recorder.test.ts:359)
#[tokio::test(start_paused = true)]
async fn a_segment_waits_outside_the_fifo_for_a_pending_init_and_is_queued_when_the_init_is_uploaded()
 {
    in_local(async {
        let h = Holder::default();
        let r = rig();
        r.os.set_handler(h.handler());
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, true);
        flush().await;
        assert_eq!(r.os.attempts(), vec!["pre/live/conn-1/init-0.mp4"]);
        h.resolve_all();
        flush().await;
        assert_eq!(
            r.os.attempts(),
            vec!["pre/live/conn-1/init-0.mp4", "pre/live/conn-1/seg-0.m4s"]
        );
        h.resolve_all();
        flush().await;
        let types: Vec<&str> = r
            .msgs()
            .iter()
            .map(|m| {
                if is_init(m) {
                    "recording_init"
                } else {
                    "recording_segment"
                }
            })
            .collect();
        assert_eq!(types, vec!["recording_init", "recording_segment"]);
        assert_eq!(r.rec.buffer_bytes(), 0);
    })
    .await;
}

/// `V3: recorder failures` / at most maxConcurrentUploads in flight; an item backing off holds no slot (test/recorder.test.ts:377)
#[tokio::test(start_paused = true)]
async fn at_most_maxconcurrentuploads_in_flight_an_item_backing_off_holds_no_slot() {
    in_local(async {
        let h = Holder::default();
        let r = rig_with("pre/", |c| c.max_concurrent_uploads = 2);
        r.os.set_handler(h.handler());
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        seg(&r.p, 1, false);
        seg(&r.p, 2, true);
        flush().await;
        assert_eq!(r.os.attempts(), vec!["pre/live/conn-1/init-0.mp4"]);
        h.resolve_first();
        flush().await;
        assert_eq!(r.os.attempts_len(), 3); // init + seg-0 + seg-1 (2 in flight)
        assert_eq!(
            h.keys(),
            vec!["pre/live/conn-1/seg-0.m4s", "pre/live/conn-1/seg-1.m4s"]
        );
        // seg-0 fails: it backs off and seg-2 takes its slot
        h.reject_first();
        flush().await;
        assert_eq!(r.os.attempts_len(), 4);
        assert_eq!(r.os.attempts()[3], "pre/live/conn-1/seg-2.m4s");
        assert_eq!(
            h.keys(),
            vec!["pre/live/conn-1/seg-1.m4s", "pre/live/conn-1/seg-2.m4s"]
        );
        advance(1000).await; // seg-0 retries, but both slots are taken
        assert_eq!(r.os.attempts_len(), 4);
        h.resolve_all();
        flush().await;
        assert_eq!(r.os.attempts_of("seg-0"), 2);
        h.resolve_all();
        flush().await;
        assert_eq!(r.rec.buffer_bytes(), 0);
    })
    .await;
}

// ---------------------------------------------------------------- V4

/// `V4: index objects` / periodic delta index: entries settled since the previous written index, seq from 0; nothing when nothing is pending (test/recorder.test.ts:412)
#[tokio::test(start_paused = true)]
async fn periodic_delta_index_entries_settled_since_the_previous_written_index_seq_from_0_nothing_when_nothing_is_pending()
 {
    in_local(async {
        let r = rig_with("pre/", |c| c.index_interval_ms = 1000);
        assert_eq!(r.index_docs(), Vec::<Value>::new());
        advance(3000).await; // no connection entries pending: no index
        r.p.init(0);
        r.p.segment_start(
            0,
            SegOpts {
                pdt: Some(500),
                ..Default::default()
            },
        );
        seg(&r.p, 0, false);
        seg(&r.p, 1, false);
        advance(1000).await;
        let mut docs = r.index_docs();
        assert_eq!(docs.len(), 1);
        assert!(
            r.os.put_keys()
                .contains(&"pre/live/conn-1/index-0.json".to_string())
        );
        assert_eq!(
            docs[0],
            json!({
                "version": 1,
                "nodeId": "node-1",
                "bootId": "boot-1",
                "connectionId": CID,
                "streamId": SID,
                "seq": 0,
                "complete": false,
                "inits": [{"rendition": "0", "version": 0, "key": "pre/live/conn-1/init-0.mp4"}],
                "segments": [
                    {"rendition": "0", "msn": 0, "status": "uploaded", "key": "pre/live/conn-1/seg-0.m4s", "initVersion": 0, "discontinuity": false, "programDateTime": 500, "durationSec": 1},
                    {"rendition": "0", "msn": 1, "status": "uploaded", "key": "pre/live/conn-1/seg-1.m4s", "initVersion": 0, "discontinuity": false, "programDateTime": utc_2026_01_01(2), "durationSec": 1},
                ],
            })
        );
        advance(5000).await; // nothing new
        assert_eq!(r.index_docs().len(), 1);
        seg(&r.p, 2, false);
        advance(1000).await;
        docs = r.index_docs();
        assert_eq!(seqs(&docs), vec![0, 1]);
        assert_eq!(docs[1]["inits"], json!([]));
        assert_eq!(msns(&docs[1]), vec![2]);
        assert_eq!(docs[1]["complete"], json!(false));
        assert!(docs[1].get("total").is_none());
        r.rec.close(1000).await;
    })
    .await;
}

/// `V4: index objects` / no second index write while one is in flight (test/recorder.test.ts:451)
#[tokio::test(start_paused = true)]
async fn no_second_index_write_while_one_is_in_flight() {
    in_local(async {
        let r = rig_with("pre/", |c| {
            c.index_interval_ms = 1000;
            c.request_timeout_ms = 600000;
            c.retry_timeout_ms = 600000;
        });
        let h = Holder::default();
        {
            let hh = h.handler();
            r.os.set_handler(Rc::new(move |key, n, s| {
                if key.contains("index-") {
                    hh(key, n, s)
                } else {
                    ok()
                }
            }));
        }
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        advance(1000).await;
        assert_eq!(r.os.attempts_of("index-"), 1);
        seg(&r.p, 1, false);
        advance(5000).await;
        assert_eq!(r.os.attempts_of("index-"), 1);
        h.resolve_all();
        flush().await;
        advance(1000).await;
        assert_eq!(r.os.attempts_of("index-"), 2);
        h.resolve_all();
        flush().await;
        let docs = r.index_docs();
        assert_eq!(
            docs.iter()
                .map(|d| (d["seq"].as_u64().unwrap(), msns(d)))
                .collect::<Vec<_>>(),
            vec![(0, vec![0]), (1, vec![1])]
        );
        let closing = r.rec.close(1000); // the final index is held: abandoned at the deadline
        advance(1000).await;
        closing.await;
    })
    .await;
}

/// `V4: index objects` / the final complete index (total) is written after an in-flight periodic index settles (test/recorder.test.ts:476)
#[tokio::test(start_paused = true)]
async fn the_final_complete_index_total_is_written_after_an_in_flight_periodic_index_settles() {
    in_local(async {
        let r = rig_with("pre/", |c| {
            c.index_interval_ms = 1000;
            c.request_timeout_ms = 600000;
            c.retry_timeout_ms = 600000;
        });
        let h = Holder::default();
        {
            let hh = h.handler();
            r.os.set_handler(Rc::new(move |key, n, s| {
                if key.contains("index-") {
                    hh(key, n, s)
                } else {
                    ok()
                }
            }));
        }
        let p = &r.p;
        p.init(0);
        p.segment_start(0, Default::default());
        seg(p, 0, false);
        let r1 = transcode_rendition(&r, None);
        r1.init(0);
        r1.segment_start(0, Default::default());
        gap_segment(&r1.out, 0);
        advance(1000).await;
        assert_eq!(r.os.attempts_of("index-"), 1); // periodic, held
        seg(p, 1, true);
        p.out.end();
        flush().await;
        assert_eq!(r.os.attempts_of("index-"), 1); // the final waits for the periodic one
        h.resolve_all();
        flush().await;
        assert_eq!(r.os.attempts_of("index-"), 2);
        assert_eq!(h.keys(), vec!["pre/live/conn-1/index-1.json"]);
        h.resolve_all();
        flush().await;
        let docs = r.index_docs();
        assert_eq!(
            docs.iter()
                .map(|d| (d["seq"].as_u64().unwrap(), d["complete"].as_bool().unwrap()))
                .collect::<Vec<_>>(),
            vec![(0, false), (1, true)]
        );
        // segments: p 0, p 1, r1 0 (gap) = 3
        assert_eq!(docs[1]["total"], json!(3));
        assert_eq!(
            docs[0]["segments"].as_array().unwrap().len()
                + docs[1]["segments"].as_array().unwrap().len(),
            3
        );
        assert_eq!(
            docs[1]["segments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| (
                    s["rendition"].as_str().unwrap().to_string(),
                    s["msn"].as_u64().unwrap()
                ))
                .collect::<Vec<_>>(),
            vec![("0".to_string(), 1)]
        );
        // forgotten after the final index: no further writes, close() is immediate
        let n = r.os.attempts_len();
        advance(10000).await;
        assert_eq!(r.os.attempts_len(), n);
        ro_released(&r); // RO: the final index is written, the connection is forgotten
        r.rec.close(1000).await;
    })
    .await;
}

/// `V4: index objects` / a dropped periodic index: its entries appear in the next index with a new seq (test/recorder.test.ts:513)
#[tokio::test(start_paused = true)]
async fn a_dropped_periodic_index_its_entries_appear_in_the_next_index_with_a_new_seq() {
    in_local(async {
        let r = rig_with("pre/", |c| {
            c.index_interval_ms = 1000;
            c.retry_timeout_ms = 3000;
        });
        r.os.set_handler(failing("index-0.json"));
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        advance(1000).await; // index-0 created
        assert_eq!(r.os.attempts_of("index-0"), 1);
        seg(&r.p, 1, false); // settles while index-0 is in retry: not part of index-0
        advance(3000).await; // t = 4000: dropped (attempts at 1000, 2000, 4000); the tick of t = 4000 writes the next index
        assert_eq!(r.os.attempts_of("index-0"), 3);
        assert_eq!(r.counters.failures.get(), 3);
        assert!(
            !r.os
                .put_keys()
                .contains(&"pre/live/conn-1/index-0.json".to_string())
        );
        advance(1000).await;
        let docs = r.index_docs();
        assert_eq!(seqs(&docs), vec![1]);
        assert_eq!(
            docs[0]["inits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["version"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(msns(&docs[0]), vec![0, 1]);
        assert_eq!(r.rec.buffer_bytes(), 0);
        r.rec.close(1000).await;
    })
    .await;
}

/// `V4: index objects` / a dropped final index: the recording stays incomplete, no further writes, the connection is forgotten (test/recorder.test.ts:535)
#[tokio::test(start_paused = true)]
async fn a_dropped_final_index_the_recording_stays_incomplete_no_further_writes_the_connection_is_forgotten()
 {
    in_local(async {
        let r = rig_with("pre/", |c| {
            c.index_interval_ms = 1000;
            c.retry_timeout_ms = 2000;
        });
        r.os.set_handler(failing("index-1.json"));
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        advance(1000).await;
        assert_eq!(seqs(&r.index_docs()), vec![0]);
        seg(&r.p, 1, true);
        r.p.out.end();
        flush().await;
        assert_eq!(r.os.attempts_of("index-1"), 1);
        advance(2000).await; // attempts at 0, 1000, 3000 -> dropped
        let failures = r.counters.failures.get();
        assert_eq!(r.os.attempts_of("index-1"), 3);
        let n = r.os.attempts_len();
        advance(600000).await;
        assert_eq!(r.os.attempts_len(), n);
        assert_eq!(r.counters.failures.get(), failures);
        assert_eq!(
            r.index_docs()
                .iter()
                .map(|d| d["complete"].as_bool().unwrap())
                .collect::<Vec<_>>(),
            vec![false]
        );
        assert_eq!(r.rec.buffer_bytes(), 0);
        ro_released(&r); // RO: the final index was dropped, the connection is forgotten
        r.rec.close(1000).await; // nothing left: immediate
    })
    .await;
}

/// `V4: index objects` / the union of all index objects equals all inits and segment entries (uploaded, dropped, gap) (test/recorder.test.ts:559)
#[tokio::test(start_paused = true)]
async fn the_union_of_all_index_objects_equals_all_inits_and_segment_entries_uploaded_dropped_gap()
{
    in_local(async {
        let r = rig_with("pre/", |c| {
            c.index_interval_ms = 1000;
            c.retry_timeout_ms = 2500;
        });
        r.os.set_handler(Rc::new(|key, _, _| {
            if key.contains("seg-1.m4s") || key.contains("index-1.json") {
                boom("boom")
            } else {
                ok()
            }
        }));
        let p = &r.p;
        p.init(0);
        p.segment_start(0, Default::default());
        let r1 = transcode_rendition(&r, None);
        r1.init(0);
        r1.segment_start(0, Default::default());
        for m in 0..6u64 {
            if m == 3 {
                gap_segment(&r1.out, m);
                r1.segment_start(m + 1, Default::default());
            } else {
                seg(&r1, m, m == 5);
            }
            seg(p, m, m == 5);
            advance(700).await;
        }
        p.out.end();
        advance(60000).await;
        let docs = r.index_docs();
        assert_eq!(docs.last().unwrap()["complete"], json!(true));
        assert_eq!(
            docs.iter().filter(|d| d["complete"] == json!(true)).count(),
            1
        );
        let segs: Vec<&Value> = docs
            .iter()
            .flat_map(|d| d["segments"].as_array().unwrap().iter())
            .collect();
        let msg_segs = r.seg_msgs();
        assert_eq!(msg_segs.len(), 12);
        let norm_doc = |s: &Value| {
            format!(
                "{:?}",
                (
                    s["rendition"].as_str().unwrap(),
                    s["msn"].as_u64().unwrap(),
                    s["status"].as_str().unwrap(),
                    s.get("key").map(|k| k.as_str().unwrap()),
                    s["initVersion"].as_u64().unwrap(),
                    s["discontinuity"].as_bool().unwrap(),
                    s["programDateTime"].as_i64().unwrap(),
                    s["durationSec"].as_f64().unwrap(),
                )
            )
        };
        let norm_msg = |s: &SegMsg| {
            format!(
                "{:?}",
                (
                    s.rendition.as_str(),
                    s.msn,
                    s.status,
                    s.key.as_deref(),
                    s.init_version as u64,
                    s.discontinuity,
                    s.program_date_time,
                    s.duration_sec,
                )
            )
        };
        let mut a: Vec<String> = segs.iter().map(|s| norm_doc(s)).collect();
        let mut b: Vec<String> = msg_segs.iter().map(norm_msg).collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);
        assert_eq!(docs.last().unwrap()["total"], json!(12));
        let uniq: std::collections::HashSet<String> = segs
            .iter()
            .map(|s| format!("{}:{}", s["rendition"].as_str().unwrap(), s["msn"]))
            .collect();
        assert_eq!(uniq.len(), 12); // no entry twice
        assert_eq!(
            segs.iter()
                .filter(|s| s["status"] == json!("dropped"))
                .map(|s| s["msn"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![1, 1]
        );
        assert_eq!(
            segs.iter().filter(|s| s["status"] == json!("gap")).count(),
            1
        );
        let mut init_keys: Vec<String> = docs
            .iter()
            .flat_map(|d| d["inits"].as_array().unwrap().iter())
            .map(|i| i["key"].as_str().unwrap().to_string())
            .collect();
        init_keys.sort();
        assert_eq!(
            init_keys,
            vec![
                "pre/live/conn-1/init-0.mp4",
                "pre/live/conn-1/r1/init-0.mp4"
            ]
        );
        let uniq_seq: std::collections::HashSet<u64> = seqs(&docs).into_iter().collect();
        assert_eq!(uniq_seq.len(), docs.len()); // keys never reused
        assert_eq!(r.rec.buffer_bytes(), 0);
    })
    .await;
}

// ---------------------------------------------------------------- D11

/// `D11: close` / with a hanging store, close(timeout) resolves at the deadline; unsettled segments are reported dropped, in-flight requests aborted, no index written (test/recorder.test.ts:601)
#[tokio::test(start_paused = true)]
async fn with_a_hanging_store_close_timeout_resolves_at_the_deadline_unsettled_segments_are_reported_dropped_in_flight_requests_aborted_no_index_written()
 {
    in_local(async {
        let r = rig_with("pre/", |c| {
            c.max_concurrent_uploads = 1;
            c.request_timeout_ms = 600000;
            c.retry_timeout_ms = 600000;
        });
        let aborted = Rc::new(Cell::new(0u32));
        {
            let aborted = Rc::clone(&aborted);
            r.os.set_handler(Rc::new(move |_k, _n, signal| {
                let aborted = Rc::clone(&aborted);
                Box::pin(async move {
                    match signal {
                        Some(s) => {
                            s.aborted().await;
                            aborted.set(aborted.get() + 1);
                            Err(StoreError::new("aborted"))
                        }
                        None => std::future::pending().await,
                    }
                })
            }));
        }
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        seg(&r.p, 1, false);
        seg(&r.p, 2, true);
        flush().await;
        assert_eq!(r.os.attempts_len(), 1); // only the init is in flight; 3 segments wait
        let done = Rc::new(Cell::new(false));
        let closing = {
            let fut = r.rec.close(5000);
            let done = Rc::clone(&done);
            tokio::task::spawn_local(async move {
                fut.await;
                done.set(true);
            })
        };
        advance(4999).await;
        assert!(!done.get());
        assert_eq!(r.seg_msgs(), vec![]);
        advance(1).await;
        closing.await.unwrap();
        assert!(done.get());
        assert_eq!(aborted.get(), 1);
        let mut got = msn_status(&r.seg_msgs());
        got.sort();
        assert_eq!(got, vec![(0, "dropped"), (1, "dropped"), (2, "dropped")]);
        assert_eq!(r.counters.dropped.get(), 3);
        assert_eq!(r.os.put_keys(), Vec::<String>::new());
        assert_eq!(r.os.attempts_len(), 1);
        assert_eq!(r.rec.buffer_bytes(), 0);
        // changes after close() are ignored
        seg(&r.p, 3, false);
        flush().await;
        assert_eq!(r.os.attempts_len(), 1);
        assert_eq!(r.seg_msgs().len(), 3);
        ro_released(&r); // RO
    })
    .await;
}

/// `D11: close` / a store that ignores the abort signal does not delay the deadline; a backing-off segment is dropped, the final index is not written (test/recorder.test.ts:641)
#[tokio::test(start_paused = true)]
async fn a_store_that_ignores_the_abort_signal_does_not_delay_the_deadline_a_backing_off_segment_is_dropped_the_final_index_is_not_written()
 {
    in_local(async {
        let r = rig_with("pre/", |c| {
            c.request_timeout_ms = 600000;
            c.retry_timeout_ms = 600000;
        });
        r.os.set_handler(Rc::new(|key, _n, _| {
            if key.contains("seg-1") {
                boom("boom")
            } else if key.contains("seg-0") {
                hang_forever()
            } else {
                ok()
            }
        }));
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        seg(&r.p, 1, true);
        advance(1500).await; // init uploaded, seg-0 hangs, seg-1 backing off
        assert!(r.os.attempts_of("seg-1") >= 1);
        let t0 = r.now();
        let closing = r.rec.close(2000);
        advance(2000).await;
        closing.await;
        assert_eq!(r.now() - t0, 2000);
        let mut got = msn_status(&r.seg_msgs());
        got.sort();
        assert_eq!(got, vec![(0, "dropped"), (1, "dropped")]);
        assert_eq!(r.counters.dropped.get(), 2);
        assert_eq!(r.os.put_keys(), vec!["pre/live/conn-1/init-0.mp4"]); // no index for the incomplete recording
        assert_eq!(r.rec.buffer_bytes(), 0);
        let n = r.os.attempts_len();
        advance(60000).await;
        assert_eq!(r.os.attempts_len(), n);
        ro_released(&r); // RO
    })
    .await;
}

/// `D11: close` / when everything settles before the deadline, close() resolves early with a final complete index; never-visible connections are forgotten (test/recorder.test.ts:664)
#[tokio::test(start_paused = true)]
async fn when_everything_settles_before_the_deadline_close_resolves_early_with_a_final_complete_index_never_visible_connections_are_forgotten()
 {
    in_local(async {
        let r = rig();
        r.rec.track("never", "s");
        r.p.init(0);
        r.p.segment_start(0, Default::default());
        seg(&r.p, 0, false);
        flush().await;
        let t0 = r.now();
        r.rec.close(10000).await;
        assert_eq!(r.now() - t0, 0);
        let docs = r.index_docs();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0]["complete"], json!(true));
        assert_eq!(docs[0]["total"], json!(1));
        assert_eq!(docs[0]["seq"], json!(0));
        assert_eq!(msns(&docs[0]), vec![0]);
        assert_eq!(r.rec.buffer_bytes(), 0);
        ro_released(&r); // RO
    })
    .await;
}

/// `D11: close` / close() with no connections resolves at once; calling it twice returns the same result (test/recorder.test.ts:681)
#[tokio::test(start_paused = true)]
async fn close_with_no_connections_resolves_at_once_calling_it_twice_returns_the_same_result() {
    in_local(async {
        let r = rig();
        r.rec.close(0).await;
        r.rec.close(0).await;
    })
    .await;
}
