//! RT: translation of `test/ertmp-parse.test.ts` of the Node engine (V1 / V4: parser vectors for the E-RTMP header grammar, the
//! controlled-failure rule and multitrack packets). 34 Node `it` definitions; the three templated ones (`for (const kind of
//! kinds)`, lines 316, 336, 349) become one Rust test per kind, so 40 Rust tests. Each doc comment gives the Node title line.
//! The Node file has no golden-hash check (the task notes that name lines 244 / 269 are the pipeline cases, translated in full).

mod helpers;

use std::cell::RefCell;
use std::sync::OnceLock;

use bytes::Bytes;
use helpers::codec_vectors::{
    MtTrack, MultitrackKind, build_av1_sequence_header, ex_audio, ex_audio_multitrack, ex_video,
    ex_video_multitrack, fixture, mod_ex, obu, si24, track,
};
use helpers::media::{bare_pipeline, pipeline_with_now, recorder};
use neolab_media_engine::media::avc::{VideoCodec, VideoConfig, parse_avcc};
use neolab_media_engine::media::errors::MediaError;
use neolab_media_engine::media::flv::{
    AudioTag, TrackMessage, VideoContext, VideoTag, parse_audio_message, parse_audio_tag,
    parse_video_message, parse_video_tag,
};
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, encode};
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};

struct Fx {
    hvc_c: Bytes,
    av1_c: Bytes,
    avc_c: Bytes,
    hevc_nals: Bytes,
    avc_nals: Bytes,
    /// Enhanced CodedFrames: header + FourCC, then the temporal unit (with delimiter).
    av1_tu: Bytes,
    hevc_video: Vec<Bytes>,
    av1_video: Vec<Bytes>,
}

/// Configuration records and one frame payload per codec, from FFmpeg-encoded fixtures.
fn fx() -> &'static Fx {
    static FX: OnceLock<Fx> = OnceLock::new();
    FX.get_or_init(|| {
        let hevc = fixture("hevc_8_1080p");
        let av1 = fixture("av1_8_1080p");
        let h264 = fixture("h264_8_854x480");
        // Coded data of a fixture frame: enhanced header + FourCC, then (CodedFrames only) SI24, then the payload.
        let payload_of = |body: &Bytes| body.slice(5 + if (body[0] & 0x0f) == 1 { 3 } else { 0 }..);
        Fx {
            hvc_c: hevc.video[0].body.slice(5..),
            av1_c: av1.video[0].body.slice(5..),
            avc_c: h264.video[0].body.slice(5..),
            hevc_nals: payload_of(&hevc.video[1].body),
            avc_nals: h264.video[1].body.slice(5..),
            av1_tu: av1.video[1].body.slice(5..),
            hevc_video: hevc.video.iter().map(|t| t.body.clone()).collect(),
            av1_video: av1.video.iter().map(|t| t.body.clone()).collect(),
        }
    })
}

fn vtag(b: &[u8], current: Option<&VideoConfig>) -> Result<VideoTag, MediaError> {
    let ctx = current.map(VideoContext::from);
    parse_video_tag(&Bytes::copy_from_slice(b), ctx.as_ref())
}

fn vtag_b(b: &Bytes, current: Option<&VideoConfig>) -> Result<VideoTag, MediaError> {
    let ctx = current.map(VideoContext::from);
    parse_video_tag(b, ctx.as_ref())
}

fn atag(b: &[u8]) -> Result<AudioTag, MediaError> {
    parse_audio_tag(&Bytes::copy_from_slice(b), None)
}

fn vmsg(b: &[u8]) -> Result<TrackMessage<VideoTag>, MediaError> {
    parse_video_message(&Bytes::copy_from_slice(b), None)
}

fn amsg(b: &[u8]) -> Result<TrackMessage<AudioTag>, MediaError> {
    parse_audio_message(&Bytes::copy_from_slice(b), None)
}

fn hevc_cfg() -> VideoTag {
    vtag(&ex_video(1, 0, Some("hvc1"), &fx().hvc_c), None).unwrap()
}

fn cfg_of(t: &VideoTag) -> VideoConfig {
    match t {
        VideoTag::Config { config } => config.clone(),
        other => panic!("not a config: {other:?}"),
    }
}

/// `detail(fn)`: the `MediaError` detail of a failing parse, `"no error"` otherwise.
fn detail<T>(r: Result<T, MediaError>) -> String {
    match r {
        Ok(_) => "no error".to_string(),
        Err(e) => e.detail,
    }
}

/// `toMatchObject({ codec, width, height })`.
fn assert_cfg(t: &VideoTag, codec: VideoCodec, w: u32, h: u32) {
    let c = cfg_of(t);
    assert_eq!((c.codec, c.width, c.height), (codec, w, h));
}

/// `toMatchObject({ kind: "frame", keyframe, cts })`.
fn assert_frame(t: &VideoTag, keyframe: bool, cts: i32) -> Bytes {
    match t {
        VideoTag::Frame {
            keyframe: k,
            cts: c,
            data,
        } => {
            assert_eq!((*k, *c), (keyframe, cts));
            data.clone()
        }
        other => panic!("not a frame: {other:?}"),
    }
}

fn is_frame(t: &VideoTag) -> bool {
    matches!(t, VideoTag::Frame { .. })
}

fn ignore() -> Result<VideoTag, MediaError> {
    Ok(VideoTag::Ignore)
}

/// `encode(name, obj)` with an AMF0 object value.
fn amf_pair(name: &str, obj: Amf0Object) -> Vec<u8> {
    encode(&[Amf0Value::String(name.to_string()), Amf0Value::Object(obj)]).unwrap()
}

fn color_info(transfer: Option<f64>) -> Vec<u8> {
    let mut cc = Amf0Object::new();
    if let Some(t) = transfer {
        cc.insert("transferCharacteristics", Amf0Value::Number(t));
    }
    let mut o = Amf0Object::new();
    o.insert("colorConfig", Amf0Value::Object(cc));
    amf_pair("colorInfo", o)
}

fn tag_of<T: Clone>(m: &TrackMessage<T>, i: usize) -> T {
    match &m.tracks[i].result {
        Ok(t) => t.clone(),
        Err(e) => panic!("{}", e.detail),
    }
}

fn ids<T>(m: &TrackMessage<T>) -> Vec<u8> {
    m.tracks.iter().map(|t| t.track_id).collect()
}

fn err_detail<T>(m: &TrackMessage<T>, i: usize) -> String {
    match &m.tracks[i].result {
        Err(e) => e.detail.clone(),
        Ok(_) => "no error".to_string(),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// V1: enhanced video packets

/// `ertmp-parse.test.ts:45` "SequenceStart for avc1, hvc1 and av01 (frame type 1 = keyframe, ignored for configuration)"
#[test]
fn sequencestart_for_avc1_hvc1_and_av01_frame_type_1_keyframe_ignored_for_configuration() {
    let f = fx();
    assert_cfg(
        &vtag(&ex_video(1, 0, Some("avc1"), &f.avc_c), None).unwrap(),
        VideoCodec::Avc1,
        854,
        480,
    );
    assert_cfg(
        &vtag(&ex_video(1, 0, Some("hvc1"), &f.hvc_c), None).unwrap(),
        VideoCodec::Hvc1,
        1920,
        1080,
    );
    assert_cfg(
        &vtag(&ex_video(1, 0, Some("av01"), &f.av1_c), None).unwrap(),
        VideoCodec::Av01,
        1920,
        1080,
    );
    // the record is copied byte for byte
    let t = vtag(&ex_video(1, 0, Some("hvc1"), &f.hvc_c), None).unwrap();
    assert_eq!(cfg_of(&t).raw, f.hvc_c);
}

/// `ertmp-parse.test.ts:53` "the FFmpeg-written enhanced fixtures (hvc1 and av01 headers) parse as written"
#[test]
fn the_ffmpeg_written_enhanced_fixtures_hvc1_and_av01_headers_parse_as_written() {
    let f = fx();
    assert_eq!(
        cfg_of(&vtag_b(&f.hevc_video[0], None).unwrap()).codec,
        VideoCodec::Hvc1
    );
    assert_eq!(
        cfg_of(&vtag_b(&f.av1_video[0], None).unwrap()).codec,
        VideoCodec::Av01
    );
    let hevc_frame = vtag_b(&f.hevc_video[1], Some(&cfg_of(&hevc_cfg()))).unwrap();
    assert!(matches!(hevc_frame, VideoTag::Frame { keyframe: true, .. }));
}

/// `ertmp-parse.test.ts:60` "CodedFrames: SI24 composition time for avc1 and hvc1 (negative too), none for av01"
#[test]
fn codedframes_si24_composition_time_for_avc1_and_hvc1_negative_too_none_for_av01() {
    let f = fx();
    let avc = cfg_of(&vtag(&ex_video(1, 0, Some("avc1"), &f.avc_c), None).unwrap());
    let hvc = cfg_of(&hevc_cfg());
    let t = vtag(
        &ex_video(1, 1, Some("avc1"), &[&si24(66)[..], &f.avc_nals].concat()),
        Some(&avc),
    )
    .unwrap();
    assert_frame(&t, true, 66);
    let t = vtag(
        &ex_video(
            2,
            1,
            Some("hvc1"),
            &[&si24(-33 & 0xffffff)[..], &f.hevc_nals].concat(),
        ),
        Some(&hvc),
    )
    .unwrap();
    assert_frame(&t, false, -33);
    let a = vtag(&ex_video(1, 1, Some("av01"), &f.av1_tu), None).unwrap();
    let data = assert_frame(&a, true, 0);
    assert_ne!(data, f.av1_tu); // temporal delimiter removed
    assert_eq!(data.len(), f.av1_tu.len() - 2);
}

/// `ertmp-parse.test.ts:71` "CodedFramesX: composition time 0, no SI24"
#[test]
fn codedframesx_composition_time_0_no_si24() {
    let f = fx();
    let avc = cfg_of(&vtag(&ex_video(1, 0, Some("avc1"), &f.avc_c), None).unwrap());
    let hvc = cfg_of(&hevc_cfg());
    let t1 = vtag(&ex_video(1, 3, Some("avc1"), &f.avc_nals), Some(&avc)).unwrap();
    assert_eq!(assert_frame(&t1, true, 0), f.avc_nals);
    let t2 = vtag(&ex_video(2, 3, Some("hvc1"), &f.hevc_nals), Some(&hvc)).unwrap();
    assert_eq!(assert_frame(&t2, false, 0), f.hevc_nals);
    assert_frame(
        &vtag(&ex_video(1, 3, Some("av01"), &f.av1_tu), None).unwrap(),
        true,
        0,
    );
}

/// `ertmp-parse.test.ts:83` "frames are NAL-framed against the current configuration (invalid framing is malformed)"
#[test]
fn frames_are_nal_framed_against_the_current_configuration_invalid_framing_is_malformed() {
    let f = fx();
    let hvc = cfg_of(&hevc_cfg());
    let cut = &f.hevc_nals[..f.hevc_nals.len() - 1];
    assert_eq!(
        detail(vtag(&ex_video(1, 3, Some("hvc1"), cut), Some(&hvc))),
        "malformed_tag"
    );
    assert_eq!(
        detail(vtag(&ex_video(1, 3, Some("hvc1"), &[]), Some(&hvc))),
        "malformed_tag"
    );
    // no configuration yet: only non-empty is checked
    assert_eq!(
        detail(vtag(&ex_video(1, 3, Some("hvc1"), &f.hevc_nals), None)),
        "no error"
    );
    assert_eq!(
        detail(vtag(&ex_video(1, 3, Some("hvc1"), &[]), None)),
        "malformed_tag"
    );
    // a frame of another codec than the current configuration
    assert_eq!(
        detail(vtag(&ex_video(1, 3, Some("avc1"), &f.avc_nals), Some(&hvc))),
        "malformed_tag"
    );
}

/// `ertmp-parse.test.ts:93` "ModEx-wrapped packets: TimestampOffsetNano skipped (8-bit and 16-bit size), the wrapped packet type applies"
#[test]
fn modex_wrapped_packets_timestampoffsetnano_skipped_8_bit_and_16_bit_size_the_wrapped_packet_type_applies()
 {
    let f = fx();
    let hvc = cfg_of(&hevc_cfg());
    let ns = [0x00u8, 0x03, 0xe7]; // 999 ns
    let hdr = 0x80 | (1 << 4);
    // video: IsExHeader | frame type 1 | ModEx(7); wrapped CodedFrames(1)
    let wrapped = mod_ex(
        hdr,
        &ns,
        1,
        &[&b"hvc1"[..], &si24(0), &f.hevc_nals].concat(),
    );
    assert_frame(&vtag_b(&wrapped, Some(&hvc)).unwrap(), true, 0);
    // wrapped CodedFramesX and SequenceStart
    let t = vtag_b(
        &mod_ex(hdr, &ns, 3, &[&b"hvc1"[..], &f.hevc_nals].concat()),
        Some(&hvc),
    )
    .unwrap();
    assert!(is_frame(&t));
    let t = vtag_b(
        &mod_ex(hdr, &ns, 0, &[&b"hvc1"[..], &f.hvc_c].concat()),
        None,
    )
    .unwrap();
    assert_eq!(cfg_of(&t).codec, VideoCodec::Hvc1);
    // 300 bytes of ModEx data use the 16-bit size form
    let big = [0x11u8; 300];
    let t = vtag_b(
        &mod_ex(
            hdr,
            &big,
            1,
            &[&b"hvc1"[..], &si24(0), &f.hevc_nals].concat(),
        ),
        Some(&hvc),
    )
    .unwrap();
    assert!(is_frame(&t));
    // two ModEx in a row: the second wraps the first's packet type
    let twice = [
        &[hdr | 7, 2, 0, 0, 0, 0x07, 2, 0, 0, 0, 0x01][..],
        b"hvc1",
        &si24(0),
        &f.hevc_nals,
    ]
    .concat();
    assert!(is_frame(&vtag(&twice, Some(&hvc)).unwrap()));
    // truncated ModEx data, an unknown ModEx type, and TimestampOffsetNano shorter than 3 bytes are malformed
    assert_eq!(detail(vtag(&[hdr | 7, 9, 0, 0], None)), "malformed_tag");
    let b = [
        &[hdr | 7, 2, 0, 0, 0, 0x11][..],
        b"hvc1",
        &si24(0),
        &f.hevc_nals,
    ]
    .concat();
    assert_eq!(detail(vtag(&b, None)), "malformed_tag");
    let b = [
        &[hdr | 7, 1, 0, 0, 0x01][..],
        b"hvc1",
        &si24(0),
        &f.hevc_nals,
    ]
    .concat();
    assert_eq!(detail(vtag(&b, None)), "malformed_tag");
    assert_eq!(detail(vtag(&[hdr | 7], None)), "malformed_tag");
}

/// `ertmp-parse.test.ts:117` "Metadata packet: frame type 0 and frame type 5 (the frame type is ignored), also ModEx-wrapped"
#[test]
fn metadata_packet_frame_type_0_and_frame_type_5_the_frame_type_is_ignored_also_modex_wrapped() {
    // colorInfo: { colorConfig: { bitDepth: 10, colorPrimaries: 1, transferCharacteristics: 1, matrixCoefficients: 1 } }
    let colorinfo = {
        let mut cc = Amf0Object::new();
        for (k, v) in [
            ("bitDepth", 10.0),
            ("colorPrimaries", 1.0),
            ("transferCharacteristics", 1.0),
            ("matrixCoefficients", 1.0),
        ] {
            cc.insert(k, Amf0Value::Number(v));
        }
        let mut o = Amf0Object::new();
        o.insert("colorConfig", Amf0Value::Object(cc));
        amf_pair("colorInfo", o)
    };
    assert_eq!(
        vtag(&ex_video(0, 4, Some("hvc1"), &colorinfo), None),
        ignore()
    );
    assert_eq!(
        vtag(&ex_video(5, 4, Some("hvc1"), &colorinfo), None),
        ignore()
    );
    assert_eq!(
        vtag(&ex_video(1, 4, Some("av01"), &colorinfo), None),
        ignore()
    );
    let w = mod_ex(0x80, &[0, 0, 1], 4, &[&b"hvc1"[..], &colorinfo].concat());
    assert_eq!(vtag_b(&w, None), ignore());
}

/// `ertmp-parse.test.ts:124` "Command frame (frame type 5): one command byte, no FourCC, ignored (also ModEx-wrapped); a missing command byte is malformed"
#[test]
fn command_frame_frame_type_5_one_command_byte_no_fourcc_ignored_also_modex_wrapped_a_missing_command_byte_is_malformed()
 {
    assert_eq!(vtag(&[0x80 | (5 << 4) | 1, 0x00], None), ignore()); // StartSeek
    assert_eq!(vtag(&[0x80 | (5 << 4) | 1, 0x01], None), ignore()); // EndSeek
    assert_eq!(
        vtag_b(&mod_ex(0x80 | (5 << 4), &[0, 0, 1], 1, &[0x00]), None),
        ignore()
    );
    assert_eq!(detail(vtag(&[0x80 | (5 << 4) | 1], None)), "malformed_tag");
}

/// `ertmp-parse.test.ts:131` "SequenceEnd is ignored for every FourCC"
#[test]
fn sequenceend_is_ignored_for_every_fourcc() {
    for cc in ["avc1", "hvc1", "av01"] {
        assert_eq!(vtag(&ex_video(1, 2, Some(cc), &[]), None), ignore());
    }
}

/// `ertmp-parse.test.ts:135` "legacy codec id 12 = HEVC with the AVC packet layout (SequenceStart, frames with SI24, end of sequence)"
#[test]
fn legacy_codec_id_12_hevc_with_the_avc_packet_layout_sequencestart_frames_with_si24_end_of_sequence()
 {
    let f = fx();
    let cfg = vtag(&[&[0x1c, 0x00, 0, 0, 0][..], &f.hvc_c].concat(), None).unwrap();
    assert_cfg(&cfg, VideoCodec::Hvc1, 1920, 1080);
    let frame = vtag(
        &[&[0x2c, 0x01][..], &si24(-40 & 0xffffff), &f.hevc_nals].concat(),
        Some(&cfg_of(&cfg)),
    )
    .unwrap();
    assert_frame(&frame, false, -40);
    assert_eq!(vtag(&[0x1c, 0x02, 0, 0, 0], None), ignore());
    assert_eq!(vtag(&[0x5c, 0x00], None), ignore()); // command frame
    // legacy H.264 is unchanged
    assert_cfg(
        &vtag(&[&[0x17, 0x00, 0, 0, 0][..], &f.avc_c].concat(), None).unwrap(),
        VideoCodec::Avc1,
        854,
        480,
    );
    assert_eq!(parse_avcc(&f.avc_c).unwrap().codec_string, "avc1.42c016");
}

/// `ertmp-parse.test.ts:147` "AV1: a sequence-header-less keyframe is accepted; a TU of only a temporal delimiter is ignored; bad OBU framing is malformed"
#[test]
fn av1_a_sequence_header_less_keyframe_is_accepted_a_tu_of_only_a_temporal_delimiter_is_ignored_bad_obu_framing_is_malformed()
 {
    let frame_obu = obu(6, &[1, 2, 3]);
    assert!(matches!(
        vtag(&ex_video(1, 1, Some("av01"), &frame_obu), None).unwrap(),
        VideoTag::Frame { keyframe: true, .. }
    ));
    assert_eq!(
        vtag(&ex_video(1, 1, Some("av01"), &obu(2, &[])), None),
        ignore()
    );
    assert_eq!(
        detail(vtag(
            &ex_video(1, 1, Some("av01"), &[0x32, 0x09, 0x01]),
            None
        )),
        "malformed_tag"
    );
    assert_eq!(
        detail(vtag(&ex_video(1, 1, Some("av01"), &[]), None)),
        "malformed_tag"
    );
}

/// `ertmp-parse.test.ts:155` "AV1 SequenceStart: an empty av1C (FFmpeg 6.1 + libaom, before the first packet) is not a configuration; a record without a sequence header OBU is malformed"
#[test]
fn av1_sequencestart_an_empty_av1c_ffmpeg_6_1_libaom_before_the_first_packet_is_not_a_configuration_a_record_without_a_sequence_header_obu_is_malformed()
 {
    assert_eq!(vtag(&ex_video(1, 0, Some("av01"), &[]), None), ignore());
    assert_eq!(
        vtag(
            &ex_video(1, 0, Some("av01"), &[0x81, 0x00, 0x00, 0x00]),
            None
        ),
        ignore()
    );
    let rec = [&[0x81u8, 0, 0, 0][..], &obu(6, &[1])].concat();
    assert_eq!(
        detail(vtag(&ex_video(1, 0, Some("av01"), &rec), None)),
        "malformed_tag"
    );
    let seq = obu(
        1,
        &build_av1_sequence_header(&helpers::codec_vectors::Av1SeqOpts::new(64, 64)),
    );
    let rec = [&[0x81u8, 8, 0, 0][..], &seq].concat();
    assert_cfg(
        &vtag(&ex_video(1, 0, Some("av01"), &rec), None).unwrap(),
        VideoCodec::Av01,
        64,
        64,
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// V1: enhanced audio packets (mp4a)

const ASC: [u8; 2] = [0x12, 0x10]; // AAC-LC 44.1 kHz stereo

fn cfg_channels(t: &AudioTag) -> u32 {
    match t {
        AudioTag::Config { config } => config.channels,
        _ => panic!("not a config"),
    }
}

fn ignore_ch(n: u32) -> Result<AudioTag, MediaError> {
    Ok(AudioTag::Ignore {
        channel_count: Some(n),
        source: None,
    })
}

/// `ertmp-parse.test.ts:171` "SequenceStart (AudioSpecificConfig) and CodedFrames"
#[test]
fn sequencestart_audiospecificconfig_and_codedframes() {
    assert_eq!(cfg_channels(&atag(&ex_audio(0, "mp4a", &ASC)).unwrap()), 2);
    match atag(&ex_audio(1, "mp4a", &[0x21, 0x22])).unwrap() {
        AudioTag::Frame { data, .. } => assert_eq!(&data[..], &[0x21, 0x22]),
        other => panic!("{other:?}"),
    }
    assert_eq!(detail(atag(&ex_audio(1, "mp4a", &[]))), "malformed_tag");
    assert_eq!(detail(atag(&[0x90, 0x6d, 0x70])), "malformed_tag"); // truncated FourCC
}

/// `ertmp-parse.test.ts:180` "ModEx-wrapped audio (CodedFrames and SequenceStart)"
#[test]
fn modex_wrapped_audio_codedframes_and_sequencestart() {
    let ns = [0u8, 1, 0];
    let t = parse_audio_tag(
        &mod_ex(0x90, &ns, 1, &[&b"mp4a"[..], &[0x21]].concat()),
        None,
    )
    .unwrap();
    assert!(matches!(t, AudioTag::Frame { .. }));
    let t = parse_audio_tag(&mod_ex(0x90, &ns, 0, &[&b"mp4a"[..], &ASC].concat()), None).unwrap();
    assert_eq!(cfg_channels(&t), 2);
    assert_eq!(
        detail(parse_audio_tag(
            &mod_ex(0x90, &[1], 1, &[&b"mp4a"[..], &[0x21]].concat()),
            None
        )),
        "malformed_tag"
    ); // < 3 bytes
}

/// `ertmp-parse.test.ts:187` "SequenceEnd is ignored"
#[test]
fn sequenceend_is_ignored() {
    assert_eq!(atag(&ex_audio(2, "mp4a", &[])), Ok(AudioTag::IGNORE));
}

/// `ertmp-parse.test.ts:191` "MultichannelConfig: channel count recorded (native flags, custom mapping, unspecified); truncation is malformed"
#[test]
fn multichannelconfig_channel_count_recorded_native_flags_custom_mapping_unspecified_truncation_is_malformed()
 {
    assert_eq!(
        atag(&ex_audio(4, "mp4a", &[1, 6, 0, 0, 0x06, 0x3f])),
        ignore_ch(6)
    ); // Native + UI32 flags
    assert_eq!(atag(&ex_audio(4, "mp4a", &[2, 3, 0, 1, 2])), ignore_ch(3)); // Custom + mapping[3]
    assert_eq!(atag(&ex_audio(4, "mp4a", &[0, 2])), ignore_ch(2));
    assert_eq!(
        detail(atag(&ex_audio(4, "mp4a", &[2, 3, 0, 1]))),
        "malformed_tag"
    );
    assert_eq!(
        detail(atag(&ex_audio(4, "mp4a", &[1, 6, 0, 0]))),
        "malformed_tag"
    );
    assert_eq!(detail(atag(&ex_audio(4, "mp4a", &[1]))), "malformed_tag");
}

/// `ertmp-parse.test.ts:200` "legacy AAC is unchanged"
#[test]
fn legacy_aac_is_unchanged() {
    assert_eq!(
        cfg_channels(&atag(&[&[0xaf, 0][..], &ASC].concat()).unwrap()),
        2
    );
    assert!(matches!(
        atag(&[0xaf, 1, 0x21]).unwrap(),
        AudioTag::Frame { .. }
    ));
}

// ---------------------------------------------------------------------------------------------------------------------
// V1: controlled failures

/// `ertmp-parse.test.ts:207` "video FourCCs other than avc1 / hvc1 / av01: vp09, vp08, vvc1, unknown -> unsupported_video_codec"
#[test]
fn video_fourccs_other_than_avc1_hvc1_av01_vp09_vp08_vvc1_unknown_unsupported_video_codec() {
    for cc in ["vp09", "vp08", "vvc1", "xxxx"] {
        for pt in [0u8, 1, 2, 3] {
            assert_eq!(
                detail(vtag(&ex_video(1, pt, Some(cc), &[0; 8]), None)),
                "unsupported_video_codec"
            );
        }
    }
}

/// `ertmp-parse.test.ts:213` "audio FourCCs other than mp4a, Opus, fLaC and ac-3: ec-3, .mp3, unknown -> unsupported_audio_codec"
#[test]
fn audio_fourccs_other_than_mp4a_opus_flac_and_ac_3_ec_3_mp3_unknown_unsupported_audio_codec() {
    for cc in ["ec-3", ".mp3", "xxxx"] {
        for pt in [0u8, 1, 2, 4] {
            assert_eq!(
                detail(atag(&ex_audio(pt, cc, &[0; 8]))),
                "unsupported_audio_codec"
            );
        }
    }
}

/// `ertmp-parse.test.ts:219` "unknown / unsupported video packet types (MPEG2TSSequenceStart 5, reserved 8..15 incl. 15) -> unsupported_packet_type"
#[test]
fn unknown_unsupported_video_packet_types_mpeg2tssequencestart_5_reserved_8_15_incl_15_unsupported_packet_type()
 {
    for pt in [5u8, 8, 9, 12, 15] {
        assert_eq!(
            detail(vtag(&ex_video(1, pt, Some("hvc1"), &[0; 8]), None)),
            "unsupported_packet_type"
        );
    }
    // an unknown ModEx-wrapped packet type too
    assert_eq!(
        detail(vtag_b(
            &mod_ex(0x80 | (1 << 4), &[0, 0, 1], 9, &[0; 8]),
            None
        )),
        "unsupported_packet_type"
    );
}

/// `ertmp-parse.test.ts:225` "unknown / unsupported audio packet types (3, 6, 8..15) -> unsupported_packet_type"
#[test]
fn unknown_unsupported_audio_packet_types_3_6_8_15_unsupported_packet_type() {
    for pt in [3u8, 6, 8, 9, 14, 15] {
        assert_eq!(
            detail(atag(&ex_audio(pt, "mp4a", &[0; 8]))),
            "unsupported_packet_type"
        );
    }
}

/// `ertmp-parse.test.ts:229` "video frame types: 0 and 6, 7 with coded frames are malformed; legacy codec ids other than 7 and 12 are unsupported"
#[test]
fn video_frame_types_0_and_6_7_with_coded_frames_are_malformed_legacy_codec_ids_other_than_7_and_12_are_unsupported()
 {
    let f = fx();
    for ft in [0u8, 6, 7] {
        assert_eq!(
            detail(vtag(&ex_video(ft, 3, Some("hvc1"), &f.hevc_nals), None)),
            "malformed_tag"
        );
    }
    assert_eq!(
        detail(vtag(&[0x1d, 0, 0, 0, 0], None)),
        "unsupported_video_codec"
    );
    assert_eq!(
        detail(vtag(&[0x14, 0, 0, 0, 0], None)),
        "unsupported_video_codec"
    );
}

/// `ertmp-parse.test.ts:235` "the single-tag parsers (parseVideoTag / parseAudioTag) reject a Multitrack packet: the pipeline uses parseVideoMessage / parseAudioMessage"
#[test]
fn the_single_tag_parsers_parsevideotag_parseaudiotag_reject_a_multitrack_packet_the_pipeline_uses_parsevideomessage_parseaudiomessage()
 {
    for mt in [0u8, 1, 2] {
        let v = [
            &[0x80 | (1 << 4) | 6, (mt << 4) | 1][..],
            b"hvc1",
            &[0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(detail(vtag(&v, None)), "unsupported_multitrack");
        let a = [&[0x90 | 5, (mt << 4) | 1][..], b"mp4a", &[0, 0, 0, 0]].concat();
        assert_eq!(detail(atag(&a)), "unsupported_multitrack");
    }
    assert_eq!(
        detail(vtag_b(
            &mod_ex(0x80 | (1 << 4), &[0, 0, 1], 6, &[0x01]),
            None
        )),
        "unsupported_multitrack"
    );
    assert_eq!(
        detail(parse_audio_tag(&mod_ex(0x90, &[0, 0, 1], 5, &[0x01]), None)),
        "unsupported_multitrack"
    );
}

/// `ertmp-parse.test.ts:244` "through the pipeline each of them calls ctl.fail exactly once (the connection closes as protocol_error)"
#[test]
fn through_the_pipeline_each_of_them_calls_ctl_fail_exactly_once_the_connection_closes_as_protocol_error()
 {
    struct Bad {
        video: Option<Bytes>,
        audio: Option<Bytes>,
        detail: &'static str,
    }
    let bad = vec![
        Bad {
            video: Some(ex_video(1, 0, Some("vp09"), &[0; 8])),
            audio: None,
            detail: "unsupported_video_codec",
        },
        Bad {
            video: Some(ex_video(1, 1, Some("vvc1"), &[0; 8])),
            audio: None,
            detail: "unsupported_video_codec",
        },
        Bad {
            video: Some(ex_video(1, 9, Some("hvc1"), &[])),
            audio: None,
            detail: "unsupported_packet_type",
        },
        // P9b: a Multitrack packet is split; OneTrack track 0 holds a frame without data
        Bad {
            video: Some(Bytes::from(
                [&[0x80 | (1 << 4) | 6, 1][..], b"hvc1", &[0, 0, 0, 0]].concat(),
            )),
            audio: None,
            detail: "malformed_tag",
        },
        Bad {
            video: None,
            audio: Some(ex_audio(1, "ec-3", &[0; 8])),
            detail: "unsupported_audio_codec",
        },
        Bad {
            video: None,
            audio: Some(ex_audio(0, ".mp3", &[0; 8])),
            detail: "unsupported_audio_codec",
        },
        // no transcode dependency (encoder none): Opus, FLAC and AC-3 close as protocol_error (R3.18, D18)
        Bad {
            video: None,
            audio: Some(ex_audio(1, "Opus", &[0; 8])),
            detail: "unsupported_audio_codec",
        },
        Bad {
            video: None,
            audio: Some(ex_audio(1, "fLaC", &[0; 8])),
            detail: "unsupported_audio_codec",
        },
        Bad {
            video: None,
            audio: Some(ex_audio(0, "ac-3", &[0; 8])),
            detail: "unsupported_audio_codec",
        },
        Bad {
            video: None,
            audio: Some(ex_audio(3, "mp4a", &[0; 8])),
            detail: "unsupported_packet_type",
        },
        // P9b: OneTrack track 0 holds a frame without data
        Bad {
            video: None,
            audio: Some(Bytes::from(
                [&[0x90 | 5, 1][..], b"mp4a", &[0, 0, 0, 0]].concat(),
            )),
            detail: "malformed_tag",
        },
    ];
    for b in &bad {
        let rec = recorder();
        let sink = bare_pipeline(&rec);
        if let Some(v) = &b.video {
            sink.on_video(0, v.clone()).unwrap();
        }
        if let Some(a) = &b.audio {
            sink.on_audio(0, a.clone()).unwrap();
        }
        // input after fail() is ignored
        sink.on_video(1, b.video.clone().unwrap_or_default())
            .unwrap();
        assert_eq!(rec.fails(), vec![b.detail.to_string()]);
        assert_eq!(rec.count("fail"), 1);
    }
}

/// `ertmp-parse.test.ts:269` "through the pipeline the enhanced and legacy paths mix: enhanced hvc1 video + enhanced mp4a audio publish an HEVC stream"
#[test]
fn through_the_pipeline_the_enhanced_and_legacy_paths_mix_enhanced_hvc1_video_enhanced_mp4a_audio_publish_an_hevc_stream()
 {
    let f = fx();
    let rec = recorder();
    let sink = pipeline_with_now(&rec, 1_700_000_000_000);
    sink.on_audio(0, ex_audio(0, "mp4a", &[0x12, 0x10]))
        .unwrap();
    sink.on_video(0, ex_video(1, 0, Some("hvc1"), &f.hvc_c))
        .unwrap();
    sink.on_video(0, Bytes::from_static(&[0x80 | (5 << 4) | 1, 0]))
        .unwrap(); // Command frame: ignored
    let md = amf_pair("colorInfo", Amf0Object::new());
    sink.on_video(0, ex_video(0, 4, Some("hvc1"), &md)).unwrap(); // Metadata: ignored
    sink.on_video(
        0,
        ex_video(1, 1, Some("hvc1"), &[&si24(0)[..], &f.hevc_nals].concat()),
    )
    .unwrap();
    sink.on_audio(10, ex_audio(2, "mp4a", &[])).unwrap(); // SequenceEnd of the audio: ignored
    sink.on_audio(10, ex_audio(1, "mp4a", &[0x21, 0x00]))
        .unwrap();
    sink.on_video(600, ex_video(2, 3, Some("hvc1"), &f.hevc_nals))
        .unwrap();
    sink.close(CloseReason::Unpublished);
    assert_eq!(rec.fails(), Vec::<String>::new());
    let info = &rec.inits()[0].info;
    assert_eq!(info.codecs, "hvc1.1.6.L120.90,mp4a.40.2");
    assert_eq!((info.width, info.height), (1920, 1080));
    assert!(!rec.parts().is_empty());
}

// ---------------------------------------------------------------------------------------------------------------------
// V4: multitrack packets (design P9 D11, R3.19)

const NS: [u8; 3] = [0x00, 0x03, 0xe7];

/// "one" carries the first only.
fn some<T>(kind: MultitrackKind, mut all: Vec<T>) -> Vec<T> {
    if kind == MultitrackKind::One {
        all.truncate(1);
    }
    all
}

fn mt(id: u8, cc: &str, data: &[u8]) -> MtTrack {
    track(id, cc, data)
}

/// `ertmp-parse.test.ts:301` "a message without Multitrack gives one entry, track 0 (legacy and enhanced)"
#[test]
fn a_message_without_multitrack_gives_one_entry_track_0_legacy_and_enhanced() {
    let f = fx();
    let m = vmsg(&[&[0x17, 0x00, 0, 0, 0][..], &f.avc_c].concat()).unwrap();
    assert!(!m.multitrack);
    assert_eq!(ids(&m), vec![0]);
    assert_eq!(cfg_of(&tag_of(&m, 0)).codec, VideoCodec::Avc1);
    let e = vmsg(&ex_video(1, 0, Some("hvc1"), &f.hvc_c)).unwrap();
    assert!(!e.multitrack);
    assert_eq!(ids(&e), vec![0]);
    let a = amsg(&ex_audio(0, "mp4a", &ASC)).unwrap();
    assert!(!a.multitrack);
    assert_eq!(ids(&a), vec![0]);
    let a = amsg(&[0xaf, 1, 0x21]).unwrap();
    assert_eq!(a.tracks[0].track_id, 0);
    assert!(matches!(a.tracks[0].result, Ok(AudioTag::Frame { .. })));
}

fn video_kind(kind: MultitrackKind) {
    let f = fx();
    let cfgs = some(
        kind,
        vec![
            mt(0, "avc1", &f.avc_c),
            mt(2, "avc1", &f.avc_c),
            mt(7, "avc1", &f.avc_c),
        ],
    );
    let cm = parse_video_message(&ex_video_multitrack(1, 0, kind, &cfgs, None), None).unwrap();
    assert!(cm.multitrack);
    assert_eq!(
        ids(&cm),
        cfgs.iter().map(|t| t.track_id).collect::<Vec<_>>()
    );
    for i in 0..cfgs.len() {
        assert_cfg(&tag_of(&cm, i), VideoCodec::Avc1, 854, 480);
    }
    let ctx = VideoContext::from(&cfg_of(&tag_of(&cm, 0)));
    let asked: RefCell<Vec<u8>> = RefCell::new(Vec::new());
    let frames = some(
        kind,
        vec![
            mt(0, "avc1", &[&si24(66)[..], &f.avc_nals].concat()),
            mt(
                2,
                "avc1",
                &[&si24(-33 & 0xffffff)[..], &f.avc_nals].concat(),
            ),
            mt(7, "avc1", &[&si24(0)[..], &f.avc_nals].concat()),
        ],
    );
    let ctx_for = |id: u8| {
        asked.borrow_mut().push(id);
        Some(ctx)
    };
    let fm = parse_video_message(
        &ex_video_multitrack(2, 1, kind, &frames, None),
        Some(&ctx_for),
    )
    .unwrap();
    assert_eq!(
        *asked.borrow(),
        frames.iter().map(|t| t.track_id).collect::<Vec<_>>()
    );
    let expected_cts = [66, -33, 0];
    for (i, cts) in expected_cts.iter().take(frames.len()).enumerate() {
        let data = assert_frame(&tag_of(&fm, i), false, *cts);
        assert_eq!(data, f.avc_nals);
    }
    // CodedFramesX
    let m = parse_video_message(
        &ex_video_multitrack(
            1,
            3,
            kind,
            &some(
                kind,
                vec![mt(1, "avc1", &f.avc_nals), mt(2, "avc1", &f.avc_nals)],
            ),
            None,
        ),
        Some(&|_| Some(ctx)),
    )
    .unwrap();
    assert_frame(&tag_of(&m, 0), true, 0);
}

fn audio_kind(kind: MultitrackKind) {
    let cfg = parse_audio_message(
        &ex_audio_multitrack(
            0,
            kind,
            &some(kind, vec![mt(0, "mp4a", &ASC), mt(1, "mp4a", &ASC)]),
            None,
        ),
        None,
    )
    .unwrap();
    assert!(cfg.multitrack);
    assert_eq!(
        ids(&cfg),
        if kind == MultitrackKind::One {
            vec![0]
        } else {
            vec![0, 1]
        }
    );
    match tag_of(&cfg, 0) {
        AudioTag::Config { config } => assert_eq!(config.channels, 2),
        other => panic!("{other:?}"),
    }
    let fr = parse_audio_message(
        &ex_audio_multitrack(
            1,
            kind,
            &some(
                kind,
                vec![mt(1, "mp4a", &[0x21, 0x22]), mt(0, "mp4a", &[0x23])],
            ),
            None,
        ),
        None,
    )
    .unwrap();
    assert_eq!(
        ids(&fr),
        if kind == MultitrackKind::One {
            vec![1]
        } else {
            vec![1, 0]
        }
    );
    let data = |i: usize| match tag_of(&fr, i) {
        AudioTag::Frame { data, .. } => data.to_vec(),
        other => panic!("{other:?}"),
    };
    assert_eq!(data(0), vec![0x21, 0x22]);
    if kind != MultitrackKind::One {
        assert_eq!(data(1), vec![0x23]);
    }
    let m = parse_audio_message(
        &ex_audio_multitrack(
            4,
            kind,
            &some(kind, vec![mt(0, "mp4a", &[1, 6, 0, 0, 0x06, 0x3f])]),
            None,
        ),
        None,
    )
    .unwrap();
    assert_eq!(
        tag_of(&m, 0),
        AudioTag::Ignore {
            channel_count: Some(6),
            source: None
        }
    );
    let m = parse_audio_message(
        &ex_audio_multitrack(2, kind, &some(kind, vec![mt(0, "mp4a", &[])]), None),
        None,
    )
    .unwrap();
    assert_eq!(tag_of(&m, 0), AudioTag::IGNORE);
}

fn modex_kind(kind: MultitrackKind) {
    let f = fx();
    let v = parse_video_message(
        &ex_video_multitrack(
            1,
            0,
            kind,
            &some(kind, vec![mt(0, "avc1", &f.avc_c), mt(1, "avc1", &f.avc_c)]),
            Some(&NS),
        ),
        None,
    )
    .unwrap();
    assert!(v.multitrack);
    assert_eq!(
        ids(&v),
        if kind == MultitrackKind::One {
            vec![0]
        } else {
            vec![0, 1]
        }
    );
    assert!(matches!(tag_of(&v, 0), VideoTag::Config { .. }));
    let a = parse_audio_message(
        &ex_audio_multitrack(
            1,
            kind,
            &some(kind, vec![mt(1, "mp4a", &[0x21])]),
            Some(&NS),
        ),
        None,
    )
    .unwrap();
    assert_eq!(ids(&a), vec![1]);
    assert!(matches!(tag_of(&a, 0), AudioTag::Frame { .. }));
}

macro_rules! kind_tests {
    ($video:ident, $audio:ident, $modex:ident, $kind:expr, $name:literal, $l1:literal, $l2:literal, $l3:literal) => {
        #[doc = concat!("`ertmp-parse.test.ts:", $l1, "` \"video ", $name, ": SequenceStart, then CodedFrames per track (SI24 composition time, keyframe flag of the message), contexts per track\"")]
        #[test]
        fn $video() {
            video_kind($kind);
        }
        #[doc = concat!("`ertmp-parse.test.ts:", $l2, "` \"audio ", $name, ": SequenceStart, CodedFrames, MultichannelConfig and SequenceEnd per track\"")]
        #[test]
        fn $audio() {
            audio_kind($kind);
        }
        #[doc = concat!("`ertmp-parse.test.ts:", $l3, "` \"", $name, ": ModEx (TimestampOffsetNano) wrapping the Multitrack packet is skipped, video and audio\"")]
        #[test]
        fn $modex() {
            modex_kind($kind);
        }
    };
}

kind_tests!(
    video_one_sequencestart_then_codedframes_per_track_si24_composition_time_keyframe_flag_of_the_message_contexts_per_track,
    audio_one_sequencestart_codedframes_multichannelconfig_and_sequenceend_per_track,
    one_modex_timestampoffsetnano_wrapping_the_multitrack_packet_is_skipped_video_and_audio,
    MultitrackKind::One,
    "one",
    "316",
    "336",
    "349"
);
kind_tests!(
    video_many_sequencestart_then_codedframes_per_track_si24_composition_time_keyframe_flag_of_the_message_contexts_per_track,
    audio_many_sequencestart_codedframes_multichannelconfig_and_sequenceend_per_track,
    many_modex_timestampoffsetnano_wrapping_the_multitrack_packet_is_skipped_video_and_audio,
    MultitrackKind::Many,
    "many",
    "316",
    "336",
    "349"
);
kind_tests!(
    video_manycodecs_sequencestart_then_codedframes_per_track_si24_composition_time_keyframe_flag_of_the_message_contexts_per_track,
    audio_manycodecs_sequencestart_codedframes_multichannelconfig_and_sequenceend_per_track,
    manycodecs_modex_timestampoffsetnano_wrapping_the_multitrack_packet_is_skipped_video_and_audio,
    MultitrackKind::ManyCodecs,
    "manycodecs",
    "316",
    "336",
    "349"
);

/// `ertmp-parse.test.ts:360` "ManyTracksManyCodecs: the FourCC is per track; a track with another codec is parsed on its own, an unsupported one is that track's error"
#[test]
fn manytracksmanycodecs_the_fourcc_is_per_track_a_track_with_another_codec_is_parsed_on_its_own_an_unsupported_one_is_that_tracks_error()
 {
    let f = fx();
    let m = parse_video_message(
        &ex_video_multitrack(
            1,
            0,
            MultitrackKind::ManyCodecs,
            &[
                mt(0, "avc1", &f.avc_c),
                mt(1, "hvc1", &f.hvc_c),
                mt(2, "vp09", &[0; 8]),
                mt(3, "av01", &f.av1_c),
            ],
            None,
        ),
        None,
    )
    .unwrap();
    assert_eq!(ids(&m), vec![0, 1, 2, 3]);
    assert_eq!(cfg_of(&tag_of(&m, 0)).codec, VideoCodec::Avc1);
    assert_eq!(cfg_of(&tag_of(&m, 1)).codec, VideoCodec::Hvc1);
    assert_eq!(err_detail(&m, 2), "unsupported_video_codec");
    assert_eq!(cfg_of(&tag_of(&m, 3)).codec, VideoCodec::Av01);
    let a = parse_audio_message(
        &ex_audio_multitrack(
            1,
            MultitrackKind::ManyCodecs,
            &[
                mt(0, "mp4a", &[0x21]),
                mt(1, "ec-3", &[1, 2]),
                mt(2, "mp4a", &[0x22]),
            ],
            None,
        ),
        None,
    )
    .unwrap();
    assert_eq!(a.tracks[0].track_id, 0);
    assert!(matches!(a.tracks[0].result, Ok(AudioTag::Frame { .. })));
    assert_eq!(err_detail(&a, 1), "unsupported_audio_codec");
    assert_eq!(a.tracks[2].track_id, 2);
    assert!(matches!(a.tracks[2].result, Ok(AudioTag::Frame { .. })));
}

/// `ertmp-parse.test.ts:373` "an error inside one track (framing, unsupported shared codec, HDR metadata) is that track's error; the others parse"
#[test]
fn an_error_inside_one_track_framing_unsupported_shared_codec_hdr_metadata_is_that_tracks_error_the_others_parse()
 {
    let f = fx();
    let cfg = cfg_of(&vtag(&ex_video(1, 0, Some("hvc1"), &f.hvc_c), None).unwrap());
    let ctx = VideoContext::from(&cfg);
    let m = parse_video_message(
        &ex_video_multitrack(
            1,
            3,
            MultitrackKind::Many,
            &[
                mt(0, "hvc1", &f.hevc_nals),
                mt(1, "hvc1", &f.hevc_nals[..f.hevc_nals.len() - 1]),
                mt(2, "hvc1", &[]),
            ],
            None,
        ),
        Some(&|_| Some(ctx)),
    )
    .unwrap();
    assert_eq!(m.tracks[0].track_id, 0);
    assert!(matches!(m.tracks[0].result, Ok(VideoTag::Frame { .. })));
    assert_eq!(err_detail(&m, 1), "malformed_tag");
    assert_eq!(err_detail(&m, 2), "malformed_tag");
    let m = parse_video_message(
        &ex_video_multitrack(1, 0, MultitrackKind::One, &[mt(3, "vp09", &[0; 8])], None),
        None,
    )
    .unwrap();
    assert_eq!(err_detail(&m, 0), "unsupported_video_codec");
    // Metadata inside Multitrack: AMF0 body per track; an HDR transfer is that track's error
    let sdr = color_info(Some(1.0));
    let hdr = color_info(Some(16.0));
    let md = parse_video_message(
        &ex_video_multitrack(
            0,
            4,
            MultitrackKind::Many,
            &[mt(0, "hvc1", &sdr), mt(1, "hvc1", &hdr)],
            None,
        ),
        None,
    )
    .unwrap();
    assert_eq!(md.tracks[0].track_id, 0);
    assert_eq!(md.tracks[0].result, Ok(VideoTag::Ignore));
    assert_eq!(err_detail(&md, 1), "hdr_unsupported");
}

/// `ertmp-parse.test.ts:388` "a Command frame with the Multitrack packet type is a command (no tracks to split)"
#[test]
fn a_command_frame_with_the_multitrack_packet_type_is_a_command_no_tracks_to_split() {
    let m = vmsg(&[0x80 | (5 << 4) | 6, 0x00]).unwrap();
    assert!(!m.multitrack);
    assert_eq!(m.tracks.len(), 1);
    assert_eq!(m.tracks[0].track_id, 0);
    assert_eq!(m.tracks[0].result, Ok(VideoTag::Ignore));
}

/// `ertmp-parse.test.ts:394` "malformed structure is malformed_tag (video and audio): truncated header, FourCC, trackId, size; a size past the message; stray bytes after the last track; no track at all"
#[test]
fn malformed_structure_is_malformed_tag_video_and_audio_truncated_header_fourcc_trackid_size_a_size_past_the_message_stray_bytes_after_the_last_track_no_track_at_all()
 {
    let v = |b: &[u8]| [&[0x80u8 | (1 << 4) | 6][..], b].concat();
    let a = |b: &[u8]| [&[0x90u8 | 5][..], b].concat();
    let cc = |s: &str| s.as_bytes().to_vec();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("no multitrack byte", vec![]),
        ("OneTrack: FourCC cut", [vec![0x01], cc("hv")].concat()),
        ("OneTrack: no trackId", [vec![0x01], cc("hvc1")].concat()),
        ("ManyTracks: no trackId", [vec![0x11], cc("hvc1")].concat()),
        (
            "ManyTracks: size cut",
            [vec![0x11], cc("hvc1"), vec![0, 0, 0]].concat(),
        ),
        (
            "ManyTracks: size past the message",
            [vec![0x11], cc("hvc1"), vec![0, 0, 0, 5, 1, 2, 3, 4]].concat(),
        ),
        (
            "ManyTracks: second track's size past the message",
            [
                vec![0x11],
                cc("hvc1"),
                vec![0, 0, 0, 1, 0x61, 1, 0, 0, 9, 1],
            ]
            .concat(),
        ),
        (
            "ManyTracks: stray byte after the last track",
            [vec![0x11], cc("hvc1"), vec![0, 0, 0, 1, 0x61, 0x7f]].concat(),
        ),
        (
            "ManyTracks: nothing after the shared FourCC",
            [vec![0x11], cc("hvc1")].concat(),
        ),
        (
            "ManyTracksManyCodecs: nothing after the type byte",
            vec![0x21],
        ),
        (
            "ManyTracksManyCodecs: FourCC cut",
            [vec![0x21], cc("hv")].concat(),
        ),
        (
            "ManyTracksManyCodecs: no trackId",
            [vec![0x21], cc("hvc1")].concat(),
        ),
        (
            "ManyTracksManyCodecs: size past the message",
            [vec![0x21], cc("hvc1"), vec![0, 0, 0, 9, 1]].concat(),
        ),
    ];
    for (name, bytes) in &cases {
        assert_eq!(detail(vmsg(&v(bytes))), "malformed_tag", "video {name}");
        // the audio packet type nibble is the same position; FourCC "mp4a" in place of "hvc1"
        let mut audio_bytes = bytes.clone();
        if let Some(p) = audio_bytes.windows(4).position(|w| w == b"hvc1") {
            audio_bytes[p..p + 4].copy_from_slice(b"mp4a");
        }
        if !bytes.is_empty() {
            assert_eq!(
                detail(amsg(&a(&audio_bytes))),
                "malformed_tag",
                "audio {name}"
            );
        }
    }
    assert_eq!(detail(amsg(&a(&[]))), "malformed_tag");
    assert_eq!(detail(vmsg(&[0x80 | (1 << 4) | 6])), "malformed_tag");
    // a size that is exactly the rest is fine (including 0 for a track without data: SequenceEnd)
    let m = vmsg(&v(&[vec![0x12], cc("hvc1"), vec![0, 0, 0, 0]].concat())).unwrap();
    assert_eq!(tag_of(&m, 0), VideoTag::Ignore);
    assert_eq!(
        detail(vmsg(&[0x80 | (1 << 4) | 7, 0, 0, 0, 1])),
        "malformed_tag"
    ); // ModEx data cut
}

/// `ertmp-parse.test.ts:426` "the packet type inside Multitrack: Multitrack is malformed, ModEx / reserved are unsupported; a reserved multitrack type is unsupported_multitrack"
#[test]
fn the_packet_type_inside_multitrack_multitrack_is_malformed_modex_reserved_are_unsupported_a_reserved_multitrack_type_is_unsupported_multitrack()
 {
    let tr = vec![mt(0, "hvc1", &[0; 4])];
    let one = MultitrackKind::One;
    let vm = |inner: u8| parse_video_message(&ex_video_multitrack(1, inner, one, &tr, None), None);
    assert_eq!(detail(vm(6)), "malformed_tag");
    assert_eq!(detail(vm(7)), "unsupported_packet_type");
    assert_eq!(detail(vm(5)), "unsupported_packet_type");
    assert_eq!(detail(vm(9)), "unsupported_packet_type");
    let atr = vec![mt(0, "mp4a", &[0; 4])];
    let am = |inner: u8| parse_audio_message(&ex_audio_multitrack(inner, one, &atr, None), None);
    assert_eq!(detail(am(5)), "malformed_tag");
    assert_eq!(detail(am(7)), "unsupported_packet_type");
    for m in [3u8, 4, 15] {
        let v = [
            &[0x80 | (1 << 4) | 6, (m << 4) | 1][..],
            b"hvc1",
            &[0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(detail(vmsg(&v)), "unsupported_multitrack");
        let a = [&[0x90 | 5, (m << 4) | 1][..], b"mp4a", &[0, 0, 0, 0]].concat();
        assert_eq!(detail(amsg(&a)), "unsupported_multitrack");
    }
    // an unsupported inner packet type of audio is the track's error (the caller ignores tracks but 0)
    let m = am(3).unwrap();
    assert_eq!(err_detail(&m, 0), "unsupported_packet_type");
}
