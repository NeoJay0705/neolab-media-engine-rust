//! R2.3 / D2 of `docs/20261208-1600_memory-sizing_design.md`: the "GOP 2 s profile" (`hls.maxSegmentDurationSec` 4,
//! `hls.segmentTargetMs` 1000, `rtmp.timestampJumpMs` 900, all other keys default) never closes an encoder that sends a
//! keyframe every 2 s with `segment_too_long`.
//!
//! Scheduler level: the profile in 90 kHz ticks (as `src/media/pipeline.rs`), 10, 15, 30 and 60 fps, 120 s of frames each.
//! Pipeline level: the harness of `tests/media_timeline_pipeline.rs` (copied; tests are separate crates). Config level:
//! `config.example.json` with the three profile keys through `load_config`.
//!
//! Step convention: at scheduler level a "forward DTS step of 900 ms" is 900 ms ADDED to the normal frame interval of every
//! following frame (stricter than the timeline, which keeps a frame-to-frame delta <= timestampJumpMs including the interval).
//! At pipeline level the step is the whole frame-to-frame delta of the timestamps (900 ms kept, 901 ms a discontinuity).

mod helpers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;

use bytes::Bytes;
use helpers::media::{
    FlvTag, Recorder, create_media_pipeline_with, ffmpeg_flv, pipeline_deps, read_flv, recorder,
    scratch_dir,
};
use neolab_media_engine::config::{HlsConfig, load_config};
use neolab_media_engine::media::pipeline::PipelineSink;
use neolab_media_engine::media::scheduler::{
    EndReason, SEGMENT_TOO_LONG, Scheduler, SchedulerCommand, SchedulerConfig, SchedulerFrame,
};
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};

const NOW: i64 = 1_700_000_000_000;
const FPS: [i64; 4] = [10, 15, 30, 60];
const SECONDS: i64 = 120;
const TICKS_PER_MS: i64 = 90;
/// Profile: partTargetMs 500, segmentTargetMs 1000, maxSegmentDurationSec 4.
const PART_MS: i64 = 500;
const PROFILE_SEG_MS: i64 = 1000;
const TD_SEC: i64 = 4;
const MAX_TICKS: i64 = TD_SEC * 90_000;
const STEP_TICKS: i64 = 900 * TICKS_PER_MS;
/// The GOP in which the single event of cases b / c happens (a later GOP: segments are in steady state).
const EVENT_GOP: i64 = 3;

/// Keyframe jitter in frames as a function of the keyframe number k.
type Jitter = Box<dyn Fn(i64) -> i64>;

fn frame_ticks(fps: i64) -> i64 {
    90_000 / fps
}

fn gop_frames(fps: i64) -> i64 {
    2 * fps
}

// ---------------------------------------------------------------- scheduler level

struct Run {
    /// Index of the frame for which `frame()` returned `Some(SEGMENT_TOO_LONG)`.
    too_long: Option<i64>,
    /// Longest completed segment (start `key_pts` to `end_pts` of its `End`), in ticks.
    max_segment: i64,
    segments: usize,
}

/// Feeds `120 s` of frames (dts = pts = index * frame duration + the steps already passed) to a scheduler with the profile
/// (`seg_ms` is `segmentTargetMs`, `part_ms` is `partTargetMs`). `keys[i]` marks keyframes; `steps` are `(frame index, shift ticks)`. Stops at the first
/// `SEGMENT_TOO_LONG` (the caller fails the connection then).
fn run(fps: i64, seg_ms: i64, part_ms: i64, keys: &[bool], steps: &[(i64, i64)]) -> Run {
    let dur = frame_ticks(fps);
    let s = Scheduler::new(SchedulerConfig {
        part_target_ticks: part_ms * TICKS_PER_MS,
        segment_target_ticks: seg_ms * TICKS_PER_MS,
        max_segment_ticks: MAX_TICKS,
        now: Box::new(|| NOW),
        can_start: Box::new(|| true),
    });
    let start_pts = Rc::new(Cell::new(0i64));
    let max_segment = Rc::new(Cell::new(0i64));
    let segments = Rc::new(Cell::new(0usize));
    let seen_start = Rc::new(RefCell::new(false));
    {
        let (sp, ms, sg, seen) = (
            start_pts.clone(),
            max_segment.clone(),
            segments.clone(),
            seen_start.clone(),
        );
        let _ = s.subscribe(
            Rc::new(move |c| match c {
                SchedulerCommand::Start { key_pts, .. } => {
                    sp.set(*key_pts);
                    *seen.borrow_mut() = true;
                }
                SchedulerCommand::End {
                    end_pts, reason, ..
                } => {
                    assert_eq!(*reason, EndReason::Keyframe, "only keyframe cuts expected");
                    assert!(*seen.borrow());
                    ms.set(ms.get().max(end_pts - sp.get()));
                    sg.set(sg.get() + 1);
                }
                SchedulerCommand::Progress { .. } => {}
            }),
            false,
        );
    }
    assert_eq!(keys.len() as i64, SECONDS * fps);
    assert!(keys[0], "the first frame must be a keyframe");
    let mut too_long = None;
    for (i, &key) in keys.iter().enumerate() {
        let i = i as i64;
        let shift: i64 = steps
            .iter()
            .filter(|(at, _)| *at <= i)
            .map(|(_, d)| d)
            .sum();
        let t = i * dur + shift;
        if s.frame(SchedulerFrame {
            dts: t,
            pts: t,
            keyframe: key,
        }) == Some(SEGMENT_TOO_LONG)
        {
            too_long = Some(i);
            break;
        }
    }
    Run {
        too_long,
        max_segment: max_segment.get(),
        segments: segments.get(),
    }
}

/// Keyframes at `k * GOP + jitter(k)` (k = 0 has no jitter), over 120 s.
fn periodic_keys(fps: i64, jitter: &dyn Fn(i64) -> i64) -> Vec<bool> {
    let n = SECONDS * fps;
    let mut keys = vec![false; n as usize];
    keys[0] = true;
    let mut k = 1;
    while k * gop_frames(fps) - 1 < n + 1 {
        let p = k * gop_frames(fps) + jitter(k);
        if (0..n).contains(&p) {
            keys[p as usize] = true;
        }
        k += 1;
    }
    keys
}

/// Regular keyframes every GOP, one extra keyframe at `EVENT_GOP * GOP + x`. `restart`: the GOP restarts at the extra
/// keyframe (the regular keyframes after the event are dropped; next ones at x + 2 s, x + 4 s, ...).
fn extra_key_keys(fps: i64, x: i64, restart: bool) -> Vec<bool> {
    let g = gop_frames(fps);
    let n = (SECONDS * fps) as usize;
    let at = EVENT_GOP * g + x;
    let mut keys = vec![false; n];
    if restart {
        let mut p = 0;
        while p <= EVENT_GOP * g {
            keys[p as usize] = true;
            p += g;
        }
        let mut p = at;
        while (p as usize) < n {
            keys[p as usize] = true;
            p += g;
        }
    } else {
        let mut p = 0;
        while (p as usize) < n {
            keys[p as usize] = true;
            p += g;
        }
        keys[at as usize] = true;
    }
    keys
}

/// Largest frame position x in a GOP that does NOT cut: `x * dur < segmentTarget - dur / 2` (scheduler.rs closing rule).
fn worst_x(fps: i64, seg_ms: i64) -> i64 {
    let dur = frame_ticks(fps);
    let target = (seg_ms * TICKS_PER_MS) as f64;
    (1..gop_frames(fps))
        .filter(|x| ((x * dur) as f64) < target - dur as f64 / 2.0)
        .max()
        .expect("a non-cutting position exists")
}

fn secs(ticks: i64) -> f64 {
    ticks as f64 / 90_000.0
}

fn check(r: &Run, what: &str) {
    assert_eq!(r.too_long, None, "{what}: segment_too_long");
    assert!(r.segments > 0, "{what}: no completed segment");
    assert!(
        r.max_segment <= MAX_TICKS,
        "{what}: segment of {:.4} s",
        secs(r.max_segment)
    );
}

/// R2.3 case (a): periodic keyframes every 2 s, each moved by -1, 0 or +1 frame (cycling in the three phases, the two
/// alternating patterns and the constant -1 / +1 shifts), at 10, 15, 30 and 60 fps: never `segment_too_long`, every
/// completed segment <= 4 s.
#[test]
fn r2_3_case_a_periodic_2s_keyframes_with_one_frame_jitter_never_segment_too_long() {
    for fps in FPS {
        let mut max = 0;
        let patterns: Vec<(String, Jitter)> = vec![
            ("cycle0".into(), Box::new(|k| (k % 3) - 1)),
            ("cycle1".into(), Box::new(|k| ((k + 1) % 3) - 1)),
            ("cycle2".into(), Box::new(|k| ((k + 2) % 3) - 1)),
            (
                "alt-+".into(),
                Box::new(|k| if k % 2 == 0 { 1 } else { -1 }),
            ),
            (
                "alt+-".into(),
                Box::new(|k| if k % 2 == 0 { -1 } else { 1 }),
            ),
            ("all-1".into(), Box::new(|_| -1)),
            ("all+1".into(), Box::new(|_| 1)),
        ];
        for (name, j) in &patterns {
            let r = run(
                fps,
                PROFILE_SEG_MS,
                PART_MS,
                &periodic_keys(fps, j.as_ref()),
                &[],
            );
            check(&r, &format!("a {fps} fps {name}"));
            max = max.max(r.max_segment);
        }
        println!("case a: {fps} fps max segment {:.4} s", secs(max));
    }
}

/// R2.3 case (b): one extra keyframe at every frame position x (0 < x < 2 s) of a GOP, variant (i) the regular 2 s period
/// continues and variant (ii) the GOP restarts at x, at 10, 15, 30 and 60 fps: never `segment_too_long`.
#[test]
fn r2_3_case_b_extra_keyframe_at_every_position_never_segment_too_long() {
    for fps in FPS {
        let (mut max_i, mut max_ii) = (0, 0);
        for x in 1..gop_frames(fps) {
            let r = run(
                fps,
                PROFILE_SEG_MS,
                PART_MS,
                &extra_key_keys(fps, x, false),
                &[],
            );
            check(&r, &format!("b(i) {fps} fps x={x}"));
            max_i = max_i.max(r.max_segment);
            let r = run(
                fps,
                PROFILE_SEG_MS,
                PART_MS,
                &extra_key_keys(fps, x, true),
                &[],
            );
            check(&r, &format!("b(ii) {fps} fps x={x}"));
            max_ii = max_ii.max(r.max_segment);
        }
        println!(
            "case b: {fps} fps max segment (i) {:.4} s, (ii) {:.4} s",
            secs(max_i),
            secs(max_ii)
        );
    }
}

/// R2.3 case (c), alone: a forward DTS step of 900 ms (all following frames shifted) at every frame position of a GOP
/// (regular 2 s keyframes), at 10, 15, 30 and 60 fps: never `segment_too_long`.
#[test]
fn r2_3_case_c_forward_900ms_step_at_every_gop_position_never_segment_too_long() {
    for fps in FPS {
        let g = gop_frames(fps);
        let mut max = 0;
        for p in 0..g {
            let keys = periodic_keys(fps, &|_| 0);
            let r = run(
                fps,
                PROFILE_SEG_MS,
                PART_MS,
                &keys,
                &[(EVENT_GOP * g + p, STEP_TICKS)],
            );
            check(&r, &format!("c {fps} fps step at {p}"));
            max = max.max(r.max_segment);
        }
        println!("case c: {fps} fps max segment {:.4} s", secs(max));
    }
}

/// R2.3 case (c) combined with (b)(ii): the extra keyframe at the worst x (the largest position that does not cut,
/// x < 1000 ms - half a frame) with a GOP restart, plus a 900 ms forward step at every frame position from the start of
/// that segment to the keyframe that ends it (so after x, and also before it): never `segment_too_long`.
#[test]
fn r2_3_case_c_step_combined_with_case_b_ii_at_the_worst_x_never_segment_too_long() {
    for fps in FPS {
        let g = gop_frames(fps);
        let x = worst_x(fps, PROFILE_SEG_MS);
        let mut max = 0;
        let keys = extra_key_keys(fps, x, true);
        for p in (EVENT_GOP * g + 1)..=(EVENT_GOP * g + x + g) {
            let r = run(fps, PROFILE_SEG_MS, PART_MS, &keys, &[(p, STEP_TICKS)]);
            check(&r, &format!("b(ii)+c {fps} fps x={x} step at {p}"));
            max = max.max(r.max_segment);
        }
        println!(
            "case b(ii)+c: {fps} fps worst x={x} ({:.1} ms) max segment {:.4} s",
            (x * frame_ticks(fps)) as f64 / 90.0,
            secs(max)
        );
    }
}

/// R2.3 case (d) as specified: case (b)(ii) with `segmentTargetMs` 2000 and TD 4. The expected `segment_too_long` does NOT
/// occur: with a 2 s GOP every position x < 2 s is below the cut threshold (2000 ms - f/2), so the extra keyframe never
/// cuts and the restarted GOP's next keyframe at x + 2 s cuts at <= 4 s - f. This test documents that: no x fails and the
/// longest segment is exactly 4 s - f. The working negative controls are `..._d2_...` and `..._d3_...`.
#[test]
fn r2_3_case_d_literal_b_ii_with_segment_target_2000_does_not_fail() {
    for fps in FPS {
        let mut max = 0;
        for x in 1..gop_frames(fps) {
            let r = run(fps, 2000, PART_MS, &extra_key_keys(fps, x, true), &[]);
            assert_eq!(r.too_long, None, "{fps} fps x={x}");
            max = max.max(r.max_segment);
        }
        println!(
            "case d (literal b(ii), seg 2000): {fps} fps no failing x, max segment {:.4} s",
            secs(max)
        );
        assert_eq!(max, 2 * 90_000 + 2 * 90_000 - frame_ticks(fps));
    }
}

/// R2.3 case (d2), negative control for case (a): the periodic 2 s keyframes with the alternating -1 / +1 frame jitter
/// with `segmentTargetMs` 2000 (and TD 4) give `segment_too_long` at every frame rate (a keyframe one frame early does
/// not cut, the next one one frame late ends a segment of 4 s + 2 frames), while the profile (1000) does not.
#[test]
fn r2_3_case_d2_negative_control_case_a_with_segment_target_2000_fails() {
    let alt = |k: i64| if k % 2 == 0 { 1 } else { -1 };
    for fps in FPS {
        let keys = periodic_keys(fps, &alt);
        let r = run(fps, 2000, PART_MS, &keys, &[]);
        println!(
            "case d2: {fps} fps seg 2000 fails at frame {:?}",
            r.too_long
        );
        assert!(r.too_long.is_some(), "{fps} fps");
        check(
            &run(fps, PROFILE_SEG_MS, PART_MS, &keys, &[]),
            "profile control",
        );
    }
}

/// `extra_key_keys(.., restart = true)` with every keyframe after the extra one (the restarted GOP's) moved by `jitter`
/// frames (the extra keyframe itself stays at the worst x).
fn restarted_keys_jittered(fps: i64, x: i64, jitter: i64) -> Vec<bool> {
    let mut keys = extra_key_keys(fps, x, true);
    if jitter != 0 {
        let at = (EVENT_GOP * gop_frames(fps) + x) as usize;
        let later: Vec<usize> = (at + 1..keys.len()).filter(|&p| keys[p]).collect();
        for &p in &later {
            keys[p] = false;
        }
        for p in later {
            if let Some(k) = keys.get_mut((p as i64 + jitter) as usize) {
                *k = true;
            }
        }
    }
    keys
}

/// Extra shift (ticks) that makes the whole frame-to-frame delta of the step frame `delta_ms` (shift = delta - frame).
fn shift_for_delta(fps: i64, delta_ms: i64) -> i64 {
    delta_ms * TICKS_PER_MS - frame_ticks(fps)
}

/// Case b(ii) at the worst x with one forward step of `shift` extra ticks at every frame position from the start of the
/// segment containing x (the keyframe at the event GOP start) through the keyframe that ends it (position x + GOP + jitter).
/// Returns the longest completed segment over all positions and the failing positions.
fn step_sweep(fps: i64, part_ms: i64, shift: i64, jitter: i64) -> (i64, Vec<i64>) {
    let g = gop_frames(fps);
    let x = worst_x(fps, PROFILE_SEG_MS);
    let keys = restarted_keys_jittered(fps, x, jitter);
    let (mut max, mut failing) = (0, Vec::new());
    for p in (EVENT_GOP * g + 1)..=(EVENT_GOP * g + x + g + jitter) {
        let r = run(fps, PROFILE_SEG_MS, part_ms, &keys, &[(p, shift)]);
        if r.too_long.is_some() {
            failing.push(p);
        } else {
            assert!(
                r.segments > 0,
                "{fps} fps step at {p}: no completed segment"
            );
            max = max.max(r.max_segment);
        }
    }
    (max, failing)
}

/// R2.3 case (c) combined with (b)(ii) at the worst x, with the step sizes that matter for the scheduler's frame-duration
/// rule (a frame-to-frame gap <= partTargetMs counts as the frame duration, so a step with a delta <= 500 ms can lengthen
/// the worst segment by about twice its size): at every frame position from the segment start through the ending keyframe,
/// (i) an extra shift of 900 ms (delta > 500: falls back to the last duration), (ii) an extra shift such that the
/// frame-to-frame delta is exactly 500 ms, (iii) both again with the restarted GOP's keyframes moved by +1 frame.
/// Never `segment_too_long`, every segment <= 4 s; the maxima are printed.
#[test]
fn r2_3_case_c_step_sizes_incl_part_target_delta_with_b_ii_worst_x_never_segment_too_long() {
    for fps in FPS {
        let x = worst_x(fps, PROFILE_SEG_MS);
        let variants: [(&str, i64, i64); 4] = [
            ("(i) 900 ms shift", STEP_TICKS, 0),
            ("(ii) 500 ms delta", shift_for_delta(fps, PART_MS), 0),
            ("(iii) 900 ms shift, keys +1", STEP_TICKS, 1),
            (
                "(iii) 500 ms delta, keys +1",
                shift_for_delta(fps, PART_MS),
                1,
            ),
        ];
        for (name, shift, jitter) in variants {
            let (max, failing) = step_sweep(fps, PART_MS, shift, jitter);
            println!(
                "case b(ii)+c {name}: {fps} fps worst x={x} max segment {:.4} s, failing positions {failing:?}",
                secs(max)
            );
            assert!(
                failing.is_empty(),
                "{name} {fps} fps: segment_too_long at {failing:?}"
            );
            assert!(
                max <= MAX_TICKS,
                "{name} {fps} fps: segment of {:.4} s",
                secs(max)
            );
        }
    }
}

/// Negative control for the test above: with partTargetMs 600 (instead of 500) a step whose frame-to-frame delta is exactly
/// 600 ms counts as the frame duration and gives `segment_too_long` for at least one position (case b(ii), worst x) at 30
/// and 60 fps; at 10 and 15 fps no position fails (the frame-rate-dependent margin: the worst segment stays <= 4 s), which
/// is asserted too. Shows the profile must keep partTargetMs at 500.
#[test]
fn r2_3_case_c_negative_control_part_target_600_with_600ms_delta_fails() {
    let mut results = Vec::new();
    for fps in FPS {
        let (_, failing) = step_sweep(fps, 600, shift_for_delta(fps, 600), 0);
        println!(
            "case b(ii)+c, partTargetMs 600, 600 ms delta: {fps} fps failing positions {failing:?}"
        );
        results.push((fps, failing));
    }
    // Observed, not weakened silently: the worst non-closing frame (the one before the ending keyframe, step on it) checks
    // since_segment + 600 ms against 4 s: 3.9 s at 10 fps and exactly 4.0 s (not greater) at 15 fps, so those do not fail;
    // at 30 and 60 fps it exceeds 4 s (the failing positions are printed).
    for (fps, failing) in &results {
        assert_eq!(!failing.is_empty(), *fps >= 30, "{fps} fps: {results:?}");
    }
}

/// The 900 ms step right after the extra keyframe at x.
fn step_after(g: i64, x: i64) -> [(i64, i64); 1] {
    [(EVENT_GOP * g + x + 1, STEP_TICKS)]
}

/// R2.3 case (d3), negative control for (b)(ii) + (c): the extra keyframe at x with a GOP restart plus a 900 ms forward
/// step right after x, with `segmentTargetMs` 2000 (and TD 4), gives `segment_too_long` for at least one x
/// at every frame rate (the list of failing x is printed); with the profile (1000) no x fails.
#[test]
fn r2_3_case_d3_negative_control_b_ii_with_step_and_segment_target_2000_fails_for_some_x() {
    for fps in FPS {
        let g = gop_frames(fps);
        let failing: Vec<i64> = (1..g)
            .filter(|&x| {
                run(
                    fps,
                    2000,
                    PART_MS,
                    &extra_key_keys(fps, x, true),
                    &step_after(g, x),
                )
                .too_long
                .is_some()
            })
            .collect();
        println!("case d3: {fps} fps seg 2000 failing x: {failing:?}");
        assert!(!failing.is_empty(), "{fps} fps");
        for x in 1..g {
            check(
                &run(
                    fps,
                    PROFILE_SEG_MS,
                    PART_MS,
                    &extra_key_keys(fps, x, true),
                    &step_after(g, x),
                ),
                "profile control",
            );
        }
    }
}

// ---------------------------------------------------------------- pipeline level

/// The profile: partTargetMs 500 (default), segmentTargetMs 1000, maxSegmentDurationSec 4, others default.
fn profile_hls() -> HlsConfig {
    HlsConfig {
        part_target_ms: 500,
        segment_target_ms: 1000,
        max_segment_duration_sec: 4,
        extra_window_segments: 0,
        hold_timeout_ms: None,
        retention_ms: 60000,
    }
}

struct Cfgs {
    vcfg: Bytes,
    acfg: Bytes,
}

fn cfgs() -> &'static Cfgs {
    static FX: OnceLock<Cfgs> = OnceLock::new();
    FX.get_or_init(|| {
        let dir = scratch_dir("gop2s-profile");
        ffmpeg_flv(&dir.join("a.flv"), "320x240", "30", 44100, 1, 30, None);
        let a: Vec<FlvTag> = read_flv(&dir.join("a.flv"));
        let cfg = |kind: u8| -> Bytes {
            a.iter()
                .find(|x| x.kind == kind && x.body[1] == 0)
                .unwrap()
                .body
                .clone()
        };
        Cfgs {
            vcfg: cfg(9),
            acfg: cfg(8),
        }
    })
}

fn u32b(n: i64) -> [u8; 4] {
    (n as u32).to_be_bytes()
}

fn v_frame(key: bool, idx: i64) -> Bytes {
    let mut v = vec![
        if key { 0x17 } else { 0x27 },
        1,
        0,
        0,
        0,
        0,
        0,
        0,
        5,
        if key { 0x65 } else { 0x41 },
    ];
    v.extend_from_slice(&u32b(idx));
    Bytes::from(v)
}

fn a_frame(idx: i64) -> Bytes {
    let mut v = vec![0xaf, 0x01];
    v.extend_from_slice(&u32b(idx));
    Bytes::from(v)
}

struct Outcome {
    fails: Vec<String>,
    starts: usize,
    discontinuities: usize,
}

/// Profile pipeline (jump 900, tolerance default 100): 30 fps video (integer-ms RTMP times, keyframe every 60 frames) and
/// 44.1 kHz AAC for 12 s, RTMP base time 1234. At video frame `step_at` both tracks' timestamps jump so that the first frame
/// of each track after the step is `step_ms` after its predecessor (the whole frame-to-frame delta).
fn pipeline(step_at: i64, step_ms: i64) -> Outcome {
    let rec: Recorder = recorder();
    let wall = Rc::new(Cell::new(NOW));
    let mut d = pipeline_deps(&rec, profile_hls());
    let w = wall.clone();
    d.now = Some(Rc::new(move || w.get()));
    d.timestamp_jump_ms = Some(900);
    let sink: PipelineSink = create_media_pipeline_with(d, rec.ctl.clone());
    let c = cfgs();
    sink.on_video(0, c.vcfg.clone()).unwrap();
    sink.on_audio(0, c.acfg.clone()).unwrap();

    let v_t = |j: i64| (j * 1000) / 30;
    let a_t = |k: i64| ((k as f64 * 1024000.0) / 44100.0).floor() as i64;
    let step_time = v_t(step_at);
    let v_shift = step_ms - (v_t(step_at) - v_t(step_at - 1));
    let a_first = (0..).find(|&k| a_t(k) >= step_time).unwrap();
    let a_shift = step_ms - (a_t(a_first) - a_t(a_first - 1));
    let end = 12_000;

    struct F {
        t: i64,
        video: bool,
        i: i64,
    }
    let mut frames: Vec<F> = Vec::new();
    let mut j = 0;
    while v_t(j) < end {
        frames.push(F {
            t: v_t(j),
            video: true,
            i: j,
        });
        j += 1;
    }
    let mut k = 0;
    while a_t(k) < end {
        frames.push(F {
            t: a_t(k),
            video: false,
            i: k,
        });
        k += 1;
    }
    frames.sort_by(|x, y| x.t.cmp(&y.t).then(y.video.cmp(&x.video)));
    for f in &frames {
        if f.video {
            let shift = if f.i >= step_at { v_shift } else { 0 };
            let raw = (1234 + f.t + shift) as u32;
            sink.on_video(raw, v_frame(f.i % 60 == 0, f.i)).unwrap();
        } else {
            let shift = if f.i >= a_first { a_shift } else { 0 };
            let raw = (1234 + f.t + shift) as u32;
            sink.on_audio(raw, a_frame(f.i)).unwrap();
        }
    }
    sink.close(CloseReason::Unpublished);
    let starts = rec.segment_starts();
    Outcome {
        fails: rec.fails(),
        starts: starts.len(),
        discontinuities: starts.iter().filter(|s| s.discontinuity).count(),
    }
}

/// Video frame positions of the step: on a keyframe (4 s), just after it, mid-GOP (5 s) and the last frame before a keyframe.
const STEP_POSITIONS: [i64; 4] = [120, 121, 150, 179];

/// R2.3 pipeline case: with the profile (TD 4, segmentTargetMs 1000, partTargetMs 500, timestampJumpMs 900) a 30 fps stream
/// with 2 s keyframes and a forward RTMP timestamp step of 900 ms (frame-to-frame delta of both tracks) has no failure and
/// no discontinuity (the timeline keeps the step as a gap inside the segment).
#[test]
fn r2_3_pipeline_900ms_forward_step_has_no_failure_and_no_discontinuity() {
    for at in STEP_POSITIONS {
        let o = pipeline(at, 900);
        assert_eq!(o.fails, Vec::<String>::new(), "step at frame {at}");
        assert_eq!(o.discontinuities, 0, "step at frame {at}");
        assert!(o.starts >= 4, "step at frame {at}: {} segments", o.starts);
    }
}

/// R2.3 pipeline case: the same stream with a step of 901 ms has exactly one discontinuity and no failure.
#[test]
fn r2_3_pipeline_901ms_forward_step_has_exactly_one_discontinuity_and_no_failure() {
    for at in STEP_POSITIONS {
        let o = pipeline(at, 901);
        assert_eq!(o.fails, Vec::<String>::new(), "step at frame {at}");
        assert_eq!(o.discontinuities, 1, "step at frame {at}");
        assert!(o.starts >= 4, "step at frame {at}: {} segments", o.starts);
    }
}

// ---------------------------------------------------------------- config

/// R2.3 config case: `config.example.json` with `hls.maxSegmentDurationSec` 4, `hls.segmentTargetMs` 1000 and
/// `rtmp.timestampJumpMs` 900 loads through `load_config` without problems, and the loaded values are those three.
#[test]
fn r2_3_config_example_with_the_profile_keys_loads() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.json");
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v["hls"]["maxSegmentDurationSec"] = 4.into();
    v["hls"]["segmentTargetMs"] = 1000.into();
    v["rtmp"]["timestampJumpMs"] = 900.into();
    let tmp = scratch_dir("gop2s-profile").join("profile-config.json");
    std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    let cfg = load_config(tmp.to_str().unwrap()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(cfg.hls.max_segment_duration_sec, 4);
    assert_eq!(cfg.hls.segment_target_ms, 1000);
    assert_eq!(cfg.rtmp.timestamp_jump_ms, 900);
    // the other keys stay at the example's (default) values
    assert_eq!(cfg.hls.part_target_ms, 500);
    assert_eq!(cfg.rtmp.timestamp_tolerance_ms, 100);
}
