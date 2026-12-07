//! RT: translation of `test/media-pipeline.test.ts` of the Node engine: all 18 of its `it` cases. The 18th, "every live playlist has
//! exactly one PRELOAD-HINT …" (line 329, describe "V5: live playlist across a codec config change (pipeline -> store -> renderer)"
//! at line 326), needs the hls store and was added in T6 (the other 17 came with T5b). None of the titles is templated. Each doc
//! comment gives the exact Node title and its line in `test/media-pipeline.test.ts`.
//!
//! `beforeAll` (the four FFmpeg-generated FLVs) runs once per test process. Golden-hash tracking is dropped by design.

mod helpers;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;

use bytes::Bytes;
use helpers::media::{
    Ev, FlvTag, Recorder, create_media_pipeline_with, digest, feed, ffmpeg_decode, ffmpeg_flv,
    ffprobe_streams, hls, pipeline_deps, pipeline_with_now, read_flv, recorder, scratch_dir,
};
use neolab_media_engine::hls::playlist::render_playlist;
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::media::aac::parse_audio_specific_config;
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::pipeline::{PipelineSink, codec_string};
use neolab_media_engine::media::rendition::{
    InitInfo, PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
};
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink, SinkControl};

const NOW: i64 = 1_700_000_000_000;

struct Fx {
    dir: PathBuf,
    a: Vec<FlvTag>,
    b: Vec<FlvTag>,
}

fn fx() -> &'static Fx {
    static FX: OnceLock<Fx> = OnceLock::new();
    FX.get_or_init(|| {
        let dir = scratch_dir("t5b-media-pipeline");
        ffmpeg_flv(&dir.join("a.flv"), "320x240", "30", 44100, 6, 60, None);
        ffmpeg_flv(&dir.join("b.flv"), "640x360", "30", 48000, 5, 60, None);
        ffmpeg_flv(&dir.join("g250.flv"), "320x240", "30", 44100, 20, 250, None);
        ffmpeg_flv(&dir.join("g600.flv"), "320x240", "30", 44100, 25, 600, None);
        Fx {
            a: read_flv(&dir.join("a.flv")),
            b: read_flv(&dir.join("b.flv")),
            dir,
        }
    })
}

fn run(tags: &[FlvTag]) -> (Recorder, PipelineSink) {
    run_close(tags, true)
}

fn run_close(tags: &[FlvTag], close: bool) -> (Recorder, PipelineSink) {
    let rec = recorder();
    let sink = pipeline_with_now(&rec, NOW);
    feed(&sink, tags, 0);
    if close {
        sink.close(CloseReason::Unpublished);
    }
    (rec, sink)
}

fn segment_bytes(rec: &Recorder, msn: u64) -> Vec<u8> {
    rec.parts()
        .iter()
        .filter(|p| p.msn == msn)
        .flat_map(|p| p.bytes.to_vec())
        .collect()
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn max_ts(tags: &[FlvTag]) -> u32 {
    tags.iter().map(|t| t.ts).max().unwrap()
}

fn is_video_cfg(t: &FlvTag) -> bool {
    t.kind == 9 && t.body[1] == 0
}

fn is_audio_cfg(t: &FlvTag) -> bool {
    t.kind == 8 && t.body[1] == 0
}

fn decodes(f: &std::path::Path) -> (Option<i32>, String) {
    ffmpeg_decode(f)
}

/// `media-pipeline.test.ts:44` "init + one part and init + one full segment decode as h264 320x240 + aac"
#[test]
fn init_one_part_and_init_one_full_segment_decode_as_h264_320x240_aac() {
    let fx = fx();
    let (rec, _) = run(&fx.a);
    let init = rec.inits()[0].bytes.clone();
    let parts = rec.parts();
    let part0 = &parts[0];
    assert_eq!(part0.msn, 0);
    assert!(part0.independent);
    let part_file = fx.dir.join("pipeline-init+part.mp4");
    let seg_file = fx.dir.join("pipeline-init+segment.mp4");
    std::fs::write(&part_file, concat(&[&init, &part0.bytes])).unwrap();
    let seg0_parts = parts.iter().filter(|p| p.msn == 0).count();
    assert!(seg0_parts > 3);
    std::fs::write(&seg_file, concat(&[&init, &segment_bytes(&rec, 0)])).unwrap();
    for f in [&part_file, &seg_file] {
        let probe = ffprobe_streams(f);
        let v = probe.iter().find(|s| s.codec_name == "h264").unwrap();
        let au = probe.iter().find(|s| s.codec_name == "aac").unwrap();
        assert_eq!((v.width, v.height), (Some(320), Some(240)));
        assert_eq!(au.sample_rate.as_deref(), Some("44100"));
        let dec = decodes(f);
        assert_eq!(dec.1, "");
        assert_eq!(dec.0, Some(0));
    }
}

/// `media-pipeline.test.ts:68` "every segment decodes with init and the whole stream is emitted in order"
#[test]
fn every_segment_decodes_with_init_and_the_whole_stream_is_emitted_in_order() {
    let fx = fx();
    let (rec, _) = run(&fx.a);
    let inits = rec.inits();
    assert_eq!(inits.len(), 1);
    let segs = rec.segment_ends();
    assert!(segs.len() >= 3);
    for s in &segs[..3] {
        let f = fx.dir.join(format!("pipeline-seg-{}.mp4", s.msn));
        std::fs::write(&f, concat(&[&inits[0].bytes, &segment_bytes(&rec, s.msn)])).unwrap();
        let dec = decodes(&f);
        assert_eq!(dec.1, "");
        assert_eq!(dec.0, Some(0));
    }
    assert!((segs[0].duration_sec - 2.0).abs() < 0.05); // toBeCloseTo(2, 1)
}

/// `media-pipeline.test.ts:86` "emits init -> segmentStart -> part, ready right after the first part, hint after every non-final part"
#[test]
fn emits_init_segment_start_part_ready_right_after_the_first_part_hint_after_every_non_final_part()
{
    let (rec, _) = run(&fx().a);
    let ev = rec.events();
    assert_eq!(ev[0].name(), "init");
    match &ev[1] {
        Ev::SegmentStart(s) => assert_eq!(
            (s.msn, s.init_version, s.discontinuity, s.program_date_time),
            (0, 0, false, NOW)
        ),
        e => panic!("segmentStart expected, got {e:?}"),
    }
    assert_eq!(ev[2].name(), "part");
    assert_eq!(ev[3].name(), "ready");
    assert_eq!(rec.count("ready"), 1);
    let flat: Vec<&Ev> = ev
        .iter()
        .filter(|e| matches!(e, Ev::Part(_) | Ev::Hint(_)))
        .collect();
    for (i, e) in flat.iter().enumerate() {
        if let Ev::Hint(h) = e {
            match flat[i + 1] {
                Ev::Part(p) => assert_eq!((p.msn, p.index), (h.msn, h.index)),
                other => panic!("a part must follow the hint, got {other:?}"),
            }
        }
    }
    assert_eq!(rec.hints().len(), rec.parts().len() - 1);
    // programDateTime = wall clock at first sample + DTS offset of the segment start
    let starts = rec.segment_starts();
    let d = starts[1].program_date_time - starts[0].program_date_time;
    assert!(d >= 1999);
    assert!(d <= 2001);
    assert_eq!(rec.count("end"), 1);
    assert_eq!(ev.last().unwrap().name(), "end");
}

/// `media-pipeline.test.ts:107` "close after ready: final part, segmentEnd, end, and no trailing hint"
#[test]
fn close_after_ready_final_part_segment_end_end_and_no_trailing_hint() {
    let tags: Vec<FlvTag> = fx().a.iter().filter(|t| t.ts <= 1300).cloned().collect();
    let (rec, _) = run(&tags);
    let ev = rec.events();
    let tail = &ev[ev.len() - 3..];
    assert_eq!(
        tail.iter().map(Ev::name).collect::<Vec<_>>(),
        ["part", "segmentEnd", "end"]
    );
    let last_hint = *rec.hints().last().unwrap();
    let Ev::Part(final_part) = &tail[0] else {
        panic!()
    };
    assert_eq!(
        (last_hint.msn, last_hint.index),
        (final_part.msn, final_part.index)
    );
    assert_eq!(ev[ev.len() - 4].name(), "hint");
    let Ev::SegmentEnd(seg) = &tail[1] else {
        panic!()
    };
    let sum: f64 = rec
        .parts()
        .iter()
        .filter(|p| p.msn == seg.msn)
        .fold(0.0, |n, p| n + p.duration_sec);
    assert!((seg.duration_sec - sum).abs() < 0.5e-9); // toBeCloseTo(sum, 9)
}

/// `media-pipeline.test.ts:120` "close before ready emits only end"
#[test]
fn close_before_ready_emits_only_end() {
    let tags: Vec<FlvTag> = fx().a.iter().filter(|t| t.ts <= 100).cloned().collect();
    let (rec, _) = run(&tags);
    assert_eq!(rec.names(), ["end"]);
    let (empty, _) = run(&[]);
    assert_eq!(empty.names(), ["end"]);
}

/// `media-pipeline.test.ts:127` "drops video before the first keyframe and audio before the first segment; needs both configs"
#[test]
fn drops_video_before_the_first_keyframe_and_audio_before_the_first_segment_needs_both_configs() {
    let a = &fx().a;
    let video_cfg = a.iter().find(|t| is_video_cfg(t)).unwrap().clone();
    let audio_cfg = a.iter().find(|t| is_audio_cfg(t)).unwrap().clone();
    let frames: Vec<FlvTag> = a
        .iter()
        .filter(|t| t.kind == 9 && t.body[1] == 1)
        .cloned()
        .collect();
    // video-only stream never becomes ready
    let mut v_only = vec![video_cfg.clone()];
    v_only.extend(frames.iter().cloned());
    let (rec, _) = run_close(&v_only, true);
    assert_eq!(rec.names(), ["end"]);
    // a non-key frame before the first keyframe is dropped
    let rec2 = recorder();
    let sink = pipeline_with_now(&rec2, NOW);
    sink.on_video(0, video_cfg.body.clone()).unwrap();
    sink.on_audio(0, audio_cfg.body.clone()).unwrap();
    let inter = Bytes::copy_from_slice(&frames.iter().find(|f| f.body[0] == 0x27).unwrap().body);
    sink.on_video(0, inter).unwrap();
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec2.names(), ["end"]);
}

/// `media-pipeline.test.ts:145` "the same input produces byte-identical output (deterministic)"
#[test]
fn the_same_input_produces_byte_identical_output_deterministic() {
    let a = &fx().a;
    assert_eq!(digest(&run(a).0.events()), digest(&run(a).0.events()));
}

/// `media-pipeline.test.ts:151` "accepts -g 250 at 30 fps with the default config" (describe "V4: maximum segment duration")
#[test]
fn accepts_g_250_at_30_fps_with_the_default_config() {
    let tags = read_flv(&fx().dir.join("g250.flv"));
    let (rec, _) = run(&tags);
    assert!(rec.fails().is_empty());
    let ends = rec.segment_ends();
    assert!(ends.len() >= 2);
    assert!((ends[0].duration_sec - 250.0 / 30.0).abs() < 0.05); // toBeCloseTo(250 / 30, 1)
    for e in &ends {
        assert!(e.duration_sec <= 12.0);
    }
}

/// `media-pipeline.test.ts:160` "-g 600 at 30 fps fails with segment_too_long when the open segment plus one frame passes 12 s, before the 2nd keyframe" (describe "V4: maximum segment duration")
#[test]
fn g_600_at_30_fps_fails_with_segment_too_long_when_the_open_segment_plus_one_frame_passes_12_s_before_the_2nd_keyframe()
 {
    let tags = read_flv(&fx().dir.join("g600.flv"));
    let rec = recorder();
    let last_ts = Rc::new(Cell::new(-1i64));
    let fail_ts = Rc::new(Cell::new(-1i64));
    let ctl = {
        let (r, f, l) = (rec.ctl.clone(), rec.ctl.clone(), rec.ctl.clone());
        let (last_ts, fail_ts) = (last_ts.clone(), fail_ts.clone());
        SinkControl::new(
            move || r.ready(),
            move |d| {
                fail_ts.set(last_ts.get());
                f.fail(d);
            },
            move |d| l.limit_exceeded(d),
        )
    };
    let mut deps = pipeline_deps(&rec, hls());
    deps.now = Some(Rc::new(|| NOW));
    let sink = create_media_pipeline_with(deps, ctl);
    for t in &tags {
        last_ts.set(i64::from(t.ts));
        if t.kind == 9 {
            sink.on_video(t.ts, t.body.clone()).unwrap();
        } else if t.kind == 8 {
            sink.on_audio(t.ts, t.body.clone()).unwrap();
        }
    }
    assert_eq!(rec.fails(), ["segment_too_long"]);
    // the last frame could end the segment at ts + 1 frame (33 ms): rejected as soon as that passes 12 s
    assert!(fail_ts.get() > 11_900);
    assert!(fail_ts.get() <= 12_000);
    assert_eq!(rec.segment_starts().len(), 1); // the 2nd keyframe (20 s) never started a segment
    // input after fail() is ignored
    assert!(rec.parts().iter().all(|p| p.msn == 0));
    sink.close(CloseReason::ProtocolError);
    assert_eq!(rec.events().last().unwrap().name(), "end");
}

/// `media-pipeline.test.ts:187` "a->b gives exactly one new init version and one discontinuity; both sides decode" (describe "V5: codec config change")
#[test]
fn a_b_gives_exactly_one_new_init_version_and_one_discontinuity_both_sides_decode() {
    let fx = fx();
    let rec = recorder();
    let sink = pipeline_with_now(&rec, NOW);
    feed(&sink, &fx.a, 0);
    feed(&sink, &fx.b, max_ts(&fx.a) + 100);
    sink.close(CloseReason::Unpublished);
    assert!(rec.fails().is_empty());
    let inits = rec.inits();
    assert_eq!(inits.iter().map(|i| i.version).collect::<Vec<_>>(), [0, 1]);
    let starts = rec.segment_starts();
    let discont: Vec<_> = starts.iter().filter(|s| s.discontinuity).collect();
    assert_eq!(discont.len(), 1);
    assert_eq!(discont[0].init_version, 1);
    for s in &starts {
        assert_eq!(s.init_version, if s.msn < discont[0].msn { 0 } else { 1 });
    }
    // order: init(1) comes right before the discontinuity segment start, after the previous segment ended and the
    // hint of the new segment's part 0 (so the live playlist keeps a PRELOAD-HINT while waiting for the keyframe)
    let ev = rec.events();
    let i_init1 = ev
        .iter()
        .position(|e| matches!(e, Ev::Init { version: 1, .. }))
        .unwrap();
    match &ev[i_init1 + 1] {
        Ev::SegmentStart(s) => assert!(s.discontinuity && s.msn == discont[0].msn),
        e => panic!("{e:?}"),
    }
    match &ev[i_init1 - 1] {
        Ev::Hint(h) => assert_eq!((h.msn, h.index), (discont[0].msn, 0)),
        e => panic!("{e:?}"),
    }
    match &ev[i_init1 - 2] {
        Ev::SegmentEnd(s) => assert_eq!(s.msn, discont[0].msn - 1),
        e => panic!("{e:?}"),
    }
    // msn is continuous across the change
    assert_eq!(
        starts.iter().map(|s| s.msn).collect::<Vec<_>>(),
        (0..starts.len() as u64).collect::<Vec<_>>()
    );

    // pre-change side
    let f0 = fx.dir.join("v5-a.mp4");
    std::fs::write(&f0, concat(&[&inits[0].bytes, &segment_bytes(&rec, 0)])).unwrap();
    assert_eq!(decodes(&f0), (Some(0), String::new()));

    // post-change side: init alone reports 640x360 / 48000, and its first segment decodes
    let init_file = fx.dir.join("v5-init1.mp4");
    std::fs::write(&init_file, &inits[1].bytes).unwrap();
    let probe = ffprobe_streams(&init_file);
    let v = probe.iter().find(|s| s.codec_name == "h264").unwrap();
    assert_eq!((v.width, v.height), (Some(640), Some(360)));
    let au = probe.iter().find(|s| s.codec_name == "aac").unwrap();
    assert_eq!(au.sample_rate.as_deref(), Some("48000"));
    let f1 = fx.dir.join("v5-b.mp4");
    std::fs::write(
        &f1,
        concat(&[&inits[1].bytes, &segment_bytes(&rec, discont[0].msn)]),
    )
    .unwrap();
    assert_eq!(decodes(&f1), (Some(0), String::new()));
    let v = ffprobe_streams(&f1)
        .into_iter()
        .find(|s| s.codec_name == "h264")
        .unwrap();
    assert_eq!((v.width, v.height), (Some(640), Some(360)));
}

/// `media-pipeline.test.ts:227` "re-feeding a's identical config mid-stream changes nothing" (describe "V5: codec config change")
#[test]
fn re_feeding_a_s_identical_config_mid_stream_changes_nothing() {
    let a = &fx().a;
    let baseline = run(a).0.events();
    let rec = recorder();
    let sink = pipeline_with_now(&rec, NOW);
    let vcfg = a.iter().find(|t| is_video_cfg(t)).unwrap();
    let acfg = a.iter().find(|t| is_audio_cfg(t)).unwrap();
    let (mut last_v, mut last_a, mut n) = (0, 0, 0);
    for t in a {
        if t.kind == 9 {
            sink.on_video(t.ts, t.body.clone()).unwrap();
            last_v = t.ts;
        } else if t.kind == 8 {
            sink.on_audio(t.ts, t.body.clone()).unwrap();
            last_a = t.ts;
        }
        n += 1;
        if n % 40 == 0 {
            sink.on_video(last_v, vcfg.body.clone()).unwrap();
            sink.on_audio(last_a, acfg.body.clone()).unwrap();
        }
    }
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.inits().len(), 1);
    assert!(!rec.segment_starts().iter().any(|s| s.discontinuity));
    assert_eq!(digest(&rec.events()), digest(&baseline));
}

/// `media-pipeline.test.ts:250` "before ready, a changed config just replaces the stored one (no discontinuity, one init)" (describe "V5: codec config change")
#[test]
fn before_ready_a_changed_config_just_replaces_the_stored_one_no_discontinuity_one_init() {
    let fx = fx();
    let rec = recorder();
    let sink = pipeline_with_now(&rec, NOW);
    // b's configs first, then a's configs + frames, all before the first part is produced
    let b_cfgs: Vec<FlvTag> =
        fx.b.iter()
            .filter(|t| t.ts == 0 && t.body.get(1) == Some(&0))
            .take(2)
            .cloned()
            .collect();
    feed(&sink, &b_cfgs, 0);
    feed(&sink, &fx.a, 0);
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.inits().len(), 1);
    assert!(
        rec.segment_starts()
            .iter()
            .all(|s| !s.discontinuity && s.init_version == 0)
    );
    let f = fx.dir.join("v5-prebuilt.mp4");
    std::fs::write(
        &f,
        concat(&[&rec.inits()[0].bytes, &segment_bytes(&rec, 0)]),
    )
    .unwrap();
    let v = ffprobe_streams(&f)
        .into_iter()
        .find(|s| s.codec_name == "h264")
        .unwrap();
    assert_eq!((v.width, v.height), (Some(320), Some(240)));
    assert_eq!(decodes(&f), (Some(0), String::new()));
}

/// `media-pipeline.test.ts:265` "before ready, a changed config after the first keyframe restarts the first segment silently (msn 0, one init, no discontinuity)" (describe "V5: codec config change")
#[test]
fn before_ready_a_changed_config_after_the_first_keyframe_restarts_the_first_segment_silently_msn_0_one_init_no_discontinuity()
 {
    let fx = fx();
    let rec = recorder();
    let sink = pipeline_with_now(&rec, NOW);
    let first: Vec<FlvTag> = fx.a.iter().filter(|t| t.ts <= 100).cloned().collect();
    feed(&sink, &first, 0); // opens segment 0 internally; nothing published yet
    feed(&sink, &fx.b, 200);
    sink.close(CloseReason::Unpublished);
    assert!(rec.fails().is_empty());
    assert_eq!(rec.inits().len(), 1);
    let s0 = &rec.segment_starts()[0];
    assert_eq!((s0.msn, s0.init_version, s0.discontinuity), (0, 0, false));
    assert!(rec.segment_starts().iter().all(|s| !s.discontinuity));
    let f = fx.dir.join("v5-prereset.mp4");
    std::fs::write(
        &f,
        concat(&[&rec.inits()[0].bytes, &segment_bytes(&rec, 0)]),
    )
    .unwrap();
    let v = ffprobe_streams(&f)
        .into_iter()
        .find(|s| s.codec_name == "h264")
        .unwrap();
    assert_eq!((v.width, v.height), (Some(640), Some(360)));
    assert_eq!(decodes(&f), (Some(0), String::new()));
}

fn avcc(p: u8, c: u8, l: u8) -> [u8; 6] {
    [1, p, c, l, 0xff, 0xe1]
}

fn aac(asc: &[u8]) -> neolab_media_engine::media::aac::AacConfig {
    parse_audio_specific_config(asc).unwrap()
}

/// `media-pipeline.test.ts:286` "avc1 from profile / compatibility / level, zero-padded lowercase hex" (describe "V8: codec string")
#[test]
fn avc1_from_profile_compatibility_level_zero_padded_lowercase_hex() {
    assert_eq!(
        codec_string(None, &avcc(0x64, 0x00, 0x1f), &aac(&[0x12, 0x10])),
        "avc1.64001f,mp4a.40.2"
    );
    assert_eq!(
        codec_string(None, &avcc(0x42, 0xe0, 0x0a), &aac(&[0x12, 0x10])),
        "avc1.42e00a,mp4a.40.2"
    );
}

/// `media-pipeline.test.ts:291` "mp4a.40.<objectType>: plain and escaped (objectType 31 -> 32 + 10 = 42)" (describe "V8: codec string")
#[test]
fn mp4a_40_object_type_plain_and_escaped_object_type_31_32_10_42() {
    assert_eq!(aac(&[0x12, 0x10]).object_type, 2);
    assert_eq!(
        codec_string(None, &avcc(0x64, 0, 0x1f), &aac(&[0x12, 0x10])),
        "avc1.64001f,mp4a.40.2"
    );
    // 11111 001010 0100 0010: escape, 6-bit extension 10, 44100 Hz, 2 channels
    let ext = aac(&[0xf9, 0x48, 0x40]);
    assert_eq!(ext.object_type, 42);
    assert_eq!(
        codec_string(None, &avcc(0x64, 0, 0x1f), &ext),
        "avc1.64001f,mp4a.40.42"
    );
}

/// `/^avc1\.[0-9a-f]{6},mp4a\.40\.\d+$/` (describe "V8: pipeline init info")
fn codecs_match(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("avc1.") else {
        return false;
    };
    let Some((video, audio)) = rest.split_once(',') else {
        return false;
    };
    let Some(n) = audio.strip_prefix("mp4a.40.") else {
        return false;
    };
    video.len() == 6
        && video
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
}

/// `media-pipeline.test.ts:304` "the first init carries codecs and the SPS size" (describe "V8: pipeline init info")
#[test]
fn the_first_init_carries_codecs_and_the_sps_size() {
    let (rec, _) = run(&fx().a);
    let inits = rec.inits();
    assert_eq!(inits.len(), 1);
    assert!(
        codecs_match(&inits[0].info.codecs),
        "{}",
        inits[0].info.codecs
    );
    assert_eq!((inits[0].info.width, inits[0].info.height), (320, 240));
}

/// `media-pipeline.test.ts:312` "a codec config change passes the info of the new init" (describe "V8: pipeline init info")
#[test]
fn a_codec_config_change_passes_the_info_of_the_new_init() {
    let fx = fx();
    let rec = recorder();
    let sink = pipeline_with_now(&rec, NOW);
    feed(&sink, &fx.a, 0);
    feed(&sink, &fx.b, max_ts(&fx.a) + 100);
    sink.close(CloseReason::Unpublished);
    let inits = rec.inits();
    assert_eq!(inits.iter().map(|i| i.version).collect::<Vec<_>>(), [0, 1]);
    assert_eq!((inits[0].info.width, inits[0].info.height), (320, 240));
    assert_eq!((inits[1].info.width, inits[1].info.height), (640, 360));
    for i in &inits {
        assert!(codecs_match(&i.info.codecs), "{}", i.info.codecs);
    }
}

// ---------------------------------------------------------------- V5: live playlist across a codec config change

/// `(msn, index)` of the first `URI="part-<msn>.<index>.m4s"` in `l` (`/URI="part-(\d+)\.(\d+)\.m4s"/`).
fn part_uri(l: &str) -> (u64, u64) {
    let rest = l
        .split("URI=\"part-")
        .nth(1)
        .unwrap_or_else(|| panic!("no part uri in {l}"));
    let (msn, rest) = rest.split_once('.').unwrap();
    let (index, _) = rest.split_once(".m4s\"").unwrap();
    (msn.parse().unwrap(), index.parse().unwrap())
}

/// Records every output call and forwards it to the store's output (`wrapped` of the Node test).
struct Wrapped {
    rec: Rc<dyn PipelineOutput>,
    out: Rc<dyn PipelineOutput>,
    hinted: Rc<RefCell<Vec<Hint>>>,
    produced: Rc<RefCell<std::collections::HashSet<(u64, u32)>>>,
}

impl PipelineOutput for Wrapped {
    fn init(&self, v: u32, b: Bytes, i: InitInfo) {
        self.rec.init(v, b.clone(), i.clone());
        self.out.init(v, b, i);
    }
    fn segment_start(&self, e: PipelineSegmentStart) {
        self.rec.segment_start(e.clone());
        self.out.segment_start(e);
    }
    fn part(&self, e: PipelinePart) {
        self.rec.part(e.clone());
        self.produced.borrow_mut().insert((e.msn, e.index));
        self.out.part(e);
    }
    fn hint(&self, e: Hint) {
        self.rec.hint(e);
        self.hinted.borrow_mut().push(e);
        self.out.hint(e);
    }
    fn segment_end(&self, e: PipelineSegmentEnd) {
        self.rec.segment_end(e.clone());
        self.out.segment_end(e);
    }
    fn end(&self) {
        self.rec.end();
        self.out.end();
    }
}

/// `every live playlist has exactly one PRELOAD-HINT and no segment tags without a following part; the hint is produced` (media-pipeline.test.ts:329)
#[tokio::test]
async fn every_live_playlist_has_exactly_one_preload_hint_and_no_segment_tags_without_a_following_part_the_hint_is_produced()
 {
    helpers::in_local(async {
        const SEG_TAGS: [&str; 3] = [
            "#EXT-X-DISCONTINUITY",
            "#EXT-X-MAP:",
            "#EXT-X-PROGRAM-DATE-TIME:",
        ];
        let fx = fx();
        let store = HlsStore::new(StoreOptions {
            hls: hls(),
            logger: None,
            mono: Some(Rc::new(|| NOW)),
        });
        let out = store.output("c1", "s1");
        let rec = recorder();
        let hinted: Rc<RefCell<Vec<Hint>>> = Rc::default();
        let produced: Rc<RefCell<std::collections::HashSet<(u64, u32)>>> = Rc::default();
        let checks = Rc::new(Cell::new(0usize));
        let saw_hint_at_discontinuity = Rc::new(Cell::new(false));
        let tag_no = Rc::new(Cell::new(0usize));

        let check = {
            let (store, checks, saw, tag_no) = (
                store.clone(),
                checks.clone(),
                saw_hint_at_discontinuity.clone(),
                tag_no.clone(),
            );
            move || {
                let what = format!("after tag {}", tag_no.get());
                let Some(st) = store.get("c1") else { return };
                if st.ended() {
                    return;
                }
                let l: Vec<String> = render_playlist(&st.primary().view())
                    .split('\n')
                    .filter(|x| !x.is_empty())
                    .map(String::from)
                    .collect();
                let hints: Vec<&String> = l
                    .iter()
                    .filter(|x| x.starts_with("#EXT-X-PRELOAD-HINT"))
                    .collect();
                assert_eq!(hints.len(), 1, "{what}: hints");
                assert_eq!(l.last().unwrap(), hints[0], "{what}");
                let body = &l[..l.len() - 1];
                let (hm, hi) = part_uri(hints[0]);
                let hint = (hm, hi);
                let seq: u64 = l
                    .iter()
                    .find_map(|x| x.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
                    .unwrap()
                    .parse()
                    .unwrap();
                let complete = body.iter().filter(|x| x.starts_with("seg-")).count() as u64;
                let last = body.last().unwrap();
                if SEG_TAGS.iter().any(|t| last.starts_with(t)) {
                    // the open segment has no part yet: only its part 0 (the hint) may follow its tags
                    assert_eq!(hint, (seq + complete, 0), "{what}: hint after segment tags");
                    if last.starts_with("#EXT-X-PROGRAM-DATE-TIME:")
                        && body.iter().any(|x| x == "#EXT-X-DISCONTINUITY")
                    {
                        saw.set(true);
                    }
                } else if last.starts_with("#EXT-X-PART:") {
                    let cur = part_uri(last);
                    assert!(
                        [(cur.0, cur.1 + 1), (cur.0 + 1, 0)].contains(&hint),
                        "{what}: hint follows the last part"
                    );
                } else {
                    // last segment complete, next one not started yet (stream is between two segments)
                    assert!(
                        last.starts_with("seg-")
                            && last.ends_with(".m4s")
                            && last[4..last.len() - 4].bytes().all(|b| b.is_ascii_digit()),
                        "{what}: {last}"
                    );
                    assert_eq!(
                        hint,
                        (seq + complete, 0),
                        "{what}: hint after a complete segment"
                    );
                }
                checks.set(checks.get() + 1);
            }
        };

        let wrapped: Rc<dyn PipelineOutput> = Rc::new(Wrapped {
            rec: rec.output.clone(),
            out: out.clone(),
            hinted: hinted.clone(),
            produced: produced.clone(),
        });
        let mut deps = pipeline_deps(&rec, hls());
        deps.output = wrapped;
        deps.now = Some(Rc::new(|| NOW));
        let sink = create_media_pipeline_with(deps, rec.ctl.clone());
        // The store notifies HTTP waiters once per pipeline operation (microtask), so that is the state a client can see:
        // check it there, and also after every input tag.
        // (the store swallows listener errors, so failures are collected and asserted below)
        let failures: Rc<RefCell<Vec<String>>> = Rc::default();
        {
            let failures = failures.clone();
            let check = check.clone();
            let _ = store.subscribe(move |_| {
                if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&check)) {
                    failures.borrow_mut().push(
                        e.downcast_ref::<String>()
                            .cloned()
                            .unwrap_or_else(|| "panic".into()),
                    );
                }
            });
        }
        let offset_b = max_ts(&fx.a) + 100;
        for t in &fx.a {
            tag_no.set(tag_no.get() + 1);
            feed(&sink, std::slice::from_ref(t), 0);
            tokio::task::yield_now().await;
        }
        for t in &fx.b {
            tag_no.set(tag_no.get() + 1);
            feed(&sink, std::slice::from_ref(t), offset_b);
            tokio::task::yield_now().await;
        }
        sink.close(CloseReason::Unpublished);
        tokio::task::yield_now().await;
        assert_eq!(*failures.borrow(), Vec::<String>::new());
        assert!(rec.fails().is_empty());
        assert!(checks.get() > 20, "{}", checks.get());

        // the config change closed segment N-1 and hinted part 0 of N, the discontinuity segment
        let events = rec.events();
        let discont = rec
            .segment_starts()
            .into_iter()
            .find(|s| s.discontinuity)
            .unwrap();
        let i_disc = events
            .iter()
            .position(|e| matches!(e, Ev::SegmentStart(s) if s.discontinuity))
            .unwrap();
        let i_end = events
            .iter()
            .position(|e| matches!(e, Ev::SegmentEnd(s) if s.msn + 1 == discont.msn))
            .unwrap();
        assert!(
            matches!(&events[i_end + 1], Ev::Hint(h) if h.msn == discont.msn && h.index == 0),
            "{:?}",
            events[i_end + 1]
        );
        assert!(i_disc > i_end + 1);
        assert!(saw_hint_at_discontinuity.get());
        // every hinted part is eventually produced
        assert!(hinted.borrow().len() > 10);
        for h in hinted.borrow().iter() {
            assert!(
                produced.borrow().contains(&(h.msn, h.index)),
                "hinted {}.{} produced",
                h.msn,
                h.index
            );
        }
        // ended playlist: no hint
        assert!(
            !render_playlist(&store.get("c1").unwrap().primary().view()).contains("PRELOAD-HINT")
        );
    })
    .await;
}
