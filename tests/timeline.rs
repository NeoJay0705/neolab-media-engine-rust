//! RT: translation of `test/timeline.test.ts` of the Node engine (35 `it(` cases; the three `for (const cfg of VARIANTS)`
//! loops with templated `describe` / `it` titles are expanded into one test per row: 55 test functions).
//!
//! P6 V2: deterministic coverage of every Timeline branch. Each doc comment gives the exact Node title and its line in
//! `test/timeline.test.ts`; the Node `describe` title is the module path.

use neolab_media_engine::media::timeline::{
    Timeline, TimelineConfig, TimelineKind, TimelineResult, Track,
};

const WRAP: i64 = 1 << 32;
const VIDEO_STEP: i64 = 33;
const AUDIO_STEP: i64 = 23;
/// Allowed A/V alignment error per jump event (integer-ms rounding for constant-interval sources).
const ALIGN_TOL_MS: i64 = 2;

#[derive(Clone, Copy)]
struct Cfg {
    tolerance_ms: i64,
    jump_ms: i64,
    range_gap_ms: i64,
}

/// `VARIANTS` (test/timeline.test.ts:18-22); the names are the module names below.
const VARIANTS: [Cfg; 3] = [
    // "tol100 jump5000 gap500"
    Cfg {
        tolerance_ms: 100,
        jump_ms: 5000,
        range_gap_ms: 500,
    },
    // "tol100 jump1000 gap1000 (partTarget >= jump)"
    Cfg {
        tolerance_ms: 100,
        jump_ms: 1000,
        range_gap_ms: 1000,
    },
    // "tol100 jump5000 gap5000 (partTarget >= jump)"
    Cfg {
        tolerance_ms: 100,
        jump_ms: 5000,
        range_gap_ms: 5000,
    },
];

fn mk(c: &Cfg) -> Timeline {
    Timeline::new(TimelineConfig {
        tolerance_ms: c.tolerance_ms,
        jump_ms: c.jump_ms,
        range_gap_ms: c.range_gap_ms,
    })
}

fn default_cfg() -> TimelineConfig {
    TimelineConfig {
        tolerance_ms: 100,
        jump_ms: 5000,
        range_gap_ms: 500,
    }
}

struct Rec {
    track: Track,
    /// True (source) time in ms.
    t: i64,
    raw: u32,
    res: TimelineResult,
}

/// A track clock: raw = base + t, plus `delta` for every jump whose time is <= t.
#[derive(Clone, Default)]
struct Clock {
    base: i64,
    jumps: Vec<(i64, i64)>,
}

fn clock(base: i64, jumps: &[(i64, i64)]) -> Clock {
    Clock {
        base,
        jumps: jumps.to_vec(),
    }
}

fn raw_of(c: &Clock, t: i64) -> u32 {
    let mut v = c.base + t;
    for (at, delta) in &c.jumps {
        if t >= *at {
            v += delta;
        }
    }
    v.rem_euclid(WRAP) as u32
}

/// Frames of both tracks in source-time order (video every 33 ms from t=0, audio every 23 ms from t=7).
fn simulate(tl: &mut Timeline, video: &Clock, audio: &Clock, end_t: i64) -> Vec<Rec> {
    let mut frames: Vec<(Track, i64)> = Vec::new();
    let mut t = 0;
    while t < end_t {
        frames.push((Track::Video, t));
        t += VIDEO_STEP;
    }
    let mut t = 7;
    while t < end_t {
        frames.push((Track::Audio, t));
        t += AUDIO_STEP;
    }
    frames.sort_by_key(|f| f.1);
    frames
        .into_iter()
        .map(|(track, t)| {
            let raw = raw_of(if track == Track::Video { video } else { audio }, t);
            Rec {
                track,
                t,
                raw,
                res: tl.map(track, raw),
            }
        })
        .collect()
}

fn of(recs: &[Rec], track: Track) -> Vec<&Rec> {
    recs.iter().filter(|r| r.track == track).collect()
}
fn jumps(recs: &[Rec]) -> Vec<&Rec> {
    recs.iter()
        .filter(|r| r.res.kind == TimelineKind::Jump)
        .collect()
}
fn is_jump(r: &Rec) -> bool {
    r.res.kind == TimelineKind::Jump
}

fn expect_monotonic_non_negative(recs: &[Rec]) {
    for track in [Track::Video, Track::Audio] {
        let mut last = -1;
        for r in of(recs, track) {
            assert!(r.res.out_ms >= 0);
            assert!(r.res.out_ms >= last);
            last = r.res.out_ms;
        }
    }
}

/// A/V alignment after an event: skew(frame) = outMs - t (constant while a track is on one clock). For every frame
/// from the first jump frame on the skew difference to the NEXT frame of the other track (which has already had the jump's
/// delta applied) equals the pre-event skew difference `pre_diff` (audio minus video) within ALIGN_TOL_MS per jump event
/// (constant-interval sources: only integer-ms rounding; D6 advances the other track by S - (lastOut + step)).
fn expect_aligned(recs: &[Rec], _from_t: i64, pre_diff: i64, events: i64) {
    let first_jump = recs.iter().position(is_jump).expect("a jump");
    let skew = |r: &Rec| r.res.out_ms - r.t;
    let mut checked = 0;
    for (i, a) in recs.iter().enumerate() {
        if i < first_jump {
            continue;
        }
        let Some(bi) = recs
            .iter()
            .enumerate()
            .position(|(j, r)| j > i && r.track != a.track)
        else {
            continue;
        };
        let b = &recs[bi];
        // a further jump between a and b changes the skew of a's track only after b: not comparable
        if recs[i + 1..=bi].iter().any(is_jump) {
            continue;
        }
        let diff = if a.track == Track::Audio {
            skew(a) - skew(b)
        } else {
            skew(b) - skew(a)
        };
        assert!(
            (diff - pre_diff).abs() <= ALIGN_TOL_MS * events,
            "t={} {:?}",
            a.t,
            a.track
        );
        checked += 1;
    }
    assert!(checked > 10);
}

const T: i64 = 3000; // event time (source ms)
const END: i64 = 7000;
const BASE: i64 = 5000;

fn ok(out_ms: i64, shift_ms: i64) -> TimelineResult {
    TimelineResult {
        kind: TimelineKind::Ok,
        out_ms,
        shift_ms,
    }
}
fn jump_res(out_ms: i64) -> TimelineResult {
    TimelineResult {
        kind: TimelineKind::Jump,
        out_ms,
        shift_ms: 0,
    }
}

// ---- describe("Timeline walk-throughs (V2)") ----

fn walk_1(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T, 60000)]),
        &clock(BASE, &[(T + 60, 60000)]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 1);
    assert_eq!(jumps(&recs)[0].track, Track::Video);
    // old-clock audio frames really were interleaved
    let old = of(&recs, Track::Audio)
        .into_iter()
        .filter(|r| r.t >= T && r.t < T + 60)
        .count();
    assert!(old >= 2);
    assert!(old <= 3);
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 0, 1);
}

fn walk_2(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T + 70, 60000)]),
        &clock(BASE, &[(T, 60000)]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 1);
    assert_eq!(jumps(&recs)[0].track, Track::Audio);
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 0, 1);
}

fn walk_3(cfg: &Cfg) {
    let back = -(BASE + T); // new raw clock = t - T: starts at 0
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T, back)]),
        &clock(BASE, &[(T + 60, back)]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 1);
    assert_eq!(jumps(&recs)[0].track, Track::Video);
    let first = of(&recs, Track::Video)
        .into_iter()
        .find(|r| r.t >= T)
        .unwrap();
    assert!(i64::from(first.raw) < VIDEO_STEP);
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 0, 1);
}

fn walk_4(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T, 60000)]),
        &clock(BASE, &[]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 1);
    assert_eq!(jumps(&recs)[0].track, Track::Video);
    assert!(
        of(&recs, Track::Audio)
            .iter()
            .all(|r| r.res.kind == TimelineKind::Ok)
    );
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 0, 1);
    // new range starts at max(lastOut) + gap
    let before = recs
        .iter()
        .filter(|r| r.t < T)
        .map(|r| r.res.out_ms)
        .max()
        .unwrap();
    assert_eq!(jumps(&recs)[0].res.out_ms, before + cfg.range_gap_ms);
}

fn walk_5(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[]),
        &clock(BASE, &[(T, 60000)]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 1);
    assert_eq!(jumps(&recs)[0].track, Track::Audio);
    assert!(
        of(&recs, Track::Video)
            .iter()
            .all(|r| r.res.kind == TimelineKind::Ok)
    );
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 0, 1);
}

fn walk_7a(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T, 60000), (T + 200, 60000)]),
        &clock(BASE, &[]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 2);
    assert!(jumps(&recs).iter().all(|r| r.track == Track::Video));
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 0, 2);
}

fn walk_7b(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T, 60000), (T + 200, 60000)]),
        &clock(BASE, &[(T + 260, 120000)]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 2);
    assert!(jumps(&recs).iter().all(|r| r.track == Track::Video));
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 0, 2);
}

fn walk_8(cfg: &Cfg) {
    // each on a video frame (33 ms interval)
    let at: Vec<i64> = [3000, 3500, 4000, 4500, 5000]
        .iter()
        .map(|x| x - (x % VIDEO_STEP))
        .collect();
    let jump_list: Vec<(i64, i64)> = at.iter().map(|x| (*x, 60000)).collect();
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &jump_list),
        &clock(BASE, &[]),
        8000,
    );
    assert_eq!(jumps(&recs).len(), 5);
    assert!(jumps(&recs).iter().all(|r| r.track == Track::Video));
    assert!(
        of(&recs, Track::Audio)
            .iter()
            .all(|r| r.res.kind == TimelineKind::Ok)
    );
    expect_monotonic_non_negative(&recs);
    let skew = |r: &Rec| r.res.out_ms - r.t;
    // audio-minus-video skew, measured on the audio frame and the next video frame
    let diff_at = |from: i64, to: i64| -> Vec<i64> {
        let mut out = Vec::new();
        for (i, r) in recs.iter().enumerate() {
            if r.track != Track::Audio || r.t < from || r.t >= to {
                continue;
            }
            let vi = recs[i + 1..]
                .iter()
                .position(|x| x.track == Track::Video)
                .map(|p| p + i + 1);
            if let Some(vi) = vi {
                if !recs[i + 1..=vi].iter().any(is_jump) {
                    out.push(skew(r) - skew(&recs[vi]));
                }
            }
        }
        out
    };
    let pre = diff_at(1000, 2900);
    assert!(!pre.is_empty() && pre.iter().all(|d| *d == pre[0])); // constant before any jump
    let post = diff_at(at[4] + 100, 8000);
    assert!(post.len() > 10);
    for d in post {
        assert!((d - pre[0]).abs() <= ALIGN_TOL_MS);
    }
}

fn walk_6(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T, 5100)]),
        &clock(BASE + 200, &[]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 1);
    assert_eq!(jumps(&recs)[0].track, Track::Video);
    assert!(
        of(&recs, Track::Audio)
            .iter()
            .all(|r| r.res.kind == TimelineKind::Ok)
    );
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 200, 1);
}

fn walk_6b(cfg: &Cfg) {
    let recs = simulate(
        &mut mk(cfg),
        &clock(BASE, &[(T, 5100)]),
        &clock(BASE + 200, &[(T + 60, 5100)]),
        END,
    );
    assert_eq!(jumps(&recs).len(), 1);
    expect_monotonic_non_negative(&recs);
    expect_aligned(&recs, T, 200, 1);
}

/// The eight `it` cases of `describe(cfg.name)` (test/timeline.test.ts:102-218) for `VARIANTS[$idx]`.
macro_rules! walk_cases {
    ($idx:expr) => {
        /// "(1) both tracks jump +60 s, video first, 2-3 old-clock audio frames interleaved" (test/timeline.test.ts:103)
        #[test]
        fn case_1_both_tracks_jump_60_s_video_first_2_3_old_clock_audio_frames_interleaved() {
            super::walk_1(&super::VARIANTS[$idx]);
        }

        /// "(2) both tracks jump +60 s, audio first" (test/timeline.test.ts:118)
        #[test]
        fn case_2_both_tracks_jump_60_s_audio_first() {
            super::walk_2(&super::VARIANTS[$idx]);
        }

        /// "(3) both tracks jump back to 0, video first, old-clock audio interleaved" (test/timeline.test.ts:129)
        #[test]
        fn case_3_both_tracks_jump_back_to_0_video_first_old_clock_audio_interleaved() {
            super::walk_3(&super::VARIANTS[$idx]);
        }

        /// "(4) only video jumps: audio continues advanced by the delta" (test/timeline.test.ts:142)
        #[test]
        fn case_4_only_video_jumps_audio_continues_advanced_by_the_delta() {
            super::walk_4(&super::VARIANTS[$idx]);
        }

        /// "(5) only audio jumps: video continues advanced by the delta" (test/timeline.test.ts:157)
        #[test]
        fn case_5_only_audio_jumps_video_continues_advanced_by_the_delta() {
            super::walk_5(&super::VARIANTS[$idx]);
        }

        /// "(7a) a second video jump before audio shows the first; audio keeps its own clock" (test/timeline.test.ts:169)
        #[test]
        fn case_7a_a_second_video_jump_before_audio_shows_the_first_audio_keeps_its_own_clock() {
            super::walk_7a(&super::VARIANTS[$idx]);
        }

        /// "(7b) a second video jump before audio shows the first; audio then shows the second" (test/timeline.test.ts:180)
        #[test]
        fn case_7b_a_second_video_jump_before_audio_shows_the_first_audio_then_shows_the_second() {
            super::walk_7b(&super::VARIANTS[$idx]);
        }

        /// "(8) 30 fps video-only jump repeated 5 times: audio-minus-video skew after the 5th jump equals the pre-jump skew (no accumulation)" (test/timeline.test.ts:191)
        #[test]
        fn case_8_30_fps_video_only_jump_repeated_5_times_audio_minus_video_skew_after_the_5th_jump_equals_the_pre_jump_skew_no_accumulation()
         {
            super::walk_8(&super::VARIANTS[$idx]);
        }
    };
}

/// `describe("tol100 jump5000 gap500")`
mod walk_through_tol100_jump5000_gap500 {
    walk_cases!(0);
}
/// `describe("tol100 jump1000 gap1000 (partTarget >= jump)")`
mod walk_through_tol100_jump1000_gap1000_part_target_ge_jump {
    walk_cases!(1);
}
/// `describe("tol100 jump5000 gap5000 (partTarget >= jump)")`
mod walk_through_tol100_jump5000_gap5000_part_target_ge_jump {
    walk_cases!(2);
}

/// The two `it` cases of `describe(`${cfg.name}, audio 200 ms ahead`)` (test/timeline.test.ts:222-244) for `VARIANTS[$idx]`
/// (the loop runs over the variants with `jumpMs === 5000`: indices 0 and 2).
macro_rules! ahead_cases {
    ($idx:expr) => {
        /// "(6) video jumps 5.1 s while audio is 200 ms ahead in the same range: still a jump" (test/timeline.test.ts:223)
        #[test]
        fn case_6_video_jumps_5_1_s_while_audio_is_200_ms_ahead_in_the_same_range_still_a_jump() {
            super::walk_6(&super::VARIANTS[$idx]);
        }

        /// "(6b) same, and audio then shows the same 5.1 s jump (one source clock): still one jump" (test/timeline.test.ts:235)
        #[test]
        fn case_6b_same_and_audio_then_shows_the_same_5_1_s_jump_one_source_clock_still_one_jump() {
            super::walk_6b(&super::VARIANTS[$idx]);
        }
    };
}

/// `describe("tol100 jump5000 gap500, audio 200 ms ahead")`
mod walk_through_tol100_jump5000_gap500_audio_200_ms_ahead {
    ahead_cases!(0);
}
/// `describe("tol100 jump5000 gap5000 (partTarget >= jump), audio 200 ms ahead")`
mod walk_through_tol100_jump5000_gap5000_part_target_ge_jump_audio_200_ms_ahead {
    ahead_cases!(2);
}

// ---- describe("Timeline wrap (V2, R3.14)") ----

/// "a single track continues across 2^32 without a jump" (test/timeline.test.ts:249)
#[test]
fn a_single_track_continues_across_2_32_without_a_jump() {
    let mut tl = Timeline::new(default_cfg());
    let mut outs: Vec<i64> = Vec::new();
    for i in 0..400 {
        let r = tl.map(Track::Video, ((WRAP - 5000 + i * VIDEO_STEP) % WRAP) as u32);
        assert_eq!(r.kind, TimelineKind::Ok);
        outs.push(r.out_ms);
    }
    assert_eq!(outs[0], WRAP - 5000);
    for i in 1..outs.len() {
        assert_eq!(outs[i] - outs[i - 1], VIDEO_STEP);
    }
    assert!(*outs.last().unwrap() > WRAP);
}

fn wrap_both_tracks(cfg: &Cfg) {
    let b = WRAP - 5000;
    let recs = simulate(&mut mk(cfg), &clock(b, &[]), &clock(b, &[]), 9000);
    assert_eq!(jumps(&recs).len(), 0);
    assert!(recs.iter().all(|r| r.res.shift_ms == 0));
    expect_monotonic_non_negative(&recs);
    // out = true time + 2^32 - 5000 for both tracks (shared offset, no rebasing)
    for r in &recs {
        assert_eq!(r.res.out_ms, WRAP - 5000 + r.t);
    }
    assert!(recs.iter().any(|r| r.res.out_ms > WRAP));
}

/// "both tracks starting near 2^32 - 5000 stay continuous across the wrap (${cfg.name})" (test/timeline.test.ts:263), row `tol100 jump5000 gap500`
#[test]
fn both_tracks_starting_near_2_32_5000_stay_continuous_across_the_wrap_tol100_jump5000_gap500() {
    wrap_both_tracks(&VARIANTS[0]);
}

/// "both tracks starting near 2^32 - 5000 stay continuous across the wrap (${cfg.name})" (test/timeline.test.ts:263), row `tol100 jump1000 gap1000 (partTarget >= jump)`
#[test]
fn both_tracks_starting_near_2_32_5000_stay_continuous_across_the_wrap_tol100_jump1000_gap1000_part_target_ge_jump()
 {
    wrap_both_tracks(&VARIANTS[1]);
}

/// "both tracks starting near 2^32 - 5000 stay continuous across the wrap (${cfg.name})" (test/timeline.test.ts:263), row `tol100 jump5000 gap5000 (partTarget >= jump)`
#[test]
fn both_tracks_starting_near_2_32_5000_stay_continuous_across_the_wrap_tol100_jump5000_gap5000_part_target_ge_jump()
 {
    wrap_both_tracks(&VARIANTS[2]);
}

/// "a wrapping timestamp with a small backward step on top is still a small step" (test/timeline.test.ts:274)
#[test]
fn a_wrapping_timestamp_with_a_small_backward_step_on_top_is_still_a_small_step() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, (WRAP - 10) as u32);
    let r = tl.map(Track::Video, 5); // +15 ms across the wrap
    assert_eq!(r, ok(WRAP + 5, 0));
    let s = tl.map(Track::Video, 0); // -5 ms
    assert_eq!(s, ok(WRAP + 6, 6));
}

// ---- describe("Timeline small steps (V2, R3.12)") ----

fn mk_default() -> Timeline {
    Timeline::new(default_cfg())
}

/// "small video step -> out = lastOut + 1 with shiftMs keeping the PTS" (test/timeline.test.ts:287)
#[test]
fn small_video_step_out_last_out_1_with_shift_ms_keeping_the_pts() {
    let mut tl = mk_default();
    assert_eq!(tl.map(Track::Video, 1000), ok(1000, 0));
    assert_eq!(tl.map(Track::Video, 1033), ok(1033, 0));
    assert_eq!(tl.map(Track::Video, 1016), ok(1034, 18));
    // the next frame continues from its own raw timestamp
    assert_eq!(tl.map(Track::Video, 1050), ok(1050, 0));
}

/// "equal video timestamp -> lastOut + 1, shiftMs 1" (test/timeline.test.ts:296)
#[test]
fn equal_video_timestamp_last_out_1_shift_ms_1() {
    let mut tl = mk_default();
    tl.map(Track::Video, 2000);
    assert_eq!(tl.map(Track::Video, 2000), ok(2001, 1));
}

/// "small audio step is clamped to lastOut and reported" (test/timeline.test.ts:302)
#[test]
fn small_audio_step_is_clamped_to_last_out_and_reported() {
    let mut tl = mk_default();
    tl.map(Track::Audio, 1000);
    tl.map(Track::Audio, 1023);
    assert_eq!(tl.map(Track::Audio, 1003), ok(1023, 20));
    assert_eq!(tl.map(Track::Audio, 1046), ok(1046, 0));
}

/// "small audio step just after a start near 0 is never negative" (test/timeline.test.ts:310)
#[test]
fn small_audio_step_just_after_a_start_near_0_is_never_negative() {
    let mut tl = mk_default();
    assert_eq!(tl.map(Track::Audio, 5).out_ms, 5);
    let r = tl.map(Track::Audio, 0);
    assert_eq!(r, ok(5, 5));
    // video start near 0 as well
    let mut v = mk_default();
    v.map(Track::Video, 3);
    assert_eq!(v.map(Track::Video, 0), ok(4, 4));
}

/// "audio starting at 0 while video is at 10: shared offset, output 0 (not negative)" (test/timeline.test.ts:321)
#[test]
fn audio_starting_at_0_while_video_is_at_10_shared_offset_output_0_not_negative() {
    let mut tl = mk_default();
    tl.map(Track::Video, 10);
    assert_eq!(tl.map(Track::Audio, 0), ok(0, 0));
    assert_eq!(tl.map(Track::Audio, 23).out_ms, 23);
}

/// "repeated small steps cannot walk backward: they end in a jump" (test/timeline.test.ts:328)
#[test]
fn repeated_small_steps_cannot_walk_backward_they_end_in_a_jump() {
    let mut tl = Timeline::new(TimelineConfig {
        tolerance_ms: 60,
        jump_ms: 5000,
        range_gap_ms: 500,
    });
    let mut outs: Vec<i64> = Vec::new();
    let mut kinds: Vec<TimelineKind> = Vec::new();
    for raw in [1000, 960, 920, 880, 840] {
        let r = tl.map(Track::Video, raw);
        outs.push(r.out_ms);
        kinds.push(r.kind);
    }
    assert_eq!(kinds[1], TimelineKind::Ok);
    assert_eq!(kinds[2], TimelineKind::Jump); // d = 920 - 1001 = -81 < -60
    for i in 1..outs.len() {
        assert!(outs[i] >= outs[i - 1]);
    }
}

/// "repeated audio steps back: clamped while within tolerance of lastOut, then a jump" (test/timeline.test.ts:342)
#[test]
fn repeated_audio_steps_back_clamped_while_within_tolerance_of_last_out_then_a_jump() {
    let mut tl = Timeline::new(TimelineConfig {
        tolerance_ms: 60,
        jump_ms: 5000,
        range_gap_ms: 500,
    });
    tl.map(Track::Audio, 1000);
    assert_eq!(tl.map(Track::Audio, 950), ok(1000, 50));
    assert_eq!(tl.map(Track::Audio, 900).kind, TimelineKind::Jump); // 900 - 1000 = -100 < -60
}

/// "a backward step beyond the tolerance is a jump; within it is not" (test/timeline.test.ts:349)
#[test]
fn a_backward_step_beyond_the_tolerance_is_a_jump_within_it_is_not() {
    let mut tl = mk_default();
    tl.map(Track::Video, 10000);
    assert_eq!(tl.map(Track::Video, 9900).kind, TimelineKind::Ok); // exactly -tolerance
    let mut tl2 = mk_default();
    tl2.map(Track::Video, 10000);
    assert_eq!(tl2.map(Track::Video, 9899).kind, TimelineKind::Jump);
}

/// "a forward step up to jumpMs is normal, beyond it a jump" (test/timeline.test.ts:358)
#[test]
fn a_forward_step_up_to_jump_ms_is_normal_beyond_it_a_jump() {
    let mut tl = mk_default();
    tl.map(Track::Audio, 10000);
    assert_eq!(tl.map(Track::Audio, 15000).kind, TimelineKind::Ok);
    assert_eq!(tl.map(Track::Audio, 20001).kind, TimelineKind::Jump);
}

// ---- describe("Timeline jump rules (V2, R3.13)") ----

/// "forward jump: new start = max(lastOut over tracks) + gap; output never decreases" (test/timeline.test.ts:369)
#[test]
fn forward_jump_new_start_max_last_out_over_tracks_gap_output_never_decreases() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    tl.map(Track::Audio, 10150);
    let r = tl.map(Track::Video, 100000);
    assert_eq!(r, jump_res(10150 + 500));
    assert_eq!(tl.map(Track::Video, 100033), ok(10683, 0));
}

/// "backward jump: new start = max + gap" (test/timeline.test.ts:378)
#[test]
fn backward_jump_new_start_max_gap() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 50000);
    let r = tl.map(Track::Video, 100);
    assert_eq!(r, jump_res(50500));
    assert_eq!(tl.map(Track::Video, 133).out_ms, 50533);
}

/// "the other track is advanced by the delta (video jump, audio keeps its clock)" (test/timeline.test.ts:386)
#[test]
fn the_other_track_is_advanced_by_the_delta_video_jump_audio_keeps_its_clock() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    tl.map(Track::Audio, 10010);
    // video jumps: S = 10010 + 500; delta = S - 10000 = 510
    assert_eq!(tl.map(Track::Video, 70000), jump_res(10510));
    assert_eq!(tl.map(Track::Audio, 10033), ok(10033 + 510, 0));
    assert_eq!(tl.map(Track::Audio, 10056), ok(10056 + 510, 0));
}

/// "the other track adopts the new offset and range when it shows the same jump" (test/timeline.test.ts:396)
#[test]
fn the_other_track_adopts_the_new_offset_and_range_when_it_shows_the_same_jump() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    tl.map(Track::Audio, 10010);
    assert_eq!(tl.map(Track::Video, 70000).kind, TimelineKind::Jump);
    let a = tl.map(Track::Audio, 70010); // same source clock: audio 10 ms ahead of video, as before
    assert_eq!(a.kind, TimelineKind::Ok);
    assert_eq!(a.out_ms, 10510 + 10);
    assert_eq!(tl.map(Track::Video, 70033).out_ms, 10510 + 33);
}

/// "the retry is refused when the result would be far from the other track (new jump)" (test/timeline.test.ts:407)
#[test]
fn the_retry_is_refused_when_the_result_would_be_far_from_the_other_track_new_jump() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    tl.map(Track::Audio, 10010);
    tl.map(Track::Video, 70000); // jump 1
    assert_eq!(tl.map(Track::Audio, 200000).kind, TimelineKind::Jump); // matches neither clock
}

/// "a jump while the other track is ahead in the same range is still a jump (no retry in the same range)" (test/timeline.test.ts:415)
#[test]
fn a_jump_while_the_other_track_is_ahead_in_the_same_range_is_still_a_jump_no_retry_in_the_same_range()
 {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    tl.map(Track::Audio, 10200);
    assert_eq!(tl.map(Track::Video, 15100).kind, TimelineKind::Jump); // d = 5100 > 5000; audio is only 4900 behind the retry result
}

/// "the pending shift is excluded from the step check only once" (test/timeline.test.ts:422)
#[test]
fn the_pending_shift_is_excluded_from_the_step_check_only_once() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    tl.map(Track::Audio, 10000);
    tl.map(Track::Video, 70000); // jump: delta 500
    assert_eq!(tl.map(Track::Audio, 10023).kind, TimelineKind::Ok);
    // pendingShift is consumed: a real +1000 step in the audio clock is a normal step again (not hidden)
    let r = tl.map(Track::Audio, 11023);
    assert_eq!(r.kind, TimelineKind::Ok);
    assert_eq!(r.out_ms, 10023 + 500 + 1000);
}

/// "a track that never had a position is not advanced; it aligns by D7 when it starts" (test/timeline.test.ts:432)
#[test]
fn a_track_that_never_had_a_position_is_not_advanced_it_aligns_by_d7_when_it_starts() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    tl.map(Track::Video, 90000); // jump with no audio yet: S = 10500
    assert_eq!(tl.map(Track::Audio, 90010), ok(10510, 0));
}

// ---- describe("Timeline track start (V2, D7)") ----

/// "same clock, second track several hundred ms earlier -> shared offset" (test/timeline.test.ts:443)
#[test]
fn same_clock_second_track_several_hundred_ms_earlier_shared_offset() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 100000);
    assert_eq!(tl.map(Track::Audio, 99600), ok(99600, 0));
    assert_eq!(tl.map(Track::Video, 100033).out_ms, 100033);
    assert_eq!(tl.map(Track::Audio, 99623).out_ms, 99623);
}

/// "same clock, second track hundreds of ms later -> shared offset" (test/timeline.test.ts:451)
#[test]
fn same_clock_second_track_hundreds_of_ms_later_shared_offset() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Audio, 40000);
    assert_eq!(tl.map(Track::Video, 40700).out_ms, 40700);
}

/// "different start clocks are aligned by arrival" (test/timeline.test.ts:457)
#[test]
fn different_start_clocks_are_aligned_by_arrival() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 1000000);
    let a = tl.map(Track::Audio, 3);
    assert_eq!(a, ok(1000000, 0));
    assert_eq!(tl.map(Track::Audio, 26).out_ms, 1000023);
    assert_eq!(tl.map(Track::Video, 1000033).out_ms, 1000033);
}

/// "a first frame that would be negative with the shared offset is aligned by arrival" (test/timeline.test.ts:466)
#[test]
fn a_first_frame_that_would_be_negative_with_the_shared_offset_is_aligned_by_arrival() {
    let mut tl = Timeline::new(default_cfg());
    tl.map(Track::Video, 10000);
    let r = tl.map(Track::Video, 90000);
    assert_eq!(r.kind, TimelineKind::Jump);
    assert_eq!(r.out_ms, 10500); // video offset = -79500
    // audio raw 5 would map to -79495: arrival alignment instead, never negative
    assert_eq!(tl.map(Track::Audio, 5), ok(10500, 0));
}

/// "the first frame of the first track keeps its timestamp (offset 0)" (test/timeline.test.ts:474)
#[test]
fn the_first_frame_of_the_first_track_keeps_its_timestamp_offset_0() {
    assert_eq!(
        Timeline::new(default_cfg()).map(Track::Video, 123456),
        ok(123456, 0)
    );
}
