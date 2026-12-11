//! R1.7 / D7: durations, timeouts, retry limits, back-off and grace periods use a monotonic clock, so a wall-clock step (NTP
//! step, VM resume) does not change them. One test per site; each runs with a fake wall clock that jumps by +-1 hour while
//! the monotonic clock advances normally, and the duration-based behaviour must be the unchanged one.
//!
//! The sites: HLS retired-segment availability, recorder retry limit, transcoder restart back-off, transcode session stall, metadata
//! no-progress watchdog, RTMP connection `durationMs`.
//!
//! `Clocks` is the pair of fakes. The monotonic one is what the module under test is given (`mono`); the wall one is the
//! fake `Date.now()` with a step. A module that still measured a duration with the wall clock would be given the wall fake
//! in its place (this is how the failing run on the old code was made, see the report of T7): the tests would then see the
//! step.

mod helpers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::harness::{
    EngineOptions, run, sleep as real_sleep, start_engine, wait_for, wait_until,
};
use helpers::hls::{CID, CompleteOpts, Producer, SID};
use helpers::in_local;
use helpers::media::hls;
use helpers::metadata::{
    HubFixtureOptions, Mode, SubOpts, Subscriber, settle, start_hub_server, until,
};
use helpers::node::node_dir;
use helpers::rtmp_client::RawRtmpClient;
use helpers::transcoder_rig::{TcRig, TcRigOptions};
use helpers::{StubReply, start_stub_hook};
use neolab_media_engine::config::RecordingConfig;
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::log::{Clock, MonoClock, create_logger};
use neolab_media_engine::media::avc::{VideoCodec, VideoConfig, parse_avcc};
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::recording::storage::{ObjectStore, PutFuture, PutOptions, StoreError};
use neolab_media_engine::recording::{Recorder, RecorderOptions};
use neolab_media_engine::transcode::flvreader::{FlvReaderKind, OutputVideoFrame};
use neolab_media_engine::transcode::mkv::{MkvTrack, MkvVideoTrack};
use neolab_media_engine::transcode::session::{
    FfmpegSession, SessionFailure, SessionFailureKind, SessionHandlers, SessionOptions,
    SessionOutputSpec,
};
use serde_json::json;

/// One hour in milliseconds: the size of the wall-clock steps.
const HOUR: i64 = 3_600_000;
const WALL_BASE: i64 = 1_700_000_000_000;

// ---------------------------------------------------------------- fake clocks

/// A fake wall clock and a fake monotonic clock. `set` / `advance` move both the way real time does; `step_wall` moves only
/// the wall clock (the step).
#[derive(Clone, Default)]
struct Clocks {
    mono: Rc<Cell<i64>>,
    wall_step: Rc<Cell<i64>>,
}

impl Clocks {
    fn new() -> Clocks {
        Clocks::default()
    }
    fn mono_clock(&self) -> MonoClock {
        let m = Rc::clone(&self.mono);
        Rc::new(move || m.get())
    }
    fn wall_clock(&self) -> Clock {
        let (m, s) = (Rc::clone(&self.mono), Rc::clone(&self.wall_step));
        Rc::new(move || WALL_BASE + m.get() + s.get())
    }
    /// Real time that passes: both clocks move.
    fn set(&self, ms: i64) {
        self.mono.set(ms);
    }
    /// The wall-clock step (NTP, VM resume); the monotonic clock does not notice.
    fn step_wall(&self, ms: i64) {
        self.wall_step.set(self.wall_step.get() + ms);
    }
}

/// `Clocks` that follow tokio's clock (paused in the tests that use it), so timers and clocks agree.
#[derive(Clone)]
struct TokioClocks {
    t0: tokio::time::Instant,
    wall_step: Rc<Cell<i64>>,
}

impl TokioClocks {
    fn new() -> TokioClocks {
        TokioClocks {
            t0: tokio::time::Instant::now(),
            wall_step: Rc::default(),
        }
    }
    fn mono_clock(&self) -> MonoClock {
        let t0 = self.t0;
        Rc::new(move || t0.elapsed().as_millis() as i64)
    }
    #[allow(dead_code)] // what a module that still measured with the wall clock would be given
    fn wall_clock(&self) -> Clock {
        let (t0, s) = (self.t0, Rc::clone(&self.wall_step));
        Rc::new(move || WALL_BASE + t0.elapsed().as_millis() as i64 + s.get())
    }
    fn step_wall(&self, ms: i64) {
        self.wall_step.set(self.wall_step.get() + ms);
    }
}

async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    settle().await;
}

// ---------------------------------------------------------------- HLS retired-segment grace

/// A removed segment's media stays downloadable until its H2 deadline of monotonic time, whatever the wall clock does.
///
/// Hand computation (TD 2, W 6, 2 s segments, every event at the same monotonic clock c0 because the paused tokio time
/// does not move during the feed): segment 0 has listed_at = c0 and longest = 6 (window sums 2, 4, 6 after each evict);
/// it is evicted at the end of segment 3 (sum 8, the newest 3 segments reach W). Media deadline c0 + (2 + 6) * 1000 =
/// c0 + 8000. The playlist after it is 6 s = 3 x TD, not above, so parts_unlisted_at is the eviction clock c0 and the
/// part deadline is c0 + 6000; floor c0. deadline = ceil(max(8000, 6000, 0)) + 5000 = c0 + 13000.
async fn retired_segment_grace(jump: i64) {
    in_local(async move {
        let c = TokioClocks::new();
        let mut cfg = hls();
        cfg.max_segment_duration_sec = 2; // deadline 13000 ms after the eviction (see above)
        cfg.window_sec = 6;
        cfg.retention_ms = 600_000;
        let store = HlsStore::new(StoreOptions {
            hls: cfg,
            logger: None,
            mono: Some(c.mono_clock()),
        });
        let out = store.output(CID, SID);
        let p = Producer::new(out.clone() as Rc<dyn PipelineOutput>);
        p.init(0);
        p.segment_start(0, Default::default());
        for m in 0..6 {
            p.complete(m, 4); // 2 s segments: the window keeps 3..5, segments 0..2 are retired
        }
        let rend = store.get(CID).unwrap().primary();
        assert!(rend.get_segment(0).is_some(), "retired, still served");
        assert!(rend.get_segment(3).is_some());

        advance(2000).await;
        c.step_wall(jump); // the wall clock steps in the middle of the grace
        advance(3000).await; // 5000 ms after the eviction
        assert!(rend.get_segment(0).is_some(), "kept within the grace");
        assert!(rend.get_part(0, 0).is_some());
        advance(8000).await; // exactly 13000 ms: still kept (`<=`)
        assert!(
            rend.get_segment(0).is_some(),
            "kept at the end of the grace"
        );
        advance(1).await; // 13001 ms
        assert!(rend.get_segment(0).is_none(), "purged after the grace");
        assert!(rend.get_segment(3).is_some(), "the window is untouched");
        store.close();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn retired_segment_grace_is_monotonic_wall_clock_steps_forward() {
    retired_segment_grace(HOUR).await;
}

#[tokio::test(start_paused = true)]
async fn retired_segment_grace_is_monotonic_wall_clock_steps_backward() {
    retired_segment_grace(-HOUR).await;
}

// ---------------------------------------------------------------- recorder retry limit

struct FailingStore {
    attempts: RefCell<Vec<String>>,
}

impl ObjectStore for FailingStore {
    fn put(&self, key: &str, _body: Vec<Bytes>, _opts: PutOptions) -> PutFuture {
        self.attempts.borrow_mut().push(key.to_string());
        let fail = key.contains("seg-0");
        Box::pin(async move {
            if fail {
                Err(StoreError::new("boom"))
            } else {
                Ok(())
            }
        })
    }
}

impl FailingStore {
    fn attempts_of(&self, pat: &str) -> usize {
        self.attempts
            .borrow()
            .iter()
            .filter(|k| k.contains(pat))
            .count()
    }
}

/// A failing upload is retried until `retryTimeoutMs` of monotonic time after the first attempt (attempts at 0, 1000, 3000 and
/// 5000 ms with the 1 s doubling back-off and the last delay cut to the limit), then dropped.
async fn recorder_retry_limit(jump: i64) {
    in_local(async move {
        let c = TokioClocks::new();
        let mut cfg = hls();
        cfg.max_segment_duration_sec = 12;
        cfg.retention_ms = 600_000;
        let store = HlsStore::new(StoreOptions {
            hls: cfg,
            logger: None,
            mono: Some(c.mono_clock()),
        });
        let os = Rc::new(FailingStore {
            attempts: RefCell::default(),
        });
        let dropped = Rc::new(Cell::new(0u32));
        let failures = Rc::new(Cell::new(0u32));
        let rec = Recorder::new(RecorderOptions {
            store: Rc::new(store.clone()),
            object_store: os.clone(),
            prefix: "pre/".into(),
            recording: RecordingConfig {
                storage: None,
                max_buffer_bytes: 1 << 20,
                max_concurrent_uploads: 4,
                retry_timeout_ms: 5000,
                request_timeout_ms: 15000,
                index_interval_ms: 60000,
            },
            node_id: "node-1".into(),
            boot_id: "boot-1".into(),
            notify: Rc::new(|_c, _s, _m| {}),
            on_dropped: Some({
                let d = Rc::clone(&dropped);
                Rc::new(move || d.set(d.get() + 1))
            }),
            on_upload_failure: Some({
                let f = Rc::clone(&failures);
                Rc::new(move || f.set(f.get() + 1))
            }),
            logger: None,
            mono: Some(c.mono_clock()),
        });
        store.set_observer(rec.clone()).unwrap();
        rec.track(CID, SID);
        let p = Producer::new(store.output(CID, SID) as Rc<dyn PipelineOutput>);
        p.init(0);
        p.segment_start(0, Default::default());
        p.complete_with(
            0,
            2,
            CompleteOpts {
                last: true,
                ..Default::default()
            },
        );

        advance(500).await;
        c.step_wall(jump); // the wall clock steps after the first failure
        advance(4499).await; // t = 4999
        assert_eq!(dropped.get(), 0);
        assert_eq!(
            os.attempts_of("seg-0"),
            3,
            "attempts at 0, 1000 and 3000 ms"
        );
        advance(1).await; // t = 5000: the last attempt, then dropped
        assert_eq!(
            os.attempts_of("seg-0"),
            4,
            "the last attempt is at the limit"
        );
        assert_eq!((dropped.get(), failures.get()), (1, 4));
        advance(60_000).await;
        assert_eq!(os.attempts_of("seg-0"), 4, "no more attempts");
        assert_eq!(rec.buffer_bytes(), 0);
        store.close();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn recorder_retry_limit_is_monotonic_wall_clock_steps_forward() {
    recorder_retry_limit(HOUR).await;
}

#[tokio::test(start_paused = true)]
async fn recorder_retry_limit_is_monotonic_wall_clock_steps_backward() {
    recorder_retry_limit(-HOUR).await;
}

// ---------------------------------------------------------------- transcoder restart back-off

/// Feeds the source frames up to (excluding) source time `ms`; the clocks are set to each frame's time first.
fn feed_to(t: &TcRig, c: &Clocks, next: &Cell<usize>, ms: i64) {
    let n = (ms as f64 / helpers::renditions::FRAME_MS as f64).round() as usize;
    while next.get() < n {
        c.set(t.frames[next.get()].t);
        t.feed(1);
        next.set(next.get() + 1);
    }
}

/// After a failure at 3200 ms the next session starts at the first scheduler start after 4200 ms (the 1 s back-off): the
/// starts are every 2 s, so the start at 4000 ms is inside the back-off and the one at 6000 ms is the first after it,
/// whatever the wall clock does in between.
fn transcoder_restart_backoff(jump: i64) {
    let c = Clocks::new();
    let next = Cell::new(0usize);
    let t = TcRig::new(TcRigOptions {
        mono: Some(c.mono_clock()),
        ..Default::default()
    });
    feed_to(&t, &c, &next, 3200);
    assert_eq!(t.session_count(), 1);
    t.last().fail_exit(); // at 3200: restart not before 4200
    c.step_wall(jump);
    feed_to(&t, &c, &next, 5900);
    assert_eq!(
        t.session_count(),
        1,
        "the start at 4000 is inside the back-off"
    );
    feed_to(&t, &c, &next, 6400); // the start at 6000 is after the back-off; 8+ frames later the session starts
    feed_to(&t, &c, &next, 6800);
    assert_eq!(t.session_count(), 2, "restarted after the back-off");
    assert_eq!(t.counters().restarts, 1);
}

#[test]
fn transcoder_restart_backoff_is_monotonic_wall_clock_steps_forward() {
    transcoder_restart_backoff(HOUR);
}

#[test]
fn transcoder_restart_backoff_is_monotonic_wall_clock_steps_backward() {
    transcoder_restart_backoff(-HOUR);
}

// ---------------------------------------------------------------- transcode session stall

#[derive(Default)]
struct Failed(RefCell<Option<SessionFailure>>);

struct Handlers(Rc<Failed>);

impl SessionHandlers for Handlers {
    fn config(&self, _i: usize, _config: &VideoConfig) {}
    fn video(&self, _i: usize, _frame: OutputVideoFrame) {}
    fn eof(&self, _i: usize) {}
    fn failed(&self, failure: SessionFailure, _stderr_tail: Vec<String>) {
        *self.0.0.borrow_mut() = Some(failure);
    }
    fn done(&self) {}
}

const AVCC_HEX: &str = "0142c00affe100166742c00ada109b0110000003001000000303c0f1226a01000468ce0fc8";

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn session_options(mono: MonoClock, stall_timeout_ms: u64) -> SessionOptions {
    let fake = json!({ "mode": "silent" });
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.push(("FAKE_FFMPEG".into(), fake.to_string()));
    SessionOptions {
        ffmpeg_path: format!("{}/test/helpers/fake-ffmpeg.mjs", node_dir()),
        args: ["-f", "flv", "pipe:3", "pipe:4"]
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        tracks: vec![MkvTrack::Video(MkvVideoTrack {
            number: 1,
            codec: VideoCodec::Avc1,
            codec_private: parse_avcc(&hex(AVCC_HEX)).unwrap().raw,
            width: 64,
            height: 64,
            default_duration_ns: 33_333_333.0,
        })],
        video_track: Some(1),
        audio_track: None,
        base_ticks: 90.0 * 1000.0,
        outputs: (0..2)
            .map(|i| SessionOutputSpec {
                kind: FlvReaderKind::Video,
                fd: 3 + i,
            })
            .collect(),
        max_input_buffer_ms: 2000,
        stall_timeout_ms,
        logger: create_logger(Some(Rc::new(|_: &str| {})), None, None),
        end_grace_ms: None,
        kill_grace_ms: None,
        env: Some(env),
        mono: Some(mono),
    }
}

fn frame(i: u64) -> OutputVideoFrame {
    OutputVideoFrame {
        dts: ((1000 + i * 40) * 90) as f64,
        cts: 0.0,
        keyframe: i % 25 == 0,
        data: Bytes::from(vec![1u8; 10]),
    }
}

/// An encoder that is silent on every output while the input is fed is a stall after `stallTimeoutMs` of monotonic time.
/// The session runs with a real child and real timers, but the monotonic clock it is given is a controllable fake:
/// 1. the fake stands still while more than twice `stallTimeoutMs` of real time passes with the input fed: no stall (a
///    session that read the wall clock / `SystemTime` would fail here);
/// 2. the fake advances past `stallTimeoutMs` with the input fed: the stall failure fires (kind `Stall`).
///
/// The wall-clock step `jump` is applied in between; nothing in the session may notice it.
async fn session_stall(jump: i64) {
    run(20_000, async move {
        let c = Clocks::new();
        let failed = Rc::new(Failed::default());
        let stall_ms = 500u64;
        let session = FfmpegSession::new(
            session_options(c.mono_clock(), stall_ms),
            Rc::new(Handlers(Rc::clone(&failed))),
        )
        .expect("a session");
        let t0 = Instant::now();
        let mut i = 0;
        let mut stepped = false;
        // Phase 1: real time passes (> 2 x stallTimeoutMs, several check intervals), the monotonic clock stands still.
        while t0.elapsed() < Duration::from_millis(2 * stall_ms + 400) {
            session.write_video(frame(i)).unwrap();
            real_sleep(40).await;
            i += 1;
            if !stepped && t0.elapsed() >= Duration::from_millis(150) {
                c.step_wall(jump);
                stepped = true;
            }
            assert!(
                failed.0.borrow().is_none(),
                "failed without monotonic time: {:?}",
                failed.0.borrow()
            );
        }
        // Phase 2: monotonic time passes while the input is fed (the input must not look idle: steps below 1 s).
        c.set(300);
        session.write_video(frame(i)).unwrap();
        c.set(stall_ms as i64 + 100);
        session.write_video(frame(i + 1)).unwrap();
        wait_until(
            || failed.0.borrow().is_some(),
            5000,
            "the stall failure after monotonic time passed",
        )
        .await;
        let f = failed.0.borrow().clone().expect("a stall failure");
        assert_eq!(f.kind, SessionFailureKind::Stall);
        assert!(
            f.detail.contains("for 600 ms"),
            "the stall is measured on the monotonic clock: {}",
            f.detail
        );
        let pid = session.pid();
        session.close();
        if let Some(pid) = pid {
            wait_until(
                || unsafe { libc::kill(pid as i32, 0) } != 0,
                5000,
                "the child ends",
            )
            .await;
        }
    })
    .await;
}

#[tokio::test]
async fn session_stall_is_monotonic_wall_clock_steps_forward() {
    session_stall(HOUR).await;
}

#[tokio::test]
async fn session_stall_is_monotonic_wall_clock_steps_backward() {
    session_stall(-HOUR).await;
}

// ---------------------------------------------------------------- metadata no-progress watchdog

const THRESHOLD: u64 = 65536;
const NO_PROGRESS_MS: u64 = 1000;

fn long() -> String {
    "x".repeat(1484)
}

/// A subscriber that never reads is cut off once its backlog made no progress for `noProgressTimeoutMs` of monotonic time:
/// not before (the wall clock steps and 2.5 s of real time pass while the monotonic clock stands still), and at the first
/// watchdog check after it.
async fn watchdog(jump: i64) {
    in_local(async move {
        let c = Clocks::new();
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            no_progress_timeout_ms: NO_PROGRESS_MS,
            backlog_threshold_bytes: Some(THRESHOLD),
            hls: Some(Box::new(|h| {
                h.max_segment_duration_sec = 4;
                h.window_sec = 12;
            })),
            mono: Some(c.mono_clock()),
            ..Default::default()
        })
        .await;
        let cid = format!("live-{}", long());
        let out = f.store.output(&cid, "live-stream");
        let p = Producer::new(out.clone() as Rc<dyn PipelineOutput>);
        p.init(0);
        p.segment_start(0, Default::default());
        p.hint(0, 0);
        let sub = Subscriber::open(
            &f,
            &json!({"streamIds": ["live-stream"]}),
            SubOpts::mode(Mode::Paused),
        )
        .await;
        until(|| f.hub.stats().len() == 1, 3000, "the subscription").await;
        let (mut msn, mut idx, mut ops) = (0u64, 0u32, 0u64);
        while !f.hub.stats()[0].coalescing {
            assert!(ops <= 200_000, "no backpressure");
            for _ in 0..10 {
                p.part(msn, idx);
                ops += 1;
                if idx < 3 {
                    idx += 1;
                    p.hint(msn, idx);
                } else {
                    p.segment_end(msn, 2.0);
                    msn += 1;
                    idx = 0;
                    p.segment_start(msn, Default::default());
                    p.hint(msn, 0);
                }
            }
            tokio::task::yield_now().await;
        }
        c.step_wall(jump);
        // 2.5 s of real time (two watchdog checks) pass: the monotonic clock did not move, the subscription stays
        real_sleep(2500).await;
        assert_eq!(f.hub.stats().len(), 1, "cut off without monotonic time");
        assert!(!f.res(0).destroyed());
        assert!(!f.logs_contain(|l| l.contains("metadata subscription stalled")));
        // monotonic time passes: the next check (within 1 s) cuts it off with exactly that much no-progress time
        c.set(NO_PROGRESS_MS as i64 + 100);
        until(|| f.res(0).destroyed(), 3000, "cut off").await;
        assert!(
            f.logs_contain(|l| l.contains("metadata subscription stalled")
                && l.contains("\"noProgressMs\":1100"))
        );
        drop(sub);
        f.stop().await;
    })
    .await;
}

#[tokio::test]
async fn metadata_watchdog_is_monotonic_wall_clock_steps_forward() {
    watchdog(HOUR).await;
}

#[tokio::test]
async fn metadata_watchdog_is_monotonic_wall_clock_steps_backward() {
    watchdog(-HOUR).await;
}

// ---------------------------------------------------------------- connection durationMs

/// `durationMs` of the close line is the monotonic duration (2500 ms); `startedAt` of the snapshot stays the injected
/// wall-clock value.
async fn connection_duration(jump: i64) {
    run(10_000, async move {
        let c = Clocks::new();
        c.set(1_000);
        let hook =
            start_stub_hook(|_| StubReply::json(&json!({ "allow": true, "streamId": "s1" }))).await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url.clone()),
            now: Some(c.wall_clock()),
            mono: Some(c.mono_clock()),
            ..Default::default()
        })
        .await;
        let a = RawRtmpClient::connect(engine.port).await.unwrap();
        a.handshake().await;
        a.start_publish("k1", "live");
        wait_until(
            || a.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
            10000,
            "publish start",
        )
        .await;
        // `startedAt` is the wall clock at the connectionId assignment (kept for timestamps), not a monotonic value
        let started_at = WALL_BASE + 1_000;
        let snapshots = engine.server.list();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].started_at, started_at);
        c.set(1_000 + 2_500);
        c.step_wall(jump); // the wall clock steps while the connection lives
        real_sleep(50).await;
        let snapshots = engine.server.list();
        assert_eq!(snapshots[0].started_at, started_at, "startedAt is fixed");
        assert_ne!(
            (c.wall_clock())(),
            started_at + 2_500,
            "the wall clock really stepped"
        );
        a.destroy();
        let line = wait_for(|| engine.first_closed_log(), 10000, "close line").await;
        assert_eq!(line["reason"], "disconnected");
        assert_eq!(line["durationMs"], json!(2500));
        engine.stop().await;
    })
    .await;
}

#[tokio::test]
async fn connection_duration_ms_is_monotonic_wall_clock_steps_forward() {
    connection_duration(HOUR).await;
}

#[tokio::test]
async fn connection_duration_ms_is_monotonic_wall_clock_steps_backward() {
    connection_duration(-HOUR).await;
}

// ---------------------------------------------------------------- mono_clock origin (per instance)

/// Two runtimes one after the other in one process: each `mono_clock()` starts at 0 on its own runtime's paused clock. The
/// first runtime is 2 h ahead when its clock is created; a process-wide origin would then lie in the future of the second
/// runtime's clock, which would read 0 until it caught up.
#[test]
fn mono_clock_origin_is_per_instance_across_runtimes() {
    let paused = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
    };
    let first = paused();
    first.block_on(async {
        tokio::time::advance(Duration::from_secs(2 * 3600)).await;
        let c = neolab_media_engine::log::mono_clock();
        assert_eq!(c(), 0, "starts at 0 whatever time already passed");
        tokio::time::advance(Duration::from_millis(10)).await;
        assert_eq!(c(), 10);
    });
    let second = paused();
    second.block_on(async {
        let c = neolab_media_engine::log::mono_clock();
        assert_eq!(c(), 0, "a fresh clock starts at 0");
        tokio::time::advance(Duration::from_millis(1500)).await;
        assert_eq!(c(), 1500);
    });
}
