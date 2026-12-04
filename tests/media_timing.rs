//! RT: translation of `test/media-timing.test.ts` of the Node engine (8 `it` cases; none templated). Each doc comment gives the
//! exact Node title and its line. The file's local `parseMoof` / `audioDts` are the shared `helpers::moof::{parse_moof, sample_dts}`
//! (the same reader). `beforeAll` (two FFmpeg FLVs) runs once per test process.

mod helpers;

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use bytes::Bytes;
use helpers::media::{
    FlvTag, Recorder, create_media_pipeline_with, feed, ffmpeg_decode, ffmpeg_flv, pipeline_deps,
    read_flv, recorder, scratch_dir,
};
use helpers::moof::{parse_moof, sample_dts};
use neolab_media_engine::media::aac::parse_audio_specific_config;
use neolab_media_engine::media::flv::{VideoTag, parse_video_tag};
use neolab_media_engine::media::fmp4::{VideoSample, build_part};
use neolab_media_engine::media::pipeline::PipelineSink;
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};

const NOW: i64 = 1_700_000_000_000;

struct Fx {
    dir: std::path::PathBuf,
    a: Vec<FlvTag>,
    bframes: Vec<FlvTag>,
}

fn fx() -> &'static Fx {
    static FX: OnceLock<Fx> = OnceLock::new();
    FX.get_or_init(|| {
        let dir = scratch_dir("t5b-media-timing");
        ffmpeg_flv(&dir.join("a.flv"), "320x240", "30", 44100, 3, 60, None);
        let bf = dir.join("bf.flv");
        let r = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100",
                "-t",
                "5",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-bf",
                "2",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "60",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
                "-f",
                "flv",
            ])
            .arg(&bf)
            .output()
            .expect("ffmpeg");
        assert!(
            r.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        Fx {
            a: read_flv(&dir.join("a.flv")),
            bframes: read_flv(&bf),
            dir,
        }
    })
}

fn sink_of(rec: &Recorder) -> PipelineSink {
    let mut d = pipeline_deps(rec, helpers::media::hls());
    d.now = Some(std::rc::Rc::new(|| NOW));
    create_media_pipeline_with(d, rec.ctl.clone())
}

fn tag(kind: u8, ts: u32, body: &Bytes) -> FlvTag {
    FlvTag {
        kind,
        ts,
        body: body.clone(),
    }
}

/// `[...video, ...audio].sort((x, y) => x.ts - y.ts || (x.type === 9 ? -1 : 1))`
fn merge(video: Vec<FlvTag>, audio: Vec<FlvTag>) -> Vec<FlvTag> {
    let mut m: Vec<FlvTag> = video.into_iter().chain(audio).collect();
    m.sort_by(|x, y| x.ts.cmp(&y.ts).then((y.kind == 9).cmp(&(x.kind == 9))));
    m
}

fn find_cfg(a: &[FlvTag], kind: u8) -> Bytes {
    a.iter()
        .find(|t| t.kind == kind && t.body[1] == 0)
        .unwrap()
        .body
        .clone()
}

fn aac() -> Bytes {
    Bytes::from_static(&[0xaf, 0x01, 0x21, 0x20, 0x00])
}

fn track(bytes: &[u8], id: u32) -> helpers::moof::TrafInfo {
    parse_moof(bytes)
        .into_iter()
        .find(|t| t.track_id == id)
        .unwrap()
}

/// `media-timing.test.ts:98` "an RTMP audio timestamp jump of more than one frame moves DTS forward; slight backward drift never moves it back" (describe "audio DTS resync (RTMP clock vs AAC frame grid)")
#[test]
fn an_rtmp_audio_timestamp_jump_of_more_than_one_frame_moves_dts_forward_slight_backward_drift_never_moves_it_back()
 {
    let a = &fx().a;
    let video_cfg = find_cfg(a, 9);
    let audio_cfg = find_cfg(a, 8);
    let video: Vec<FlvTag> = a
        .iter()
        .filter(|t| t.kind == 9 && t.body[1] == 1 && t.ts <= 700)
        .cloned()
        .collect();
    // 44.1 kHz AAC: 23.2 ms per frame; the first video keyframe is at 23 ms, audio before it is dropped. Jump 100 -> 330 ms
    // (> 1 frame ahead), then a clock that runs slightly behind the frame grid.
    let audio_ts: [u32; 11] = [30, 53, 76, 100, 330, 353, 370, 393, 416, 440, 463];
    let audio: Vec<FlvTag> = audio_ts.iter().map(|&ts| tag(8, ts, &aac())).collect();
    let merged = merge(video, audio);

    let rec = recorder();
    let sink = sink_of(&rec);
    sink.on_video(0, video_cfg).unwrap();
    sink.on_audio(0, audio_cfg).unwrap();
    feed(&sink, &merged, 0);
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.fails(), Vec::<String>::new());

    let part0 = &rec.parts()[0];
    let dts = sample_dts(&track(&part0.bytes, 2));
    let tick = |ms: f64| -> i64 { (ms * 44100.0 / 1000.0).round() as i64 };
    assert_eq!(
        dts[..4].to_vec(),
        (0..4).map(|k| tick(30.0) + k * 1024).collect::<Vec<_>>()
    ); // within one frame of the grid: grid kept
    assert_eq!(dts[4], tick(330.0)); // jumped forward to the RTMP clock
    // afterwards the grid continues in 1024 steps even though the RTMP clock (ts 353 -> 15567 < 15577) is behind
    for i in 5..dts.len() {
        assert_eq!(dts[i] - dts[i - 1], 1024, "step {i}");
    }
    assert_eq!(dts.len(), audio_ts.len());
    for i in 1..dts.len() {
        assert!(dts[i] > dts[i - 1]); // never backward
    }
    // the sample that arrived 'behind' (ts 353) was placed after the previous sample, not at its own earlier time
    assert_eq!(dts[5], tick(330.0) + 1024);
    assert!(tick(353.0) < dts[5]);
}

/// `media-timing.test.ts:133` "parseVideoTag decodes positive and negative 24-bit CTS" (describe "signed composition time")
#[test]
fn parse_video_tag_decodes_positive_and_negative_24_bit_cts() {
    let body = |c: [u8; 3]| Bytes::from(vec![0x27, 0x01, c[0], c[1], c[2], 0, 0, 0, 1, 0x41]);
    let cts = |c: [u8; 3]| match parse_video_tag(&body(c), None).unwrap() {
        VideoTag::Frame { cts, .. } => cts,
        t => panic!("frame expected, got {t:?}"),
    };
    assert_eq!(cts([0x00, 0x00, 0x21]), 33);
    assert_eq!(cts([0xff, 0xff, 0xdf]), -33);
    assert_eq!(cts([0x00, 0x00, 0x00]), 0);
    assert_eq!(cts([0x7f, 0xff, 0xff]), 8388607);
    assert_eq!(cts([0x80, 0x00, 0x00]), -8388608);
}

/// `media-timing.test.ts:142` "trun v1 writes composition offsets as signed int32" (describe "signed composition time")
#[test]
fn trun_v1_writes_composition_offsets_as_signed_int32() {
    let sample = |dts: i64, cts: i64| VideoSample {
        dts,
        cts,
        duration: 3000,
        data: Bytes::from_static(&[1, 2, 3]),
        keyframe: dts == 0,
    };
    let part = build_part(
        1,
        &[
            sample(0, 0x21 * 90),
            sample(3000, -0x21 * 90),
            sample(6000, -1),
        ],
        &[],
    );
    let v = track(&part, 1);
    assert_eq!(
        v.samples.iter().map(|s| s.cts).collect::<Vec<_>>(),
        [Some(2970), Some(-2970), Some(-1)]
    );
    // raw bytes: -2970 = 0xFFFFF466 as int32
    assert!(part.windows(4).any(|w| w == [0xff, 0xff, 0xf4, 0x66]));
}

/// `media-timing.test.ts:151` "an FFmpeg clip with B-frames (-bf 2) goes through the pipeline; init + segment decode cleanly" (describe "signed composition time")
#[test]
fn an_ffmpeg_clip_with_b_frames_bf_2_goes_through_the_pipeline_init_segment_decode_cleanly() {
    let fx = fx();
    // the clip does carry composition offsets
    let cts: Vec<i32> = fx
        .bframes
        .iter()
        .filter(|t| t.kind == 9 && t.body[1] == 1)
        .map(|t| {
            let u =
                (u32::from(t.body[2]) << 16) | (u32::from(t.body[3]) << 8) | u32::from(t.body[4]);
            ((u << 8) as i32) >> 8
        })
        .collect();
    assert!(cts.iter().any(|&c| c > 0));

    let rec = recorder();
    let sink = sink_of(&rec);
    feed(&sink, &fx.bframes, 0);
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.fails(), Vec::<String>::new());
    let init = rec.inits()[0].bytes.clone();
    let seg0: Vec<u8> = rec
        .parts()
        .iter()
        .filter(|p| p.msn == 0)
        .flat_map(|p| p.bytes.to_vec())
        .collect();
    let parsed = track(&seg0, 1);
    assert!(parsed.samples.iter().any(|s| s.cts.is_some_and(|c| c > 0)));
    for msn in [0u64, 1] {
        let f = fx.dir.join(format!("bf-{msn}.mp4"));
        let mut all = init.to_vec();
        for p in rec.parts().iter().filter(|p| p.msn == msn) {
            all.extend_from_slice(&p.bytes);
        }
        std::fs::write(&f, all).unwrap();
        assert_eq!(
            ffmpeg_decode(Path::new(&f)),
            (Some(0), String::new()),
            "segment {msn}"
        );
    }
}

fn cfg_tag(asc: &[u8]) -> Bytes {
    let mut v = vec![0xaf, 0x00];
    v.extend_from_slice(asc);
    Bytes::from(v)
}

/// 00010 0011 0010 1 0 0: AAC-LC, 48 kHz, stereo, frameLengthFlag = 1 (960 samples)
const ASC_960: [u8; 2] = [0x11, 0x94];
/// 11101 0110 0001 0011 00010 000: type 29 (PS), core 24 kHz, mono core, output 48 kHz, core AAC-LC, 1024 samples
const ASC_PS: [u8; 4] = [0xeb, 0x09, 0x88, 0x00];

/// `run(asc, audioStepMs, seconds)` of the describe "V4: AAC frame length and HE-AAC metadata in the pipeline (R3.15)".
fn run(asc: &[u8], audio_step_ms: u32, seconds: f64) -> (Recorder, PipelineSink) {
    let a = &fx().a;
    let video_cfg = find_cfg(a, 9);
    let limit = seconds * 1000.0;
    let video: Vec<FlvTag> = a
        .iter()
        .filter(|t| t.kind == 9 && t.body[1] == 1 && f64::from(t.ts) <= limit)
        .cloned()
        .collect();
    let mut audio = Vec::new();
    let mut ts = 0u32;
    while f64::from(ts) <= limit {
        audio.push(tag(8, ts, &aac()));
        ts += audio_step_ms;
    }
    let merged = merge(video, audio);
    let rec = recorder();
    let sink = sink_of(&rec);
    sink.on_video(0, video_cfg).unwrap();
    sink.on_audio(0, cfg_tag(asc)).unwrap();
    feed(&sink, &merged, 0);
    (rec, sink)
}

/// `media-timing.test.ts:197` "960-sample config: audio sample durations are 960 ticks at non-final part cuts and at the final flush" (describe "V4: AAC frame length and HE-AAC metadata in the pipeline (R3.15)")
#[test]
fn x960_sample_config_audio_sample_durations_are_960_ticks_at_non_final_part_cuts_and_at_the_final_flush()
 {
    assert_eq!(
        parse_audio_specific_config(&ASC_960)
            .unwrap()
            .samples_per_frame,
        960
    );
    // 48 kHz, 960 samples = 20 ms exactly, so the audio clock and the RTMP clock agree
    let (rec, sink) = run(&ASC_960, 20, 1.2);
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.fails(), Vec::<String>::new());
    let parts = rec.parts();
    assert!(parts.len() >= 3); // several non-final cuts plus the final flush
    let mut prev_end: Option<i64> = None;
    for (i, p) in parts.iter().enumerate() {
        let aud = track(&p.bytes, 2);
        assert!(!aud.samples.is_empty(), "part {i}");
        for s in &aud.samples {
            assert_eq!(s.duration, 960, "part {i}");
        }
        if let Some(pe) = prev_end {
            assert_eq!(aud.base_dts, pe, "part {i} continuous");
        }
        prev_end = Some(aud.base_dts + aud.samples.len() as i64 * 960);
    }
}

/// `media-timing.test.ts:215` "960-sample config: the 'RTMP clock moved forward by more than one frame' rule uses 960" (describe "V4: AAC frame length and HE-AAC metadata in the pipeline (R3.15)")
#[test]
fn x960_sample_config_the_rtmp_clock_moved_forward_by_more_than_one_frame_rule_uses_960() {
    let a = &fx().a;
    let video_cfg = find_cfg(a, 9);
    let video: Vec<FlvTag> = a
        .iter()
        .filter(|t| t.kind == 9 && t.body[1] == 1 && t.ts <= 700)
        .cloned()
        .collect();
    // 48 kHz, 960 samples. Frame 3 (ts 101 ms = 4848 ticks) is 1008 ticks ahead of the grid (3840): more than 960 but
    // not more than 1024, so only the 960-sample rule moves it forward.
    let audio: Vec<FlvTag> = [40u32, 60, 101, 120]
        .iter()
        .map(|&ts| tag(8, ts, &aac()))
        .collect();
    let merged = merge(video, audio);
    let rec = recorder();
    let sink = sink_of(&rec);
    sink.on_video(0, video_cfg).unwrap();
    sink.on_audio(0, cfg_tag(&ASC_960)).unwrap();
    feed(&sink, &merged, 0);
    sink.close(CloseReason::Unpublished);
    let dts = sample_dts(&track(&rec.parts()[0].bytes, 2));
    // 40 ms = 1920 ticks, grid +960; 101 ms moves forward to 4848; then the grid continues in 960 steps (120 ms = 5760 < 5808)
    assert_eq!(dts, [1920, 2880, 4848, 5808]);
}

/// `media-timing.test.ts:234` "InitInfo carries the output sample rate and channels: HE-AAC v2 (core 24 kHz) -> 48000 Hz, 2 channels, mp4a.40.29" (describe "V4: AAC frame length and HE-AAC metadata in the pipeline (R3.15)")
#[test]
fn init_info_carries_the_output_sample_rate_and_channels_he_aac_v2_core_24_khz_48000_hz_2_channels_mp4a_40_29()
 {
    let (rec, sink) = run(&ASC_PS, 43, 1.0);
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.fails(), Vec::<String>::new());
    let init = &rec.inits()[0];
    assert_eq!((init.info.channels, init.info.sample_rate), (2, 48000));
    assert!(init.info.codecs.ends_with(",mp4a.40.29"));
    // 24 kHz core: 1024 ticks per frame in the part, core-rate timescale
    let aud = track(&rec.parts()[0].bytes, 2);
    let n = aud.samples.len() - 1;
    for s in &aud.samples[..n] {
        assert_eq!(s.duration, 1024);
    }
}

/// `media-timing.test.ts:246` "AAC-LC 44.1 kHz stays mp4a.40.2 with the core rate in InitInfo" (describe "V4: AAC frame length and HE-AAC metadata in the pipeline (R3.15)")
#[test]
fn aac_lc_44_1_khz_stays_mp4a_40_2_with_the_core_rate_in_init_info() {
    let (rec, sink) = run(&[0x12, 0x10], 23, 1.0);
    sink.close(CloseReason::Unpublished);
    let init = &rec.inits()[0];
    assert_eq!((init.info.channels, init.info.sample_rate), (2, 44100));
    assert!(init.info.codecs.ends_with(",mp4a.40.2"));
}
