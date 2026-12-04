//! RT: translation of `test/cutter.test.ts` of the Node engine (14 `it` cases; the `for (const [name, fps, gop] of cases)`
//! loop with the templated title `${name}, 2 s GOP: …` is expanded into one test per row: 17 test functions).
//!
//! Golden-hash tracking (`goldenTrack`, `test/helpers/golden.ts`) is dropped by design (covered by the differential suite);
//! every other assertion is kept. Each doc comment gives the exact Node title and its line in `test/cutter.test.ts`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

use bytes::Bytes;
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::cutter::{
    BeginOptions, Boundary, Cutter, CutterConfig, CutterOutput, CutterPart, Hint, SegmentEnd,
    SegmentStart,
};
use neolab_media_engine::media::fmp4::{AudioSample, VideoSample};
use neolab_media_engine::media::js_round;
use neolab_media_engine::media::scheduler::{
    EndReason, Scheduler, SchedulerCommand, SchedulerConfig, SchedulerFrame,
};
use serde_json::Value;

const PART: i64 = 500 * 90;
const SEG: i64 = 2000 * 90;
const MAX: i64 = 12 * 90000;
const SEED_V1: u32 = 11;

#[derive(Clone, Debug)]
enum CEv {
    SegmentStart {
        #[allow(dead_code)]
        msn: u64,
        start_dts: i64,
    },
    Part(CutterPart),
    Hint {
        msn: u64,
        index: u32,
    },
    SegmentEnd(SegmentEnd),
}

#[derive(Default)]
struct Recorder {
    events: RefCell<Vec<CEv>>,
}

impl CutterOutput for Recorder {
    fn segment_start(&self, s: SegmentStart) {
        self.events.borrow_mut().push(CEv::SegmentStart {
            msn: s.msn,
            start_dts: s.start_dts,
        });
    }
    fn part(&self, p: CutterPart) {
        self.events.borrow_mut().push(CEv::Part(p));
    }
    fn hint(&self, h: Hint) {
        self.events.borrow_mut().push(CEv::Hint {
            msn: h.msn,
            index: h.index,
        });
    }
    fn segment_end(&self, s: SegmentEnd) {
        self.events.borrow_mut().push(CEv::SegmentEnd(s));
    }
}

/// P9 follow mode: the segment decisions are the Scheduler's, the Cutter follows them. This is the synchronous primary wiring
/// (what RenditionPipeline does for the primary) reduced to the cutter's own events: the scheduler sees each frame first, its
/// `start` command makes the frame the cutter's segment start (`begin`, or the `boundary` that closes the open segment) and an
/// `end{flush}` flushes the cutter.
struct Follow {
    cutter: Rc<Cutter>,
    start: Rc<RefCell<Option<(u64, bool)>>>,
    fmt: Cell<(u32, u32)>,
    scheduler: Scheduler,
}

impl Follow {
    fn new(cutter: Rc<Cutter>) -> Follow {
        let scheduler = Scheduler::new(SchedulerConfig {
            part_target_ticks: PART,
            segment_target_ticks: SEG,
            max_segment_ticks: MAX,
            now: Box::new(|| 0),
            can_start: Box::new(|| true),
        });
        scheduler.mark_published();
        let start: Rc<RefCell<Option<(u64, bool)>>> = Rc::new(RefCell::new(None));
        let (st, c) = (Rc::clone(&start), Rc::clone(&cutter));
        let _ = scheduler.subscribe(
            Rc::new(move |cmd| match cmd {
                SchedulerCommand::Start {
                    msn, discontinuity, ..
                } => *st.borrow_mut() = Some((*msn, *discontinuity)),
                SchedulerCommand::End {
                    reason: EndReason::Flush,
                    hint_next,
                    ..
                } => c.flush(*hint_next),
                _ => {}
            }),
            false,
        );
        Follow {
            cutter,
            start,
            fmt: Cell::new((48000, 1024)),
            scheduler,
        }
    }

    /// Starts the stream at keyframe `first` (the scheduler decides; the audio parameters are the segment's).
    fn begin(&self, first: VideoSample, audio_rate: u32, audio_frame_samples: u32) {
        self.fmt.set((audio_rate, audio_frame_samples));
        assert_eq!(self.push_video(first), None);
        assert!(self.cutter.open());
    }

    fn push_video(&self, f: VideoSample) -> Option<&'static str> {
        let r = self.scheduler.frame(SchedulerFrame {
            dts: f.dts,
            pts: f.dts + f.cts,
            keyframe: f.keyframe,
        });
        if r.is_some() {
            return r;
        }
        let s = self.start.borrow_mut().take();
        match s {
            None => {
                if self.cutter.open() {
                    self.cutter.push_video(f, None);
                }
            }
            Some((msn, discontinuity)) => {
                if self.cutter.open() {
                    self.cutter
                        .push_video(f, Some(Boundary { msn, discontinuity }));
                } else {
                    let (audio_rate, audio_frame_samples) = self.fmt.get();
                    self.cutter
                        .begin(
                            f,
                            BeginOptions {
                                msn,
                                discontinuity,
                                audio_rate,
                                audio_frame_samples,
                                hint: false,
                            },
                        )
                        .unwrap();
                }
            }
        }
        None
    }

    fn push_audio(&self, a: AudioSample) {
        self.cutter.push_audio(a);
    }

    /// End of the stream: the scheduler's `end{flush}` closes the open part and segment.
    fn flush(&self) {
        self.scheduler.close();
    }
}

struct Setup {
    cutter: Follow,
    rec: Rc<Recorder>,
    logs: Rc<RefCell<Vec<Value>>>,
}

impl Setup {
    fn events(&self) -> Vec<CEv> {
        self.rec.events.borrow().clone()
    }
    fn logs(&self) -> Vec<Value> {
        self.logs.borrow().clone()
    }
}

fn setup() -> Setup {
    let rec = Rc::new(Recorder::default());
    let logs: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&logs);
    let logger = create_logger(
        Some(Rc::new(move |l: &str| {
            sink.borrow_mut().push(serde_json::from_str(l).unwrap())
        })),
        None,
        None,
    );
    let out: Rc<dyn CutterOutput> = rec.clone();
    let cutter = Follow::new(Rc::new(Cutter::new(
        CutterConfig {
            part_target_ticks: PART,
            segment_target_ticks: SEG,
            max_segment_ticks: MAX,
        },
        out,
        logger,
    )));
    Setup { cutter, rec, logs }
}

fn vs(ts_ms: i64, keyframe: bool) -> VideoSample {
    VideoSample {
        dts: ts_ms * 90,
        cts: 0,
        duration: 0,
        data: Bytes::from_static(&[0]),
        keyframe,
    }
}

fn audio_sample(dts: i64) -> AudioSample {
    AudioSample {
        dts,
        duration: 0,
        data: Bytes::from_static(&[0]),
    }
}

#[derive(Clone, Copy)]
struct Frame {
    ts_ms: i64,
    key: bool,
}

fn frames(fps: f64, seconds: i64, gop_frames: i64) -> Vec<Frame> {
    let mut out = Vec::new();
    for i in 0..(seconds as f64 * fps) as i64 {
        out.push(Frame {
            ts_ms: js_round((i * 1000) as f64 / fps) as i64,
            key: i % gop_frames == 0,
        });
    }
    out
}

fn parts(events: &[CEv]) -> Vec<CutterPart> {
    events
        .iter()
        .filter_map(|e| match e {
            CEv::Part(p) => Some(p.clone()),
            _ => None,
        })
        .collect()
}

fn segment_starts(events: &[CEv]) -> Vec<i64> {
    events
        .iter()
        .filter_map(|e| match e {
            CEv::SegmentStart { start_dts, .. } => Some(*start_dts),
            _ => None,
        })
        .collect()
}

fn segment_ends(events: &[CEv]) -> Vec<SegmentEnd> {
    events
        .iter()
        .filter_map(|e| match e {
            CEv::SegmentEnd(s) => Some(*s),
            _ => None,
        })
        .collect()
}

fn warns(logs: &[Value], only_warn_level: bool) -> Vec<Value> {
    logs.iter()
        .filter(|l| (!only_warn_level || l["level"] == "warn") && l["msg"] == "part_exceeds_target")
        .cloned()
        .collect()
}

/// `events.filter(e => e.e === "part" || e.e === "hint")`
fn parts_and_hints(events: &[CEv]) -> Vec<CEv> {
    events
        .iter()
        .filter(|e| matches!(e, CEv::Part(_) | CEv::Hint { .. }))
        .cloned()
        .collect()
}

fn begin_default(c: &Follow, ts: i64) {
    c.begin(vs(ts, true), 48000, 1024);
}

// ---- describe("cutter") ----

fn gop_case(fps: f64, gop: i64) {
    let s = setup();
    let input = frames(fps, 10, gop);
    let audio_rate: i64 = 44100;
    let mut audio_dts: i64 = 0;
    let mut audio_count = 0usize;
    for (i, f) in input.iter().enumerate() {
        if i == 0 {
            s.cutter.begin(vs(f.ts_ms, true), 44100, 1024);
        } else {
            s.cutter.push_video(vs(f.ts_ms, f.key));
        }
        // audio with DTS up to this video timestamp
        while (audio_dts * 1000) as f64 / audio_rate as f64 <= f.ts_ms as f64 {
            s.cutter.push_audio(audio_sample(audio_dts));
            audio_dts += 1024;
            audio_count += 1;
        }
    }
    s.cutter.flush();

    let events = s.events();
    let ps = parts(&events);
    assert!(ps.len() > 10);
    for (i, p) in ps.iter().enumerate() {
        let final_of_segment = i == ps.len() - 1 || ps[i + 1].msn != p.msn;
        assert!(p.duration_ticks <= PART, "part {}.{}", p.msn, p.index);
        if !p.independent && !final_of_segment {
            assert!(
                p.duration_ticks as f64 >= 0.85 * PART as f64,
                "part {}.{}",
                p.msn,
                p.index
            );
        }
        // INDEPENDENT iff the part starts with a keyframe
        assert_eq!(p.video[0].keyframe, p.independent);
        // video sample durations are contiguous
        for k in 1..p.video.len() {
            assert_eq!(p.video[k].dts, p.video[k - 1].dts + p.video[k - 1].duration);
        }
    }

    // segments: start with keyframes, close at the first keyframe at/after the target
    let keyframes: Vec<i64> = input
        .iter()
        .filter(|f| f.key)
        .map(|f| f.ts_ms * 90)
        .collect();
    let mut expected_starts = vec![keyframes[0]];
    for k in &keyframes {
        if k - expected_starts[expected_starts.len() - 1] >= SEG {
            expected_starts.push(*k);
        }
    }
    let starts = segment_starts(&events);
    assert_eq!(starts, expected_starts);
    let ends = segment_ends(&events);
    assert_eq!(ends.len(), starts.len());
    for end in &ends {
        let sum: i64 = ps
            .iter()
            .filter(|p| p.msn == end.msn)
            .map(|p| p.duration_ticks)
            .sum();
        assert_eq!(end.duration_ticks, sum);
    }
    // parts of one segment tile the segment without gaps; part indices restart per segment
    for (i, p) in ps.iter().enumerate() {
        assert_eq!(
            p.index as usize,
            ps[..i].iter().filter(|q| q.msn == p.msn).count()
        );
    }

    // hint == the part actually produced next (also across segment boundaries); none after the final part
    let flat = parts_and_hints(&events);
    let mut hints = 0;
    for (i, e) in flat.iter().enumerate() {
        let CEv::Hint { msn, index } = e else {
            continue;
        };
        hints += 1;
        assert!(matches!(flat[i - 1], CEv::Part(_)));
        let next = flat.get(i + 1);
        assert!(matches!(next, Some(CEv::Part(_))));
        if let Some(CEv::Part(n)) = next {
            assert_eq!((*msn, *index), (n.msn, n.index));
        }
    }
    assert_eq!(hints, ps.len() - 1);
    assert!(matches!(flat[flat.len() - 1], CEv::Part(_)));

    // every audio sample is emitted exactly once, in order
    let audio: Vec<&AudioSample> = ps.iter().flat_map(|p| p.audio.iter()).collect();
    assert_eq!(audio.len(), audio_count);
    for (i, a) in audio.iter().enumerate() {
        assert_eq!(a.dts, i as i64 * 1024);
    }
    for a in &audio[..audio.len() - 1] {
        assert_eq!(a.duration, 1024);
    }
}

/// "${name}, 2 s GOP: part bounds, keyframe segmentation, hint == next part" (test/cutter.test.ts:104), row `["25 fps", 25, 50]`
#[test]
fn case_25_fps_2_s_gop_part_bounds_keyframe_segmentation_hint_next_part() {
    gop_case(25.0, 50);
}

/// "${name}, 2 s GOP: part bounds, keyframe segmentation, hint == next part" (test/cutter.test.ts:104), row `["29.97 fps", 30000 / 1001, 60]`
#[test]
fn case_29_97_fps_2_s_gop_part_bounds_keyframe_segmentation_hint_next_part() {
    gop_case(30000.0 / 1001.0, 60);
}

/// "${name}, 2 s GOP: part bounds, keyframe segmentation, hint == next part" (test/cutter.test.ts:104), row `["30 fps", 30, 60]`
#[test]
fn case_30_fps_2_s_gop_part_bounds_keyframe_segmentation_hint_next_part() {
    gop_case(30.0, 60);
}

/// "${name}, 2 s GOP: part bounds, keyframe segmentation, hint == next part" (test/cutter.test.ts:104), row `["60 fps", 60, 120]`
#[test]
fn case_60_fps_2_s_gop_part_bounds_keyframe_segmentation_hint_next_part() {
    gop_case(60.0, 120);
}

/// "a part holds audio with DTS before the cut; audio arriving after the cut goes to the next part" (test/cutter.test.ts:172)
#[test]
fn a_part_holds_audio_with_dts_before_the_cut_audio_arriving_after_the_cut_goes_to_the_next_part() {
    let s = setup();
    let c = &s.cutter;
    begin_default(c, 0);
    let a = |n: i64| audio_sample(n * 1024);
    for i in 0..20 {
        c.push_audio(a(i)); // up to ~405 ms
    }
    for k in 1..=12 {
        c.push_video(vs(k * 33, false));
    }
    for i in 20..=22 {
        c.push_audio(a(i)); // a22 = 469 ms
    }
    c.push_video(vs(13 * 33, false));
    c.push_video(vs(14 * 33, false));
    c.push_video(vs(15 * 33, false)); // 495+33+1 > 500: cut at 495 ms
    c.push_audio(a(23)); // 490 ms: before the cut DTS but arrived after it -> next part
    c.push_audio(a(24));
    c.push_video(vs(16 * 33, false));
    c.flush();
    let ps = parts(&s.events());
    assert_eq!(ps.len(), 2);
    let idx = |p: &CutterPart| -> Vec<i64> { p.audio.iter().map(|x| x.dts / 1024).collect() };
    assert_eq!(idx(&ps[0]), (0..23).collect::<Vec<i64>>()); // arrived before the cut
    assert_eq!(idx(&ps[1]), vec![23, 24]);
    assert_eq!(ps[0].audio.last().unwrap().duration, 1024);
}

/// "a 0.8 s inter-frame gap yields one over-target part and a part_exceeds_target warning" (test/cutter.test.ts:193)
#[test]
fn a_0_8_s_inter_frame_gap_yields_one_over_target_part_and_a_part_exceeds_target_warning() {
    let s = setup();
    let c = &s.cutter;
    let mut t = 0;
    begin_default(c, 0);
    for i in 1..60 {
        t = js_round((i * 1000) as f64 / 30.0) as i64 + if i >= 15 { 800 } else { 0 };
        c.push_video(vs(t, false));
    }
    c.flush();
    let ps = parts(&s.events());
    let over: Vec<&CutterPart> = ps.iter().filter(|p| p.duration_ticks > PART).collect();
    assert_eq!(over.len(), 1);
    assert!(over[0].duration_ticks >= 800 * 90);
    let w = warns(&s.logs(), true);
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["msn"], over[0].msn);
    assert_eq!(w[0]["index"], over[0].index);
    // timestamps stay true: parts tile the timeline from the first to the last frame plus its duration
    let total: i64 = ps.iter().map(|p| p.duration_ticks).sum();
    assert_eq!(
        total,
        t * 90 + ps.last().unwrap().video.last().unwrap().duration
    );
    for p in &ps {
        assert!(p.duration_ticks > 0);
    }
}

/// "segment_too_long is reported as soon as the open segment plus the last frame duration passes the maximum, before any keyframe" (test/cutter.test.ts:214)
#[test]
fn segment_too_long_is_reported_as_soon_as_the_open_segment_plus_the_last_frame_duration_passes_the_maximum_before_any_keyframe()
 {
    let s = setup();
    begin_default(&s.cutter, 0);
    let mut result: Option<&str> = None;
    let mut t = 0;
    while result.is_none() {
        t += 33;
        result = s.cutter.push_video(vs(t, false));
    }
    assert_eq!(result, Some("segment_too_long"));
    assert!((t + 33) * 90 > MAX); // a flush after this frame would end the segment past the maximum
    assert!(t * 90 <= MAX);
    assert!((t - 33 + 33) * 90 <= MAX);
}

/// "no segment's rounded EXTINF exceeds TARGETDURATION, also at low fps: the last frame's duration counts" (test/cutter.test.ts:229)
#[test]
fn no_segments_rounded_extinf_exceeds_targetduration_also_at_low_fps_the_last_frames_duration_counts()
 {
    // 2 fps: the segment would end at 12.5 s when flushed after the frame at 12 s (EXTINF rounds to 13 > 12)
    let s = setup();
    begin_default(&s.cutter, 0);
    let mut failed_at = -1;
    let mut t = 500;
    while t <= 14000 {
        if s.cutter.push_video(vs(t, false)) == Some("segment_too_long") {
            failed_at = t;
            break;
        }
        t += 500;
    }
    assert_eq!(failed_at, 12000); // frame at 11.5 s still fits (ends at 12.0 s)
    s.cutter.flush();
    let end = segment_ends(&s.events())[0];
    assert_eq!(end.duration_ticks, MAX);
    assert!(js_round(end.duration_ticks as f64 / 90000.0) <= 12.0);
}

/// "a congestion gap does not widen the keyframe tolerance: a keyframe 233 ms before the target after a 0.8 s gap does not close the segment" (test/cutter.test.ts:247)
#[test]
fn a_congestion_gap_does_not_widen_the_keyframe_tolerance_a_keyframe_233_ms_before_the_target_after_a_0_8_s_gap_does_not_close_the_segment()
 {
    let s = setup();
    let c = &s.cutter;
    begin_default(c, 0);
    let starts =
        |s: &Setup| -> Vec<i64> { segment_starts(&s.events()).iter().map(|d| d / 90).collect() };
    let mut t;
    for i in 1..=28 {
        t = js_round((i * 1000) as f64 / 30.0) as i64 + if i >= 15 { 800 } else { 0 }; // 0.8 s gap before frame 15
        c.push_video(vs(t, false));
    }
    // frame 29: 1767 ms
    t = js_round((29 * 1000) as f64 / 30.0) as i64 + 800;
    assert_eq!(t, 1767);
    c.push_video(vs(t, true)); // 233 ms below the 2000 ms target: with tolerance 400 ms (gap) it would have closed
    assert_eq!(starts(&s), vec![0]);
    c.push_video(vs(1800, false));
    c.push_video(vs(2133, true)); // past the target: closes
    assert_eq!(starts(&s), vec![0, 2133]);
    // and a keyframe within half a normal frame below the target still closes (ms rounding tolerance kept)
    let b = setup();
    begin_default(&b.cutter, 0);
    for i in 1..=14 {
        b.cutter
            .push_video(vs(js_round((i * 1000) as f64 / 30.0) as i64, false));
    }
    b.cutter.push_video(vs(1300, false)); // 0.8 s gap
    for i in 1..=21 {
        b.cutter
            .push_video(vs(1300 + js_round((i * 1000) as f64 / 30.0) as i64, false));
    }
    b.cutter.push_video(vs(1999, true)); // 1999 ms: within 16.7 ms of the target
    assert_eq!(segment_starts(&b.events()).len(), 2);
}

/// "a keyframe within half a frame below the segment target (ms rounding) closes the segment" (test/cutter.test.ts:274)
#[test]
fn a_keyframe_within_half_a_frame_below_the_segment_target_ms_rounding_closes_the_segment() {
    let s = setup();
    begin_default(&s.cutter, 0);
    for i in 1..=59 {
        s.cutter
            .push_video(vs(js_round((i * 1000) as f64 / 30.0) as i64, false));
    }
    s.cutter.push_video(vs(1999, true)); // 1999 ms < 2000 ms target, but within half of a 33 ms frame
    let starts: Vec<i64> = segment_starts(&s.events()).iter().map(|d| d / 90).collect();
    assert_eq!(starts, vec![0, 1999]);
}

/// "a keyframe more than half a frame below the segment target does not close the segment" (test/cutter.test.ts:283)
#[test]
fn a_keyframe_more_than_half_a_frame_below_the_segment_target_does_not_close_the_segment() {
    let s = setup();
    begin_default(&s.cutter, 0);
    for i in 1..=59 {
        s.cutter
            .push_video(vs(js_round((i * 1000) as f64 / 30.0) as i64, false));
    }
    s.cutter.push_video(vs(1980, true)); // 20 ms early > 16.7 ms
    assert_eq!(segment_starts(&s.events()).len(), 1);
}

/// "segmentEnd reports videoFrames and the real DTS of the segment's first and last video sample (P5 D4)" (test/cutter.test.ts:291)
#[test]
fn segment_end_reports_video_frames_and_the_real_dts_of_the_segments_first_and_last_video_sample_p5_d4()
 {
    let s = setup();
    let all = frames(30.0, 4, 60); // keyframes at 0 and 2000 ms
    s.cutter.begin(vs(all[0].ts_ms, true), 48000, 1024);
    for f in &all[1..] {
        s.cutter.push_video(vs(f.ts_ms, f.key));
    }
    s.cutter.flush();
    let ends = segment_ends(&s.events());
    assert_eq!(ends.len(), 2);
    // segment 0: frames 0..59 (the keyframe of frame 60 closes it); segment 1 (flushed): frames 60..119
    assert_eq!(
        (
            ends[0].msn,
            ends[0].video_frames,
            ends[0].first_video_dts,
            ends[0].last_video_dts
        ),
        (0, 60, all[0].ts_ms * 90, all[59].ts_ms * 90)
    );
    assert_eq!(
        (
            ends[1].msn,
            ends[1].video_frames,
            ends[1].first_video_dts,
            ends[1].last_video_dts
        ),
        (1, 60, all[60].ts_ms * 90, all[119].ts_ms * 90)
    );
}

/// "a flush right after the start reports the one frame (first == last DTS)" (test/cutter.test.ts:304)
#[test]
fn a_flush_right_after_the_start_reports_the_one_frame_first_last_dts() {
    let s = setup();
    s.cutter.begin(vs(1000, true), 48000, 1024);
    s.cutter.flush();
    let end = segment_ends(&s.events())[0];
    assert_eq!(
        (end.video_frames, end.first_video_dts, end.last_video_dts),
        (1, 1000 * 90, 1000 * 90)
    );
}

/// "audioFrameSamples is the duration of the held audio sample at a non-final cut and at the final flush (R3.15)" (test/cutter.test.ts:312; the `for (const n of [960, 1024])` is inside the `it`)
#[test]
fn audio_frame_samples_is_the_duration_of_the_held_audio_sample_at_a_non_final_cut_and_at_the_final_flush_r3_15()
 {
    for n in [960i64, 1024] {
        let s = setup();
        s.cutter.begin(vs(0, true), 48000, n as u32);
        for i in 0..20 {
            s.cutter.push_audio(audio_sample(i * n)); // last (held) one before the cut
        }
        for k in 1..=16 {
            s.cutter.push_video(vs(k * 33, false)); // 495 + 33 + 1 > 500: cut, no audio after it
        }
        s.cutter.push_audio(audio_sample(20 * n));
        s.cutter.flush(); // final flush: holds one audio sample
        let ps = parts(&s.events());
        assert_eq!(ps.len(), 2);
        // non-final cut: the held sample (index 19) is flushed with the configured frame length
        assert_eq!(ps[0].audio.len(), 20);
        let d0: Vec<i64> = ps[0].audio.iter().map(|x| x.duration).collect();
        assert_eq!(d0, vec![n; 20]);
        // final flush: the last held sample too
        let d1: Vec<i64> = ps[1].audio.iter().map(|x| x.duration).collect();
        assert_eq!(d1, vec![n]);
    }
}

// P8: variable frame gaps must not push a part past PART-TARGET (D1).
/// 30 fps with 33/34 ms gaps and an occasional 35-40 ms gap (VFR encoder), a keyframe every 60 frames (~2 s): four
/// pseudo-random segments, then two explicit segments:
///  - a mid-segment split of a NON-independent part: part 0 is cut at 495 ms, part 1 (non-independent) starts there; the
///    frame at 957 ms (part 1 lasts 462 ms so far, no normal cut) is followed by a 40 ms gap (997 ms), so adding it would end
///    part 1 at 502 ms: D1 closes part 1 at 957 ms (462 ms >= 85 %) and the segment continues (no closing keyframe);
///  - a segment whose last part is split by D1 at frame 1947 ms (a 40 ms gap to the closing keyframe at 1987 ms; the part
///    started at 1485 ms and would have ended at 502 ms).
fn vfr_stream(seed: u32) -> Vec<Frame> {
    let mut x = seed;
    let mut rnd = |n: u32| -> i64 {
        x = x.wrapping_mul(1103515245).wrapping_add(12345);
        i64::from((x >> 8) % n)
    };
    let mut out: Vec<Frame> = Vec::new();
    let mut t: i64 = 0;
    for i in 0..60 * 4 {
        out.push(Frame {
            ts_ms: t,
            key: i % 60 == 0,
        });
        t += if rnd(4) == 0 {
            35 + rnd(6)
        } else {
            33 + if rnd(3) == 0 { 1 } else { 0 }
        };
    }
    // mid-segment split of the non-independent part 1: 33 ms steps to 957 ms, 40 ms gap, 33 ms steps to 1987 ms, key at 2020 ms
    let mid: Vec<i64> = (0..30)
        .map(|k| 33 * k)
        .chain((0..32).map(|j| 997 + 33 * j))
        .collect();
    for (k, o) in mid.iter().enumerate() {
        out.push(Frame {
            ts_ms: t + o,
            key: k == 0,
        });
    }
    t += 997 + 33 * 31; // 2020 ms: the keyframe that closes the segment starts the next one
    for k in 0..60 {
        out.push(Frame {
            ts_ms: t + 33 * k,
            key: k == 0,
        });
    }
    out.push(Frame {
        ts_ms: t + 33 * 59 + 40,
        key: true,
    });
    out.push(Frame {
        ts_ms: t + 33 * 60 + 40,
        key: false,
    });
    out
}

const A_RATE: f64 = 48000.0;
const VIDEO_HZ: f64 = 90000.0;

fn a_ticks(a: &AudioSample) -> f64 {
    (a.dts as f64 * VIDEO_HZ) / A_RATE
}

struct Run {
    events: Vec<CEv>,
    logs: Vec<Value>,
    ps: Vec<CutterPart>,
    audio_count: usize,
}

/// Feeds a stream with audio (1024-sample frames) pushed up to each video frame's time before that frame.
fn run(input: &[Frame]) -> Run {
    let s = setup();
    let mut audio_dts: i64 = 0;
    let mut audio_count = 0usize;
    for (i, f) in input.iter().enumerate() {
        if i == 0 {
            s.cutter.begin(vs(f.ts_ms, true), 48000, 1024);
        }
        while (audio_dts as f64 * VIDEO_HZ) / A_RATE <= (f.ts_ms * 90) as f64 {
            s.cutter.push_audio(audio_sample(audio_dts));
            audio_dts += 1024;
            audio_count += 1;
        }
        if i > 0 {
            s.cutter.push_video(vs(f.ts_ms, f.key));
        }
    }
    s.cutter.flush();
    let events = s.events();
    let ps = parts(&events);
    Run {
        events,
        logs: s.logs(),
        ps,
        audio_count,
    }
}

/// Number of parts that D1 closed before the held frame, and of those immediately followed by a closing keyframe.
fn d1_splits(ps: &[CutterPart]) -> (usize, usize) {
    let mut splits = 0;
    let mut split_then_close = 0;
    for (i, p) in ps.iter().enumerate() {
        let Some(next) = ps.get(i + 1) else {
            continue;
        };
        if next.msn != p.msn {
            continue;
        }
        // the normal cut is predicted when the next part's first frame arrived as `f`: p's last duration is the gap before it
        let last = p.video.last().unwrap();
        let start_dts = p.video[0].dts;
        let predicted = next.video[0].dts + last.duration + 90 - start_dts > PART;
        if predicted {
            continue;
        }
        splits += 1;
        let after_next = ps.get(i + 2);
        if next.video.len() == 1 && after_next.is_none_or(|a| a.msn != next.msn) {
            split_then_close += 1;
        }
    }
    (splits, split_then_close)
}

fn check_vfr(ps: &[CutterPart], events: &[CEv], audio_count: usize) {
    assert!(ps.len() > 20);
    for (i, p) in ps.iter().enumerate() {
        let final_of_segment = i == ps.len() - 1 || ps[i + 1].msn != p.msn;
        let id = format!("part {}.{}", p.msn, p.index);
        assert!(p.duration_ticks <= PART, "{id}");
        if !p.independent && !final_of_segment {
            assert!(p.duration_ticks as f64 >= 0.85 * PART as f64, "{id}");
        }
        assert_eq!(p.independent, p.video[0].keyframe, "{id}");
        // every audio sample lies in the part whose time range covers its DTS
        let start = p.video[0].dts;
        let end = start + p.duration_ticks;
        for a in &p.audio {
            assert!(a_ticks(a) >= start as f64, "{id} audio");
            assert!(a_ticks(a) < end as f64, "{id} audio");
        }
    }
    assert_eq!(ps.iter().flat_map(|p| p.audio.iter()).count(), audio_count);
    // each hint equals the (msn, index) of the next emitted part
    let flat = parts_and_hints(events);
    let mut hints = 0;
    for (i, e) in flat.iter().enumerate() {
        let CEv::Hint { msn, index } = e else {
            continue;
        };
        hints += 1;
        let next = flat.get(i + 1);
        assert!(matches!(flat[i - 1], CEv::Part(_)));
        assert!(matches!(next, Some(CEv::Part(_))));
        if let Some(CEv::Part(n)) = next {
            assert_eq!((*msn, *index), (n.msn, n.index));
        }
    }
    assert_eq!(hints, ps.len() - 1);
}

/// "V1: variable frame gaps (33/34 ms with 35-40 ms gaps): every part <= PART-TARGET, non-exempt parts >= 85 %, audio and hints consistent" (test/cutter.test.ts:434)
#[test]
fn v1_variable_frame_gaps_33_34_ms_with_35_40_ms_gaps_every_part_part_target_non_exempt_parts_85_audio_and_hints_consistent()
 {
    let r = run(&vfr_stream(SEED_V1));
    check_vfr(&r.ps, &r.events, r.audio_count);
    assert_eq!(warns(&r.logs, false).len(), 0);
    let msns: BTreeSet<u64> = r.ps.iter().map(|p| p.msn).collect();
    assert_eq!(msns.len(), 7);
    let (splits, split_then_close) = d1_splits(&r.ps);
    // the crafted mid-segment split (non-independent part, not followed by a closing keyframe) and the split-then-close one
    assert!(splits - split_then_close >= 1);
    assert!(split_then_close >= 1);
    // explicitly: segment 4 (the crafted mid-segment one) has a non-independent, non-final part closed by D1 at 957 ms
    let seg4: Vec<&CutterPart> = r.ps.iter().filter(|p| p.msn == 4).collect();
    assert!(!seg4[1].independent);
    assert_eq!(seg4[1].duration_ticks, 462 * 90);
    assert!(seg4.len() > 3);
}

/// Frames at the given timestamps; the first is a keyframe, the others are not unless listed.
fn plain(ts: &[i64]) -> Vec<Frame> {
    ts.iter()
        .enumerate()
        .map(|(i, t)| Frame {
            ts_ms: *t,
            key: i == 0,
        })
        .collect()
}

fn steps(from: i64, to: i64) -> Vec<i64> {
    let mut out = Vec::new();
    let mut t = from;
    while t <= to {
        out.push(t);
        t += 33;
    }
    out
}

/// "V2a: a 100 ms gap after a non-independent part reached 410 ms: the part exceeds the target, is logged, no part < 85 %" (test/cutter.test.ts:458)
#[test]
fn v2a_a_100_ms_gap_after_a_non_independent_part_reached_410_ms_the_part_exceeds_the_target_is_logged_no_part_85()
 {
    // part 0 is cut at 495 ms; part 1 (non-independent) starts there and reaches 410 ms at the frame at 905 ms
    let mut ts = steps(0, 495);
    ts.extend(steps(528, 891));
    ts.extend([905, 1005]);
    ts.extend(steps(1038, 1900));
    let r = run(&plain(&ts));
    let over: Vec<&CutterPart> = r.ps.iter().filter(|p| p.duration_ticks > PART).collect();
    assert_eq!(over.len(), 1);
    assert_eq!(
        (
            over[0].msn,
            over[0].index,
            over[0].independent,
            over[0].duration_ticks
        ),
        (0, 1, false, 510 * 90)
    );
    let w = warns(&r.logs, false);
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["msn"], 0);
    assert_eq!(w[0]["index"], 1);
    assert_eq!(w[0]["durationMs"], 510);
    for (i, p) in r.ps.iter().enumerate() {
        if !p.independent && i < r.ps.len() - 1 {
            assert!(
                p.duration_ticks as f64 >= 0.85 * PART as f64,
                "part {}.{}",
                p.msn,
                p.index
            );
        }
    }
    assert!(r.ps.len() >= 4);
    assert_eq!(
        r.ps.iter().flat_map(|p| p.audio.iter()).count(),
        r.audio_count
    );
    let hints = r
        .events
        .iter()
        .filter(|e| matches!(e, CEv::Hint { .. }))
        .count();
    assert_eq!(hints, r.ps.len() - 1);
}

/// "V2b: the same gap after an independent part that reached 410 ms: split at p.dts, no log, every part <= PART-TARGET" (test/cutter.test.ts:476)
#[test]
fn v2b_the_same_gap_after_an_independent_part_that_reached_410_ms_split_at_p_dts_no_log_every_part_part_target()
 {
    let mut ts = steps(0, 396);
    ts.extend([410, 510]);
    ts.extend(steps(543, 1500));
    let r = run(&plain(&ts));
    assert_eq!(
        (
            r.ps[0].msn,
            r.ps[0].index,
            r.ps[0].independent,
            r.ps[0].duration_ticks
        ),
        (0, 0, true, 410 * 90)
    );
    assert_eq!(r.ps[1].video[0].dts, 410 * 90); // the held frame p starts the next part
    assert!(!r.ps[1].independent);
    assert_eq!(warns(&r.logs, false).len(), 0);
    for p in &r.ps {
        assert!(p.duration_ticks <= PART, "part {}.{}", p.msn, p.index);
    }
    assert_eq!(
        r.ps.iter().flat_map(|p| p.audio.iter()).count(),
        r.audio_count
    );
    let flat = parts_and_hints(&r.events);
    for (i, e) in flat.iter().enumerate() {
        let CEv::Hint { msn, index } = e else {
            continue;
        };
        let next = flat.get(i + 1);
        assert!(matches!(next, Some(CEv::Part(_))));
        if let Some(CEv::Part(n)) = next {
            assert_eq!((*msn, *index), (n.msn, n.index));
        }
    }
}
