//! RT: translation of `test/p5-output.test.ts` of the Node engine (14 `it` cases; the loop at line 311 over
//! `[["fps30", 30], ["fps5994", 60000 / 1001]]` is expanded to one function per row, so 15 Rust functions).
//!
//! Dropped: `goldenTap(...)` around the store output (the golden-recording tap of the Node test helper; it only records).
//! "V8: heartbeat timer rules (fake timers, D7)" ran on `vi.useFakeTimers` and `FakeRes`; here: tokio's paused clock and a
//! `Pipe` (see `tests/helpers/metadata.rs`). The FakeRes with scripted `writableNeedDrain`/`writableLength` of the coalescing case
//! (line 159) is a real backed-up response: 60 connections with 1500-character ids make the snapshot larger than 64 KiB, the
//! client does not read (in-memory connection of 1 KiB) until the test lets it drain.

mod helpers;

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use helpers::hls::{CID, Producer, SID, SegOpts};
use helpers::in_local;
use helpers::media::{FlvTag, feed, ffmpeg_flv, hls, read_flv, recorder, scratch_dir};
use helpers::metadata::{
    Bridge, HubFixture, HubFixtureOptions, Pipe, SubOpts, Subscriber, metadata_config, settle,
    sleep, start_hub_server, type_of,
};
use neolab_media_engine::evloop;
use neolab_media_engine::hls::playlist::render_playlist;
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::cutter::SegmentEnd;
use neolab_media_engine::media::pipeline::{
    PipelineDeps, create_media_pipeline, measured_frame_rate,
};
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::metadata::{MetadataHub, MetadataHubOptions};
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};
use serde_json::{Value, json};

fn producer(
    f: &HubFixture,
    cid: &str,
) -> (
    Producer,
    Rc<neolab_media_engine::hls::store::ConnectionOutput>,
) {
    let out = f.store.output(cid, SID);
    (Producer::new(out.clone() as Rc<dyn PipelineOutput>), out)
}

fn near(value: f64, target: f64) {
    assert!(
        (value - target).abs() / target <= 0.001,
        "{value} vs {target}"
    );
}

fn beats(s: &Subscriber) -> Vec<Vec<Value>> {
    s.batches()
        .into_iter()
        .filter(|b| b.iter().any(|m| type_of(m) == "heartbeat"))
        .collect()
}

// ================================================================ V8: playlist tag

/// `V8: playlist tag` / renderPlaylist has #EXT-X-INDEPENDENT-SEGMENTS right after #EXT-X-VERSION; the example builder renders the same (test/p5-output.test.ts:31)
#[tokio::test]
async fn render_playlist_has_independent_segments_right_after_version_the_example_builder_renders_the_same()
 {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions::default()).await;
        let (p, _out) = producer(&f, CID);
        p.up_to(2);
        let text = render_playlist(&f.store.get(CID).unwrap().primary().view());
        let l: Vec<&str> = text.split('\n').collect();
        assert!(l[1].starts_with("#EXT-X-VERSION:"), "{}", l[1]);
        assert_eq!(l[2], "#EXT-X-INDEPENDENT-SEGMENTS");
        assert_eq!(
            l.iter()
                .filter(|x| **x == "#EXT-X-INDEPENDENT-SEGMENTS")
                .count(),
            1
        );
        let s = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        assert_eq!(s.render(CID, "0"), text);
        f.stop().await;
    })
    .await;
}

// ================================================================ V8: hello

/// `V8: hello` / has protocolVersion 2, nodeId, bootId and the configured heartbeatIntervalMs, without ver (test/p5-output.test.ts:47)
#[tokio::test]
async fn hello_has_protocol_version_2_node_id_boot_id_and_the_configured_heartbeat_interval_ms_without_ver()
 {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions { heartbeat_interval_ms: 12345, ..Default::default() }).await;
        let s = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end").await;
        let want = json!({"type": "hello", "protocolVersion": 2, "nodeId": "node-test", "bootId": "boot-test", "heartbeatIntervalMs": 12345});
        assert_eq!(s.messages()[0], want);
        assert_eq!(s.state_json()["hello"], json!({"protocolVersion": 2, "nodeId": "node-test", "bootId": "boot-test", "heartbeatIntervalMs": 12345}));
        s.destroy();
        f.stop().await;
    })
    .await;
}

// ================================================================ V8: heartbeat (real TCP)

const INTERVAL: u64 = 200;
const TOLERANCE: u64 = 400;

/// `V8: heartbeat (real TCP)` / an idle subscription receives [{type:heartbeat}] as its own line, within the interval + tolerance, repeatedly; the reducer ignores it (test/p5-output.test.ts:62)
#[tokio::test]
async fn an_idle_subscription_receives_heartbeat_as_its_own_line_within_the_interval_tolerance_repeatedly_the_reducer_ignores_it()
 {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions {
            heartbeat_interval_ms: INTERVAL,
            ..Default::default()
        })
        .await;
        let s = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        let t0 = Instant::now();
        s.wait_for(|| !beats(&s).is_empty(), 2000, "first heartbeat")
            .await;
        let first = t0.elapsed().as_millis() as u64;
        assert!(first < INTERVAL + TOLERANCE, "{first}");
        s.wait_for(|| beats(&s).len() >= 3, 3000, "three heartbeats")
            .await;
        let spread = t0.elapsed().as_millis() as u64;
        assert!(spread < 3 * (INTERVAL + TOLERANCE), "{spread}");
        for b in beats(&s) {
            assert_eq!(b, vec![json!({"type": "heartbeat"})]); // own line, no ver, not batched
        }
        assert_eq!(s.error(), None);
        assert_eq!(s.state_json()["snapshotEnd"], json!(true));
        println!(
            "V8 heartbeat: interval {INTERVAL} ms, first after {first} ms, 3 within {spread} ms"
        );
        s.destroy();
        f.stop().await;
    })
    .await;
}

/// `V8: heartbeat (real TCP)` / every line written refreshes the timer: no heartbeat while lines keep coming faster than the interval (test/p5-output.test.ts:81)
#[tokio::test]
async fn every_line_written_refreshes_the_timer_no_heartbeat_while_lines_keep_coming_faster_than_the_interval()
 {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions {
            heartbeat_interval_ms: INTERVAL,
            t: 1,
            ..Default::default()
        })
        .await;
        let (p, _out) = producer(&f, CID);
        p.up_to(0);
        let s = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        // 12 hints, one every 60 ms (< 200 ms): the idle time never reaches the interval
        for i in 0..12 {
            p.hint(0, i + 1);
            sleep(60).await;
        }
        assert_eq!(beats(&s).len(), 0);
        assert!(s.of_type("hint").len() >= 12);
        s.wait_for(|| !beats(&s).is_empty(), 2000, "heartbeat once idle")
            .await;
        s.destroy();
        f.stop().await;
    })
    .await;
}

/// `V8: heartbeat (real TCP)` / no heartbeat is written after close(): the response ends cleanly (test/p5-output.test.ts:99)
#[tokio::test]
async fn no_heartbeat_is_written_after_close_the_response_ends_cleanly() {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions {
            heartbeat_interval_ms: INTERVAL,
            ..Default::default()
        })
        .await;
        let s = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        f.hub.close(1000).await;
        s.wait_for(|| s.ended(), 2000, "end").await;
        let n = s.messages().len();
        sleep(INTERVAL * 2).await;
        assert_eq!(s.messages().len(), n);
        assert_eq!(f.hub.subscription_count(), 0);
        f.stop().await;
    })
    .await;
}

// ================================================================ V8: heartbeat timer rules (fake timers, D7)

const I: u64 = 1000;

struct Rig {
    store: HlsStore,
    hub: MetadataHub,
}

fn setup() -> Rig {
    let logger = create_logger(Some(Rc::new(|_: &str| {})), None, None);
    let mut cfg = hls();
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
        metadata: metadata_config(10, 5, 600000, I),
        store: Rc::new(store.clone()),
        logger,
        backlog_threshold_bytes: Some(65536),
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

fn hb_lines() -> Vec<Vec<Value>> {
    vec![vec![json!({"type": "heartbeat"})]]
}

const BODY: &str = r#"{"streamIds":["stream-1"]}"#;

/// `V8: heartbeat timer rules (fake timers, D7)` / armed after the snapshot, refreshed by every line, one heartbeat per idle interval (test/p5-output.test.ts:135)
#[tokio::test(start_paused = true)]
async fn armed_after_the_snapshot_refreshed_by_every_line_one_heartbeat_per_idle_interval() {
    in_local(async {
        let Rig { store, hub } = setup();
        let p = Producer::new(store.output(CID, SID) as Rc<dyn PipelineOutput>);
        p.up_to(0);
        let pipe = Pipe::subscribe(&hub, BODY).await;
        let base = pipe.lines().len();
        advance(I - 1).await;
        assert_eq!(pipe.lines().len(), base);
        advance(1).await;
        assert_eq!(pipe.lines()[base..], hb_lines()[..]);
        // a line written at +600 ms restarts the interval
        advance(600).await;
        p.hint(0, 1);
        advance(5).await; // batch timer: the hint line is written
        let after_hint = pipe.lines().len();
        let last: Vec<String> = pipe
            .lines()
            .last()
            .unwrap()
            .iter()
            .map(|m| type_of(m).to_string())
            .collect();
        assert_eq!(last, ["hint"]);
        advance(I - 1).await;
        assert_eq!(pipe.lines().len(), after_hint);
        advance(1).await;
        assert_eq!(pipe.lines()[after_hint..], hb_lines()[..]);
        hub.close(100).await;
    })
    .await;
}

/// `V8: heartbeat timer rules (fake timers, D7)` / not written while coalescing; re-armed when coalescing ends even though nothing is written then; cleared by close() (test/p5-output.test.ts:159)
///
/// Deviation: the scripted FakeRes (`writableNeedDrain`, `writableLength` 65537 from the first line, `emit("drain")`) is a response
/// that really backs up (see the module comment); "nothing written" is the response's `writable_length` not moving while it is
/// backed up and no new line reaching the client after the drain.
#[tokio::test(start_paused = true)]
async fn not_written_while_coalescing_re_armed_when_coalescing_ends_even_though_nothing_is_written_then_cleared_by_close()
 {
    in_local(async {
        let Rig { store, hub } = setup();
        for i in 0..60 {
            let out = store.output(&format!("{i}-{}", "x".repeat(1500)), SID);
            let p = Producer::new(out as Rc<dyn PipelineOutput>);
            p.init(0);
            p.segment_start(0, SegOpts::default());
            p.part(0, 0);
        }
        // backlogged from the first line on: the snapshot enters coalescing
        let pipe = Pipe::subscribe_with(&hub, BODY, 1024, false).await;
        assert!(hub.stats()[0].coalescing);
        let stuck = pipe.response().writable_length();
        assert!(stuck > 65536 && pipe.response().writable_need_drain());
        assert_eq!(evloop::active_timer_count(), 1); // the watchdog only: the heartbeat timer was cleared
        advance(3 * I).await;
        assert_eq!(pipe.response().writable_length(), stuck);
        // the backlog drains: resume() has nothing dirty to write
        pipe.set_reading(true);
        for _ in 0..200 {
            if !hub.stats()[0].coalescing {
                break;
            }
            settle().await;
        }
        assert!(!hub.stats()[0].coalescing);
        settle().await;
        let base = pipe.lines().len();
        assert_eq!(base, 7); // hello + 60 streams + snapshot_end in lines of 10
        assert_eq!(evloop::active_timer_count(), 1); // the heartbeat timer
        advance(I - 1).await;
        assert_eq!(pipe.lines().len(), base);
        advance(1).await;
        assert_eq!(pipe.lines()[base..], hb_lines()[..]);
        // ending: the timer is cleared and nothing is written
        hub.close(100).await;
        assert_eq!(evloop::active_timer_count(), 0);
        advance(5 * I).await;
        assert_eq!(pipe.lines()[base..], hb_lines()[..]);
    })
    .await;
}

/// `V8: heartbeat timer rules (fake timers, D7)` / cleared when the response closes (test/p5-output.test.ts:188)
#[tokio::test(start_paused = true)]
async fn cleared_when_the_response_closes() {
    in_local(async {
        let Rig { hub, .. } = setup();
        let pipe = Pipe::subscribe(&hub, BODY).await;
        assert_eq!(evloop::active_timer_count(), 1);
        pipe.destroy();
        settle().await;
        assert_eq!(hub.subscription_count(), 0);
        assert_eq!(evloop::active_timer_count(), 0);
        let n = pipe.body_len();
        advance(5 * I).await;
        assert_eq!(pipe.body_len(), n);
    })
    .await;
}

// ================================================================ V8: example builder apply

/// `V8: example builder apply` / returns the state unchanged for heartbeat and for an unknown type, before the connectionId lookup (test/p5-output.test.ts:205)
///
/// Through the bridge: "unchanged" (`toBe(s0)`) is `changed: false`; `toThrow(/unknown connection/)` is an `ok: false` answer.
#[test]
fn returns_the_state_unchanged_for_heartbeat_and_for_an_unknown_type_before_the_connection_id_lookup()
 {
    let b = Bridge::start();
    let st = b.new_state();
    assert_eq!(b.apply(st, &json!({"type": "hello", "protocolVersion": 2, "nodeId": "n", "bootId": "b", "heartbeatIntervalMs": 5000})), Ok(true));
    assert_eq!(b.apply(st, &json!({"type": "heartbeat"})), Ok(false));
    assert_eq!(
        b.apply(
            st,
            &json!({"type": "heartbeat", "connectionId": "nope", "ver": 9})
        ),
        Ok(false)
    );
    assert_eq!(
        b.apply(
            st,
            &json!({"type": "future_thing", "connectionId": "nope", "ver": 1, "extra": true})
        ),
        Ok(false)
    );
    assert_eq!(b.apply(st, &json!({"type": "future_thing"})), Ok(false));
    // a known incremental for an unknown connection still throws
    let e = b
        .apply(
            st,
            &json!({"type": "part", "connectionId": "nope", "ver": 1}),
        )
        .unwrap_err();
    assert!(e.contains("unknown connection"), "{e}");
}

// ================================================================ P5 D4: measuredFrameRate

/// `P5 D4: measuredFrameRate` / (n-1)/span rounded to 3 decimals; 0 for n < 2 or a span below 1 s (test/p5-output.test.ts:218)
#[test]
fn n_1_span_rounded_to_3_decimals_0_for_n_less_than_2_or_a_span_below_1_s() {
    const T: f64 = 90000.0;
    let m = |frames: u64, first: f64, last: f64| {
        measured_frame_rate(&SegmentEnd {
            msn: 0,
            duration_ticks: 0,
            video_frames: frames,
            first_video_dts: first as i64,
            last_video_dts: last as i64,
            gap: false,
        })
    };
    assert_eq!(m(61, 0.0, 2.0 * T), 30.0);
    assert_eq!(m(120, 0.0, 1.985 * T), 59.95);
    assert_eq!(m(3, 0.0, 3.0 * T), 0.667);
    assert_eq!(m(0, 0.0, 0.0), 0.0);
    assert_eq!(m(1, 5.0, 5.0), 0.0);
    assert_eq!(m(30, 0.0, T - 1.0), 0.0);
    assert_eq!(m(31, 0.0, T), 30.0);
}

// ================================================================ V8: complete segments of a store ended without segmentEnd

/// `V8: complete segments of a store ended without segmentEnd report frameRate 0` / stream message of an ended connection: the segment completed by end() has frameRate 0, an earlier one keeps its rate (test/p5-output.test.ts:230)
#[tokio::test]
async fn stream_message_of_an_ended_connection_the_segment_completed_by_end_has_frame_rate_0_an_earlier_one_keeps_its_rate()
 {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions::default()).await;
        let (p, out) = producer(&f, CID);
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        p.segment_end_fr(0, 2.0, 29.97);
        p.segment_start(1, SegOpts::default());
        p.part(1, 0);
        out.end();
        let s = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
            .await;
        let st = s.of_type("stream")[0].clone();
        let segs = st["renditions"][0]["segments"].as_array().unwrap();
        let got: Vec<Value> = segs
            .iter()
            .map(|x| json!([x["msn"], x["complete"], x["frameRate"]]))
            .collect();
        assert_eq!(got, vec![json!([0, true, 29.97]), json!([1, true, 0])]);
        s.destroy();
        f.stop().await;
    })
    .await;
}

// ================================================================ FFmpeg inputs

fn flv(name: &str) -> &'static Vec<FlvTag> {
    static FLV: OnceLock<HashMap<&'static str, Vec<FlvTag>>> = OnceLock::new();
    FLV.get_or_init(|| {
        let dir: PathBuf = scratch_dir("p5-output");
        let mut m = HashMap::new();
        let mut mk = |name: &'static str,
                      size: &str,
                      fps: &str,
                      rate: u32,
                      seconds: u32,
                      gop: u32,
                      channels: Option<u32>| {
            let p = dir.join(format!("{name}.flv"));
            ffmpeg_flv(&p, size, fps, rate, seconds, gop, channels);
            m.insert(name, read_flv(&p));
        };
        mk("fps30", "320x240", "30", 44100, 6, 60, None);
        mk("fps5994", "320x240", "60000/1001", 44100, 6, 120, None);
        mk("st48", "320x240", "30", 48000, 3, 60, Some(2));
        mk("mono44", "320x240", "30", 44100, 3, 60, Some(1));
        m
    })
    .get(name)
    .unwrap()
}

fn ffmpeg_hub() -> HubFixtureOptions {
    HubFixtureOptions {
        hls: Some(Box::new(|h| {
            h.max_segment_duration_sec = 12;
            h.window_sec = 36;
        })),
        t: 1,
        ..Default::default()
    }
}

/// `pipe(f, cid)`: `createMediaPipeline({ hls: { ...HLS, maxSegmentDurationSec: 12 }, logger, output, now: () => 1_700_000_000_000 }, ctl)`.
fn pipe(f: &HubFixture) -> neolab_media_engine::media::pipeline::PipelineSink {
    let rec = recorder();
    let mut h = hls();
    h.max_segment_duration_sec = 12;
    create_media_pipeline(
        PipelineDeps {
            hls: h,
            logger: rec.logger.clone(),
            output: f.store.output(CID, SID) as Rc<dyn PipelineOutput>,
            add_rendition: None,
            transcode: None,
            now: Some(Rc::new(|| 1_700_000_000_000)),
            timestamp_tolerance_ms: None,
            timestamp_jump_ms: None,
        },
        rec.ctl.clone(),
    )
}

/// `V8: init / stream audio fields from an FFmpeg input` / stream.inits[] and the incremental init (after a config change) carry channels and sampleRate; the reducer keeps them (test/p5-output.test.ts:280)
#[tokio::test]
async fn stream_inits_and_the_incremental_init_after_a_config_change_carry_channels_and_sample_rate_the_reducer_keeps_them()
 {
    in_local(async {
        let f = start_hub_server(ffmpeg_hub()).await;
        let sink = pipe(&f);
        let sub = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        sub.wait_for(|| sub.snapshot_ended(), 5000, "snapshot_end")
            .await;
        feed(&sink, flv("st48"), 0); // 48 kHz stereo
        sub.wait_for(|| sub.of_type("stream").len() == 1, 3000, "stream message")
            .await;
        let inits0 = sub.of_type("stream")[0]["renditions"][0]["inits"].clone();
        assert_eq!(inits0.as_array().unwrap().len(), 1);
        assert_eq!(inits0[0]["version"], json!(0));
        assert_eq!(inits0[0]["channels"], json!(2));
        assert_eq!(inits0[0]["sampleRate"], json!(48000));

        // a later snapshot (new subscriber) has the same fields
        let late = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        late.wait_for(|| late.snapshot_ended(), 5000, "snapshot_end")
            .await;
        let li = &late.of_type("stream")[0]["renditions"][0]["inits"][0];
        assert_eq!(
            (li["channels"].clone(), li["sampleRate"].clone()),
            (json!(2), json!(48000))
        );

        // config change: 44.1 kHz mono
        let last_ts = flv("st48").iter().map(|t| t.ts).max().unwrap();
        feed(&sink, flv("mono44"), last_ts + 100);
        sub.wait_for(|| sub.of_type("init").len() == 1, 3000, "init message")
            .await;
        let init = sub.of_type("init")[0].clone();
        assert_eq!(init["connectionId"], json!(CID));
        assert_eq!(
            (
                init["version"].clone(),
                init["channels"].clone(),
                init["sampleRate"].clone()
            ),
            (json!(1), json!(1), json!(44100))
        );
        let inits: Vec<Value> = sub.conn(CID)["renditions"]["0"]["inits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| json!([i["version"], i["channels"], i["sampleRate"]]))
            .collect();
        assert_eq!(inits, vec![json!([0, 2, 48000]), json!([1, 1, 44100])]);
        assert_eq!(sub.error(), None);
        sink.close(CloseReason::Unpublished);
        late.destroy();
        sub.destroy();
        f.stop().await;
    })
    .await;
}

async fn frame_rate_case(name: &'static str, target: f64) {
    in_local(async move {
        let f = start_hub_server(ffmpeg_hub()).await;
        let sink = pipe(&f);
        let live = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        live.wait_for(|| live.snapshot_ended(), 5000, "snapshot_end").await;
        feed(&sink, flv(name), 0);
        sink.close(CloseReason::Unpublished); // flushes the last segment: it is longer than 1 s here, so it is measured as well
        live.wait_for(|| live.of_type("closed").len() == 1, 3000, "closed").await;

        let ends = live.of_type("segment_end");
        assert!(ends.len() >= 3);
        let mut measured = Vec::new();
        for e in &ends {
            assert!(e["durationSec"].as_f64().unwrap() > 1.9); // span >= 1 s: measured
            let r = e["frameRate"].as_f64().unwrap();
            near(r, target);
            measured.push(e["frameRate"].clone());
        }

        let snap = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        snap.wait_for(|| snap.snapshot_ended(), 5000, "snapshot_end").await;
        let st = snap.of_type("stream")[0].clone();
        let segs = st["renditions"][0]["segments"].as_array().unwrap();
        assert_eq!(segs.len(), ends.len());
        let mut from_snapshot = Vec::new();
        for s in segs {
            assert_eq!(s["complete"], json!(true));
            near(s["frameRate"].as_f64().unwrap(), target);
            from_snapshot.push(s["frameRate"].clone());
        }
        assert_eq!(from_snapshot, measured); // the snapshot carries the same values as segment_end
        assert_eq!(live.error(), None);
        println!("V8 frameRate {name} (target {target:.5}): segment_end {measured:?}; snapshot {from_snapshot:?}");
        live.destroy();
        snap.destroy();
        f.stop().await;
    })
    .await;
}

/// `V8: frameRate from FFmpeg inputs` / fps30: segment_end.frameRate and complete snapshot segments are within 0.1 % of 30.000: the `for` row `["fps30", 30]` (test/p5-output.test.ts:311)
#[tokio::test]
async fn fps30_segment_end_frame_rate_and_complete_snapshot_segments_are_within_0_1_percent_of_30_000()
 {
    frame_rate_case("fps30", 30.0).await;
}

/// `V8: frameRate from FFmpeg inputs` / fps5994: segment_end.frameRate and complete snapshot segments are within 0.1 % of 59.940: the `for` row `["fps5994", 60000 / 1001]` (test/p5-output.test.ts:311)
#[tokio::test]
async fn fps5994_segment_end_frame_rate_and_complete_snapshot_segments_are_within_0_1_percent_of_59_940()
 {
    frame_rate_case("fps5994", 60000.0 / 1001.0).await;
}

/// `V8: frameRate from FFmpeg inputs` / a short segment flushed at close (span < 1 s) reports frameRate 0 (test/p5-output.test.ts:350)
#[tokio::test]
async fn a_short_segment_flushed_at_close_span_below_1_s_reports_frame_rate_0() {
    in_local(async {
        let f = start_hub_server(ffmpeg_hub()).await;
        let sink = pipe(&f);
        let live = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        live.wait_for(|| live.snapshot_ended(), 5000, "snapshot_end")
            .await;
        // 700 ms of the stream: the first part (500 ms) is out, so the segment is announced; the segment has ~21 frames
        let short: Vec<FlvTag> = flv("fps30")
            .iter()
            .filter(|t| t.ts <= 700)
            .cloned()
            .collect();
        feed(&sink, &short, 0);
        sink.close(CloseReason::Unpublished);
        live.wait_for(|| live.of_type("closed").len() == 1, 3000, "closed")
            .await;
        let ends = live.of_type("segment_end");
        assert_eq!(ends.len(), 1);
        assert!(ends[0]["durationSec"].as_f64().unwrap() < 1.0);
        assert_eq!(ends[0]["frameRate"], json!(0));
        let snap = Subscriber::open(&f, &json!({"streamIds": [SID]}), SubOpts::default()).await;
        snap.wait_for(|| snap.snapshot_ended(), 5000, "snapshot_end")
            .await;
        let st = snap.of_type("stream")[0].clone();
        let segs: Vec<Value> = st["renditions"][0]["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| json!([s["complete"], s["frameRate"]]))
            .collect();
        assert_eq!(segs, vec![json!([true, 0])]);
        live.destroy();
        snap.destroy();
        f.stop().await;
    })
    .await;
}
