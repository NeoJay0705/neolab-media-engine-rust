//! RT: `node:test/transcode-transcoder.test.ts` (P9c T8a: the per-connection transcoder, D16 lifecycle and failure, D17, D19), in
//! process with fake sessions that loop the source frames back as encoder output. The source is 25 fps with a keyframe every
//! second; segments are 2 s. 16 cases, same names and expected values; each function names its Node line.
//!
//! The rig is `helpers::transcoder_rig` (`node:test/helpers/transcoder-rig.ts`).

mod helpers;

use std::rc::Rc;

use helpers::harness::assert_match_object;
use helpers::prom::{Prom, parse_prom};
use helpers::renditions::{Ev, Rec, SegInfo, segments};
use helpers::transcoder_rig::{Counters, TcRig, TcRigOptions, clip_config, e};
use neolab_media_engine::control::server::DrainMode;
use neolab_media_engine::media::avc::VideoCodec;
use neolab_media_engine::media::js_round;
use neolab_media_engine::media::scheduler::{DiscontinuityKind, SchedulerCommand};
use neolab_media_engine::metrics::engine::{EngineMetricSources, create_engine_metrics};
use neolab_media_engine::transcode::TranscodeHooks;
use neolab_media_engine::transcode::mkv::MkvTrack;
use neolab_media_engine::transcode::session::SessionFailureKind;
use neolab_media_engine::transcode::transcoder::measure_frame_rate;
use serde_json::json;

fn msns(r: &[SegInfo]) -> Vec<u64> {
    r.iter().map(|s| s.msn).collect()
}

/// The finished segments (the last one may still be open).
fn done(r: &Rec) -> Vec<SegInfo> {
    segments(r)
        .into_iter()
        .filter(|s| s.duration_sec.is_some())
        .collect()
}

fn render(m: &neolab_media_engine::metrics::engine::EngineMetrics) -> Prom {
    parse_prom(&m.registry.render().unwrap()).unwrap()
}

fn rig() -> TcRig {
    TcRig::new(TcRigOptions::default())
}

fn close_to(a: f64, b: f64, digits: i32) -> bool {
    (a - b).abs() < 10f64.powi(-digits) / 2.0
}

// ---------------------------------------------------------------- frame rate measurement (D15)

/// `dts(fps, n, round)`.
fn dts(fps: f64, n: usize, round: bool) -> Vec<f64> {
    (0..n)
        .map(|i| {
            let ms = (i as f64 * 1000.0) / fps;
            (if round { js_round(ms) } else { ms }) * 90.0
        })
        .collect()
}

/// transcode-transcoder.test.ts:19
#[test]
fn snaps_to_a_standard_rate_when_the_ms_rounded_timestamps_are_within_1_5() {
    assert_eq!(measure_frame_rate(&dts(30.0, 31, true)), 30.0);
    assert_eq!(measure_frame_rate(&dts(60.0, 31, true)), 60.0);
    assert_eq!(measure_frame_rate(&dts(25.0, 8, true)), 25.0);
    assert!(close_to(
        measure_frame_rate(&dts(30000.0 / 1001.0, 31, true)),
        30000.0 / 1001.0,
        5
    ));
    assert!(close_to(
        measure_frame_rate(&dts(60000.0 / 1001.0, 31, true)),
        60000.0 / 1001.0,
        5
    ));
    assert_eq!(measure_frame_rate(&dts(24.0, 25, true)), 24.0);
    assert!((measure_frame_rate(&dts(30.0, 9, true)) - 30.0).abs() < 0.05); // 8 frames: 30 or 29.97, both fine
}

/// transcode-transcoder.test.ts:28
#[test]
fn keeps_an_unusual_rate_2_decimals_and_defaults_to_30_without_a_span() {
    assert!(close_to(measure_frame_rate(&dts(17.0, 12, false)), 17.0, 1));
    assert_eq!(measure_frame_rate(&[0.0]), 30.0);
    assert_eq!(measure_frame_rate(&[90.0, 90.0]), 30.0);
}

// ---------------------------------------------------------------- session start and feed (D15, D16)

/// transcode-transcoder.test.ts:36
#[test]
fn the_first_session_starts_at_the_first_scheduler_start_once_the_source_rate_is_measured_it_gets_the_keyframe_first_the_base_is_its_pts_and_one_output_per_planned_rendition()
 {
    let t = rig();
    t.feed(5);
    assert_eq!(t.session_count(), 0); // measuring: fewer than 8 frames
    t.feed(5);
    assert_eq!(t.session_count(), 1);
    let s = t.session(0);
    assert_eq!(s.written_dts_ms()[..3], [0, 40, 80]);
    assert!(s.written.borrow()[0].keyframe);
    assert_eq!(s.written.borrow().len(), 10); // the buffered frames, then live
    assert_eq!(s.opts.base_ticks, 0.0);
    assert_eq!(
        s.opts.outputs.iter().map(|o| o.fd).collect::<Vec<_>>(),
        [3, 4]
    );
    assert!(s.opts.args.iter().any(|a| a == "fps=25"));
    match &s.opts.tracks[0] {
        MkvTrack::Video(v) => {
            assert_eq!(v.codec, VideoCodec::Avc1);
            assert_eq!((v.width, v.height), (1280, 720));
            assert_eq!(v.default_duration_ns, 40_000_000.0);
        }
        other => panic!("not a video track: {other:?}"),
    }
    let r: Vec<(String, Option<u64>)> = t
        .renditions
        .borrow()
        .iter()
        .map(|r| (r.spec.role.as_str().to_string(), r.spec.target_bitrate))
        .collect();
    assert_eq!(
        r,
        [
            ("transcode".to_string(), Some(1_000_000)),
            ("transcode".to_string(), Some(1_000_000))
        ]
    );
    assert_match_object(
        &t.find_log("transcoder session start").unwrap(),
        json!({ "connectionId": "conn-tc", "restart": false, "sourceFps": 25 }),
    );
}

/// transcode-transcoder.test.ts:54
#[test]
fn every_renditions_segments_follow_the_primarys_same_msn_and_segment_start_pts() {
    let t = rig();
    t.feed_to(7000);
    t.rig.close();
    t.tc.close();
    let prim = segments(&t.rig.primary.rec);
    assert_eq!(msns(&prim), [0, 1, 2, 3]);
    for r in t.rendition_recs() {
        let segs = segments(&r);
        assert_eq!(msns(&segs)[..3], [0, 1, 2]);
        assert_eq!(
            segs[..3].iter().map(|s| s.start_pts).collect::<Vec<_>>(),
            prim[..3].iter().map(|s| s.start_pts).collect::<Vec<_>>()
        );
        assert!(segs.iter().all(|s| !s.gap));
    }
}

/// transcode-transcoder.test.ts:69
#[test]
fn close_the_session_is_closed_every_renditions_output_ends_and_later_input_is_ignored() {
    let t = rig();
    t.feed_to(3000);
    t.tc.close();
    assert!(t.last().closed.get());
    for r in t.rendition_recs() {
        assert_eq!(r.events().last(), Some(&Ev::End));
    }
    let n = t.last().written.borrow().len();
    t.feed(10);
    assert_eq!(t.last().written.borrow().len(), n);
    t.tc.close(); // idempotent
    assert_eq!(t.logs_of("transcoder session stop").len(), 1);
}

// ---------------------------------------------------------------- failure, outage and restart (D16, V9 failure / restart metrics)

/// transcode-transcoder.test.ts:84
#[test]
fn a_failure_puts_every_follower_in_outage_gap_parts_counts_the_failure_logs_a_warning_with_the_cause_and_the_stderr_tail_and_requests_one_probe()
 {
    let t = rig();
    t.feed_to(2500); // msn 0 complete, msn 1 open
    t.last()
        .fail(SessionFailureKind::Stall, Some("no frame on output 1"));
    assert_eq!(
        t.counters(),
        Counters {
            failures: 1,
            restarts: 0,
            probes: 1
        }
    );
    let w = t.find_log("transcoder session failed").unwrap();
    assert_match_object(
        &w,
        json!({ "level": "warn", "connectionId": "conn-tc", "cause": "stall", "detail": "no frame on output 1", "restartDelayMs": 1000, "stderr": ["fake ffmpeg: last line"] }),
    );
    t.feed_to(4500);
    for r in t.rendition_recs() {
        let segs = done(&r);
        assert_eq!(
            segs.iter().map(|s| (s.msn, s.gap)).collect::<Vec<_>>(),
            [(0, false), (1, true)]
        );
        assert!(r.parts().iter().any(|p| p.gap));
    }
    // the primary has no gap
    assert!(segments(&t.rig.primary.rec).iter().all(|s| !s.gap));
    assert!(t.rig.primary.rec.parts().iter().all(|p| !p.gap));
}

/// transcode-transcoder.test.ts:102
#[test]
fn no_restart_before_the_delay_has_passed_at_the_first_start_after_it_the_session_restarts_restart_counted_the_renditions_recover_at_that_segment_start_without_a_discontinuity()
 {
    let t = rig();
    t.feed_to(2500);
    t.last().fail_exit(); // at 2500: restart not before 3500
    t.feed_to(4000); // the start at 4000 is after the delay
    assert_eq!(t.session_count(), 1);
    t.feed_to(4400); // 8+ frames after the start: the session starts
    t.feed_to(4800);
    assert_eq!(t.session_count(), 2);
    assert_eq!(t.counters().restarts, 1);
    assert_eq!(
        t.logs_of("transcoder session start")
            .iter()
            .map(|l| l["restart"].as_bool().unwrap())
            .collect::<Vec<_>>(),
        [false, true]
    );
    t.feed_to(8500);
    let prim = segments(&t.rig.primary.rec);
    for r in t.rendition_recs() {
        let segs = done(&r);
        assert_eq!(
            segs.iter().map(|s| (s.msn, s.gap)).collect::<Vec<_>>(),
            [(0, false), (1, true), (2, false), (3, false)]
        );
        assert!(segs.iter().all(|s| !s.discontinuity));
        assert_eq!(
            segs.iter()
                .filter(|s| !s.gap && s.msn >= 2)
                .map(|s| s.start_pts)
                .collect::<Vec<_>>(),
            prim.iter()
                .filter(|s| s.msn >= 2)
                .map(|s| s.start_pts)
                .take(2)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            segs.iter().find(|s| s.msn == 2).unwrap().program_date_time,
            prim[2].program_date_time
        );
    }
}

/// transcode-transcoder.test.ts:124
#[test]
fn the_restart_delay_is_1_s_doubles_on_repeated_failures_up_to_restart_max_delay_ms_and_resets_after_a_session_completed_a_segment_on_every_output()
 {
    let t = TcRig::new(TcRigOptions {
        restart_max_delay_ms: Some(4000),
        ..Default::default()
    });
    let mut fail_times: Vec<f64> = Vec::new();
    let mut start_times: Vec<f64> = Vec::new();
    // Feeds until the next session exists; records the source time of its first frame.
    let run_until_session = |n: usize, start_times: &mut Vec<f64>| {
        let mut i = 0;
        while i < 1000 && t.session_count() < n {
            t.feed(1);
            i += 1;
        }
        assert_eq!(t.session_count(), n);
        start_times.push(t.last().written.borrow()[0].dts as f64 / 90.0);
    };
    run_until_session(1, &mut start_times);
    for n in 2..=5 {
        t.feed(2); // fails right after its start: no segment completed
        fail_times.push(t.clock.get() as f64);
        t.last().fail_exit();
        run_until_session(n, &mut start_times);
    }
    assert_eq!(t.failure_delays(), [1000, 2000, 4000, 4000]);
    let waits: Vec<f64> = fail_times
        .iter()
        .enumerate()
        .map(|(i, f)| start_times[i + 1] - f)
        .collect();
    assert!(waits[0] >= 1000.0);
    assert!(waits[1] >= 2000.0);
    assert!(waits[2] >= 4000.0);
    assert!(waits[3] >= 4000.0);
    assert!(waits[3] < 4000.0 + 2000.0 + 400.0); // not 8 s: capped, and the next start comes at most one segment later
    // this session now completes segments on every output (two matched key frames each), then fails: the delay is back to 1 s
    t.feed_to(t.clock.get() + 6000);
    t.last().fail_exit();
    assert_eq!(t.failure_delays(), [1000, 2000, 4000, 4000, 1000]);
    assert_eq!(
        t.counters(),
        Counters {
            failures: 5,
            restarts: 4,
            probes: 5
        }
    );
}

/// transcode-transcoder.test.ts:155
#[test]
fn the_5_metrics_change_on_their_triggers_engine_transcoder_failures_total_on_a_failure_engine_transcoder_restarts_total_on_the_restart()
 {
    let m = Rc::new(create_engine_metrics(EngineMetricSources {
        connections: Box::new(|| 0.0),
        drain_mode: Box::new(|| DrainMode::None),
        subscriptions: Box::new(Vec::new),
        max_streams: None,
        transcode: None,
        recording: None,
    }));
    let t = TcRig::new(TcRigOptions {
        hooks: Some(TranscodeHooks {
            failure: {
                let m = Rc::clone(&m);
                Rc::new(move || m.transcoder_failure())
            },
            restart: {
                let m = Rc::clone(&m);
                Rc::new(move || m.transcoder_restart())
            },
        }),
        ..Default::default()
    });
    let scrape = || {
        let p = render(&m);
        (
            p.get("engine_transcoder_failures_total", &[])
                .unwrap_or(0.0),
            p.get("engine_transcoder_restarts_total", &[])
                .unwrap_or(0.0),
        )
    };
    assert_eq!(scrape(), (0.0, 0.0));
    t.feed_to(2500);
    assert_eq!(scrape(), (0.0, 0.0));
    t.last().fail_exit();
    assert_eq!(scrape(), (1.0, 0.0));
    t.feed_to(5000);
    assert_eq!(scrape(), (1.0, 1.0));
}

/// transcode-transcoder.test.ts:171
#[test]
fn a_spawn_failure_is_a_session_failure_like_any_other() {
    let t = rig();
    t.feed_to(1000);
    t.last()
        .fail(SessionFailureKind::SpawnError, Some("spawn ffmpeg ENOENT"));
    assert_eq!(t.counters().failures, 1);
    assert_match_object(
        &t.find_log("transcoder session failed").unwrap(),
        json!({ "cause": "spawn_error" }),
    );
}

/// transcode-transcoder.test.ts:179
#[test]
fn a_misaligned_follower_not_a_key_frame_at_the_segment_starts_pts_is_a_session_failure_not_a_removal_every_rendition_enters_outage_the_store_outputs_stay_open()
 {
    let t = rig();
    t.feed_to(1500);
    t.last().auto.set(false);
    t.feed_to(2200); // the start at 2000 is in the followers' queues
    // the encoder's output 0 delivers a non-key frame at the start's PTS
    for f in t.frames.iter().filter(|x| x.t >= 1500 && x.t <= 2000) {
        t.last()
            .output_at((f.t * 90) as f64, 0.0, f.t != 2000 && f.key, Some(0));
    }
    assert_eq!(
        t.misaligned
            .borrow()
            .iter()
            .map(|m| m.kind.as_str())
            .collect::<Vec<_>>(),
        ["not_keyframe"]
    );
    assert_eq!(t.counters().failures, 1);
    assert_match_object(
        &t.find_log("transcoder session failed").unwrap(),
        json!({ "cause": "misaligned" }),
    );
    assert!(t.last().closed.get());
    for r in t.rendition_recs() {
        assert!(!r.events().iter().any(Ev::is_end));
    }
}

/// RO (Rust only): the FLV reader's frame times are JS numbers; with a session base that is not a whole millisecond they are
/// not integers (e.g. 90.99999999999999 for 91), and the followers' ticks are the rounded values. A non-key frame at the
/// segment start's PTS is reported as `misaligned` with the follower's `dts` / `pts`: 180000, not 179999 (truncated).
#[test]
fn a_frame_time_just_below_a_whole_tick_is_rounded_not_truncated() {
    let t = rig();
    t.feed_to(1500);
    t.last().auto.set(false);
    t.feed_to(2200); // the start at 2000 is in the followers' queues
    let below = |ticks: i64| ticks as f64 - 1e-9; // 180000 -> 179999.999999999
    for f in t.frames.iter().filter(|x| x.t >= 1500 && x.t <= 2000) {
        let dts = below(f.t * 90);
        assert!(dts < (f.t * 90) as f64 && dts as i64 == f.t * 90 - 1); // `as i64` would truncate it
        t.last().output_at(dts, 0.0, f.t != 2000 && f.key, Some(0));
    }
    let m = t.misaligned.borrow();
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(m[0].kind.as_str(), "not_keyframe");
    assert_eq!((m[0].dts, m[0].pts), (180_000, 180_000));
}

// ---------------------------------------------------------------- D17: a restarted session's changed configuration

/// transcode-transcoder.test.ts:195
#[test]
fn keeps_the_session_keeps_the_follower_in_outage_discards_that_output_until_the_next_start_which_becomes_a_discontinuity_for_every_rendition_primary_included_no_further_restart()
 {
    let t = TcRig::new(TcRigOptions {
        output_config: Some(Rc::new(|session, _| {
            if session == 0 {
                clip_config("640x360")
            } else {
                clip_config("320x180")
            }
        })),
        ..Default::default()
    });
    t.feed_to(2500);
    t.last().fail_exit();
    t.feed_to(5000); // restart at the start 4000 (after 3500): the new session's config differs from the last init
    assert_eq!(t.session_count(), 2);
    assert!(t.logs.borrow().iter().any(|l| {
        l["level"] == "warn"
            && l["msg"]
                .as_str()
                .unwrap()
                .starts_with("transcoder output configuration changed")
    }));
    t.feed_to(10500);
    // no restart loop, the session was neither ended nor closed
    assert_eq!(t.session_count(), 2);
    assert!(!t.last().closed.get());
    assert_eq!(t.counters().failures, 1);
    // the forced discontinuity: the first start after the change is a discontinuity for the primary too, and only that one
    let starts: Vec<(u64, bool)> = t
        .rig
        .commands
        .borrow()
        .iter()
        .filter_map(|c| match c {
            SchedulerCommand::Start {
                msn, discontinuity, ..
            } => Some((*msn, *discontinuity)),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        [
            (0, false),
            (1, false),
            (2, false),
            (3, true),
            (4, false),
            (5, false)
        ]
    );
    for r in t.rendition_recs() {
        let segs = done(&r);
        assert_eq!(
            segs.iter()
                .map(|s| (s.msn, s.gap, s.discontinuity))
                .collect::<Vec<_>>(),
            [
                (0, false, false),
                (1, true, false),
                (2, true, false),
                (3, false, true),
                (4, false, false)
            ]
        );
        assert_eq!(r.inits().iter().map(|i| i.0).collect::<Vec<_>>(), [0, 1]); // the new configuration is a new init version
        assert_eq!(
            segs.iter().find(|s| s.msn == 3).unwrap().disc_before,
            Some(0)
        );
        assert_eq!(
            segs.iter().find(|s| s.msn == 4).unwrap().disc_before,
            Some(1)
        );
    }
    let prim = segments(&t.rig.primary.rec);
    assert!(prim.iter().find(|s| s.msn == 3).unwrap().discontinuity);
    assert_eq!(
        segments(&t.rendition_rec(0))
            .iter()
            .find(|s| s.msn == 3)
            .unwrap()
            .start_pts,
        prim.iter().find(|s| s.msn == 3).unwrap().start_pts
    );
}

// ---------------------------------------------------------------- D17 after a failed recovery

/// transcode-transcoder.test.ts:224
#[test]
fn restart_d17_with_raw1_the_session_fails_before_the_first_output_frame_restart_producing_raw1_the_configuration_is_compared_with_the_last_emitted_init_first_the_recovery_is_a_discontinuity_or_consistent_with_the_emitted_init_never_raw1_frames_under_an_older_init()
 {
    let c0 = clip_config("640x360");
    let c1 = clip_config("320x180");
    let t = TcRig::new(TcRigOptions {
        output_config: Some(Rc::new(
            move |session, _| {
                if session == 0 { c0.clone() } else { c1.clone() }
            },
        )),
        ..Default::default()
    });
    t.feed_to(2500);
    t.last().fail_exit(); // session 0 fails: the restart waits until 3500
    t.feed_to(5100); // session 1 starts at the keyframe 4000 (+ the measuring frames) and reports raw1: held, a discontinuity is requested
    assert_eq!(t.session_count(), 2);
    t.last().auto.set(false); // the encoder's output is late
    t.feed_to(6100); // the discontinuity start at 6000 resumes the outputs with raw1; no output frame arrived
    t.last().fail_exit(); // fails before the first output frame of the discontinuity segment
    assert_eq!(t.counters().failures, 2);
    t.feed_to(14500); // the restart (delay 2 s) at the start 10000: session 2 reports raw1 again
    assert_eq!(t.session_count(), 3);
    assert!(!t.last().closed.get());
    for r in t.rendition_recs() {
        let segs = segments(&r);
        let inits = r.inits();
        // every media segment's init carries the configuration of its frames: raw1 frames only under the init of raw1
        let media_after: Vec<&SegInfo> = segs.iter().filter(|x| !x.gap && x.msn >= 3).collect();
        assert!(!media_after.is_empty());
        for m in media_after {
            let start = r
                .segment_starts()
                .into_iter()
                .find(|e| e.msn == m.msn)
                .unwrap();
            assert_eq!(
                start.init_version,
                inits.last().unwrap().0,
                "segment {}",
                m.msn
            );
        }
        assert_eq!(inits.iter().map(|i| i.0).collect::<Vec<_>>(), [0, 1]);
        assert!(
            segs.iter()
                .filter(|x| x.msn >= 3)
                .all(|x| x.discontinuity == (x.msn == 3))
        ); // one discontinuity, the one the change asked for
        assert!(
            segs.iter()
                .find(|x| !x.gap && x.msn >= 3 && x.msn < 5)
                .is_none()
        );
    }
    assert_eq!(t.counters().failures, 2);
}

// ---------------------------------------------------------------- a pending start that waited too long for the ending session (D16)

/// A source discontinuity at `at`; the ending session never exits. Returns the rig fed up to `to`.
fn stalled(key_every: usize, at: i64, to: i64) -> TcRig {
    let t = TcRig::new(TcRigOptions {
        key_every: Some(key_every),
        ..Default::default()
    });
    t.feed_to(at);
    t.last().hang_on_end.set(true); // the session does not exit after the end of its input
    t.rig
        .scheduler
        .source_discontinuity(DiscontinuityKind::Config); // the session ends; the next keyframe starts a new range
    assert!(t.last().ended.get());
    t.feed_to(to);
    t
}

/// What the followers must show after the stall: gap segments for the range, then media at a later start; no misalignment.
fn expect_recovered(t: &TcRig, first_start: i64) {
    assert_eq!(t.session_count(), 2);
    assert!(t.session(0).closed.get()); // the stalled process was terminated
    assert!(!t.last().closed.get());
    assert_eq!(
        t.counters(),
        Counters {
            failures: 1,
            restarts: 1,
            probes: 1
        }
    );
    assert_match_object(
        &t.find_log("transcoder session failed").unwrap(),
        json!({ "cause": "end_timeout", "restartDelayMs": 1000 }),
    );
    assert!(t.misaligned.borrow().is_empty()); // no missing_keyframe
    assert!(
        !t.logs
            .borrow()
            .iter()
            .any(|l| { l["msg"] == "transcoder session failed" && l["cause"] == "misaligned" })
    );
    let prim = segments(&t.rig.primary.rec);
    let next = t.session(1).written.borrow()[0].dts; // the new session starts at a keyframe, a later start
    assert!(next as f64 / 90.0 > first_start as f64);
    for r in t.rendition_recs() {
        let segs = segments(&r);
        let range: Vec<&SegInfo> = segs
            .iter()
            .filter(|x| x.msn >= 2 && x.start_pts.is_none())
            .collect();
        // the range of the stranded start: gap parts only, every segment from it up to the new session's start is a gap
        assert!(!range.is_empty());
        assert!(
            range
                .iter()
                .all(|x| x.gap && !x.parts.is_empty() && x.parts.iter().all(|p| p.gap))
        );
        assert!(range[0].discontinuity);
        assert_eq!(
            prim.iter()
                .find(|x| x.msn == range[0].msn)
                .unwrap()
                .start_pts,
            Some(first_start * 90)
        );
        let resume = segs
            .iter()
            .find(|x| x.msn >= 2 && x.start_pts.is_some())
            .unwrap();
        assert_eq!(resume.start_pts, Some(next));
        assert_eq!(
            resume.start_pts,
            prim.iter().find(|x| x.msn == resume.msn).unwrap().start_pts
        );
        assert!(!resume.gap);
        assert!(
            segs.iter()
                .filter(|x| x.msn > range[0].msn && x.msn < resume.msn)
                .all(|x| x.gap)
        );
    }
}

/// transcode-transcoder.test.ts:297
#[test]
fn the_pending_input_span_passes_max_input_buffer_ms_3_s_keyframes_the_stalled_session_is_terminated_as_a_failure_every_follower_is_in_outage_gap_parts_so_the_start_is_consumed_the_next_session_starts_at_a_later_start()
 {
    let t = stalled(75, 4000, 8000); // the discontinuity start is 6000; its pending input reaches 2000 ms at 8040
    assert!(!t.session(0).closed.get());
    t.feed_to(8100);
    assert!(t.session(0).closed.get());
    assert_eq!(t.session_count(), 1);
    assert_eq!(
        t.counters(),
        Counters {
            failures: 1,
            restarts: 0,
            probes: 1
        }
    );
    t.feed_to(14000); // the delay (1 s) ends at 9040: the next start is 12000
    expect_recovered(&t, 6000);
    assert_eq!(t.session(1).written.borrow()[0].dts, 12000 * 90);
}

/// transcode-transcoder.test.ts:309
#[test]
fn a_new_start_arrives_while_the_previous_one_is_still_waiting_for_the_ending_session_2_s_segments_the_same_the_earlier_start_is_not_stranded()
 {
    let t = stalled(25, 2500, 4900); // discontinuity start 3000, still pending
    assert!(!t.session(0).closed.get());
    t.feed_to(9500); // start 5000 comes: terminate; the delay ends at 6000: the next start is 7000
    expect_recovered(&t, 3000);
    assert_eq!(t.session(1).written.borrow()[0].dts, 7000 * 90);
}

// ---------------------------------------------------------------- D19: source resolution change

/// transcode-transcoder.test.ts:319
#[test]
fn compat_retargets_renditions_no_longer_below_the_source_are_removed_output_ended_units_released_the_session_ends_at_the_discontinuity_and_a_new_one_starts_with_the_new_plan()
 {
    let t = TcRig::new(TcRigOptions {
        video_codec: Some(VideoCodec::Hvc1),
        ladder: Some(vec![e(480), e(360)]),
        ..Default::default()
    });
    assert_eq!(
        t.plan
            .renditions
            .iter()
            .map(|r| r.key.as_str())
            .collect::<Vec<_>>(),
        ["compat", "t0", "t1"]
    );
    assert_eq!(t.lease.units(), 3);
    t.feed_to(4500);
    assert_eq!(t.session_count(), 1);
    assert_eq!(
        t.renditions
            .borrow()
            .iter()
            .map(|r| r.spec.role.as_str())
            .collect::<Vec<_>>(),
        ["compat", "transcode", "transcode"]
    );
    // the source becomes 640x360: the primary's config change, then its discontinuity (what the pipeline does)
    let next = clip_config("640x360");
    t.tc.source_config(&next, Some(&t.configs.aac));
    assert_eq!(t.lease.units(), 1); // 480 and 360 are no longer below 360
    assert_eq!(t.rendition_rec(1).events().last(), Some(&Ev::End));
    assert_eq!(t.rendition_rec(2).events().last(), Some(&Ev::End));
    assert!(!t.rendition_rec(0).events().iter().any(Ev::is_end));
    t.rig
        .primary
        .r
        .set_configs(Some(next), Some(t.configs.aac.clone()));
    t.rig
        .scheduler
        .source_discontinuity(DiscontinuityKind::Config);
    assert!(t.session(0).ended.get());
    assert!(
        t.logs
            .borrow()
            .iter()
            .any(|l| l["msg"] == "rendition_removed" && l["level"] == "warn")
    );
    t.feed_to(8000);
    assert_eq!(t.session_count(), 2);
    let s2 = t.session(1);
    assert_eq!(s2.opts.outputs.len(), 1);
    assert!(s2.opts.args.iter().any(|a| a == "scale=640:360"));
    match &s2.opts.tracks[0] {
        MkvTrack::Video(v) => assert_eq!((v.width, v.height), (640, 360)),
        other => panic!("not a video track: {other:?}"),
    }
    let disc: Vec<u64> = t
        .rig
        .commands
        .borrow()
        .iter()
        .filter_map(|c| match c {
            SchedulerCommand::Start {
                msn,
                discontinuity: true,
                ..
            } => Some(*msn),
            _ => None,
        })
        .collect();
    assert_eq!(disc.len(), 1);
    let msn = disc[0];
    let compat = segments(&t.rendition_rec(0));
    assert!(compat.iter().find(|s| s.msn == msn).unwrap().discontinuity);
    assert!(compat.iter().filter(|s| s.msn < msn).all(|s| !s.gap));
    assert_eq!(t.counters().failures, 0);
}
