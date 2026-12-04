//! RT: the M1 cases of `test/codec-config.test.ts` of the Node engine (H.264 only; HEVC / AV1 / Enhanced-RTMP cases are M3).
//! Translated (13 fns = 6 + 1 + 3 + 1 + 1 + 1 Node cases / expanded rows):
//!  - line 91 loop "V2: codec configurations of FFmpeg-encoded samples", title-templated: the 6 H.264 rows of `SDR_CASES`
//!    (lines 48, 50, 52, 54, 55, 56) are expanded to one fn each;
//!  - line 104, line 126 loop (3 H.264 rows of `HDR_CASES`: lines 75-77, expanded), line 139 (H.264 inputs only: the 3 rows
//!    `h264_pq`, `h264_hlg`, `h264_sar_pq` of `HDR_CASES`), line 314, line 417.
//!
//! Not translated: every other case of the file (HEVC, AV1, Enhanced-RTMP packets, HEVC / AV1 SPS and sequence-header builders,
//! temporal units, the HEVC and AV1 fMP4 cases at lines 392 and 410). Hence `BitWriter`, `escapeRbsp`, `exVideo`, ... of
//! `test/helpers/codec-vectors.ts` are not ported either.

mod helpers;

use std::sync::OnceLock;

use bytes::Bytes;
use helpers::codec_vectors::fixture;
use helpers::media::{
    FlvTag, ffmpeg_flv, ffprobe_streams, hls, pipeline_deps, read_flv, recorder, scratch_dir,
};
use neolab_media_engine::media::avc::{
    VideoCodec, VideoConfig, parse_avcc, parse_sps, parse_sps_info,
};
use neolab_media_engine::media::flv::{VideoTag, parse_video_tag};
use neolab_media_engine::media::pipeline::create_media_pipeline;
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};

/// The configuration record of the first video tag (legacy: 5 header bytes).
fn record_of(name: &str) -> Bytes {
    fixture(name).video[0].body.slice(5..)
}

struct Sdr {
    name: &'static str,
    width: u32,
    height: u32,
    bit_depth: u64,
    transfer: u32,
    codec_string: &'static str,
}

/// The title-templated test of line 91 for one row.
fn sdr(c: Sdr) {
    let rec = record_of(c.name);
    let cfg: VideoConfig = parse_avcc(&rec).unwrap();
    assert_eq!(cfg.codec, VideoCodec::Avc1);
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
    assert_eq!(cfg.nal_length_size, Some(4));
    assert_eq!(cfg.raw, rec);
}

/// `codec-config.test.ts:91` "h264_8_1080p: 1920x1080, 8-bit, transfer 2, avc1.42c028" (expanded row of the loop over `SDR_CASES`, row at line 48)
#[test]
fn h264_8_1080p_1920x1080_8_bit_transfer_2_avc1_42c028() {
    sdr(Sdr {
        name: "h264_8_1080p",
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
        width: 640,
        height: 360,
        bit_depth: 8,
        transfer: 1,
        codec_string: "avc1.42c016",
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

fn hdr(name: &str, transfer: u32) {
    let cfg = parse_avcc(&record_of(name)).unwrap();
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

/// `codec-config.test.ts:139` "through the pipeline: the connection fails with hdr_unsupported (closes as protocol_error) before anything is published"
///
/// The Node loop runs over all 8 `HDR_CASES`; only its H.264 rows (`h264_pq`, `h264_hlg`, `h264_sar_pq`) are M1.
#[test]
fn through_the_pipeline_the_connection_fails_with_hdr_unsupported_closes_as_protocol_error_before_anything_is_published()
 {
    for name in ["h264_pq", "h264_hlg", "h264_sar_pq"] {
        let rec = recorder();
        let sink = create_media_pipeline(pipeline_deps(&rec, hls()), rec.ctl.clone());
        for t in &fixture(name).video {
            sink.on_video(t.ts, t.body.clone()).unwrap();
        }
        assert_eq!(rec.fails(), ["hdr_unsupported"], "{name}");
        assert_eq!(rec.count("init"), 0, "{name}");
    }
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

struct Fx {
    dir: std::path::PathBuf,
    aac: Vec<FlvTag>,
}

fn fx() -> &'static Fx {
    static FX: OnceLock<Fx> = OnceLock::new();
    FX.get_or_init(|| {
        // describe "V2: fMP4 output for HEVC and AV1 ..." (line 361): its shared setup, which the H.264 case at line 417 uses
        let dir = scratch_dir("t5b-codec-config");
        let flv = dir.join("aac.flv");
        ffmpeg_flv(&flv, "64x64", "10", 44100, 2, 10, Some(2));
        let aac = read_flv(&flv).into_iter().filter(|t| t.kind == 8).collect();
        Fx { dir, aac }
    })
}

/// `codec-config.test.ts:417` "avc1 (unchanged): ftyp brands iso6 isom avc1 mp41, codecs string from the configuration"
#[test]
fn avc1_unchanged_ftyp_brands_iso6_isom_avc1_mp41_codecs_string_from_the_configuration() {
    let fx = fx();
    // `run("h264_8_1080p")` of the describe at line 361
    let rec = recorder();
    let mut d = pipeline_deps(&rec, hls());
    d.now = Some(std::rc::Rc::new(|| 1_700_000_000_000));
    let sink = create_media_pipeline(d, rec.ctl.clone());
    let f = fixture("h264_8_1080p");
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
    let mut all = init.bytes.to_vec();
    for p in rec.parts() {
        all.extend_from_slice(&p.bytes);
    }
    let file = fx.dir.join("h264_8_1080p.mp4");
    std::fs::write(&file, all).unwrap();

    // brands: after size, "ftyp", major, minor
    let size = u32::from_be_bytes(init.bytes[..4].try_into().unwrap()) as usize;
    assert_eq!(
        std::str::from_utf8(&init.bytes[16..size]).unwrap(),
        "iso6isomavc1mp41"
    );
    assert_eq!(init.info.codecs, "avc1.42c028,mp4a.40.2");
    let v = ffprobe_streams(&file)
        .into_iter()
        .find(|s| s.codec_name == "h264")
        .unwrap();
    assert_eq!((v.width, v.height), (Some(1920), Some(1080)));
}
