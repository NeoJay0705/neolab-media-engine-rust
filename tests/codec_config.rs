//! RT: translation of `test/codec-config.test.ts` of the Node engine (V2). M1 translated the H.264 cases; M3-T1 adds every other
//! case (HEVC, AV1, Enhanced-RTMP metadata, synthetic parameter sets, temporal units, HEVC / AV1 fMP4 output). Title-templated
//! cases of the Node file are expanded to one fn each:
//!  - line 91 loop over `SDR_CASES` (16 rows: lines 48-56 H.264 (M1), 58-66 HEVC, 68-71 AV1);
//!  - line 126 loop over `HDR_CASES` (8 rows: lines 75-77 H.264 (M1), 78-80 HEVC, 81-82 AV1);
//!  - line 164 loop over frame types [0, 5], with `it`s at lines 166 (AMF0 object) and 169 (ECMA arrays) x transfers [16, 18]:
//!    8 fns.
//!
//! Every other `it` is one fn. The Node file has no golden-hash check at v0.1.0.

mod helpers;

use std::process::Command;
use std::sync::OnceLock;

use bytes::Bytes;
use helpers::codec_vectors::{
    Av1SeqOpts, ForceScreenContent, HevcRecordOpts, HevcSpsOpts, HevcVui, RpsDesc, ScalingList,
    av1_record, build_av1_sequence_header, build_hevc_sps, ex_video, fixture, hevc_record, obu,
    obu_with,
};
use helpers::media::{
    FlvTag, ffmpeg_flv, ffprobe_streams, hls, pipeline_deps, read_flv, recorder, scratch_dir,
};
use neolab_media_engine::media::av1::{
    av1_codec_string, parse_av1c, parse_sequence_header, strip_temporal_delimiters,
};
use neolab_media_engine::media::avc::{
    VideoCodec, VideoConfig, parse_avcc, parse_sps, parse_sps_info,
};
use neolab_media_engine::media::flv::{VideoContext, VideoTag, parse_video_tag};
use neolab_media_engine::media::hevc::{hevc_codec_string, parse_hevc_sps, parse_hevcc};
use neolab_media_engine::media::pipeline::create_media_pipeline;
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, encode};
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};

/// The configuration record of the first video tag (legacy: 5 header bytes; enhanced: header byte + FourCC).
fn record_of(name: &str) -> Bytes {
    fixture(name).video[0].body.slice(5..)
}

/// `parserFor(name)`.
fn parser_for(name: &str, raw: &[u8]) -> VideoConfig {
    if name.starts_with("h264") {
        parse_avcc(raw).unwrap()
    } else if name.starts_with("hevc") {
        parse_hevcc(raw).unwrap()
    } else {
        parse_av1c(raw).unwrap()
    }
}

struct Sdr {
    name: &'static str,
    codec: VideoCodec,
    width: u32,
    height: u32,
    bit_depth: u64,
    transfer: u32,
    codec_string: &'static str,
}

/// The title-templated test of line 91 for one row.
fn sdr(c: Sdr) {
    let rec = record_of(c.name);
    let cfg: VideoConfig = parser_for(c.name, &rec);
    assert_eq!(cfg.codec, c.codec);
    assert_eq!(
        (cfg.width, cfg.height, cfg.bit_depth, cfg.transfer),
        (c.width, c.height, c.bit_depth, c.transfer)
    );
    assert_eq!(cfg.codec_string, c.codec_string);
    // the same through the FLV tag parser
    match parse_video_tag(&fixture(c.name).video[0].body, None).unwrap() {
        VideoTag::Config { config } => assert_eq!(config.codec_string, c.codec_string),
        t => panic!("config expected, got {t:?}"),
    }
    if c.codec == VideoCodec::Avc1 {
        assert_eq!(cfg.nal_length_size, Some(4));
    }
    if c.codec == VideoCodec::Hvc1 {
        assert_eq!(cfg.nal_length_size, Some(4));
    }
    if c.codec == VideoCodec::Av01 {
        assert_eq!(cfg.nal_length_size, None);
    }
    assert_eq!(cfg.raw, rec);
}

/// `codec-config.test.ts:91` "h264_8_1080p: 1920x1080, 8-bit, transfer 2, avc1.42c028" (expanded row of the loop over `SDR_CASES`, row at line 48)
#[test]
fn h264_8_1080p_1920x1080_8_bit_transfer_2_avc1_42c028() {
    sdr(Sdr {
        name: "h264_8_1080p",
        codec: VideoCodec::Avc1,
        width: 1920,
        height: 1080,
        bit_depth: 8,
        transfer: 2,
        codec_string: "avc1.42c028",
    });
}

/// `codec-config.test.ts:91` "h264_8_854x480: 854x480, 8-bit, transfer 2, avc1.42c016" (expanded row of the loop over `SDR_CASES`, row at line 50)
#[test]
fn h264_8_854x480_854x480_8_bit_transfer_2_avc1_42c016() {
    sdr(Sdr {
        name: "h264_8_854x480",
        codec: VideoCodec::Avc1,
        width: 854,
        height: 480,
        bit_depth: 8,
        transfer: 2,
        codec_string: "avc1.42c016",
    });
}

/// `codec-config.test.ts:91` "h264_10_360p: 640x360, 10-bit, transfer 2, avc1.6e0016" (expanded row of the loop over `SDR_CASES`, row at line 52)
#[test]
fn h264_10_360p_640x360_10_bit_transfer_2_avc1_6e0016() {
    sdr(Sdr {
        name: "h264_10_360p",
        codec: VideoCodec::Avc1,
        width: 640,
        height: 360,
        bit_depth: 10,
        transfer: 2,
        codec_string: "avc1.6e0016",
    });
}

/// `codec-config.test.ts:91` "h264_422_10_360p: 640x360, 10-bit, transfer 2, avc1.7a0016" (expanded row of the loop over `SDR_CASES`, row at line 54)
#[test]
fn h264_422_10_360p_640x360_10_bit_transfer_2_avc1_7a0016() {
    sdr(Sdr {
        name: "h264_422_10_360p",
        codec: VideoCodec::Avc1,
        width: 640,
        height: 360,
        bit_depth: 10,
        transfer: 2,
        codec_string: "avc1.7a0016",
    });
}

/// `codec-config.test.ts:91` "h264_bt709: 640x360, 8-bit, transfer 1, avc1.42c016" (expanded row of the loop over `SDR_CASES`, row at line 55)
#[test]
fn h264_bt709_640x360_8_bit_transfer_1_avc1_42c016() {
    sdr(Sdr {
        name: "h264_bt709",
        codec: VideoCodec::Avc1,
        width: 640,
        height: 360,
        bit_depth: 8,
        transfer: 1,
        codec_string: "avc1.42c016",
    });
}

/// `codec-config.test.ts:91` "h264_sar_bt709: 640x360, 8-bit, transfer 1, avc1.42c016" (expanded row of the loop over `SDR_CASES`, row at line 56)
#[test]
fn h264_sar_bt709_640x360_8_bit_transfer_1_avc1_42c016() {
    sdr(Sdr {
        name: "h264_sar_bt709",
        codec: VideoCodec::Avc1,
        width: 640,
        height: 360,
        bit_depth: 8,
        transfer: 1,
        codec_string: "avc1.42c016",
    });
}

/// `codec-config.test.ts:91` "hevc_8_1080p: 1920x1080, 8-bit, transfer 2, hvc1.1.6.L120.90" (expanded row of the loop over `SDR_CASES`, row at line 58)
#[test]
fn hevc_8_1080p_1920x1080_8_bit_transfer_2_hvc1_1_6_l120_90() {
    sdr(Sdr {
        name: "hevc_8_1080p",
        codec: VideoCodec::Hvc1,
        width: 1920,
        height: 1080,
        bit_depth: 8,
        transfer: 2,
        codec_string: "hvc1.1.6.L120.90",
    });
}

/// `codec-config.test.ts:91` "hevc_8_2160p: 3840x2160, 8-bit, transfer 2, hvc1.1.6.L150.90" (expanded row of the loop over `SDR_CASES`, row at line 59)
#[test]
fn hevc_8_2160p_3840x2160_8_bit_transfer_2_hvc1_1_6_l150_90() {
    sdr(Sdr {
        name: "hevc_8_2160p",
        codec: VideoCodec::Hvc1,
        width: 3840,
        height: 2160,
        bit_depth: 8,
        transfer: 2,
        codec_string: "hvc1.1.6.L150.90",
    });
}

/// `codec-config.test.ts:91` "hevc_10_480p: 854x480, 10-bit, transfer 2, hvc1.2.4.L90.90" (expanded row of the loop over `SDR_CASES`, row at line 61)
#[test]
fn hevc_10_480p_854x480_10_bit_transfer_2_hvc1_2_4_l90_90() {
    sdr(Sdr {
        name: "hevc_10_480p",
        codec: VideoCodec::Hvc1,
        width: 854,
        height: 480,
        bit_depth: 10,
        transfer: 2,
        codec_string: "hvc1.2.4.L90.90",
    });
}

/// `codec-config.test.ts:91` "hevc_422_10_360p: 640x360, 10-bit, transfer 2, hvc1.4.10.L63.9D.8" (expanded row of the loop over `SDR_CASES`, row at line 63)
#[test]
fn hevc_422_10_360p_640x360_10_bit_transfer_2_hvc1_4_10_l63_9d_8() {
    sdr(Sdr {
        name: "hevc_422_10_360p",
        codec: VideoCodec::Hvc1,
        width: 640,
        height: 360,
        bit_depth: 10,
        transfer: 2,
        codec_string: "hvc1.4.10.L63.9D.8",
    });
}

/// `codec-config.test.ts:91` "hevc_bt709: 640x360, 8-bit, transfer 1, hvc1.1.6.L63.90" (expanded row of the loop over `SDR_CASES`, row at line 64)
#[test]
fn hevc_bt709_640x360_8_bit_transfer_1_hvc1_1_6_l63_90() {
    sdr(Sdr {
        name: "hevc_bt709",
        codec: VideoCodec::Hvc1,
        width: 640,
        height: 360,
        bit_depth: 8,
        transfer: 1,
        codec_string: "hvc1.1.6.L63.90",
    });
}

/// `codec-config.test.ts:91` "hevc_sar_gop_bt709: 640x360, 8-bit, transfer 1, hvc1.1.6.L63.90" (expanded row of the loop over `SDR_CASES`, row at line 66)
#[test]
fn hevc_sar_gop_bt709_640x360_8_bit_transfer_1_hvc1_1_6_l63_90() {
    sdr(Sdr {
        name: "hevc_sar_gop_bt709",
        codec: VideoCodec::Hvc1,
        width: 640,
        height: 360,
        bit_depth: 8,
        transfer: 1,
        codec_string: "hvc1.1.6.L63.90",
    });
}

/// `codec-config.test.ts:91` "av1_8_1080p: 1920x1080, 8-bit, transfer 2, av01.0.08M.08" (expanded row of the loop over `SDR_CASES`, row at line 68)
#[test]
fn av1_8_1080p_1920x1080_8_bit_transfer_2_av01_0_08m_08() {
    sdr(Sdr {
        name: "av1_8_1080p",
        codec: VideoCodec::Av01,
        width: 1920,
        height: 1080,
        bit_depth: 8,
        transfer: 2,
        codec_string: "av01.0.08M.08",
    });
}

/// `codec-config.test.ts:91` "av1_10_360p: 640x360, 10-bit, transfer 2, av01.0.01M.10" (expanded row of the loop over `SDR_CASES`, row at line 69)
#[test]
fn av1_10_360p_640x360_10_bit_transfer_2_av01_0_01m_10() {
    sdr(Sdr {
        name: "av1_10_360p",
        codec: VideoCodec::Av01,
        width: 640,
        height: 360,
        bit_depth: 10,
        transfer: 2,
        codec_string: "av01.0.01M.10",
    });
}

/// `codec-config.test.ts:91` "av1_8_2160p: 3840x2160, 8-bit, transfer 2, av01.0.12M.08" (expanded row of the loop over `SDR_CASES`, row at line 70)
#[test]
fn av1_8_2160p_3840x2160_8_bit_transfer_2_av01_0_12m_08() {
    sdr(Sdr {
        name: "av1_8_2160p",
        codec: VideoCodec::Av01,
        width: 3840,
        height: 2160,
        bit_depth: 8,
        transfer: 2,
        codec_string: "av01.0.12M.08",
    });
}

/// `codec-config.test.ts:91` "av1_bt709: 640x360, 8-bit, transfer 1, av01.0.01M.08" (expanded row of the loop over `SDR_CASES`, row at line 71)
#[test]
fn av1_bt709_640x360_8_bit_transfer_1_av01_0_01m_08() {
    sdr(Sdr {
        name: "av1_bt709",
        codec: VideoCodec::Av01,
        width: 640,
        height: 360,
        bit_depth: 8,
        transfer: 1,
        codec_string: "av01.0.01M.08",
    });
}

fn sps_of(name: &str) -> Bytes {
    let record = record_of(name);
    let sps_len = u16::from_be_bytes([record[6], record[7]]) as usize;
    record.slice(8..8 + sps_len)
}

/// `codec-config.test.ts:104` "the parsers give the H.264 SPS size the old way: parseSps({ width, height }) only"
#[test]
fn the_parsers_give_the_h264_sps_size_the_old_way_parse_sps_width_height_only() {
    let sps = sps_of("h264_8_1080p");
    assert_eq!(parse_sps(&sps).unwrap(), (1920, 1080));
    let i = parse_sps_info(&sps).unwrap();
    assert_eq!(
        (i.width, i.height, i.bit_depth, i.transfer),
        (1920, 1080, 8, 2)
    );
}

/// `codec-config.test.ts:112` "AV1 4:4:4 (profile 1, libaom): FFmpeg 6.1 sends an empty av1C first (ignored), then the real SequenceStart"
#[test]
fn av1_4_4_4_profile_1_libaom_ffmpeg_6_1_sends_an_empty_av1c_first_ignored_then_the_real_sequencestart()
 {
    let f = fixture("av1_444_360p");
    assert_eq!(f.video[0].body.len(), 5); // header + FourCC, no record
    assert_eq!(
        parse_video_tag(&f.video[0].body, None),
        Ok(VideoTag::Ignore)
    );
    // ffprobe: av1, High, 640x360, yuv444p, level 1; trace_headers: seq_profile 1, seq_level_idx[0] 1, high_bitdepth 0
    match parse_video_tag(&f.video[1].body, None).unwrap() {
        VideoTag::Config { config: c } => {
            assert_eq!(c.codec, VideoCodec::Av01);
            assert_eq!(
                (c.width, c.height, c.bit_depth, c.transfer),
                (640, 360, 8, 2)
            );
            assert_eq!(c.codec_string, "av01.1.01M.08");
        }
        t => panic!("config expected, got {t:?}"),
    }
}

fn hdr(name: &str, transfer: u32) {
    let cfg = parser_for(name, &record_of(name));
    assert_eq!(cfg.transfer, transfer);
    let err = parse_video_tag(&fixture(name).video[0].body, None).unwrap_err();
    assert_eq!(err.detail, "hdr_unsupported");
}

/// `codec-config.test.ts:126` "h264_pq: parser reports transfer 16, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 75)
#[test]
fn h264_pq_parser_reports_transfer_16_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("h264_pq", 16);
}

/// `codec-config.test.ts:126` "h264_hlg: parser reports transfer 18, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 76)
#[test]
fn h264_hlg_parser_reports_transfer_18_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("h264_hlg", 18);
}

/// `codec-config.test.ts:126` "h264_sar_pq: parser reports transfer 16, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 77)
#[test]
fn h264_sar_pq_parser_reports_transfer_16_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("h264_sar_pq", 16);
}

/// `codec-config.test.ts:126` "hevc_pq: parser reports transfer 16, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 78)
#[test]
fn hevc_pq_parser_reports_transfer_16_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("hevc_pq", 16);
}

/// `codec-config.test.ts:126` "hevc_hlg: parser reports transfer 18, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 79)
#[test]
fn hevc_hlg_parser_reports_transfer_18_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("hevc_hlg", 18);
}

/// `codec-config.test.ts:126` "hevc_sar_gop_pq: parser reports transfer 16, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 80)
#[test]
fn hevc_sar_gop_pq_parser_reports_transfer_16_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("hevc_sar_gop_pq", 16);
}

/// `codec-config.test.ts:126` "av1_pq: parser reports transfer 16, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 81)
#[test]
fn av1_pq_parser_reports_transfer_16_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("av1_pq", 16);
}

/// `codec-config.test.ts:126` "av1_hlg: parser reports transfer 18, the FLV tag parser throws hdr_unsupported" (expanded row of the loop over `HDR_CASES`, row at line 82)
#[test]
fn av1_hlg_parser_reports_transfer_18_the_flv_tag_parser_throws_hdr_unsupported() {
    hdr("av1_hlg", 18);
}

/// `codec-config.test.ts:139` "through the pipeline: the connection fails with hdr_unsupported (closes as protocol_error) before anything is published"
#[test]
fn through_the_pipeline_the_connection_fails_with_hdr_unsupported_closes_as_protocol_error_before_anything_is_published()
 {
    for name in [
        "h264_pq",
        "h264_hlg",
        "h264_sar_pq",
        "hevc_pq",
        "hevc_hlg",
        "hevc_sar_gop_pq",
        "av1_pq",
        "av1_hlg",
    ] {
        let rec = recorder();
        let sink = create_media_pipeline(pipeline_deps(&rec, hls()), rec.ctl.clone());
        for t in &fixture(name).video {
            sink.on_video(t.ts, t.body.clone()).unwrap();
        }
        assert_eq!(rec.fails(), ["hdr_unsupported"], "{name}");
        assert_eq!(rec.count("fail"), 1, "{name}");
        assert_eq!(rec.count("init"), 0, "{name}");
    }
}

fn number(o: &mut Amf0Object, k: &str, v: f64) {
    o.insert(k, Amf0Value::Number(v));
}

/// `colorConfig: { bitDepth: 10, colorPrimaries: 9, transferCharacteristics: transfer, matrixCoefficients: 9 }`
fn color_config(transfer: f64) -> Amf0Object {
    let mut cc = Amf0Object::new();
    number(&mut cc, "bitDepth", 10.0);
    number(&mut cc, "colorPrimaries", 9.0);
    number(&mut cc, "transferCharacteristics", transfer);
    number(&mut cc, "matrixCoefficients", 9.0);
    cc
}

/// `colorInfo(transfer)`: `{ colorConfig, hdrCll: { maxFall: 400, maxCLL: 1000 } }`
fn color_info(transfer: f64) -> Amf0Object {
    let mut o = Amf0Object::new();
    o.insert("colorConfig", Amf0Value::Object(color_config(transfer)));
    let mut cll = Amf0Object::new();
    number(&mut cll, "maxFall", 400.0);
    number(&mut cll, "maxCLL", 1000.0);
    o.insert("hdrCll", Amf0Value::Object(cll));
    o
}

fn s(v: &str) -> Amf0Value {
    Amf0Value::String(v.to_string())
}

fn metadata_body(values: Vec<Amf0Value>) -> Vec<u8> {
    encode(&values).unwrap()
}

fn metadata_tag(amf: &[u8], frame_type: u8) -> Bytes {
    ex_video(frame_type, 4, Some("hvc1"), amf)
}

fn detail_of(body: &Bytes) -> Option<String> {
    parse_video_tag(body, None).err().map(|e| e.detail)
}

/// The two loop bodies of lines 166 / 169: `ecma` false = colorInfo as an AMF0 object, true = as ECMA arrays.
fn metadata_hdr(frame_type: u8, transfer: f64, ecma: bool) {
    let value = if ecma {
        let mut inner = Amf0Object::new();
        inner.insert("colorConfig", Amf0Value::EcmaArray(color_config(transfer)));
        Amf0Value::EcmaArray(inner)
    } else {
        Amf0Value::Object(color_info(transfer))
    };
    let body = metadata_body(vec![s("colorInfo"), value]);
    assert_eq!(
        detail_of(&metadata_tag(&body, frame_type)).as_deref(),
        Some("hdr_unsupported")
    );
}

/// `codec-config.test.ts:166` "Metadata packet (frame type 0) with colorInfo as an AMF0 object, transfer 16 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_0_with_colorinfo_as_an_amf0_object_transfer_16_hdr_unsupported() {
    metadata_hdr(0, 16.0, false);
}

/// `codec-config.test.ts:169` "Metadata packet (frame type 0) with colorInfo / colorConfig as ECMA arrays, transfer 16 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_0_with_colorinfo_colorconfig_as_ecma_arrays_transfer_16_hdr_unsupported()
 {
    metadata_hdr(0, 16.0, true);
}

/// `codec-config.test.ts:166` "Metadata packet (frame type 0) with colorInfo as an AMF0 object, transfer 18 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_0_with_colorinfo_as_an_amf0_object_transfer_18_hdr_unsupported() {
    metadata_hdr(0, 18.0, false);
}

/// `codec-config.test.ts:169` "Metadata packet (frame type 0) with colorInfo / colorConfig as ECMA arrays, transfer 18 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_0_with_colorinfo_colorconfig_as_ecma_arrays_transfer_18_hdr_unsupported()
 {
    metadata_hdr(0, 18.0, true);
}

/// `codec-config.test.ts:166` "Metadata packet (frame type 5) with colorInfo as an AMF0 object, transfer 16 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_5_with_colorinfo_as_an_amf0_object_transfer_16_hdr_unsupported() {
    metadata_hdr(5, 16.0, false);
}

/// `codec-config.test.ts:169` "Metadata packet (frame type 5) with colorInfo / colorConfig as ECMA arrays, transfer 16 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_5_with_colorinfo_colorconfig_as_ecma_arrays_transfer_16_hdr_unsupported()
 {
    metadata_hdr(5, 16.0, true);
}

/// `codec-config.test.ts:166` "Metadata packet (frame type 5) with colorInfo as an AMF0 object, transfer 18 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_5_with_colorinfo_as_an_amf0_object_transfer_18_hdr_unsupported() {
    metadata_hdr(5, 18.0, false);
}

/// `codec-config.test.ts:169` "Metadata packet (frame type 5) with colorInfo / colorConfig as ECMA arrays, transfer 18 -> hdr_unsupported" (expanded row of the loops over frame types and transfers)
#[test]
fn metadata_packet_frame_type_5_with_colorinfo_colorconfig_as_ecma_arrays_transfer_18_hdr_unsupported()
 {
    metadata_hdr(5, 18.0, true);
}

/// `codec-config.test.ts:177` "Metadata packet: colorInfo wrapped in one object, and without the FourCC, is recognised too"
#[test]
fn metadata_packet_colorinfo_wrapped_in_one_object_and_without_the_fourcc_is_recognised_too() {
    let mut wrapper = Amf0Object::new();
    wrapper.insert("colorInfo", Amf0Value::Object(color_info(16.0)));
    let body = metadata_body(vec![s("onMetaData"), Amf0Value::Object(wrapper)]);
    assert_eq!(
        detail_of(&metadata_tag(&body, 0)).as_deref(),
        Some("hdr_unsupported")
    );
    let body = metadata_body(vec![s("colorInfo"), Amf0Value::Object(color_info(18.0))]);
    assert_eq!(
        detail_of(&ex_video(0, 4, None, &body)).as_deref(),
        Some("hdr_unsupported")
    );
}

/// `codec-config.test.ts:182` "Metadata packet: SDR colorInfo, an empty colorInfo, undefined (reset) and no colorInfo are ignored"
#[test]
fn metadata_packet_sdr_colorinfo_an_empty_colorinfo_undefined_reset_and_no_colorinfo_are_ignored() {
    let ignored = |values: Vec<Amf0Value>| {
        assert_eq!(
            parse_video_tag(&metadata_tag(&metadata_body(values), 0), None),
            Ok(VideoTag::Ignore)
        );
    };
    ignored(vec![s("colorInfo"), Amf0Value::Object(color_info(1.0))]);
    ignored(vec![s("colorInfo"), Amf0Value::Object(Amf0Object::new())]);
    ignored(vec![s("colorInfo"), Amf0Value::Undefined]);
    let mut other = Amf0Object::new();
    number(&mut other, "a", 1.0);
    ignored(vec![s("other"), Amf0Value::Object(other)]);
    assert_eq!(
        parse_video_tag(&metadata_tag(&[], 0), None),
        Ok(VideoTag::Ignore)
    );
}

/// `codec-config.test.ts:190` "Metadata packet: an AMF decode error is a MediaError (malformed_tag), not an internal error"
#[test]
fn metadata_packet_an_amf_decode_error_is_a_mediaerror_malformed_tag_not_an_internal_error() {
    let good = metadata_body(vec![s("colorInfo"), Amf0Value::Object(color_info(1.0))]);
    let d = |amf: &[u8]| detail_of(&metadata_tag(amf, 0));
    assert_eq!(d(&good[..good.len() - 3]).as_deref(), Some("malformed_tag")); // truncated
    assert_eq!(
        d(&[0x02, 0x00, 0x09, 0x63]).as_deref(),
        Some("malformed_tag")
    ); // string longer than the data
    assert_eq!(d(&[0x07]).as_deref(), Some("malformed_tag")); // unsupported marker
    assert_eq!(d(&[0x09]).as_deref(), Some("malformed_tag")); // stray object end
    assert_eq!(
        detail_of(&ex_video(0, 4, None, &[])).as_deref(),
        Some("malformed_tag")
    ); // no FourCC and no body at all
    // through the pipeline: ctl.fail, not an exception
    let rec = recorder();
    let sink = create_media_pipeline(pipeline_deps(&rec, hls()), rec.ctl.clone());
    assert!(sink.on_video(0, metadata_tag(&good[..10], 0)).is_ok());
    assert_eq!(rec.fails(), ["malformed_tag"]);
    assert_eq!(rec.count("fail"), 1);
}

// ---- V2: synthetic parameter sets ----

fn used() -> (bool, Option<bool>) {
    (true, None)
}

fn rps_mixed() -> Vec<RpsDesc> {
    vec![
        RpsDesc::Explicit {
            neg: vec![0, 1],
            pos: vec![1],
        }, // S0 = {-1, -3}, S1 = {+2}
        RpsDesc::Inter {
            sign: 1,
            abs_minus1: 0,
            flags: vec![used(), used(), used(), used()],
        }, // deltaRps -1, all used
        RpsDesc::Inter {
            sign: 0,
            abs_minus1: 1,
            flags: vec![
                used(),
                (false, Some(false)),
                used(),
                (false, Some(true)),
                used(),
            ],
        },
        RpsDesc::Inter {
            sign: 1,
            abs_minus1: 2,
            flags: vec![
                (false, Some(true)),
                used(),
                used(),
                (false, Some(false)),
                used(),
            ],
        },
        RpsDesc::Explicit {
            neg: vec![0],
            pos: vec![],
        },
    ]
}

fn hevc_sps_info(o: &HevcSpsOpts) -> (u32, u32, u64, u32) {
    let i = parse_hevc_sps(&build_hevc_sps(o)).unwrap();
    (i.width, i.height, i.bit_depth, i.transfer)
}

/// `codec-config.test.ts:216` "HEVC SPS: inter-RPS prediction, long-term pictures, PCM, explicit scaling lists, sub-layers, VUI with extended SAR + overscan"
#[test]
fn hevc_sps_inter_rps_prediction_long_term_pictures_pcm_explicit_scaling_lists_sub_layers_vui_with_extended_sar_overscan()
 {
    let sps = build_hevc_sps(&HevcSpsOpts {
        width: 1920,
        height: 1088,
        conf: Some([0, 0, 0, 4]),
        bit_depth: Some(10),
        max_sub_layers_minus1: Some(2),
        sub_layer_ordering_info_present: Some(false),
        scaling_list: Some(ScalingList::Data),
        pcm: true,
        rps: rps_mixed(),
        long_term_lsbs: 3,
        vui: Some(HevcVui {
            sar: true,
            overscan: true,
            transfer: Some(16),
        }),
        ..Default::default()
    });
    let i = parse_hevc_sps(&sps).unwrap();
    assert_eq!(
        (i.width, i.height, i.bit_depth, i.transfer),
        (1920, 1080, 10, 16)
    );
}

/// `codec-config.test.ts:233` "HEVC SPS: plain 8-bit, no VUI (transfer unspecified); VUI without colour description; 4:4:4 and 4:2:2 conformance window units"
#[test]
fn hevc_sps_plain_8_bit_no_vui_transfer_unspecified_vui_without_colour_description_4_4_4_and_4_2_2_conformance_window_units()
 {
    let o = |width, height| HevcSpsOpts {
        width,
        height,
        ..Default::default()
    };
    assert_eq!(hevc_sps_info(&o(640, 360)), (640, 360, 8, 2));
    let (_, _, _, t) = hevc_sps_info(&HevcSpsOpts {
        conf: Some([0, 0, 0, 4]),
        vui: Some(HevcVui::default()),
        ..o(640, 368)
    });
    assert_eq!(t, 2);
    let wh = |conf, chroma| {
        let (w, h, _, _) = hevc_sps_info(&HevcSpsOpts {
            conf: Some(conf),
            chroma_format: Some(chroma),
            ..o(648, 368)
        });
        (w, h)
    };
    assert_eq!(wh([4, 4, 4, 4], 3), (640, 360));
    assert_eq!(wh([2, 2, 4, 4], 2), (640, 360));
    assert_eq!(wh([2, 2, 2, 2], 1), (640, 360));
}

/// `codec-config.test.ts:241` "HEVC: transfer 18 behind the whole synthetic SPS"
#[test]
fn hevc_transfer_18_behind_the_whole_synthetic_sps() {
    let rec = hevc_record(
        &build_hevc_sps(&HevcSpsOpts {
            width: 640,
            height: 360,
            rps: rps_mixed(),
            vui: Some(HevcVui {
                transfer: Some(18),
                ..Default::default()
            }),
            ..Default::default()
        }),
        &HevcRecordOpts::default(),
    );
    let c = parse_hevcc(&rec).unwrap();
    assert_eq!((c.transfer, c.width, c.height), (18, 640, 360));
}

/// `codec-config.test.ts:246` "HEVC: truncated or malformed SPS and records -> MediaError"
#[test]
fn hevc_truncated_or_malformed_sps_and_records_mediaerror() {
    let sps = build_hevc_sps(&HevcSpsOpts {
        width: 640,
        height: 360,
        rps: rps_mixed(),
        vui: Some(HevcVui {
            transfer: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(parse_hevc_sps(&sps[..20]).is_err());
    assert!(parse_hevc_sps(&[0x40, 0x01, 1, 2, 3, 4, 5, 6]).is_err()); // not an SPS
    let rec = hevc_record(&sps, &HevcRecordOpts::default());
    assert!(parse_hevcc(&rec[..40]).is_err());
    assert!(parse_hevcc(&[&[2u8][..], &rec[1..]].concat()).is_err()); // version 2
    let no_sps = [&rec[..22], &[0u8][..]].concat();
    assert!(parse_hevcc(&no_sps).is_err()); // no SPS array
}

/// `codec-config.test.ts:257` "hevcCodecString: profile space letters, tier H, trailing-zero constraint bytes dropped, bit-reversed compatibility flags"
#[test]
fn hevccodecstring_profile_space_letters_tier_h_trailing_zero_constraint_bytes_dropped_bit_reversed_compatibility_flags()
 {
    let rec = |profile_byte: u8, compat: u32, constraints: [u8; 6], level: u8| -> Vec<u8> {
        hevc_record(
            &build_hevc_sps(&HevcSpsOpts {
                width: 64,
                height: 64,
                ..Default::default()
            }),
            &HevcRecordOpts {
                profile_byte: Some(profile_byte),
                compat: Some(compat),
                constraints: Some(constraints),
                level: Some(level),
            },
        )
    };
    // space 0, tier 0, profile 1; flags {1,2} -> reversed 0x6; constraint 0x90 then zeros
    assert_eq!(
        hevc_codec_string(&rec(0x01, 0x6000_0000, [0x90, 0, 0, 0, 0, 0], 93)),
        "hvc1.1.6.L93.90"
    );
    // tier H, Main 10
    assert_eq!(
        hevc_codec_string(&rec(0x22, 0x2000_0000, [0xb0, 0, 0, 0, 0, 0], 153)),
        "hvc1.2.4.H153.B0"
    );
    // profile space 1 -> "A"; flag 31 (LSB) -> reversed 0x80000000; all-zero constraints -> no constraint part
    assert_eq!(
        hevc_codec_string(&rec(0x41, 0x0000_0001, [0, 0, 0, 0, 0, 0], 120)),
        "hvc1.A1.80000000.L120"
    );
    // a zero byte in the middle is kept, trailing ones are dropped
    assert_eq!(
        hevc_codec_string(&rec(0x04, 0x0800_0000, [0x9d, 0x00, 0x40, 0, 0, 0], 63)),
        "hvc1.4.10.L63.9D.0.40"
    );
}

fn av_seq(o: &Av1SeqOpts) -> neolab_media_engine::media::av1::SequenceHeader {
    parse_sequence_header(&build_av1_sequence_header(o)).unwrap()
}

/// `codec-config.test.ts:271` "AV1 sequence header: timing info + decoder model, three operating points (tier bit above level 7), initial display delay, frame ids"
#[test]
fn av1_sequence_header_timing_info_decoder_model_three_operating_points_tier_bit_above_level_7_initial_display_delay_frame_ids()
 {
    let h = av_seq(&Av1SeqOpts {
        levels: Some(vec![9, 4, 13]),
        tiers: Some(vec![1, 0, 1]),
        timing: Some(helpers::codec_vectors::Av1Timing {
            decoder_model: true,
            equal_picture_interval: true,
        }),
        initial_display_delay: true,
        frame_ids: true,
        high_bitdepth: true,
        color: Some((9, 16, 9)),
        ..Av1SeqOpts::new(1920, 1080)
    });
    assert_eq!(
        (
            h.profile,
            h.level,
            h.tier,
            h.bit_depth,
            h.width,
            h.height,
            h.transfer
        ),
        (0, 9, 1, 10, 1920, 1080, 16)
    );
    assert_eq!(
        av1_codec_string(h.profile, h.level, h.tier, h.bit_depth),
        "av01.0.09H.10"
    );
}

/// `codec-config.test.ts:287` "AV1 sequence header: timing info without decoder model; screen content tools forced / not; no order hint"
#[test]
fn av1_sequence_header_timing_info_without_decoder_model_screen_content_tools_forced_not_no_order_hint()
 {
    for sc in [
        ForceScreenContent::Choose,
        ForceScreenContent::Zero,
        ForceScreenContent::One,
    ] {
        for order_hint in [true, false] {
            let h = av_seq(&Av1SeqOpts {
                levels: Some(vec![5, 5]),
                timing: Some(helpers::codec_vectors::Av1Timing {
                    decoder_model: false,
                    equal_picture_interval: false,
                }),
                force_screen_content: Some(sc),
                order_hint: Some(order_hint),
                color: Some((1, 18, 1)),
                ..Av1SeqOpts::new(1280, 720)
            });
            assert_eq!(
                (h.width, h.height, h.level, h.tier, h.bit_depth, h.transfer),
                (1280, 720, 5, 0, 8, 18),
                "{sc:?} {order_hint}"
            );
        }
    }
}

/// `codec-config.test.ts:296` "AV1 sequence header: reduced still-picture header, profile 2 12-bit, profile 1 (no mono_chrome bit), no colour description"
#[test]
fn av1_sequence_header_reduced_still_picture_header_profile_2_12_bit_profile_1_no_mono_chrome_bit_no_colour_description()
 {
    let h = av_seq(&Av1SeqOpts {
        reduced: true,
        levels: Some(vec![3]),
        ..Av1SeqOpts::new(100, 50)
    });
    assert_eq!(
        (
            h.profile,
            h.level,
            h.tier,
            h.bit_depth,
            h.width,
            h.height,
            h.transfer
        ),
        (0, 3, 0, 8, 100, 50, 2)
    );
    let h = av_seq(&Av1SeqOpts {
        profile: Some(2),
        high_bitdepth: true,
        twelve_bit: true,
        levels: Some(vec![14]),
        color: Some((2, 1, 2)),
        ..Av1SeqOpts::new(4096, 2176)
    });
    assert_eq!((h.profile, h.bit_depth, h.transfer), (2, 12, 1));
    let h = av_seq(&Av1SeqOpts {
        profile: Some(2),
        high_bitdepth: true,
        twelve_bit: false,
        levels: Some(vec![14]),
        ..Av1SeqOpts::new(4096, 2176)
    });
    assert_eq!(h.bit_depth, 10);
    let h = av_seq(&Av1SeqOpts {
        profile: Some(1),
        color: Some((1, 16, 1)),
        ..Av1SeqOpts::new(640, 360)
    });
    assert_eq!((h.profile, h.bit_depth, h.transfer), (1, 8, 16));
    let h = av_seq(&Av1SeqOpts {
        mono: true,
        color: Some((1, 1, 1)),
        ..Av1SeqOpts::new(640, 360)
    });
    assert_eq!(h.transfer, 1);
}

/// `codec-config.test.ts:304` "AV1 av1C: marker / version, missing sequence header OBU, malformed OBU framing -> MediaError; HDR via the record"
#[test]
fn av1_av1c_marker_version_missing_sequence_header_obu_malformed_obu_framing_mediaerror_hdr_via_the_record()
 {
    let seq = obu(
        1,
        &build_av1_sequence_header(&Av1SeqOpts {
            color: Some((9, 18, 9)),
            ..Av1SeqOpts::new(640, 360)
        }),
    );
    assert_eq!(
        parse_av1c(&av1_record(&seq, None, None)).unwrap().transfer,
        18
    );
    let rec = av1_record(&seq, None, None);
    assert!(parse_av1c(&[&[0x01u8][..], &rec[1..]].concat()).is_err()); // marker bit missing
    assert!(parse_av1c(&av1_record(&obu(5, &[1, 2, 3]), None, None)).is_err()); // no sequence header
    assert!(parse_av1c(&av1_record(&[], None, None)).is_err());
    assert!(parse_av1c(&av1_record(&seq[..seq.len() - 2], None, None)).is_err()); // OBU larger than the data
    assert!(parse_av1c(&av1_record(&[0x0a], None, None)).is_err()); // size field missing
}

/// `codec-config.test.ts:314` "H.264: a truncated VUI keeps the legacy behaviour (transfer unspecified, no error); a VUI after extended SAR is read"
#[test]
fn h264_a_truncated_vui_keeps_the_legacy_behaviour_transfer_unspecified_no_error_a_vui_after_extended_sar_is_read()
 {
    let sps = sps_of("h264_sar_pq");
    assert_eq!(parse_sps_info(&sps).unwrap().transfer, 16);
    // cut inside the VUI: the SPS NAL up to the colour description is gone, the picture size is still read
    let cut = &sps[..sps.len() - 20];
    let i = parse_sps_info(cut).unwrap();
    assert_eq!((i.width, i.height, i.transfer), (640, 360, 2));
}

// ---- V2: AV1 temporal units ----

fn td() -> Vec<u8> {
    obu(2, &[])
}

fn frame_obu() -> Vec<u8> {
    obu(6, &[1, 2, 3, 4])
}

fn seq_obu() -> Vec<u8> {
    obu(1, &build_av1_sequence_header(&Av1SeqOpts::new(64, 64)))
}

fn strip(b: &[u8]) -> Result<Bytes, neolab_media_engine::media::errors::MediaError> {
    strip_temporal_delimiters(&Bytes::copy_from_slice(b))
}

/// `codec-config.test.ts:330` "temporal-delimiter OBUs are stripped (also with an extension header and without a size field); the rest is byte-identical"
#[test]
fn temporal_delimiter_obus_are_stripped_also_with_an_extension_header_and_without_a_size_field_the_rest_is_byte_identical()
 {
    let (td, frame, seq) = (td(), frame_obu(), seq_obu());
    assert_eq!(
        strip(&[&td[..], &seq, &frame].concat()).unwrap(),
        [&seq[..], &frame].concat()
    );
    assert_eq!(
        strip(&[&obu_with(2, &[], true, true)[..], &frame].concat()).unwrap(),
        frame
    );
    assert_eq!(
        strip(&[&frame[..], &obu_with(2, &[], false, false)].concat()).unwrap(),
        frame
    );
    let no_td = Bytes::from([&seq[..], &frame].concat());
    let out = strip_temporal_delimiters(&no_td).unwrap();
    assert_eq!(out.as_ptr(), no_td.as_ptr()); // `toBe(noTd)`: the same buffer
    assert_eq!(out.len(), no_td.len());
    assert_eq!(strip(&td).unwrap().len(), 0);
}

/// `codec-config.test.ts:339` "a keyframe without a sequence header OBU is accepted (av1C carries it)"
#[test]
fn a_keyframe_without_a_sequence_header_obu_is_accepted_av1c_carries_it() {
    let (td, frame, seq) = (td(), frame_obu(), seq_obu());
    let cfg = parse_av1c(&av1_record(&seq, None, None)).unwrap();
    let ctx = VideoContext::from(&cfg);
    let tag = parse_video_tag(
        &ex_video(1, 1, Some("av01"), &[&td[..], &frame].concat()),
        Some(&ctx),
    )
    .unwrap();
    match tag {
        VideoTag::Frame {
            keyframe,
            cts,
            data,
        } => {
            assert_eq!((keyframe, cts), (true, 0));
            assert_eq!(&data[..], &frame[..]);
        }
        t => panic!("{t:?}"),
    }
}

/// `codec-config.test.ts:346` "framing violations -> MediaError: forbidden bit, size beyond the data, unterminated leb128, missing extension byte, empty"
#[test]
fn framing_violations_mediaerror_forbidden_bit_size_beyond_the_data_unterminated_leb128_missing_extension_byte_empty()
 {
    let frame = frame_obu();
    let bad: Vec<Vec<u8>> = vec![
        vec![0x80 | 0x32, 0x00], // forbidden bit
        vec![0x32, 0x05, 0x01],  // size 5, 1 byte left
        vec![0x32, 0x80],        // leb128 runs off the end
        vec![0x32, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01], // 9-byte leb128
        vec![0x36],              // extension flag, but the extension byte is missing
        vec![],
    ];
    for b in &bad {
        assert!(strip(b).is_err(), "{b:02x?}");
    }
    // a sizeless OBU extends to the end of the temporal unit: valid as the last OBU
    let out = strip(&[&frame[..], &obu_with(6, &[9], false, false)].concat()).unwrap();
    assert_eq!(out.len(), frame.len() + 2);
}

// ---- V2: fMP4 output for HEVC and AV1 (describe at line 361) ----

struct Fx {
    dir: std::path::PathBuf,
    aac: Vec<FlvTag>,
}

fn fx() -> &'static Fx {
    static FX: OnceLock<Fx> = OnceLock::new();
    FX.get_or_init(|| {
        // describe "V2: fMP4 output for HEVC and AV1 ..." (line 361): its shared setup
        let dir = scratch_dir("t5b-codec-config");
        let flv = dir.join("aac.flv");
        ffmpeg_flv(&flv, "64x64", "10", 44100, 2, 10, Some(2));
        let aac = read_flv(&flv).into_iter().filter(|t| t.kind == 8).collect();
        Fx { dir, aac }
    })
}

struct Run {
    init_bytes: Bytes,
    codecs: String,
    file: std::path::PathBuf,
    parts: Vec<Bytes>,
}

/// `run(name)` of the describe at line 361.
fn run(name: &str) -> Run {
    let fx = fx();
    let rec = recorder();
    let mut d = pipeline_deps(&rec, hls());
    d.now = Some(std::rc::Rc::new(|| 1_700_000_000_000));
    let sink = create_media_pipeline(d, rec.ctl.clone());
    let f = fixture(name);
    sink.on_audio(0, fx.aac[0].body.clone()).unwrap(); // AudioSpecificConfig
    for (i, t) in f.video.iter().enumerate() {
        sink.on_video(if i == 0 { 0 } else { i as u32 * 600 }, t.body.clone())
            .unwrap();
    }
    for (i, t) in fx.aac[1..40].iter().enumerate() {
        sink.on_audio(i as u32 * 23, t.body.clone()).unwrap(); // 40 real AAC frames
    }
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.fails(), Vec::<String>::new());
    let init = rec.inits().remove(0);
    let parts: Vec<Bytes> = rec.parts().into_iter().map(|p| p.bytes).collect();
    let mut all = init.bytes.to_vec();
    for p in &parts {
        all.extend_from_slice(p);
    }
    let file = fx.dir.join(format!("{name}.mp4"));
    std::fs::write(&file, all).unwrap();
    Run {
        init_bytes: init.bytes,
        codecs: init.info.codecs,
        file,
        parts,
    }
}

/// `brands(init)`: after size, "ftyp", major, minor.
fn brands(init: &[u8]) -> String {
    let size = u32::from_be_bytes(init[..4].try_into().unwrap()) as usize;
    String::from_utf8_lossy(&init[16..size]).into_owned()
}

/// `Buffer.indexOf(string)`.
fn index_of(hay: &[u8], needle: &str) -> Option<usize> {
    hay.windows(needle.len())
        .position(|w| w == needle.as_bytes())
}

fn probe_and_decode(file: &std::path::Path, expected: &str) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v",
            "-show_entries",
            "stream=codec_name,codec_tag_string,width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .expect("ffprobe");
    assert_eq!(String::from_utf8_lossy(&probe.stdout).trim(), expected);
    let dec = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(file)
        .args(["-map", "0:v", "-an", "-f", "null", "-"])
        .output()
        .expect("ffmpeg");
    assert_eq!(
        (
            dec.status.code(),
            String::from_utf8_lossy(&dec.stderr).into_owned()
        ),
        (Some(0), String::new())
    );
}

/// `codec-config.test.ts:385` "hvc1: ftyp brands, hvc1 + hvcC (the received record), codecs string, ffprobe sees hevc, decodes cleanly"
#[test]
fn hvc1_ftyp_brands_hvc1_hvcc_the_received_record_codecs_string_ffprobe_sees_hevc_decodes_cleanly()
{
    let r = run("hevc_8_1080p");
    assert_eq!(brands(&r.init_bytes), "iso6isomhvc1mp41");
    assert_eq!(r.codecs, "hvc1.1.6.L120.90,mp4a.40.2");
    assert!(index_of(&r.init_bytes, "hvc1").unwrap() > 0);
    let hvcc = index_of(&r.init_bytes, "hvcC").unwrap();
    let rec = record_of("hevc_8_1080p");
    assert_eq!(&r.init_bytes[hvcc + 4..hvcc + 4 + rec.len()], &rec[..]);
    assert!(index_of(&r.init_bytes, "avc1").is_none());
    probe_and_decode(&r.file, "hevc,hvc1,1920,1080");
}

/// `codec-config.test.ts:400` "av01: ftyp brands, av01 + av1C, codecs string, samples hold no temporal delimiter, ffprobe sees av1, decodes cleanly"
#[test]
fn av01_ftyp_brands_av01_av1c_codecs_string_samples_hold_no_temporal_delimiter_ffprobe_sees_av1_decodes_cleanly()
 {
    let r = run("av1_8_1080p");
    assert_eq!(brands(&r.init_bytes), "iso6isomav01mp41");
    assert_eq!(r.codecs, "av01.0.08M.08,mp4a.40.2");
    assert!(index_of(&r.init_bytes, "av01").is_some());
    let av1c = index_of(&r.init_bytes, "av1C").unwrap();
    let rec = record_of("av1_8_1080p");
    assert_eq!(&r.init_bytes[av1c + 4..av1c + 4 + rec.len()], &rec[..]);
    // the first sample of the first part starts after moof: it is the temporal unit without its delimiter
    let mdat = index_of(&r.parts[0], "mdat").unwrap();
    let first = &r.parts[0][mdat + 4..];
    assert_ne!((first[0] >> 3) & 0x0f, 2);
    probe_and_decode(&r.file, "av1,av01,1920,1080");
}

/// `codec-config.test.ts:417` "avc1 (unchanged): ftyp brands iso6 isom avc1 mp41, codecs string from the configuration"
#[test]
fn avc1_unchanged_ftyp_brands_iso6_isom_avc1_mp41_codecs_string_from_the_configuration() {
    let r = run("h264_8_1080p");
    assert_eq!(brands(&r.init_bytes), "iso6isomavc1mp41");
    assert_eq!(r.codecs, "avc1.42c028,mp4a.40.2");
    let v = ffprobe_streams(&r.file)
        .into_iter()
        .find(|s| s.codec_name == "h264")
        .unwrap();
    assert_eq!((v.width, v.height), (Some(1920), Some(1080)));
}
