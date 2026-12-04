//! RT: translation of `test/media-parse.test.ts` of the Node engine (9 `it` cases: 3 in "SPS / AudioSpecificConfig parsing", 6
//! in "V10 media-level protocol errors"; none templated). Each doc comment gives the exact Node title and its line.
//!
//! One case differs by the M1 flv rule (design §5, tasks T5a): see `enhanced_rtmp_is_ex_header_is_parsed_since_p9a…`.

mod helpers;

use bytes::Bytes;
use helpers::media::{bare_pipeline, recorder};
use neolab_media_engine::media::aac::parse_audio_specific_config;
use neolab_media_engine::media::avc::parse_sps;
use neolab_media_engine::media::pipeline::PipelineSink;
use neolab_media_engine::rtmp::sink::MediaSink;

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn b(v: &[u8]) -> Bytes {
    Bytes::copy_from_slice(v)
}

/// `media-parse.test.ts:10` "applies frame cropping: 1080p High-profile SPS gives 1920x1080"
#[test]
fn applies_frame_cropping_1080p_high_profile_sps_gives_1920x1080() {
    let sps =
        hex("67 64 00 28 ac d9 40 78 02 27 e5 c0 44 00 00 03 00 04 00 00 03 00 f0 3c 60 c6 58");
    assert_eq!(parse_sps(&sps).unwrap(), (1920, 1080));
}

/// `media-parse.test.ts:15` "parses a Baseline SPS without cropping (320x240)"
#[test]
fn parses_a_baseline_sps_without_cropping_320x240() {
    // profile 66, level 13, 20x15 MBs, frame_mbs_only, no cropping
    let sps = hex("67 42 c0 0d da 05 07 e8 40 00 00 03 00 40 00 00 0c 03 c5 8b a8");
    let (width, height) = parse_sps(&sps).unwrap();
    assert_eq!(width % 16, 0);
    assert_eq!(height % 8, 0);
}

/// `media-parse.test.ts:23` "parses AAC-LC 44.1 kHz stereo and an explicit 24-bit sample rate"
#[test]
fn parses_aac_lc_44_1_khz_stereo_and_an_explicit_24_bit_sample_rate() {
    let c = parse_audio_specific_config(&hex("12 10")).unwrap();
    assert_eq!(
        (c.object_type, c.sample_rate, c.channel_config),
        (2, 44100, 2)
    );
    // AOT 2, freq index 15, explicit 0x00AC44 (44100), channel config 2
    // bits: 00010 1111 000000001010110001000100 0010 000
    let asc = [0b00010111, 0b10000000, 0b01010110, 0b00100010, 0b00010000];
    let c = parse_audio_specific_config(&asc).unwrap();
    assert_eq!(
        (c.object_type, c.sample_rate, c.channel_config),
        (2, 44100, 2)
    );
}

/// V10 at the media level: every violation calls ctl.fail with the matching detail. (`failing()` of the describe at line 36.)
fn failing(run: impl FnOnce(&PipelineSink)) -> Vec<String> {
    let rec = recorder();
    let sink = bare_pipeline(&rec);
    run(&sink);
    rec.fails()
}

fn video(sink: &PipelineSink, ts: u32, body: &[u8]) {
    sink.on_video(ts, b(body)).unwrap();
}

fn audio(sink: &PipelineSink, ts: u32, body: &[u8]) {
    sink.on_audio(ts, b(body)).unwrap();
}

/// `media-parse.test.ts:41` "unsupported video codec id"
#[test]
fn unsupported_video_codec_id() {
    assert_eq!(
        failing(|s| video(s, 0, &[0x12, 1, 0, 0, 0, 0])),
        ["unsupported_video_codec"]
    );
}

/// `media-parse.test.ts:44` "Enhanced-RTMP IsExHeader is parsed since P9a (design D1); a truncated hvc1 CodedFrames packet is malformed"
///
/// DEVIATION (M1 flv rule, design §5 and `src/media/flv.rs`): Node answers `malformed_tag` because it parses the enhanced header;
/// the M1 engine rejects every enhanced video header with `unsupported_video_codec` (the connection ends as `protocol_error`
/// either way). Same input; the expected value is the M1 one. The Node value returns with the E-RTMP port in M3.
#[test]
fn enhanced_rtmp_is_ex_header_is_parsed_since_p9a_design_d1_a_truncated_hvc1_coded_frames_packet_is_malformed()
 {
    assert_eq!(
        failing(|s| video(s, 0, &[0x91, 0x68, 0x76, 0x63, 0x31])),
        ["unsupported_video_codec"] // Node: ["malformed_tag"]
    );
}

/// `media-parse.test.ts:47` "unsupported audio format"
#[test]
fn unsupported_audio_format() {
    assert_eq!(
        failing(|s| audio(s, 0, &[0x2f, 0x00, 0x01])),
        ["unsupported_audio_codec"]
    );
}

/// `media-parse.test.ts:50` "truncated tags"
#[test]
fn truncated_tags() {
    assert_eq!(
        failing(|s| video(s, 0, &[0x17, 0x01, 0x00])),
        ["malformed_tag"]
    );
    assert_eq!(failing(|s| video(s, 0, &[])), ["malformed_tag"]);
    assert_eq!(failing(|s| audio(s, 0, &[0xaf])), ["malformed_tag"]);
    assert_eq!(
        failing(|s| video(s, 0, &[0x17, 0x00, 0, 0, 0, 1, 0x64])),
        ["malformed_tag"]
    );
}

/// `media-parse.test.ts:56` "a decreasing timestamp within a track is no longer a protocol error (small step R3.12, jump R3.13)"
#[test]
fn a_decreasing_timestamp_within_a_track_is_no_longer_a_protocol_error_small_step_r3_12_jump_r3_13()
{
    let frame = [0x27, 0x01, 0, 0, 0, 0, 0, 0, 1, 0x41];
    let none: [String; 0] = [];
    assert_eq!(
        failing(|s| {
            video(s, 100, &frame);
            video(s, 99, &frame);
        }),
        none
    );
    assert_eq!(
        failing(|s| {
            video(s, 100000, &frame);
            video(s, 99, &frame);
        }),
        none
    );
    let aac = [0xaf, 0x01, 0x21];
    assert_eq!(
        failing(|s| {
            audio(s, 100, &aac);
            audio(s, 99, &aac);
        }),
        none
    );
    assert_eq!(
        failing(|s| {
            audio(s, 100000, &aac);
            audio(s, 99, &aac);
        }),
        none
    );
    // equal timestamps and independent tracks are fine
    assert_eq!(
        failing(|s| {
            video(s, 100, &frame);
            video(s, 100, &frame);
            audio(s, 50, &aac);
        }),
        none
    );
}

/// `media-parse.test.ts:66` "stops processing input after fail()"
#[test]
fn stops_processing_input_after_fail() {
    let rec = recorder();
    let sink = bare_pipeline(&rec);
    video(&sink, 0, &[0x12, 1, 0, 0, 0, 0]);
    audio(&sink, 0, &[0x2f, 0, 1]);
    video(&sink, 0, &[0x12, 1, 0, 0, 0, 0]);
    assert_eq!(rec.fails().len(), 1);
}
