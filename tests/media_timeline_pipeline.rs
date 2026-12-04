//! RT: translation of `test/media-timeline-pipeline.test.ts` of the Node engine (23 `it` cases; none templated). The pipeline with
//! a fake clock and NON-default thresholds (R3.11, R3.12, R3.13, D9). Each doc comment gives the exact Node title and its line.
//!
//! `drive()` of the Node harness has an unused `videoOnly` option; it is not ported. The file-level `beforeAll` (two one-second
//! FFmpeg FLVs) runs once per test process.

mod helpers;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::OnceLock;

use bytes::Bytes;
use helpers::media::{
    Ev, FlvTag, Recorder, create_media_pipeline_with, digest, ffmpeg_flv, pipeline_deps, read_flv,
    recorder, scratch_dir,
};
use helpers::moof::{TrafInfo, parse_moof, sample_dts};
use neolab_media_engine::config::HlsConfig;
use neolab_media_engine::media::pipeline::PipelineSink;
use neolab_media_engine::media::rendition::PipelineSegmentStart;
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};

const NOW: i64 = 1_700_000_000_000;
/// Non-default: tolerance 40 (default 100), jump 1500 (derived default for maxSegmentDurationSec 4 would be 2000).
fn h_cfg() -> HlsConfig {
    HlsConfig {
        part_target_ms: 400,
        segment_target_ms: 1000,
        max_segment_duration_sec: 4,
        extra_window_segments: 0,
        hold_timeout_ms: None,
        retention_ms: 60000,
    }
}
const PART_TARGET_MS: f64 = 400.0;
const TOL: i64 = 40;
const JUMP: i64 = 1500;
/// 50 fps: one video frame is shorter than one 44.1 kHz AAC frame (23.2 ms)
const VSTEP: i64 = 20;
/// keyframe every 1000 ms
const KEY_EVERY: i64 = 50;
const AUDIO_FRAME_MS: f64 = (1024.0 * 1000.0) / 44100.0;
const WRAP: i64 = 1 << 32;
/// Allowed A/V alignment error per jump event: integer-ms rounding of the source times (floor of the audio frame time + step).
const ALIGN_TOL_MS: f64 = 2.0;

struct Fx {
    vcfg_a: Bytes,
    acfg_a: Bytes,
    vcfg_b: Bytes,
    acfg_b: Bytes,
}

fn fx() -> &'static Fx {
    static FX: OnceLock<Fx> = OnceLock::new();
    FX.get_or_init(|| {
        let dir = scratch_dir("t5b-media-timeline-pipeline");
        ffmpeg_flv(&dir.join("a.flv"), "320x240", "30", 44100, 1, 30, None);
        ffmpeg_flv(&dir.join("b.flv"), "640x360", "30", 48000, 1, 30, None);
        let (a, b) = (read_flv(&dir.join("a.flv")), read_flv(&dir.join("b.flv")));
        let cfg = |t: &[FlvTag], kind: u8| -> Bytes {
            t.iter()
                .find(|x| x.kind == kind && x.body[1] == 0)
                .unwrap()
                .body
                .clone()
        };
        Fx {
            vcfg_a: cfg(&a, 9),
            acfg_a: cfg(&a, 8),
            vcfg_b: cfg(&b, 9),
            acfg_b: cfg(&b, 8),
        }
    })
}

fn u32b(n: i64) -> [u8; 4] {
    (n as u32).to_be_bytes()
}

/// FLV video frame body: one NAL with a 4-byte length prefix (the avcC of the ffmpeg configs uses 4) carrying the frame index,
/// so that a sample read back from a part can be traced to its source time.
fn v_frame(key: bool, cts: i64, idx: i64) -> Bytes {
    let mut v = vec![
        if key { 0x17 } else { 0x27 },
        1,
        ((cts >> 16) & 0xff) as u8,
        ((cts >> 8) & 0xff) as u8,
        (cts & 0xff) as u8,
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

/// A track clock: raw = base + t, plus `delta` for every jump whose time is <= t (mod 2^32).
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
    for &(at, delta) in &c.jumps {
        if t >= at {
            v += delta;
        }
    }
    v.rem_euclid(WRAP) as u32
}

struct Harness {
    rec: Recorder,
    sink: PipelineSink,
    wall: Rc<Cell<i64>>,
}

fn harness_with(thresholds: bool) -> Harness {
    let rec = recorder();
    let wall = Rc::new(Cell::new(NOW));
    let mut d = pipeline_deps(&rec, h_cfg());
    let w = wall.clone();
    d.now = Some(Rc::new(move || w.get()));
    if thresholds {
        d.timestamp_tolerance_ms = Some(TOL);
        d.timestamp_jump_ms = Some(JUMP);
    }
    let sink = create_media_pipeline_with(d, rec.ctl.clone());
    Harness { rec, sink, wall }
}

fn harness() -> Harness {
    harness_with(true)
}

impl Harness {
    /// Sends the frames of source time [from, to): video every 20 ms, audio every 23.2 ms; video first on ties.
    fn drive_with(
        &self,
        from: i64,
        to: i64,
        v: &Clock,
        a: &Clock,
        keyframes: Option<&dyn Fn(i64) -> bool>,
        cts: i64,
    ) {
        struct F {
            t: i64,
            video: bool,
            i: i64,
        }
        let mut frames: Vec<F> = Vec::new();
        let mut i = (from as f64 / VSTEP as f64).ceil() as i64;
        while i * VSTEP < to {
            frames.push(F {
                t: i * VSTEP,
                video: true,
                i,
            });
            i += 1;
        }
        let mut k = ((from as f64 * 44100.0) / 1024000.0).ceil() as i64;
        while ((k as f64 * 1024000.0) / 44100.0).floor() < to as f64 {
            let t = ((k as f64 * 1024000.0) / 44100.0).floor() as i64;
            if t >= from {
                frames.push(F {
                    t,
                    video: false,
                    i: k,
                });
            }
            k += 1;
        }
        frames.sort_by(|x, y| x.t.cmp(&y.t).then(y.video.cmp(&x.video)));
        let default_key = |i: i64| i % KEY_EVERY == 0;
        let is_key: &dyn Fn(i64) -> bool = keyframes.unwrap_or(&default_key);
        for f in &frames {
            if f.video {
                self.sink
                    .on_video(raw_of(v, f.t), v_frame(is_key(f.i), cts, f.i))
                    .unwrap();
            } else {
                self.sink.on_audio(raw_of(a, f.t), a_frame(f.i)).unwrap();
            }
        }
    }

    fn drive(&self, from: i64, to: i64, v: &Clock, a: &Clock) {
        self.drive_with(from, to, v, a, None, 0);
    }

    fn close(&self) {
        self.sink.close(CloseReason::Unpublished);
    }

    fn video(&self, ts: u32, b: &Bytes) {
        self.sink.on_video(ts, b.clone()).unwrap();
    }

    fn audio(&self, ts: u32, b: &Bytes) {
        self.sink.on_audio(ts, b.clone()).unwrap();
    }
}

fn configs(h: &Harness, which_b: bool) {
    let fx = fx();
    if which_b {
        h.video(0, &fx.vcfg_b);
        h.audio(0, &fx.acfg_b);
    } else {
        h.video(0, &fx.vcfg_a);
        h.audio(0, &fx.acfg_a);
    }
}

struct PartInfo {
    msn: u64,
    index: u32,
    v: Option<TrafInfo>,
    a: Option<TrafInfo>,
    /// Source time (ms) of every video / audio sample, from the frame index in its payload.
    v_src: Vec<f64>,
    a_src: Vec<f64>,
}

fn be32(b: &[u8], p: usize) -> u32 {
    u32::from_be_bytes(b[p..p + 4].try_into().unwrap())
}

fn parts(rec: &Recorder) -> Vec<PartInfo> {
    rec.parts()
        .iter()
        .map(|p| {
            let t = parse_moof(&p.bytes);
            let v = t.iter().find(|x| x.track_id == 1).cloned();
            let au = t.iter().find(|x| x.track_id == 2).cloned();
            // mdat: video samples, then audio samples (fmp4.ts buildPart)
            let mut pos = be32(&p.bytes, 0) as usize + 8;
            let mut v_src = Vec::new();
            for s in v.iter().flat_map(|v| v.samples.iter()) {
                let idx = be32(&p.bytes, pos + s.size as usize - 4);
                pos += s.size as usize;
                v_src.push(f64::from(idx) * VSTEP as f64);
            }
            let mut a_src = Vec::new();
            for s in au.iter().flat_map(|a| a.samples.iter()) {
                let idx = be32(&p.bytes, pos + s.size as usize - 4);
                pos += s.size as usize;
                a_src.push(((f64::from(idx) * 1024000.0) / 44100.0).floor());
            }
            PartInfo {
                msn: p.msn,
                index: p.index,
                v,
                a: au,
                v_src,
                a_src,
            }
        })
        .collect()
}

fn discontinuities(rec: &Recorder) -> Vec<PipelineSegmentStart> {
    rec.segment_starts()
        .into_iter()
        .filter(|s| s.discontinuity)
        .collect()
}

fn no_fails(rec: &Recorder) {
    assert_eq!(rec.fails(), Vec::<String>::new());
}

/// Per track: every sample DTS strictly increases over the whole output, and every tfdt is non-decreasing.
fn expect_tfdt_monotonic(ps: &[PartInfo]) {
    for key in ["v", "a"] {
        let (mut last_base, mut last_dts) = (-1i64, -1i64);
        for p in ps {
            let Some(t) = (if key == "v" { &p.v } else { &p.a }) else {
                continue;
            };
            assert!(
                t.base_dts >= last_base,
                "{key} tfdt msn {}.{}",
                p.msn,
                p.index
            );
            last_base = t.base_dts;
            for d in sample_dts(t) {
                assert!(d > last_dts, "{key} sample msn {}.{}", p.msn, p.index);
                last_dts = d;
            }
        }
    }
}

struct Sk {
    src: f64,
    skew: f64,
}

/// A/V alignment at the new range, measured per sample against the source time (read from the payloads): skew = output time -
/// source time. For every audio sample of the segments from `from_msn` on, its skew differs from the skew of the video sample
/// nearest in source time by at most ALIGN_TOL_MS per jump event.
fn expect_aligned(ps: &[PartInfo], from_msn: u64, events: f64) {
    let (mut vs, mut aus): (Vec<Sk>, Vec<Sk>) = (Vec::new(), Vec::new());
    for p in ps {
        if p.msn < from_msn {
            continue;
        }
        if let Some(v) = &p.v {
            for (k, d) in sample_dts(v).into_iter().enumerate() {
                vs.push(Sk {
                    src: p.v_src[k],
                    skew: d as f64 / 90.0 - p.v_src[k],
                });
            }
        }
        if let Some(a) = &p.a {
            for (k, d) in sample_dts(a).into_iter().enumerate() {
                aus.push(Sk {
                    src: p.a_src[k],
                    skew: (d as f64 * 1000.0) / 44100.0 - p.a_src[k],
                });
            }
        }
    }
    assert!(vs.len() > 20);
    assert!(aus.len() > 20);
    let lo = vs.iter().map(|x| x.src).fold(f64::INFINITY, f64::min);
    let hi = vs.iter().map(|x| x.src).fold(f64::NEG_INFINITY, f64::max);
    let mut checked = 0;
    for x in &aus {
        if x.src < lo || x.src > hi {
            continue;
        }
        // reduce: the first of equally near samples stays
        let nearest = vs.iter().skip(1).fold(&vs[0], |m, y| {
            if (y.src - x.src).abs() < (m.src - x.src).abs() {
                y
            } else {
                m
            }
        });
        assert!(
            (x.skew - nearest.skew).abs() <= ALIGN_TOL_MS * events,
            "audio src {}",
            x.src
        );
        checked += 1;
    }
    assert!(checked > 20);
}

/// First video sample of the first part of segment `msn`: DTS in ms.
fn seg_start_ms(ps: &[PartInfo], msn: u64) -> f64 {
    ps.iter()
        .find(|p| p.msn == msn && p.index == 0)
        .unwrap()
        .v
        .as_ref()
        .unwrap()
        .base_dts as f64
        / 90.0
}

fn part0(ps: &[PartInfo], msn: u64) -> &PartInfo {
    ps.iter().find(|p| p.msn == msn && p.index == 0).unwrap()
}

fn includes(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Baseline stream vs the same stream with config / ignored tags re-sent with timestamp 0 every 400 ms.
fn resent(base: i64) -> (Harness, Harness) {
    let fx = fx();
    let baseline = harness();
    configs(&baseline, false);
    baseline.drive(0, 4000, &clock(base, &[]), &clock(base, &[]));
    baseline.close();

    let noisy = harness();
    configs(&noisy, false);
    let mut t = 0;
    while t < 4000 {
        noisy.drive(t, t + 400, &clock(base, &[]), &clock(base, &[]));
        noisy.video(0, &fx.vcfg_a); // unchanged configs with timestamp 0
        noisy.audio(0, &fx.acfg_a);
        noisy.video(0, &Bytes::from_static(&[0x57, 0, 0, 0, 0])); // video info / command frame (ignored)
        noisy.video(0, &Bytes::from_static(&[0x27, 0x02, 0, 0, 0])); // end of sequence (ignored)
        t += 400;
    }
    noisy.close();
    (baseline, noisy)
}

/// `media-timeline-pipeline.test.ts:217` "unchanged configs and ignored tags re-sent with timestamp 0: no new init, no new segment, output identical" (describe "V3: configuration and ignored tags are not timestamp events (R3.11)")
#[test]
fn unchanged_configs_and_ignored_tags_re_sent_with_timestamp_0_no_new_init_no_new_segment_output_identical()
 {
    let (baseline, noisy) = resent(1000);
    no_fails(&noisy.rec);
    assert_eq!(noisy.rec.inits().len(), 1);
    assert!(noisy.rec.segment_starts().iter().all(|s| !s.discontinuity));
    assert_eq!(digest(&noisy.rec.events()), digest(&baseline.rec.events()));
    assert!(noisy.rec.segment_ends().len() >= 3);
}

/// `media-timeline-pipeline.test.ts:226` "also with timestamps above 2^31: the re-sent timestamp 0 neither wraps nor jumps" (describe "V3: configuration and ignored tags are not timestamp events (R3.11)")
#[test]
fn also_with_timestamps_above_2_31_the_re_sent_timestamp_0_neither_wraps_nor_jumps() {
    let base = (1i64 << 31) + 12345;
    let (baseline, noisy) = resent(base);
    no_fails(&noisy.rec);
    assert_eq!(noisy.rec.inits().len(), 1);
    assert_eq!(discontinuities(&noisy.rec).len(), 0);
    assert_eq!(digest(&noisy.rec.events()), digest(&baseline.rec.events()));
    // output keeps the input timestamps (offset 0)
    assert_eq!(seg_start_ms(&parts(&noisy.rec), 0), base as f64);
}

/// `media-timeline-pipeline.test.ts:237` "a CHANGED config re-sent with timestamp 0 follows R3.4 (new init + discontinuity) and does not disturb the timeline" (describe "V3: configuration and ignored tags are not timestamp events (R3.11)")
#[test]
fn a_changed_config_re_sent_with_timestamp_0_follows_r3_4_new_init_discontinuity_and_does_not_disturb_the_timeline()
 {
    let fx = fx();
    let h = harness();
    configs(&h, false);
    let c = clock(1000, &[]);
    h.drive(0, 2000, &c, &c);
    h.video(0, &fx.vcfg_b);
    h.audio(0, &fx.acfg_b);
    h.drive(2000, 5000, &c, &c);
    h.close();
    no_fails(&h.rec);
    assert_eq!(
        h.rec.inits().iter().map(|i| i.version).collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(discontinuities(&h.rec).len(), 1);
    assert_eq!(discontinuities(&h.rec)[0].init_version, 1);
    expect_tfdt_monotonic(&parts(&h.rec));
}

/// `media-timeline-pipeline.test.ts:254` "a 16 ms backward step: trun DTS strictly increases, DTS + CTS stays the source PTS" (describe "V3: small backward video step keeps the PTS (R3.12)")
#[test]
fn a_16_ms_backward_step_trun_dts_strictly_increases_dts_cts_stays_the_source_pts() {
    let h = harness();
    configs(&h, false);
    const CTS: i64 = 80;
    // raw video timestamps: 20 ms steps, with frame 10 at -16 ms behind its predecessor (within tolerance 40)
    let mut raws: Vec<i64> = (0..120).map(|i| 1000 + i * VSTEP).collect();
    raws[10] = raws[9] - 16;
    raws[11] = raws[9] + VSTEP; // back on the grid
    for (i, &r) in raws.iter().enumerate() {
        h.sink
            .on_video(r as u32, v_frame(i as i64 % KEY_EVERY == 0, CTS, 0))
            .unwrap();
    }
    h.close();
    no_fails(&h.rec);
    assert_eq!(discontinuities(&h.rec).len(), 0);

    let mut samples: Vec<(i64, i64)> = Vec::new();
    for p in parts(&h.rec) {
        let v = p.v.as_ref().unwrap();
        let dts = sample_dts(v);
        for (k, s) in v.samples.iter().enumerate() {
            samples.push((dts[k], i64::from(s.cts.unwrap())));
        }
    }
    assert_eq!(samples.len(), raws.len());
    for i in 0..raws.len() {
        assert_eq!(
            samples[i].0 + samples[i].1,
            (raws[i] + CTS) * 90,
            "PTS of frame {i}"
        );
        if i > 0 {
            assert!(samples[i].0 > samples[i - 1].0);
        }
    }
    // frame 10 was moved forward to lastOut + 1 and its composition offset reduced by the same amount
    assert_eq!(samples[10].0, (raws[9] + 1) * 90);
    assert_eq!(samples[10].1, (CTS - 17) * 90);
    assert_eq!(samples[9].0, raws[9] * 90);
}

/// `media-timeline-pipeline.test.ts:284` "the thresholds come from PipelineDeps: -60 ms is beyond tolerance 40 (a jump), +1800 ms is beyond jump 1500" (describe "V3: small backward video step keeps the PTS (R3.12)")
#[test]
fn the_thresholds_come_from_pipeline_deps_60_ms_is_beyond_tolerance_40_a_jump_1800_ms_is_beyond_jump_1500()
 {
    let run = |raw: &dyn Fn(i64) -> i64, thresholds: bool| -> usize {
        let h = harness_with(thresholds);
        configs(&h, false);
        for i in 0..200 {
            h.sink
                .on_video(raw(i) as u32, v_frame(i % KEY_EVERY == 0, 0, 0))
                .unwrap();
        }
        h.close();
        discontinuities(&h.rec).len()
    };
    // -60 ms at i = 60
    let back60 = |i: i64| {
        if i < 60 {
            1000 + i * VSTEP
        } else {
            1000 + i * VSTEP - 60 - VSTEP
        }
    };
    assert_eq!(run(&back60, true), 1); // |d| = 60 > 40
    assert_eq!(run(&back60, false), 0); // defaults: tolerance 100
    let fwd = |i: i64| {
        if i < 60 {
            1000 + i * VSTEP
        } else {
            1000 + i * VSTEP + 1800
        }
    };
    assert_eq!(run(&fwd, true), 1); // 1820 > jump 1500
    assert_eq!(run(&fwd, false), 0); // derived default for maxSegmentDurationSec 4: 2000
}

const T: i64 = 3000; // a keyframe (index 150)

fn hint_before(rec: &Recorder, i: usize, msn: u64, index: u32) {
    match &rec.events()[i] {
        Ev::Hint(h) => assert_eq!((h.msn, h.index), (msn, index)),
        e => panic!("hint expected, got {e:?}"),
    }
}

fn seg_end_before(rec: &Recorder, i: usize, msn: u64) {
    match &rec.events()[i] {
        Ev::SegmentEnd(s) => assert_eq!(s.msn, msn),
        e => panic!("segmentEnd expected, got {e:?}"),
    }
}

/// `media-timeline-pipeline.test.ts:304` "jump on the keyframe: exactly one discontinuity segment, same initVersion, programDateTime = fake now, the keyframe starts it" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn jump_on_the_keyframe_exactly_one_discontinuity_segment_same_init_version_program_date_time_fake_now_the_keyframe_starts_it()
 {
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[(T, 60000)]);
    let a2 = clock(5000, &[(T, 60000)]);
    h.drive(0, T, &v, &a2);
    let before = h.rec.segment_starts().len() as u64;
    h.wall.set(NOW + 777_000); // the wall clock when the jumping keyframe arrives
    h.drive(T, T + 3000, &v, &a2);
    h.close();
    no_fails(&h.rec);

    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    assert_eq!(
        (d[0].init_version, d[0].program_date_time, d[0].msn),
        (0, NOW + 777_000, before)
    );
    assert_eq!(h.rec.inits().len(), 1);
    // the flushed segment ended, a hint announced part 0 of the new one, then the segment started
    let i_start = h
        .rec
        .events()
        .iter()
        .position(|e| matches!(e, Ev::SegmentStart(s) if *s == d[0]))
        .unwrap();
    hint_before(&h.rec, i_start - 1, d[0].msn, 0);
    seg_end_before(&h.rec, i_start - 2, d[0].msn - 1);

    let ps = parts(&h.rec);
    let first = part0(&ps, d[0].msn);
    // the keyframe itself is the first sample (sync flag), starting at the range start = last output + part target
    assert_eq!(first.v.as_ref().unwrap().samples[0].flags, 0x02000000);
    let old_end = ps
        .iter()
        .filter(|p| p.msn < d[0].msn)
        .map(|p| {
            let v = p.v.as_ref().unwrap();
            (*sample_dts(v).last().unwrap() + i64::from(v.samples.last().unwrap().duration)) as f64
                / 90.0
        })
        .fold(f64::NEG_INFINITY, f64::max);
    let first_base = first.v.as_ref().unwrap().base_dts as f64 / 90.0;
    assert!(first_base >= old_end);
    assert!(first_base <= old_end + PART_TARGET_MS + VSTEP as f64);
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
    // msn is continuous
    let starts = h.rec.segment_starts();
    assert_eq!(
        starts.iter().map(|s| s.msn).collect::<Vec<_>>(),
        (0..starts.len() as u64).collect::<Vec<_>>()
    );
}

/// `media-timeline-pipeline.test.ts:339` "jump on a non-keyframe: waits for the next keyframe of the new range; frames in between are dropped" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn jump_on_a_non_keyframe_waits_for_the_next_keyframe_of_the_new_range_frames_in_between_are_dropped()
 {
    let h = harness();
    configs(&h, false);
    let j = 3200; // not a keyframe
    let v = clock(5000, &[(j, 60000)]);
    let a2 = clock(5000, &[(j, 60000)]);
    h.drive(0, 4000, &v, &a2);
    h.wall.set(NOW + 555_000);
    h.drive(4000, 7000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    assert_eq!(
        (d[0].init_version, d[0].program_date_time),
        (0, NOW + 555_000)
    );
    let ps = parts(&h.rec);
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
}

/// `media-timeline-pipeline.test.ts:358` "video-only jump (audio keeps its clock): audio is present in part 0 of the new segment, aligned within one audio frame" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn video_only_jump_audio_keeps_its_clock_audio_is_present_in_part_0_of_the_new_segment_aligned_within_one_audio_frame()
 {
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[(T, 60000)]);
    let a2 = clock(5000, &[]);
    h.drive(0, T, &v, &a2);
    h.wall.set(NOW + 321_000);
    h.drive(T, T + 3000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    assert_eq!(
        (d[0].init_version, d[0].program_date_time),
        (0, NOW + 321_000)
    );
    let ps = parts(&h.rec);
    let p0 = part0(&ps, d[0].msn);
    assert!(p0.a.is_some(), "part 0 of the new segment has audio");
    assert!(!p0.a.as_ref().unwrap().samples.is_empty());
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
}

/// `media-timeline-pipeline.test.ts:379` "audio-only jump (video keeps its clock): no discontinuity from the video side, one jump, still aligned" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn audio_only_jump_video_keeps_its_clock_no_discontinuity_from_the_video_side_one_jump_still_aligned()
 {
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[]);
    let a2 = clock(5000, &[(T + 5, 60000)]);
    h.drive(0, T + 3000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    let ps = parts(&h.rec);
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
}

/// `media-timeline-pipeline.test.ts:394` "both tracks jump, video first, with old-clock audio frames interleaved: one discontinuity, aligned" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn both_tracks_jump_video_first_with_old_clock_audio_frames_interleaved_one_discontinuity_aligned()
{
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[(T, 60000)]);
    let a2 = clock(5000, &[(T + 60, 60000)]); // 2-3 old-clock audio frames after the video jump
    h.drive(0, T + 3000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].init_version, 0);
    let ps = parts(&h.rec);
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
    // the audio of part 0 of the new segment starts within one frame of the video (old-clock frames dropped or aligned)
    assert!(part0(&ps, d[0].msn).a.is_some());
}

/// `media-timeline-pipeline.test.ts:413` "stale-audio drop: with audio 100 ms behind video, the first segment after the jump has no audio more than one frame before its start" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn stale_audio_drop_with_audio_100_ms_behind_video_the_first_segment_after_the_jump_has_no_audio_more_than_one_frame_before_its_start()
 {
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[(T, 60000)]);
    let a2 = clock(4900, &[(T + 60, 60000)]); // audio timestamps 100 ms behind, old-clock frames after the jump
    h.drive(0, T + 3000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    let ps = parts(&h.rec);
    let start = seg_start_ms(&ps, d[0].msn);
    let first: Vec<i64> = ps
        .iter()
        .filter(|p| p.msn == d[0].msn)
        .flat_map(|p| p.a.as_ref().map(sample_dts).unwrap_or_default())
        .collect();
    assert!(first.len() > 10);
    for dts in first {
        assert!(
            (dts as f64 * 1000.0) / 44100.0 >= start - AUDIO_FRAME_MS - 1.0,
            "audio dts in the first segment after the jump"
        );
    }
    expect_tfdt_monotonic(&ps);
    // the segments after it are not subject to the drop: audio there is complete (one frame per 23.2 ms)
    let later: Vec<f64> = ps
        .iter()
        .filter(|p| p.msn == d[0].msn + 1)
        .flat_map(|p| p.a_src.clone())
        .collect();
    for i in 1..later.len() {
        assert!(later[i] - later[i - 1] <= 24.0);
    }
}

/// `media-timeline-pipeline.test.ts:434` "both tracks jump, audio first: one discontinuity, aligned" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn both_tracks_jump_audio_first_one_discontinuity_aligned() {
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[(T + 80, 60000)]);
    let a2 = clock(5000, &[(T, 60000)]);
    h.drive(0, T + 4000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    let ps = parts(&h.rec);
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
}

/// `media-timeline-pipeline.test.ts:449` "both tracks jump back to 0, video first, old-clock audio interleaved: one discontinuity, output never decreases" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn both_tracks_jump_back_to_0_video_first_old_clock_audio_interleaved_one_discontinuity_output_never_decreases()
 {
    let h = harness();
    configs(&h, false);
    let back = -(5000 + T);
    let v = clock(5000, &[(T, back)]);
    let a2 = clock(5000, &[(T + 60, back)]);
    h.drive(0, T + 3000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    let ps = parts(&h.rec);
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
}

/// `media-timeline-pipeline.test.ts:465` "a second jump while the first is pending still gives one discontinuity segment" (describe "V3: timestamp jump after ready (R3.13)")
#[test]
fn a_second_jump_while_the_first_is_pending_still_gives_one_discontinuity_segment() {
    let h = harness();
    configs(&h, false);
    let j = 3200; // non-keyframe: pending until 4000
    let v = clock(5000, &[(j, 60000), (j + 300, 60000)]);
    let a2 = clock(5000, &[(j + 360, 120000)]);
    h.drive(0, 7000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    let ps = parts(&h.rec);
    expect_tfdt_monotonic(&ps);
    expect_aligned(&ps, d[0].msn, 1.0);
}

/// `media-timeline-pipeline.test.ts:485` "jump, then a changed config while pending: one discontinuity segment with the new initVersion and a re-anchored programDateTime" (describe "V3: jump combined with configuration changes")
#[test]
fn jump_then_a_changed_config_while_pending_one_discontinuity_segment_with_the_new_init_version_and_a_re_anchored_program_date_time()
 {
    let fx = fx();
    let h = harness();
    configs(&h, false);
    let j = 3200; // non-keyframe, so the segment stays pending until the keyframe at 4000
    let v = clock(5000, &[(j, 60000)]);
    let a2 = clock(5000, &[(j, 60000)]);
    h.drive(0, 3600, &v, &a2);
    assert!(!h.rec.segment_ends().is_empty());
    let starts_before = h.rec.segment_starts().len();
    h.video(raw_of(&v, 3600), &fx.vcfg_b); // changed configuration while pending (cutter closed)
    h.audio(raw_of(&a2, 3600), &fx.acfg_b);
    h.wall.set(NOW + 888_000);
    h.drive(3600, 7000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    assert!(h.rec.segment_starts().len() > starts_before);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 1);
    assert_eq!(
        (d[0].init_version, d[0].program_date_time),
        (1, NOW + 888_000)
    );
    let inits = h.rec.inits();
    assert_eq!(inits.iter().map(|i| i.version).collect::<Vec<_>>(), [0, 1]);
    assert_eq!(
        (
            inits[1].info.width,
            inits[1].info.height,
            inits[1].info.sample_rate
        ),
        (640, 360, 48000)
    );
    // audio is on the 48 kHz tick grid after the rate change
    let ps = parts(&h.rec);
    let p0 = part0(&ps, d[0].msn);
    assert!(p0.a.is_some());
    let skew = |p: &PartInfo| -> f64 {
        ((p.a.as_ref().unwrap().base_dts as f64 * 1000.0) / 48000.0
            - p.v.as_ref().unwrap().base_dts as f64 / 90.0)
            .abs()
    };
    assert!(skew(p0) <= (1024.0 * 1000.0) / 48000.0);
    for p in ps
        .iter()
        .filter(|x| x.msn >= d[0].msn && x.v.is_some() && x.a.is_some())
    {
        assert!(
            skew(p) <= (1024.0 * 1000.0) / 48000.0,
            "msn {}.{}",
            p.msn,
            p.index
        );
    }
}

/// `media-timeline-pipeline.test.ts:517` "a later config-change-only discontinuity does not re-anchor programDateTime" (describe "V3: jump combined with configuration changes")
#[test]
fn a_later_config_change_only_discontinuity_does_not_re_anchor_program_date_time() {
    let fx = fx();
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[(T, 60000)]);
    let a2 = clock(5000, &[(T, 60000)]);
    h.drive(0, T, &v, &a2);
    h.wall.set(NOW + 100_000);
    h.drive(T, T + 3000, &v, &a2); // jump segment anchored at NOW + 100000
    h.wall.set(NOW + 9_999_000); // a config change must not read the clock again
    h.video(raw_of(&v, T + 3000), &fx.vcfg_b);
    h.audio(raw_of(&a2, T + 3000), &fx.acfg_b);
    h.drive(T + 3000, T + 6000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    let d = discontinuities(&h.rec);
    assert_eq!(d.len(), 2);
    assert_eq!(
        (d[0].init_version, d[0].program_date_time),
        (0, NOW + 100_000)
    );
    assert_eq!(d[1].init_version, 1);
    let ps = parts(&h.rec);
    let expected =
        NOW as f64 + 100_000.0 + (seg_start_ms(&ps, d[1].msn) - seg_start_ms(&ps, d[0].msn));
    // Math.round: half up
    assert_eq!(d[1].program_date_time, (expected + 0.5).floor() as i64);
    assert_ne!(d[1].program_date_time, NOW + 9_999_000);
}

/// `media-timeline-pipeline.test.ts:543` "a jump before the first part: no discontinuity, one init, the first segment restarts at the next keyframe" (describe "V3: jump before ready (R3.13, D8)")
#[test]
fn a_jump_before_the_first_part_no_discontinuity_one_init_the_first_segment_restarts_at_the_next_keyframe()
 {
    let h = harness();
    configs(&h, false);
    let j = 200; // the first part (400 ms) is not out yet
    let v = clock(5000, &[(j, 60000)]);
    let a2 = clock(5000, &[(j, 60000)]);
    h.drive(0, j, &v, &a2);
    assert_eq!(h.rec.count("ready"), 0);
    h.wall.set(NOW + 444_000);
    h.drive(j, 4000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    assert_eq!(h.rec.inits().len(), 1);
    let starts = h.rec.segment_starts();
    assert_eq!(
        (
            starts[0].msn,
            starts[0].init_version,
            starts[0].discontinuity
        ),
        (0, 0, false)
    );
    assert!(starts.iter().all(|s| !s.discontinuity));
    // the unpublished segment was discarded: the stream (re)starts at the keyframe at t = 1000 (anchor cleared)
    assert_eq!(starts[0].program_date_time, NOW + 444_000);
    let ps = parts(&h.rec);
    assert_eq!(ps[0].msn, 0);
    expect_tfdt_monotonic(&ps);
}

/// `media-timeline-pipeline.test.ts:566` "a jump before ready, then a CHANGED video config before the next keyframe: the init built for the first segment reflects config B (R3.4), version 0, no discontinuity" (describe "V3: jump before ready (R3.13, D8)")
#[test]
fn a_jump_before_ready_then_a_changed_video_config_before_the_next_keyframe_the_init_built_for_the_first_segment_reflects_config_b_r3_4_version_0_no_discontinuity()
 {
    let fx = fx();
    let h = harness();
    configs(&h, false); // config A (320x240)
    let j = 200; // non-keyframe; the cutter is open (keyframe at 0) but no part is out yet
    let v = clock(5000, &[(j, 60000)]);
    let a2 = clock(5000, &[(j, 60000)]);
    h.drive(0, 400, &v, &a2); // the jump at 200 discards the unpublished segment
    assert_eq!(h.rec.count("ready"), 0);
    assert_eq!(h.rec.count("part"), 0);
    h.video(raw_of(&v, 400), &fx.vcfg_b); // changed config (640x360) while no segment is open, before the next keyframe
    h.drive(400, 4000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    assert_eq!(h.rec.count("ready"), 1);
    let inits = h.rec.inits();
    assert_eq!(inits.len(), 1);
    assert_eq!(inits[0].version, 0);
    assert_eq!((inits[0].info.width, inits[0].info.height), (640, 360));
    assert!(includes(&inits[0].bytes, &fx.vcfg_b[5..])); // the avcC of config B
    assert!(!includes(&inits[0].bytes, &fx.vcfg_a[5..]));
    let starts = h.rec.segment_starts();
    assert_eq!(
        (
            starts[0].msn,
            starts[0].init_version,
            starts[0].discontinuity
        ),
        (0, 0, false)
    );
    assert_eq!(discontinuities(&h.rec).len(), 0);
}

/// `media-timeline-pipeline.test.ts:591` "an audio-only jump before ready is also silent" (describe "V3: jump before ready (R3.13, D8)")
#[test]
fn an_audio_only_jump_before_ready_is_also_silent() {
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[]);
    let a2 = clock(5000, &[(150, 60000)]);
    h.drive(0, 4000, &v, &a2);
    h.close();
    no_fails(&h.rec);
    assert_eq!(discontinuities(&h.rec).len(), 0);
    assert_eq!(h.rec.inits().len(), 1);
    expect_tfdt_monotonic(&parts(&h.rec));
}

/// `noKeys` of the describe "V3: waiting for the first keyframe after a discontinuity is bounded (D9, R5.1)": no keyframe after the event.
fn no_keys(i: i64) -> bool {
    i < T / VSTEP && i % KEY_EVERY == 0
}

/// `media-timeline-pipeline.test.ts:609` "after a jump: segment_too_long once a video frame is more than 4 s after the last flushed frame" (describe "V3: waiting for the first keyframe after a discontinuity is bounded (D9, R5.1)")
#[test]
fn after_a_jump_segment_too_long_once_a_video_frame_is_more_than_4_s_after_the_last_flushed_frame()
{
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[(T, 60000)]);
    let a2 = clock(5000, &[(T, 60000)]);
    h.drive(0, T, &v, &a2);
    no_fails(&h.rec);
    h.drive_with(T, T + 10000, &v, &a2, Some(&no_keys), 0);
    assert_eq!(h.rec.fails(), ["segment_too_long"]);
}

/// `media-timeline-pipeline.test.ts:620` "after a config change: segment_too_long as well" (describe "V3: waiting for the first keyframe after a discontinuity is bounded (D9, R5.1)")
#[test]
fn after_a_config_change_segment_too_long_as_well() {
    let fx = fx();
    let h = harness();
    configs(&h, false);
    let v = clock(5000, &[]);
    h.drive(0, T, &v, &v);
    h.video(raw_of(&v, T), &fx.vcfg_b);
    h.audio(raw_of(&v, T), &fx.acfg_b);
    h.drive_with(T, T + 10000, &v, &v, Some(&no_keys), 0);
    assert_eq!(h.rec.fails(), ["segment_too_long"]);
}

/// `media-timeline-pipeline.test.ts:631` "the bound is exact: 4000 ms after the last flushed video frame is the limit" (describe "V3: waiting for the first keyframe after a discontinuity is bounded (D9, R5.1)")
#[test]
fn the_bound_is_exact_4000_ms_after_the_last_flushed_video_frame_is_the_limit() {
    // Last video frame flushed: source 2980 -> out 7980. Last audio before the jump: source 2995 -> out 7995. The jump
    // frame (source 3000) starts the new range at S = 7995 + partTarget 400 = 8395; a frame at source 3000 + x has out
    // 8395 + x, i.e. 415 + x after the last flushed frame. x = 3580 -> 3995 ms (accepted), x = 3600 -> 4015 ms (fails).
    let failures = |key_at: i64| -> Vec<String> {
        let h = harness();
        configs(&h, false);
        let v = clock(5000, &[(T, 60000)]);
        let a2 = clock(5000, &[(T, 60000)]);
        h.drive(0, T, &v, &a2);
        let keys = move |i: i64| i * VSTEP == key_at;
        h.drive_with(T, T + 6000, &v, &a2, Some(&keys), 0);
        h.rec.fails()
    };
    assert_eq!(failures(T + 3580), Vec::<String>::new());
    assert_eq!(failures(T + 3600), ["segment_too_long"]);
}

/// `media-timeline-pipeline.test.ts:650` "a stream with continuous timestamps never reports a discontinuity or a fail, and keeps its timestamps" (describe "V3: a normal stream is unchanged")
#[test]
fn a_stream_with_continuous_timestamps_never_reports_a_discontinuity_or_a_fail_and_keeps_its_timestamps()
 {
    let h = harness();
    configs(&h, false);
    let c = clock(1234, &[]);
    h.drive(0, 6000, &c, &c);
    h.close();
    no_fails(&h.rec);
    assert_eq!(discontinuities(&h.rec).len(), 0);
    assert_eq!(seg_start_ms(&parts(&h.rec), 0), 1234.0);
}
