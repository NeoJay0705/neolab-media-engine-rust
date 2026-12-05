//! Translation of `test/transcode-capacity.test.ts` of the Node engine (v0.1.0, 24 `it` cases): M1 translated the cases at lines
//! 128 and 140 (`encoder: none`, below the helpers of that task, on the `start_engine` harness); M3-T3 translates the other 22
//! (after the `M3-T3` banner, on `start_full` with the fake transcoder, as Node does). 24 Rust tests, one per `it`, named after
//! the title; each names its Node line. The three cases that need no engine (lines 282, 306, 450) are plain `#[test]`s.
//!
//! The probe cases use a `MockRunner` for Node's `runner(...answers)` (a runner that answers from a queue and waits for
//! `gate.release()`); `ProbeRunner` is `Rc<dyn Fn(&str, &[&str], u64) -> ProbeFuture>`.

mod helpers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use helpers::audio_source::{Ac3Opts, SourceAudio, ac3_frame, flac_header, opus_head};
use helpers::codec_vectors::{ex_audio, fixture};
use helpers::e2e::{Full, FullOptions, start_full};
use helpers::fake_transcoder::FakeTranscoder;
use helpers::harness::{
    EngineOptions, HOOK_SECRET, ObservedEvent, assert_match_object, run, start_engine, wait_for,
    wait_until,
};
use helpers::hook_server::HookServer;
use helpers::in_local;
use helpers::prom::{Prom, parse_prom};
use helpers::rtmp_client::RawRtmpClient;
use neolab_media_engine::config::TranscodeEncoder;
use neolab_media_engine::control::server::DrainMode;
use neolab_media_engine::log::{Logger, create_logger};
use neolab_media_engine::media::avc::VideoCodec;
use neolab_media_engine::media::scheduler::SchedulerCommand;
use neolab_media_engine::metrics::engine::{
    EngineMetricSources, TranscodeSource, create_engine_metrics,
};
use neolab_media_engine::rtmp::sink::CloseReason;
use neolab_media_engine::transcode::capacity::TranscodeCapacity;
use neolab_media_engine::transcode::plan::{
    AudioCodec, PlanOptions, PlanSource, RenditionRole, plan_transcode, plan_units, update_plan,
};
use neolab_media_engine::transcode::probe::{
    EncoderProbe, ProbeConfig, ProbeFuture, ProbeOutcome, ProbeRunner, START_PROBE_TIMEOUT_MS,
    check_encoder_at_start,
};
use neolab_media_engine::transcode::types::LadderEntry;
use serde_json::{Value, json};

fn e(height: u64) -> Value {
    json!({"height": height, "bitrate": 1_000_000, "maxFrameRate": 30})
}

/// Hook allow file: one stream key per scenario.
fn keys() -> Value {
    json!({
        "plain": "s-plain",
        "ladder2": {"streamId": "s-ladder2", "transcode": [e(480), e(360)]},
        "ladder3": {"streamId": "s-ladder3", "transcode": [e(720), e(480), e(360)]},
    })
}

/// Connects and publishes `key`; resolves when the engine answered the publish (admitted or rejected).
async fn connect(port: u16, key: &str) -> RawRtmpClient {
    let c = RawRtmpClient::connect(port).await.unwrap();
    c.handshake().await;
    c.start_publish(key, "live");
    wait_until(|| c.on_status().is_some(), 5000, "publish status").await;
    c
}

/// `V9 T1 (D20, R4.8)` / encoder none means limit 0: every non-empty ladder is rejected; a stream without a ladder is admitted (test/transcode-capacity.test.ts:128)
#[tokio::test]
async fn encoder_none_means_limit_0_every_non_empty_ladder_is_rejected_a_stream_without_a_ladder_is_admitted()
 {
    in_local(async {
        let hook = HookServer::start(HOOK_SECRET, keys()).await;
        let seen = Rc::new(std::cell::RefCell::new(None));
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url()),
            transcode: Some(json!({})),
            with_capacity: true,
            on_admission: Some({
                // `onAdmission: metrics.admission`: the metrics object is created once the capacity exists
                let seen = Rc::clone(&seen);
                Rc::new(move |r, s| {
                    if let Some(m) = seen.borrow().as_ref() {
                        let m: &neolab_media_engine::metrics::engine::EngineMetrics = m;
                        m.admission(r, s);
                    }
                })
            }),
            ..Default::default()
        })
        .await;
        let capacity = engine.capacity.clone().unwrap();
        let metrics = {
            let c = Rc::clone(&capacity);
            let (c1, c2) = (Rc::clone(&c), c);
            create_engine_metrics(EngineMetricSources {
                connections: Box::new(|| 0.0),
                drain_mode: Box::new(|| DrainMode::None),
                subscriptions: Box::new(Vec::new),
                max_streams: None,
                transcode: Some(TranscodeSource {
                    in_use: Box::new(move || c1.in_use() as f64),
                    limit: Box::new(move || c2.limit() as f64),
                }),
                recording: None,
            })
        };
        *seen.borrow_mut() = Some(metrics);
        let scrape = || {
            let m = seen.borrow();
            parse_prom(&m.as_ref().unwrap().registry.render().unwrap()).unwrap()
        };
        assert_eq!(capacity.limit(), 0);
        assert_eq!(
            scrape().get("engine_transcode_encoders_limit", &[]),
            Some(0.0)
        );
        let c = connect(engine.port, "ladder2").await;
        assert_eq!(
            c.on_status_code().as_deref(),
            Some("NetStream.Publish.BadName")
        );
        assert_eq!(
            scrape().get(
                "engine_admissions_total",
                &[("result", "transcode_capacity")]
            ),
            Some(1.0)
        );
        drop(c);
        let ok = connect(engine.port, "plain").await;
        assert_eq!(
            ok.on_status_code().as_deref(),
            Some("NetStream.Publish.Start")
        );
        drop(ok);
        engine.stop().await;
    })
    .await;
}

/// `V9 T1 (D20, R4.8)` / maxEncoders is ignored for encoder none (limit stays 0) (test/transcode-capacity.test.ts:140)
#[tokio::test]
async fn max_encoders_is_ignored_for_encoder_none_limit_stays_0() {
    in_local(async {
        let hook = HookServer::start(HOOK_SECRET, keys()).await;
        let engine = start_engine(EngineOptions {
            hook_url: Some(hook.url()),
            transcode: Some(json!({"encoder": "none", "maxEncoders": 4})),
            with_capacity: true,
            ..Default::default()
        })
        .await;
        assert_eq!(engine.capacity.clone().unwrap().limit(), 0);
        engine.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------------------------------------------------------------
// M3-T3: the other 22 cases. They use `startFull` (`helpers::e2e::start_full`) with the fake transcoder, as Node does.
// ---------------------------------------------------------------------------------------------------------------------

fn lad(height: u64) -> LadderEntry {
    LadderEntry {
        height: height as u32,
        bitrate: 1_000_000,
        max_frame_rate: 30,
    }
}

fn ladder_3() -> Vec<LadderEntry> {
    vec![lad(720), lad(480), lad(360)]
}

fn cpu(max_encoders: u64) -> Value {
    json!({ "encoder": "cpu", "maxEncoders": max_encoders })
}

const AAC_CONFIG: [u8; 4] = [0xaf, 0x00, 0x12, 0x10];
const AAC_FRAME: [u8; 4] = [0xaf, 0x01, 0x21, 0x00];

/// The module-level `full` / `client` of the Node file and its `afterEach(stopFull)`.
#[derive(Default)]
struct Ctx {
    full: RefCell<Option<Rc<Full>>>,
    client: RefCell<Option<Rc<RawRtmpClient>>>,
}

#[derive(Default)]
struct Opts {
    transcode: Option<Value>,
    keys: Option<Value>,
    runner: Option<ProbeRunner>,
}

impl Ctx {
    async fn stop_full(&self) {
        let c = self.client.borrow_mut().take();
        if let Some(c) = c {
            c.destroy();
        }
        let f = self.full.borrow_mut().take();
        if let Some(f) = f {
            f.stop().await;
        }
    }

    async fn start(&self, o: Opts) -> (Rc<Full>, FakeTranscoder) {
        let fake = FakeTranscoder::new();
        let f = Rc::new(
            start_full(FullOptions {
                keys: Some(o.keys.unwrap_or_else(keys)),
                factory: Some(fake.factory()),
                metrics: true,
                transcode: o.transcode,
                runner: o.runner,
                ..Default::default()
            })
            .await,
        );
        *self.full.borrow_mut() = Some(Rc::clone(&f));
        (f, fake)
    }

    /// Connects and publishes `key`; resolves when the engine answered the publish (admitted or rejected).
    async fn connect(&self, f: &Full, key: &str) -> Rc<RawRtmpClient> {
        let c = Rc::new(RawRtmpClient::connect(f.rtmp_port).await.unwrap());
        *self.client.borrow_mut() = Some(Rc::clone(&c));
        c.handshake().await;
        c.start_publish(key, "live");
        c.until(|| c.on_status().is_some(), "publish status", 5000)
            .await
            .unwrap();
        c
    }
}

/// The audio configuration (AAC by default; `audio`: real E-RTMP enhanced Opus / FLAC / AC-3, whose first AC-3 frame is the
/// configuration), then the fixture's video tags (SequenceStart, keyframe, ...): T2 happens at the keyframe.
fn send_media(c: &RawRtmpClient, name: &str, audio: Option<SourceAudio>) {
    let ac3 = || ac3_frame(Ac3Opts::new(0, 2, 0));
    match audio {
        None => c.send_message(6, 8, 1, 0, &AAC_CONFIG),
        Some(SourceAudio::Opus) => {
            c.send_message(6, 8, 1, 0, &ex_audio(0, "Opus", &opus_head(2, 312)))
        }
        Some(SourceAudio::Flac) => {
            c.send_message(6, 8, 1, 0, &ex_audio(0, "fLaC", &flac_header(48000, 2, 16)))
        }
        Some(SourceAudio::Ac3) => c.send_message(6, 8, 1, 0, &ex_audio(1, "ac-3", &ac3())),
    }
    for t in fixture(name).video {
        c.send_message(7, 9, 1, i64::from(t.ts), &t.body);
    }
    match audio {
        None => c.send_message(6, 8, 1, 10, &AAC_FRAME),
        Some(SourceAudio::Opus) => {
            c.send_message(6, 8, 1, 10, &ex_audio(1, "Opus", &[0xfc, 0xff, 0xfe]))
        }
        Some(SourceAudio::Flac) => c.send_message(
            6,
            8,
            1,
            10,
            &ex_audio(1, "fLaC", &[0xff, 0xf8, 0xc9, 0x18, 0, 0]),
        ),
        Some(SourceAudio::Ac3) => c.send_message(6, 8, 1, 10, &ex_audio(1, "ac-3", &ac3())),
    }
}

fn scrape(f: &Full) -> Prom {
    parse_prom(&f.metrics.as_ref().unwrap().registry.render().unwrap()).unwrap()
}

fn in_use(f: &Full) -> usize {
    f.transcode.capacity.in_use()
}

fn closed_event(f: &Full) -> Option<ObservedEvent> {
    f.events
        .borrow()
        .iter()
        .find(|e| e.kind == "closed")
        .cloned()
}

fn closed_events(f: &Full) -> usize {
    f.events
        .borrow()
        .iter()
        .filter(|e| e.kind == "closed")
        .count()
}

fn stream_id_of(e: &ObservedEvent) -> Option<&str> {
    e.snapshot.stream_id.as_deref()
}

fn status_is(c: &RawRtmpClient, code: &str) -> bool {
    c.on_status_code().as_deref() == Some(code)
}

const BAD_NAME: &str = "NetStream.Publish.BadName";
const PUBLISH_START: &str = "NetStream.Publish.Start";

/// `V9 T1 (D20, R4.8)` / a ladder longer than the free units is rejected: closed carries the streamId, reason rejected, detail transcode_capacity; admissions{transcode_capacity} counts it; nothing is held (test/transcode-capacity.test.ts:82)
#[tokio::test]
async fn a_ladder_longer_than_the_free_units_is_rejected_closed_carries_the_streamid_reason_rejected_detail_transcode_capacity_admissions_transcode_capacity_counts_it_nothing_is_held()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(2)),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "ladder3").await;
        assert!(status_is(&c, BAD_NAME));
        let ev = wait_for(|| closed_event(&f), 5000, "closed event").await;
        assert_eq!(ev.reason, Some(CloseReason::Rejected));
        assert_eq!(stream_id_of(&ev), Some("s-ladder3"));
        assert_match_object(
            &f.closed_logs()[0],
            json!({ "reason": "rejected", "detail": "transcode_capacity", "streamId": "s-ladder3" }),
        );
        let p = scrape(&f);
        assert_eq!(
            p.get("engine_admissions_total", &[("result", "transcode_capacity")]),
            Some(1.0)
        );
        assert_eq!(
            p.get("engine_admissions_total", &[("result", "allowed")])
                .unwrap_or(0.0),
            0.0
        );
        assert_eq!(
            p.get("engine_connections_closed_total", &[("reason", "rejected")]),
            Some(1.0)
        );
        assert_eq!(in_use(&f), 0);
        assert_eq!(fake.hosts.borrow().len(), 0);
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T1 (D20, R4.8)` / the reservation counts against later publishes: a second ladder does not fit while the first is held, and fits after the first closes (test/transcode-capacity.test.ts:97)
#[tokio::test]
async fn the_reservation_counts_against_later_publishes_a_second_ladder_does_not_fit_while_the_first_is_held_and_fits_after_the_first_closes()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let mut k = keys();
        k["ladder2b"] = json!({ "streamId": "s-2b", "transcode": [e(480), e(360)] });
        let (f, _fake) = ctx
            .start(Opts {
                transcode: Some(cpu(3)),
                keys: Some(k),
                ..Default::default()
            })
            .await;
        let c1 = ctx.connect(&f, "ladder2").await;
        assert!(status_is(&c1, PUBLISH_START));
        assert_eq!(in_use(&f), 2);
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_in_use", &[]),
            Some(2.0)
        );

        let c2 = ctx.connect(&f, "ladder2b").await;
        assert!(status_is(&c2, BAD_NAME));
        assert_eq!(
            scrape(&f).get(
                "engine_admissions_total",
                &[("result", "transcode_capacity")]
            ),
            Some(1.0)
        );
        c2.destroy();

        c1.destroy();
        wait_until(|| in_use(&f) == 0, 5000, "release on close").await;
        let c3 = ctx.connect(&f, "ladder2b").await;
        assert!(status_is(&c3, PUBLISH_START));
        assert_eq!(in_use(&f), 2);
        c3.destroy();
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T1 (D20, R4.8)` / units are released when the connection closes before T2 (no media was sent) (test/transcode-capacity.test.ts:117)
#[tokio::test]
async fn units_are_released_when_the_connection_closes_before_t2_no_media_was_sent() {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(5)),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "ladder3").await;
        assert_eq!(in_use(&f), 3);
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_limit", &[]),
            Some(5.0)
        );
        c.destroy();
        wait_until(|| in_use(&f) == 0, 5000, "units released").await;
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_in_use", &[]),
            Some(0.0)
        );
        assert_eq!(fake.hosts.borrow().len(), 0);
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T2 (D19, D20)` / a 360p H.264 + AAC source with a 480/360 list needs 0 units: the reservation of 2 is released, no transcoder starts (test/transcode-capacity.test.ts:147)
#[tokio::test]
async fn a_360p_h_264_aac_source_with_a_480_360_list_needs_0_units_the_reservation_of_2_is_released_no_transcoder_starts()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(2)),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "ladder2").await;
        assert_eq!(in_use(&f), 2);
        send_media(&c, "h264_bt709", None); // 640x360
        wait_until(|| in_use(&f) == 0, 5000, "T2 release").await;
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_in_use", &[]),
            Some(0.0)
        );
        assert_eq!(fake.hosts.borrow().len(), 0);
        // the freed units are usable by another publish
        let c2 = ctx.connect(&f, "ladder2").await;
        assert!(status_is(&c2, PUBLISH_START));
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T2 (D19, D20)` / a 480p source with a 480/360 list keeps 1 unit (360 only), and hands the plan to the transcoder with the commands flowing (test/transcode-capacity.test.ts:160)
#[tokio::test]
async fn a_480p_source_with_a_480_360_list_keeps_1_unit_360_only_and_hands_the_plan_to_the_transcoder_with_the_commands_flowing()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(2)),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "ladder2").await;
        send_media(&c, "h264_8_854x480", None);
        wait_until(
            || fake.hosts.borrow().len() == 1,
            5000,
            "transcoder started",
        )
        .await;
        assert_eq!(in_use(&f), 1);
        let host = Rc::clone(&fake.hosts.borrow()[0]);
        assert_eq!(host.stream_id, "s-ladder2");
        assert_eq!(host.lease.units(), 1);
        assert_eq!(
            host.plan
                .renditions
                .iter()
                .map(|r| (r.role, r.height))
                .collect::<Vec<_>>(),
            [(RenditionRole::Transcode, 360)]
        );
        assert!(!host.plan.audio.transcode);
        assert_eq!(host.source.video.codec, VideoCodec::Avc1);
        assert_eq!(host.source.video.height, 480);
        wait_until(
            || {
                fake.commands
                    .borrow()
                    .iter()
                    .any(|x| matches!(x, SchedulerCommand::Start { .. }))
            },
            5000,
            "scheduler start reaches the transcoder",
        )
        .await; // subscribed before the first start
        c.destroy();
        wait_until(|| fake.closes.get() == 1, 5000, "transcoder closed").await;
        assert_eq!(in_use(&f), 0);
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T2 (D19, D20)` / HEVC without a ladder needs the compat unit: taken at T2 when free (the transcoder gets role compat), released on close (test/transcode-capacity.test.ts:177)
#[tokio::test]
async fn hevc_without_a_ladder_needs_the_compat_unit_taken_at_t2_when_free_the_transcoder_gets_role_compat_released_on_close()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(1)),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "plain").await;
        assert_eq!(in_use(&f), 0);
        send_media(&c, "hevc_8_1080p", None);
        wait_until(
            || fake.hosts.borrow().len() == 1,
            5000,
            "transcoder started",
        )
        .await;
        assert_eq!(in_use(&f), 1);
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_in_use", &[]),
            Some(1.0)
        );
        {
            let host = Rc::clone(&fake.hosts.borrow()[0]);
            assert_eq!(host.plan.renditions.len(), 1);
            let r = &host.plan.renditions[0];
            assert_eq!(
                (r.role, r.height, r.bitrate),
                (RenditionRole::Compat, 1080, 6_000_000)
            );
        }
        assert_eq!(closed_events(&f), 0);
        c.destroy();
        wait_until(|| in_use(&f) == 0, 5000, "release on close").await;
        wait_until(|| fake.closes.get() == 1, 5000, "transcoder closed").await;
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T2 (D19, D20)` / HEVC without free units closes with limit_exceeded / transcode_capacity (also with encoder none); counted in closed_total; the transcoder never starts (test/transcode-capacity.test.ts:192)
#[tokio::test]
async fn hevc_without_free_units_closes_with_limit_exceeded_transcode_capacity_also_with_encoder_none_counted_in_closed_total_the_transcoder_never_starts()
 {
    run(5000, async {
        let ctx = Ctx::default();
        for transcode in [Some(cpu(0)), None] {
            let (f, fake) = ctx
                .start(Opts {
                    transcode,
                    ..Default::default()
                })
                .await;
            let c = ctx.connect(&f, "plain").await;
            send_media(&c, "hevc_8_1080p", None);
            let ev = wait_for(|| closed_event(&f), 5000, "closed event").await;
            assert_eq!(ev.reason, Some(CloseReason::LimitExceeded));
            assert_eq!(stream_id_of(&ev), Some("s-plain"));
            assert_match_object(
                &f.closed_logs()[0],
                json!({ "reason": "limit_exceeded", "detail": "transcode_capacity", "level": "warn" }),
            );
            assert_eq!(
                scrape(&f).get(
                    "engine_connections_closed_total",
                    &[("reason", "limit_exceeded")]
                ),
                Some(1.0)
            );
            assert_eq!(
                scrape(&f).get("engine_admissions_total", &[("result", "allowed")]),
                Some(1.0)
            ); // T1 passed: it was admitted
            assert_eq!(in_use(&f), 0);
            assert_eq!(fake.hosts.borrow().len(), 0);
            c.destroy();
            ctx.stop_full().await;
        }
    })
    .await;
}

/// `V9 T2 (D19, D20)` / an increase that does not fit while the units are held: 1 free unit already taken by another stream -> limit_exceeded; the other stream is untouched (test/transcode-capacity.test.ts:209)
#[tokio::test]
async fn an_increase_that_does_not_fit_while_the_units_are_held_1_free_unit_already_taken_by_another_stream_limit_exceeded_the_other_stream_is_untouched()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(1)),
                ..Default::default()
            })
            .await;
        let a = ctx.connect(&f, "plain").await;
        send_media(&a, "hevc_8_1080p", None);
        wait_until(
            || fake.hosts.borrow().len() == 1,
            5000,
            "first transcoder started",
        )
        .await;
        ctx.client.borrow_mut().take();
        let b = ctx.connect(&f, "plain").await;
        send_media(&b, "hevc_8_1080p", None);
        wait_until(|| closed_event(&f).is_some(), 5000, "second closed").await;
        assert_eq!(
            closed_event(&f).unwrap().reason,
            Some(CloseReason::LimitExceeded)
        );
        assert_eq!(in_use(&f), 1);
        assert_eq!(fake.closes.get(), 0);
        a.destroy();
        b.destroy();
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T2 (D19, D20)` / non-AAC source audio (a real Opus, FLAC or AC-3 stream, no injection) needs the AAC unit: limit_exceeded without a free unit, +1 unit with one (test/transcode-capacity.test.ts:225)
#[tokio::test]
async fn non_aac_source_audio_a_real_opus_flac_or_ac_3_stream_no_injection_needs_the_aac_unit_limit_exceeded_without_a_free_unit_1_unit_with_one()
 {
    run(5000, async {
        let ctx = Ctx::default();
        for audio in [SourceAudio::Opus, SourceAudio::Flac, SourceAudio::Ac3] {
            {
                let (f, fake) = ctx
                    .start(Opts {
                        transcode: Some(cpu(0)),
                        ..Default::default()
                    })
                    .await;
                let c = ctx.connect(&f, "plain").await;
                send_media(&c, "h264_bt709", Some(audio));
                let ev = wait_for(|| closed_event(&f), 5000, "closed event").await;
                assert_eq!(ev.reason, Some(CloseReason::LimitExceeded));
                assert_match_object(
                    &f.closed_logs()[0],
                    json!({ "detail": "transcode_capacity" }),
                );
                assert_eq!(fake.hosts.borrow().len(), 0);
                c.destroy();
                ctx.stop_full().await;
            }
            let (f, fake) = ctx
                .start(Opts {
                    transcode: Some(cpu(1)),
                    ..Default::default()
                })
                .await;
            let c = ctx.connect(&f, "plain").await;
            send_media(&c, "h264_bt709", Some(audio));
            wait_until(
                || fake.hosts.borrow().len() == 1,
                5000,
                "transcoder started",
            )
            .await;
            assert_eq!(in_use(&f), 1);
            {
                let host = Rc::clone(&fake.hosts.borrow()[0]);
                assert!(host.plan.renditions.is_empty());
                assert!(host.plan.audio.transcode);
                assert_eq!(host.plan.audio.bitrate, 128_000);
            }
            c.destroy();
            wait_until(|| in_use(&f) == 0, 5000, "release on close").await;
            ctx.stop_full().await;
        }
    })
    .await;
}

/// `V9 T2 (D19, D20)` / an extra rendition ladder + compat + audio sum up: HEVC 1080p, 3-entry ladder, Opus -> 5 units (test/transcode-capacity.test.ts:250)
#[tokio::test]
async fn an_extra_rendition_ladder_compat_audio_sum_up_hevc_1080p_3_entry_ladder_opus_5_units() {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(5)),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "ladder3").await;
        assert_eq!(in_use(&f), 3);
        send_media(&c, "hevc_8_1080p", Some(SourceAudio::Opus));
        wait_until(
            || fake.hosts.borrow().len() == 1,
            5000,
            "transcoder started",
        )
        .await;
        assert_eq!(in_use(&f), 5);
        let host = Rc::clone(&fake.hosts.borrow()[0]);
        assert_eq!(host.lease.units(), 5);
        assert_eq!(plan_units(&host.plan), 5);
        c.destroy();
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 T2 (D19, D20)` / removal of a planned rendition releases its unit (the API T8 calls with updatePlan): 4 -> 2 units after a resolution drop (test/transcode-capacity.test.ts:262)
#[tokio::test]
async fn removal_of_a_planned_rendition_releases_its_unit_the_api_t8_calls_with_updateplan_4_2_units_after_a_resolution_drop()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let mut k = keys();
        k["big"] = json!({ "streamId": "s-big", "transcode": [e(720), e(480), e(360)] });
        let (f, fake) = ctx
            .start(Opts {
                transcode: Some(cpu(4)),
                keys: Some(k),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "big").await;
        send_media(&c, "hevc_8_1080p", None);
        wait_until(
            || fake.hosts.borrow().len() == 1,
            5000,
            "transcoder started",
        )
        .await;
        let host = Rc::clone(&fake.hosts.borrow()[0]);
        assert_eq!(in_use(&f), 4); // compat + 720 + 480 + 360
        let u = update_plan(
            &host.plan,
            &PlanSource {
                width: 854,
                height: 480,
                ..host.plan.source.clone()
            },
        );
        assert_eq!(
            u.removed.iter().map(|r| r.height).collect::<Vec<_>>(),
            [720, 480]
        );
        host.lease.release_units(u.removed.len());
        assert_eq!(in_use(&f), 2);
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_in_use", &[]),
            Some(2.0)
        );
        c.destroy();
        wait_until(|| in_use(&f) == 0, 5000, "release on close").await;
        host.lease.release_units(1); // after the close: no effect, no negative count
        assert_eq!(in_use(&f), 0);
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 capacity accounting (D20)` / lease / resize / releaseUnits / release: units are exact, a failed increase changes nothing, release is idempotent, a released lease cannot grow (test/transcode-capacity.test.ts:282)
#[test]
fn lease_resize_releaseunits_release_units_are_exact_a_failed_increase_changes_nothing_release_is_idempotent_a_released_lease_cannot_grow()
 {
    let cap = TranscodeCapacity::new(3);
    let a = cap.lease(2).unwrap();
    assert_eq!([cap.in_use(), cap.free(), cap.limit()], [2, 1, 3]);
    assert!(cap.lease(2).is_none());
    assert_eq!(cap.in_use(), 2);
    assert!(!a.resize(4));
    assert_eq!(a.units(), 2);
    assert!(a.resize(3));
    assert_eq!(cap.in_use(), 3);
    assert!(a.resize(1));
    assert_eq!(cap.in_use(), 1);
    a.release_units(5); // more than held: only what is held
    assert_eq!([a.units(), cap.in_use()], [0, 0]);
    let b = cap.lease(3).unwrap();
    b.release();
    b.release();
    assert_eq!(cap.in_use(), 0);
    assert!(!b.resize(1));
    assert!(cap.lease(0).is_some()); // 0 units always fit
    assert!(TranscodeCapacity::new(0).lease(0).is_some());
    assert!(TranscodeCapacity::new(0).lease(1).is_none());
}

/// `V9 capacity accounting (D20)` / the plan's unit count equals what T2 asks for (compat + ladder + audio) (test/transcode-capacity.test.ts:306)
#[test]
fn the_plan_s_unit_count_equals_what_t2_asks_for_compat_ladder_audio() {
    let s = PlanSource {
        width: 1920,
        height: 1080,
        video_codec: VideoCodec::Hvc1,
        audio_codec: AudioCodec::Opus,
        multitrack: false,
        h264_tracks: vec![],
    };
    assert_eq!(
        plan_units(&plan_transcode(
            &ladder_3(),
            &s,
            &PlanOptions {
                compat_bitrate_kbps: 6000,
                audio_bitrate_kbps: 128
            }
        )),
        5
    );
}

/// The `logger` of the probe describe: `createLogger(() => undefined)`.
fn quiet_logger() -> Logger {
    create_logger(Some(Rc::new(|_: &str| ())), None, None)
}

fn probe_cfg(encoder: TranscodeEncoder, gpu_probe_interval_ms: u64) -> ProbeConfig {
    ProbeConfig {
        encoder,
        ffmpeg_path: "ffmpeg".to_string(),
        gpu_probe_interval_ms,
    }
}

struct Call {
    path: String,
    args: Vec<String>,
    timeout: u64,
}

/// A runner that answers from a queue; records its calls. `release` resolves the latest call (`gate.release`).
struct MockRunner {
    run: ProbeRunner,
    calls: Rc<RefCell<Vec<Call>>>,
    gate: Rc<RefCell<Option<tokio::sync::oneshot::Sender<()>>>>,
}

impl MockRunner {
    fn new(answers: Vec<ProbeOutcome>) -> MockRunner {
        let calls: Rc<RefCell<Vec<Call>>> = Rc::default();
        let gate: Rc<RefCell<Option<tokio::sync::oneshot::Sender<()>>>> = Rc::default();
        let (c, g) = (Rc::clone(&calls), Rc::clone(&gate));
        let run: ProbeRunner = Rc::new(move |path: &str, args: &[&str], timeout: u64| {
            c.borrow_mut().push(Call {
                path: path.to_string(),
                args: args.iter().map(|a| (*a).to_string()).collect(),
                timeout,
            });
            let (tx, rx) = tokio::sync::oneshot::channel();
            *g.borrow_mut() = Some(tx);
            let n = c.borrow().len();
            let answer = answers[(n - 1).min(answers.len() - 1)].clone();
            Box::pin(async move {
                let _ = rx.await;
                Ok(answer)
            }) as ProbeFuture
        });
        MockRunner { run, calls, gate }
    }

    fn calls(&self) -> usize {
        self.calls.borrow().len()
    }

    fn release(&self) {
        if let Some(tx) = self.gate.borrow_mut().take() {
            let _ = tx.send(());
        }
    }
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

/// `V9 encoder probe (D21)` / a failed probe sets the effective limit to 0 (running leases stay, new ones do not fit); the periodic probe restores it after a success (test/transcode-capacity.test.ts:327)
#[tokio::test]
async fn a_failed_probe_sets_the_effective_limit_to_0_running_leases_stay_new_ones_do_not_fit_the_periodic_probe_restores_it_after_a_success()
 {
    run(5000, async {
        let cap = TranscodeCapacity::new(4);
        let held = cap.lease(1).unwrap();
        let r = MockRunner::new(vec![
            ProbeOutcome::failed("nvenc gone"),
            ProbeOutcome {
                ok: false,
                detail: None,
            },
            ProbeOutcome::ok(),
        ]);
        let probe = EncoderProbe::new(
            probe_cfg(TranscodeEncoder::Gpu, 20),
            Rc::clone(&cap),
            quiet_logger(),
            Some(Rc::clone(&r.run)),
        );
        let first = probe.request_probe();
        wait_until(|| r.calls() == 1, 1000, "probe run").await;
        r.release();
        assert!(!first.await);
        assert_eq!(cap.limit(), 0);
        assert!(cap.lease(1).is_none());
        assert_eq!(cap.in_use(), 1);
        assert_eq!(held.units(), 1);
        // the periodic probe: fails once more, then succeeds
        wait_until(|| r.calls() == 2, 2000, "periodic probe 1").await;
        r.release();
        assert_eq!(cap.limit(), 0);
        wait_until(|| r.calls() == 3, 2000, "periodic probe 2").await;
        r.release();
        wait_until(|| cap.limit() == 4, 2000, "limit restored").await;
        assert!(cap.lease(3).is_some());
        sleep_ms(100).await;
        assert_eq!(r.calls(), 3); // no further probes after a success
        probe.stop();
    })
    .await;
}

/// `V9 encoder probe (D21)` / concurrent requests share one in-flight process; a request after it finished runs again (test/transcode-capacity.test.ts:353)
#[tokio::test]
async fn concurrent_requests_share_one_in_flight_process_a_request_after_it_finished_runs_again() {
    run(5000, async {
        let cap = TranscodeCapacity::new(1);
        let r = MockRunner::new(vec![ProbeOutcome::ok()]);
        let probe = EncoderProbe::new(
            probe_cfg(TranscodeEncoder::Gpu, 20),
            Rc::clone(&cap),
            quiet_logger(),
            Some(Rc::clone(&r.run)),
        );
        let all = [
            probe.request_probe(),
            probe.request_probe(),
            probe.request_probe(),
        ];
        wait_until(|| r.calls() == 1, 1000, "probe run").await;
        r.release();
        let mut results = Vec::new();
        for p in all {
            results.push(p.await);
        }
        assert_eq!(results, [true, true, true]);
        assert_eq!(r.calls(), 1);
        let again = probe.request_probe();
        wait_until(|| r.calls() == 2, 1000, "second run").await;
        r.release();
        again.await;
        {
            let calls = r.calls.borrow();
            assert_eq!(calls[0].path, "ffmpeg");
            assert_eq!(calls[0].timeout, 10_000);
            assert_eq!(
                calls[0].args,
                [
                    "-hide_banner",
                    "-init_hw_device",
                    "cuda=cu",
                    "-filter_hw_device",
                    "cu",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=512x288:rate=30",
                    "-frames:v",
                    "1",
                    "-vf",
                    "format=nv12,hwupload_cuda,scale_cuda=256:144:format=nv12",
                    "-c:v",
                    "h264_nvenc",
                    "-f",
                    "null",
                    "-",
                ]
            );
        }
    })
    .await;
}

/// `V9 encoder probe (D21)` / after stop() requestProbe starts no process and answers the last known state; stop() also ends the periodic probe (test/transcode-capacity.test.ts:373)
#[tokio::test]
async fn after_stop_requestprobe_starts_no_process_and_answers_the_last_known_state_stop_also_ends_the_periodic_probe()
 {
    run(5000, async {
        let cap = TranscodeCapacity::new(2);
        let r = MockRunner::new(vec![ProbeOutcome::failed("gone")]);
        let probe = EncoderProbe::new(
            probe_cfg(TranscodeEncoder::Gpu, 20),
            Rc::clone(&cap),
            quiet_logger(),
            Some(Rc::clone(&r.run)),
        );
        probe.stop();
        assert!(probe.request_probe().await); // usable (never probed)
        assert_eq!(r.calls(), 0);
        assert_eq!(cap.limit(), 2);
        // a failed state stays what it was: still no run
        let first = EncoderProbe::new(
            probe_cfg(TranscodeEncoder::Gpu, 20),
            Rc::clone(&cap),
            quiet_logger(),
            Some(Rc::clone(&r.run)),
        );
        let p = first.request_probe();
        wait_until(|| r.calls() == 1, 1000, "probe run").await;
        r.release();
        assert!(!p.await);
        first.stop();
        assert!(!first.request_probe().await);
        sleep_ms(80).await;
        assert_eq!(r.calls(), 1); // neither a new request nor the periodic probe ran
    })
    .await;
}

/// `V9 encoder probe (D21)` / encoder none never probes; cpu probes `ffmpeg -version` (test/transcode-capacity.test.ts:393)
#[tokio::test]
async fn encoder_none_never_probes_cpu_probes_ffmpeg_version() {
    run(5000, async {
        let cap = TranscodeCapacity::new(0);
        let r = MockRunner::new(vec![ProbeOutcome::ok()]);
        assert!(
            EncoderProbe::new(
                probe_cfg(TranscodeEncoder::None, 20),
                cap,
                quiet_logger(),
                Some(Rc::clone(&r.run))
            )
            .request_probe()
            .await
        );
        assert_eq!(r.calls(), 0);
        let cpu_probe = EncoderProbe::new(
            probe_cfg(TranscodeEncoder::Cpu, 20),
            TranscodeCapacity::new(1),
            quiet_logger(),
            Some(Rc::clone(&r.run)),
        );
        let p = cpu_probe.request_probe();
        wait_until(|| r.calls() == 1, 1000, "probe run").await;
        r.release();
        p.await;
        assert_eq!(r.calls.borrow()[0].args, ["-version"]);
    })
    .await;
}

/// `V9 encoder probe (D21)` / a runner that throws counts as a failed probe (test/transcode-capacity.test.ts:406)
#[tokio::test]
async fn a_runner_that_throws_counts_as_a_failed_probe() {
    run(5000, async {
        let cap = TranscodeCapacity::new(2);
        let throwing: ProbeRunner = Rc::new(|_: &str, _: &[&str], _: u64| {
            Box::pin(async { Err("boom".to_string()) }) as ProbeFuture
        });
        let probe = EncoderProbe::new(
            probe_cfg(TranscodeEncoder::Gpu, 600000),
            Rc::clone(&cap),
            quiet_logger(),
            Some(throwing),
        );
        assert!(!probe.request_probe().await);
        assert_eq!(cap.limit(), 0);
        probe.stop();
    })
    .await;
}

/// `toThrow(/a.*b.*c/)`: the parts appear in this order (the messages hold no line break, so `.` matches anything between).
fn assert_in_order(message: &str, parts: &[&str]) {
    let mut rest = message;
    for p in parts {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => panic!("{message:?} does not match {parts:?} at {p:?}"),
        }
    }
}

/// `V9 encoder probe (D21)` / start check: none passes without running anything; cpu and gpu fail with a clear message when the runner fails (test/transcode-capacity.test.ts:416)
#[tokio::test]
async fn start_check_none_passes_without_running_anything_cpu_and_gpu_fail_with_a_clear_message_when_the_runner_fails()
 {
    run(5000, async {
        let r = MockRunner::new(vec![ProbeOutcome::failed(
            "exit 1: Unknown encoder 'h264_nvenc'",
        )]);
        let cfg = |encoder, path: &str| ProbeConfig {
            encoder,
            ffmpeg_path: path.to_string(),
            gpu_probe_interval_ms: 1000,
        };
        check_encoder_at_start(&cfg(TranscodeEncoder::None, "x"), Some(&r.run))
            .await
            .unwrap();
        assert_eq!(r.calls(), 0);
        let gpu_cfg = cfg(TranscodeEncoder::Gpu, "/x/ffmpeg");
        let g = tokio::task::spawn_local({
            let run = Rc::clone(&r.run);
            async move { check_encoder_at_start(&gpu_cfg, Some(&run)).await }
        });
        wait_until(|| r.calls() == 1, 1000, "probe run").await;
        r.release();
        let e = g.await.unwrap().unwrap_err();
        assert_in_order(
            &e,
            &[
                "\"gpu\"",
                "NVENC probe failed",
                "/x/ffmpeg",
                "Unknown encoder",
            ],
        );
        assert_eq!(r.calls.borrow()[0].timeout, START_PROBE_TIMEOUT_MS); // D13: the start check waits for a cold CUDA compile
        let cpu_cfg = cfg(TranscodeEncoder::Cpu, "/x/ffmpeg");
        let c = tokio::task::spawn_local({
            let run = Rc::clone(&r.run);
            async move { check_encoder_at_start(&cpu_cfg, Some(&run)).await }
        });
        wait_until(|| r.calls() == 2, 1000, "probe run").await;
        r.release();
        let e = c.await.unwrap().unwrap_err();
        assert_in_order(&e, &["\"cpu\"", "cannot run"]);
    })
    .await;
}

/// `V9 encoder probe (D21)` / through the engine: a failed runtime probe zeroes the limit gauge and T1 rejects; a later success restores both (test/transcode-capacity.test.ts:431)
#[tokio::test]
async fn through_the_engine_a_failed_runtime_probe_zeroes_the_limit_gauge_and_t1_rejects_a_later_success_restores_both()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let ok = Rc::new(Cell::new(false));
        let runner: ProbeRunner = {
            let ok = Rc::clone(&ok);
            Rc::new(move |_: &str, _: &[&str], _: u64| {
                let ok = ok.get();
                Box::pin(async move { Ok(ProbeOutcome { ok, detail: None }) }) as ProbeFuture
            })
        };
        let (f, _fake) = ctx
            .start(Opts {
                transcode: Some(
                    json!({ "encoder": "gpu", "maxEncoders": 4, "gpuProbeIntervalMs": 600000 }),
                ),
                runner: Some(runner),
                ..Default::default()
            })
            .await;
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_limit", &[]),
            Some(4.0)
        );
        assert!(!f.transcode.probe.request_probe().await);
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_limit", &[]),
            Some(0.0)
        );
        let c = ctx.connect(&f, "ladder2").await;
        assert!(status_is(&c, BAD_NAME));
        assert_eq!(
            scrape(&f).get(
                "engine_admissions_total",
                &[("result", "transcode_capacity")]
            ),
            Some(1.0)
        );
        c.destroy();
        ok.set(true);
        assert!(f.transcode.probe.request_probe().await);
        assert_eq!(
            scrape(&f).get("engine_transcode_encoders_limit", &[]),
            Some(4.0)
        );
        let c2 = ctx.connect(&f, "ladder2").await;
        assert!(status_is(&c2, PUBLISH_START));
        ctx.stop_full().await;
    })
    .await;
}

/// `V9 metrics (§5) and readiness (R9.3)` / the failure and restart counters are exported with value 0 (incremented in T8); the capacity gauges read 0 without a source (test/transcode-capacity.test.ts:450)
#[test]
fn the_failure_and_restart_counters_are_exported_with_value_0_incremented_in_t8_the_capacity_gauges_read_0_without_a_source()
 {
    let m = create_engine_metrics(EngineMetricSources {
        connections: Box::new(|| 0.0),
        drain_mode: Box::new(|| DrainMode::None),
        subscriptions: Box::new(Vec::new),
        max_streams: None,
        transcode: None,
        recording: None,
    });
    let render = |m: &neolab_media_engine::metrics::engine::EngineMetrics| {
        parse_prom(&m.registry.render().unwrap()).unwrap()
    };
    let p = render(&m);
    assert_eq!(p.get("engine_transcoder_failures_total", &[]), Some(0.0));
    assert_eq!(p.get("engine_transcoder_restarts_total", &[]), Some(0.0));
    assert_eq!(p.get("engine_transcode_encoders_in_use", &[]), Some(0.0));
    assert_eq!(p.get("engine_transcode_encoders_limit", &[]), Some(0.0));
    m.transcoder_failure();
    m.transcoder_restart();
    m.transcoder_restart();
    let p = render(&m);
    assert_eq!(
        [
            p.get("engine_transcoder_failures_total", &[]),
            p.get("engine_transcoder_restarts_total", &[])
        ],
        [Some(1.0), Some(2.0)]
    );
}

/// `V9 metrics (§5) and readiness (R9.3)` / full capacity does not make the node not-ready (rtmp.isFull stays false, which is all /health/ready reads besides draining) (test/transcode-capacity.test.ts:464)
#[tokio::test]
async fn full_capacity_does_not_make_the_node_not_ready_rtmp_isfull_stays_false_which_is_all_health_ready_reads_besides_draining()
 {
    run(5000, async {
        let ctx = Ctx::default();
        let (f, _fake) = ctx
            .start(Opts {
                transcode: Some(cpu(2)),
                ..Default::default()
            })
            .await;
        let c = ctx.connect(&f, "ladder2").await;
        assert_eq!(f.transcode.capacity.free(), 0);
        assert!(!f.rtmp.is_full());
        c.destroy();
        ctx.stop_full().await;
    })
    .await;
}
