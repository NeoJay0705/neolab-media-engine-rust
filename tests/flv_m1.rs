//! RO: the M1 rules of `src/media/flv.rs` (design §5, until M3) and the Node-vs-Rust comparison of the H.264 + AAC parsers.
//!
//! Rust-only rules (Node accepts all of these):
//! - an enhanced video header (`IsExHeader`, FourCC `avc1` / `hvc1` / `av01`, multitrack, metadata, command) and legacy HEVC
//!   (codec id 12) give `MediaError("unsupported_video_codec")`;
//! - ExAudioTagHeader (sound format 9, FourCC `mp4a` / `Opus` / ...) gives `MediaError("unsupported_audio_codec")`.
//!
//! Comparisons: everything else is compared with what the Node engine's built modules (`$NODE_ENGINE_DIR/dist/media/{flv,avc,aac}.js`)
//! return for the same bytes, obtained by one `node` subprocess per test: `parseVideoTag`, `parseAudioTag`,
//! `parseVideoMessage`, `parseAudioMessage`, `parseAvcC`, `parseAudioSpecificConfig`, for legacy H.264 config / frame /
//! end-of-sequence / command-frame, legacy AAC config / frame, legacy MP3 (sound format 2), every video / audio tag of the H.264
//! fixtures (`$NODE_ENGINE_DIR/test/fixtures/h264_*.flv`, HDR rejection of `h264_pq` / `h264_hlg` included) and of FFmpeg-made
//! H.264 + AAC FLV files, and seeded random / mutated inputs (error paths: truncation, bad lengths, bad SPS, bad ASC).

mod helpers;

use std::path::PathBuf;

use bytes::Bytes;
use helpers::media::{FlvTag, ffmpeg_flv, read_flv};
use helpers::node::{node_dir, run_node};
use neolab_media_engine::media::aac::{AacConfig, parse_audio_specific_config};
use neolab_media_engine::media::avc::{VideoCodec, VideoConfig, parse_avcc};
use neolab_media_engine::media::errors::MediaError;
use neolab_media_engine::media::flv::{
    AudioTag, TrackMessage, VideoContext, VideoTag, parse_audio_message, parse_audio_tag,
    parse_video_message, parse_video_tag,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

// ---- serialization shared with the Node script ----

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

fn video_config_json(c: &VideoConfig) -> Value {
    json!({
        "kind": "config", "codec": c.codec.as_str(), "raw": hex(&c.raw), "width": c.width, "height": c.height,
        "bitDepth": c.bit_depth, "transfer": c.transfer, "codecString": c.codec_string,
        "nalLengthSize": c.nal_length_size,
    })
}

fn audio_config_json(c: &AacConfig) -> Value {
    json!({
        "kind": "config", "raw": hex(&c.raw), "objectType": c.object_type, "coreObjectType": c.core_object_type,
        "sampleRate": c.sample_rate, "outputSampleRate": c.output_sample_rate, "channelConfig": c.channel_config,
        "channels": c.channels, "samplesPerFrame": c.samples_per_frame, "sbr": c.sbr, "ps": c.ps,
    })
}

fn err_json(e: &MediaError) -> Value {
    json!({ "error": e.detail })
}

fn video_tag_json(r: &Result<VideoTag, MediaError>) -> Value {
    match r {
        Err(e) => err_json(e),
        Ok(VideoTag::Config { config }) => video_config_json(config),
        Ok(VideoTag::Frame {
            keyframe,
            cts,
            data,
        }) => {
            json!({ "kind": "frame", "keyframe": keyframe, "cts": cts, "len": data.len(), "sha": sha(data) })
        }
        Ok(VideoTag::Ignore) => json!({ "kind": "ignore" }),
    }
}

fn audio_tag_json(r: &Result<AudioTag, MediaError>) -> Value {
    match r {
        Err(e) => err_json(e),
        Ok(AudioTag::Config { config }) => audio_config_json(config),
        Ok(AudioTag::Frame { data }) => {
            json!({ "kind": "frame", "len": data.len(), "sha": sha(data) })
        }
        Ok(AudioTag::Ignore) => json!({ "kind": "ignore" }),
    }
}

fn message_json<T>(
    r: &Result<TrackMessage<T>, MediaError>,
    tag: impl Fn(&Result<T, MediaError>) -> Value,
) -> Value
where
    T: Clone,
{
    match r {
        Err(e) => err_json(e),
        Ok(m) => json!({
            "multitrack": m.multitrack,
            "tracks": m.tracks.iter().map(|t| json!({ "trackId": t.track_id, "res": tag(&t.result) })).collect::<Vec<_>>(),
        }),
    }
}

fn ctx_json(c: &Option<VideoContext>) -> Value {
    match c {
        None => Value::Null,
        Some(c) => json!({ "codec": c.codec.as_str(), "nalLengthSize": c.nal_length_size }),
    }
}

// ---- cases ----

#[derive(Clone)]
enum Case {
    Video(Vec<u8>, Option<VideoContext>),
    Audio(Vec<u8>),
    VideoMsg(Vec<u8>, Option<VideoContext>),
    AudioMsg(Vec<u8>),
    Asc(Vec<u8>),
    Avcc(Vec<u8>),
}

impl Case {
    fn to_node(&self) -> Value {
        match self {
            Case::Video(b, c) => json!({ "op": "video", "hex": hex(b), "ctx": ctx_json(c) }),
            Case::Audio(b) => json!({ "op": "audio", "hex": hex(b) }),
            Case::VideoMsg(b, c) => json!({ "op": "videoMsg", "hex": hex(b), "ctx": ctx_json(c) }),
            Case::AudioMsg(b) => json!({ "op": "audioMsg", "hex": hex(b) }),
            Case::Asc(b) => json!({ "op": "asc", "hex": hex(b) }),
            Case::Avcc(b) => json!({ "op": "avcc", "hex": hex(b) }),
        }
    }

    fn to_rust(&self) -> Value {
        match self {
            Case::Video(b, c) => {
                video_tag_json(&parse_video_tag(&Bytes::copy_from_slice(b), c.as_ref()))
            }
            Case::Audio(b) => audio_tag_json(&parse_audio_tag(&Bytes::copy_from_slice(b), None)),
            Case::VideoMsg(b, c) => {
                let ctx = *c;
                let f = move |_: u8| ctx;
                message_json(
                    &parse_video_message(&Bytes::copy_from_slice(b), Some(&f)),
                    video_tag_json,
                )
            }
            Case::AudioMsg(b) => message_json(
                &parse_audio_message(&Bytes::copy_from_slice(b), None),
                audio_tag_json,
            ),
            Case::Asc(b) => match parse_audio_specific_config(b) {
                Ok(c) => audio_config_json(&c),
                Err(e) => err_json(&e),
            },
            Case::Avcc(b) => match parse_avcc(b) {
                Ok(c) => video_config_json(&c),
                Err(e) => err_json(&e),
            },
        }
    }
}

const NODE_SCRIPT: &str = r#"
const { parseVideoTag, parseAudioTag, parseVideoMessage, parseAudioMessage } = await import(dir + "/dist/media/flv.js");
const { parseAudioSpecificConfig } = await import(dir + "/dist/media/aac.js");
const { parseAvcC } = await import(dir + "/dist/media/avc.js");
const { readFileSync } = await import("node:fs");
const { createHash } = await import("node:crypto");
const hex = (b) => Buffer.from(b).toString("hex");
const sha = (b) => createHash("sha256").update(b).digest("hex");
const cfgV = (c) => ({ kind: "config", codec: c.codec, raw: hex(c.raw), width: c.width, height: c.height, bitDepth: c.bitDepth,
  transfer: c.transfer, codecString: c.codecString, nalLengthSize: c.nalLengthSize ?? null });
const cfgA = (c) => ({ kind: "config", raw: hex(c.raw), objectType: c.objectType, coreObjectType: c.coreObjectType,
  sampleRate: c.sampleRate, outputSampleRate: c.outputSampleRate, channelConfig: c.channelConfig, channels: c.channels,
  samplesPerFrame: c.samplesPerFrame, sbr: c.sbr, ps: c.ps });
const vtag = (t) => t.kind === "config" ? cfgV(t.config) : t.kind === "frame"
  ? { kind: "frame", keyframe: t.keyframe, cts: t.cts, len: t.data.length, sha: sha(t.data) } : { kind: t.kind };
const atag = (t) => t.kind === "config" ? cfgA(t.config) : t.kind === "frame"
  ? { kind: "frame", len: t.data.length, sha: sha(t.data) } : { kind: t.kind };
const wrap = (f) => { try { return f(); } catch (e) { return e && e.name === "MediaError" ? { error: e.detail } : { thrown: String(e) }; } };
const msg = (m, tag) => ({ multitrack: m.multitrack, tracks: m.tracks.map((t) => ({ trackId: t.trackId, res: t.error ? { error: t.error.detail } : tag(t.tag) })) });
const ctxOf = (c) => (c === null ? undefined : c.nalLengthSize === null ? { codec: c.codec } : c);
const flvTags = (path) => {
  const buf = readFileSync(path);
  let pos = buf.readUInt32BE(5) + 4;
  const tags = [];
  while (pos + 11 <= buf.length) {
    const size = buf.readUIntBE(pos + 1, 3);
    tags.push({ type: buf[pos], ts: buf.readUIntBE(pos + 4, 3) + buf[pos + 7] * 0x1000000, body: buf.subarray(pos + 11, pos + 11 + size) });
    pos += 11 + size + 4;
  }
  return tags;
};
const out = input.map((c) => {
  switch (c.op) {
    case "video": return wrap(() => vtag(parseVideoTag(Buffer.from(c.hex, "hex"), ctxOf(c.ctx))));
    case "audio": return wrap(() => atag(parseAudioTag(Buffer.from(c.hex, "hex"))));
    case "videoMsg": return wrap(() => msg(parseVideoMessage(Buffer.from(c.hex, "hex"), () => ctxOf(c.ctx)), vtag));
    case "audioMsg": return wrap(() => msg(parseAudioMessage(Buffer.from(c.hex, "hex")), atag));
    case "asc": return wrap(() => cfgA(parseAudioSpecificConfig(Buffer.from(c.hex, "hex"))));
    case "avcc": return wrap(() => cfgV(parseAvcC(Buffer.from(c.hex, "hex"))));
    case "flv": {
      let ctx;
      return flvTags(c.path).map((t) => {
        const base = { type: t.type, ts: t.ts, len: t.body.length, sha: sha(t.body) };
        if (t.type === 9) {
          const res = wrap(() => {
            const tag = parseVideoTag(t.body, ctx);
            if (tag.kind === "config") ctx = { codec: tag.config.codec, nalLengthSize: tag.config.nalLengthSize };
            return vtag(tag);
          });
          return { ...base, res };
        }
        if (t.type === 8) return { ...base, res: wrap(() => atag(parseAudioTag(t.body))) };
        return { ...base, res: null };
      });
    }
    default: throw new Error("op " + c.op);
  }
});
process.stdout.write(JSON.stringify(out));
"#;

/// Runs every case in Rust and in Node (one subprocess) and asserts that the results are equal. Returns the number compared.
fn compare(cases: &[Case]) -> usize {
    let input = Value::Array(cases.iter().map(Case::to_node).collect());
    let node = run_node(NODE_SCRIPT, &input);
    let node = node.as_array().expect("array");
    assert_eq!(node.len(), cases.len());
    for (c, n) in cases.iter().zip(node) {
        let r = c.to_rust();
        assert_eq!(&r, n, "case {}", c.to_node());
        assert!(n.get("thrown").is_none(), "Node threw: {n}");
    }
    cases.len()
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(node_dir()).join("test/fixtures").join(name)
}

fn bytes(b: &[u8]) -> Bytes {
    Bytes::copy_from_slice(b)
}

fn err_detail<T: std::fmt::Debug>(r: Result<T, MediaError>) -> String {
    r.expect_err("an error").detail
}

// ---- Rust-only M1 rules ----

fn video_err(body: &[u8]) -> String {
    let b = bytes(body);
    let direct = err_detail(parse_video_tag(&b, None));
    let ctx = VideoContext {
        codec: VideoCodec::Avc1,
        nal_length_size: Some(4),
    };
    assert_eq!(err_detail(parse_video_tag(&b, Some(&ctx))), direct);
    let msg = err_detail(parse_video_message(&b, None));
    assert_eq!(msg, direct, "parseVideoMessage");
    direct
}

fn audio_err(body: &[u8]) -> String {
    let b = bytes(body);
    let direct = err_detail(parse_audio_tag(&b, None));
    assert_eq!(
        err_detail(parse_audio_message(&b, None)),
        direct,
        "parseAudioMessage"
    );
    direct
}

/// An enhanced video packet: `b0 = 0x80 | frameType << 4 | packetType`, FourCC, data.
fn enhanced_video(frame_type: u8, packet_type: u8, fourcc: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut v = vec![0x80 | (frame_type << 4) | packet_type];
    v.extend_from_slice(fourcc);
    v.extend_from_slice(data);
    v
}

/// RO: enhanced video packets (FourCC `avc1`, `hvc1`, `av01`; every packet type) are `unsupported_video_codec` (E-RTMP is M3).
#[test]
fn enhanced_video_header_is_unsupported_video_codec() {
    let avcc = {
        let tags = read_flv(&fixture("h264_8_854x480.flv"));
        let t = tags.iter().find(|t| t.kind == 9).unwrap();
        t.body[5..].to_vec()
    };
    let mut n = 0;
    for fourcc in [b"avc1", b"hvc1", b"av01"] {
        // SequenceStart (0) with a real avcC, CodedFrames (1: SI24 cts + NAL), SequenceEnd (2), CodedFramesX (3), Metadata (4)
        for (frame_type, packet_type, data) in [
            (1u8, 0u8, avcc.clone()),
            (1, 1, vec![0, 0, 0, 0, 0, 0, 2, 0x65, 0x88]),
            (2, 1, vec![0, 0, 0, 0, 0, 0, 2, 0x41, 0x9a]),
            (1, 2, vec![]),
            (1, 3, vec![0, 0, 0, 2, 0x65, 0x88]),
            (1, 4, vec![0x02, 0, 0]),
        ] {
            let body = enhanced_video(frame_type, packet_type, fourcc, &data);
            assert_eq!(
                video_err(&body),
                "unsupported_video_codec",
                "{}",
                hex(&body)
            );
            n += 1;
        }
        // command frame, multitrack (packet type 6), ModEx (7)
        for body in [
            enhanced_video(5, 0, fourcc, &[0]),
            enhanced_video(1, 6, fourcc, &[0x00, 0, 0, 0, 0]),
            enhanced_video(1, 7, fourcc, &[0, 0, 0, 0]),
        ] {
            assert_eq!(
                video_err(&body),
                "unsupported_video_codec",
                "{}",
                hex(&body)
            );
            n += 1;
        }
    }
    // the IsExHeader bit alone, and a body of one byte: the header decides, not the length of the rest
    assert_eq!(video_err(&[0x90]), "unsupported_video_codec");
    assert_eq!(video_err(&[0x80]), "unsupported_video_codec");
    // an empty body is malformed as in Node (checked before IsExHeader)
    assert_eq!(video_err(&[]), "malformed_tag");
    // real enhanced fixtures of the Node repository (HEVC, AV1: FFmpeg 6.1 FLV muxer)
    for name in [
        "hevc_8_1080p.flv",
        "hevc_pq.flv",
        "hevc_sar_gop_bt709.flv",
        "av1_8_1080p.flv",
        "av1_pq.flv",
    ] {
        let mut seen = 0;
        for t in read_flv(&fixture(name)).iter().filter(|t| t.kind == 9) {
            assert_eq!(video_err(&t.body), "unsupported_video_codec", "{name}");
            seen += 1;
            n += 1;
        }
        assert!(seen > 0, "{name}");
    }
    assert!(n > 20);
}

/// RO: a legacy codec-id-12 (HEVC) tag is `unsupported_video_codec`, for every frame type and packet type (the command frame
/// included, which Node would ignore).
#[test]
fn legacy_hevc_codec_id_12_is_unsupported_video_codec() {
    for frame_type in 0u8..=5 {
        for packet_type in 0u8..=3 {
            let body = [
                (frame_type << 4) | 12,
                packet_type,
                0,
                0,
                0,
                0,
                0,
                0,
                2,
                0x26,
                0x01,
            ];
            assert_eq!(
                video_err(&body),
                "unsupported_video_codec",
                "{}",
                hex(&body)
            );
        }
    }
    // other legacy codec ids keep Node's error
    for id in [0u8, 1, 2, 3, 4, 5, 6, 8, 9, 10, 11, 13, 14, 15] {
        assert_eq!(
            video_err(&[0x10 | id, 0, 0, 0, 0, 0]),
            "unsupported_video_codec"
        );
    }
}

/// RO: ExAudioTagHeader (sound format 9): `mp4a`, `Opus` (and the other enhanced FourCCs) are `unsupported_audio_codec`.
#[test]
fn enhanced_audio_header_is_unsupported_audio_codec() {
    let asc = [0x12u8, 0x10];
    let mut n = 0;
    for fourcc in [b"mp4a", b"Opus", b"fLaC", b"ac-3", b"ec-3", b".mp3"] {
        // b0 = 9 << 4 | packetType: SequenceStart (0), CodedFrames (1), SequenceEnd (2), MultichannelConfig (4), Multitrack (5), ModEx (7)
        for packet_type in [0u8, 1, 2, 4, 5, 7] {
            let mut body = vec![0x90 | packet_type];
            body.extend_from_slice(fourcc);
            body.extend_from_slice(&asc);
            assert_eq!(
                audio_err(&body),
                "unsupported_audio_codec",
                "{}",
                hex(&body)
            );
            n += 1;
        }
    }
    // an `Opus` SequenceStart with a real OpusHead
    let mut body = vec![0x90];
    body.extend_from_slice(b"Opus");
    body.extend_from_slice(b"OpusHead");
    body.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xbb, 0, 0, 0, 0, 0]);
    assert_eq!(audio_err(&body), "unsupported_audio_codec");
    // the header alone
    assert_eq!(audio_err(&[0x90]), "unsupported_audio_codec");
    // an empty body is malformed as in Node
    assert_eq!(audio_err(&[]), "malformed_tag");
    assert!(n > 20);
}

// ---- comparisons with Node ----

fn fixture_tags(name: &str) -> Vec<FlvTag> {
    read_flv(&fixture(name))
}

/// Legacy H.264 config / frame / end-of-sequence / command frame, legacy AAC config / frame, legacy MP3 (sound format 2),
/// and the other legacy-error forms: Rust equals Node (`parseVideoTag`, `parseAudioTag`, `parseVideoMessage`, `parseAudioMessage`).
#[test]
fn legacy_h264_aac_mp3_tags_equal_node() {
    let tags = fixture_tags("h264_8_854x480.flv");
    let video: Vec<&FlvTag> = tags.iter().filter(|t| t.kind == 9).collect();
    let config = video.iter().find(|t| t.body[1] == 0).unwrap();
    let frame = video.iter().find(|t| t.body[1] == 1).unwrap();
    let vc = parse_avcc(&config.body[5..]).unwrap();
    let ctx4 = Some(VideoContext::from(&vc));
    let no_len = Some(VideoContext {
        codec: VideoCodec::Avc1,
        nal_length_size: None,
    });
    let mut cases: Vec<Case> = Vec::new();
    for ctx in [None, ctx4, no_len] {
        cases.push(Case::Video(config.body.to_vec(), ctx));
        cases.push(Case::Video(frame.body.to_vec(), ctx));
        cases.push(Case::VideoMsg(config.body.to_vec(), ctx));
        cases.push(Case::VideoMsg(frame.body.to_vec(), ctx));
        // end of sequence, command frame (video info), unknown packet type, short bodies, bad frame types
        for body in [
            vec![0x17, 2, 0, 0, 0],
            vec![0x27, 2, 0, 0, 0],
            vec![0x57, 0],
            vec![0x57],
            vec![0x17, 3, 0, 0, 0],
            vec![0x17, 1, 0, 0],
            vec![0x07, 1, 0, 0, 0, 0, 0, 0, 1, 0],
            vec![0x67, 1, 0, 0, 0, 0, 0, 0, 1, 0],
            vec![0x17, 1, 0xff, 0xff, 0xfb, 0, 0, 0, 1, 0x65],
            vec![0x17, 1, 0x80, 0x00, 0x00, 0, 0, 0, 1, 0x65],
            vec![0x27, 1, 0x00, 0x00, 0x21, 0, 0, 0, 1, 0x41],
            vec![0x17, 1, 0, 0, 0],
            vec![],
            vec![0x1f, 0, 0, 0, 0],
        ] {
            cases.push(Case::Video(body.clone(), ctx));
            cases.push(Case::VideoMsg(body, ctx));
        }
    }
    // an avcC without PPS, with a bad version, truncated
    for body in [
        [&[0x17u8, 0, 0, 0, 0][..], &config.body[5..9]].concat(),
        [&[0x17u8, 0, 0, 0, 0][..], &[2, 0x64, 0, 0x1f, 0xff, 0xe1]].concat(),
        [
            &[0x17u8, 0, 0, 0, 0][..],
            &config.body[5..config.body.len() - 3],
        ]
        .concat(),
    ] {
        cases.push(Case::Video(body, None));
    }

    // AAC: a config and frames of an FFmpeg-made file (below) are compared in the file test; here fixed bytes
    for asc in [
        vec![0x12u8, 0x10],                             // LC 44.1 kHz stereo
        vec![0x11, 0x90],                               // LC 48 kHz stereo
        vec![0x11, 0x88],                               // LC 48 kHz mono
        vec![0x13, 0x08],                               // LC 24 kHz mono
        vec![0x2b, 0x92, 0x08, 0x00], // HE-AAC explicit hierarchical SBR (object type 5)
        vec![0x12, 0x10, 0x56, 0xe5, 0x00], // LC with backward-compatible SBR
        vec![0x12, 0x10, 0x56, 0xe5, 0x9d, 0x48, 0x80], // + PS
        vec![0x12],
        vec![],
        vec![0xff, 0xff],
    ] {
        cases.push(Case::Asc(asc.clone()));
        cases.push(Case::Audio([&[0xaf, 0][..], &asc].concat()));
        cases.push(Case::AudioMsg([&[0xaf, 0][..], &asc].concat()));
    }
    for body in [
        vec![0xaf, 1, 0x21, 0x10, 0x04],
        vec![0xaf, 1],
        vec![0xaf, 1, 0x21],
        vec![0xaf, 2, 0x21],
        vec![0xaf],
        vec![0xae, 1, 0x21, 0x22],
        vec![],
        // MP3 (sound format 2), with and without data; other legacy formats: PCM (0, 3), ADPCM (1), Nellymoser (5, 6), Speex (11)
        vec![0x2f, 0xff, 0xfb, 0x90, 0x00],
        vec![0x2f],
        vec![0x2e, 1, 2, 3],
        vec![0x3f, 0xff],
        vec![0x0f, 0],
        vec![0x1f, 0],
        vec![0x5f, 0],
        vec![0x6f, 0],
        vec![0xbf, 0],
        vec![0xef, 0],
        vec![0xff, 0],
        vec![0x8f, 0],
        vec![0xcf, 0],
    ] {
        cases.push(Case::Audio(body.clone()));
        cases.push(Case::AudioMsg(body));
    }
    let n = compare(&cases);
    eprintln!("legacy tags: {n} comparisons equal");
    assert!(n > 150);
}

/// Every video / audio tag of the H.264 fixtures (`h264_*.flv`) and of FFmpeg-made H.264 + AAC files: the Rust result equals
/// Node's (config fields, `hdr_unsupported` for `h264_pq` / `h264_hlg` / `h264_sar_pq`, frame length / cts / keyframe / bytes).
#[test]
fn h264_fixture_and_ffmpeg_file_tags_equal_node() {
    let dir = std::env::temp_dir().join(format!("t5a-flv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut files: Vec<PathBuf> = [
        "h264_10_360p.flv",
        "h264_422_10_360p.flv",
        "h264_8_1080p.flv",
        "h264_8_854x480.flv",
        "h264_bt709.flv",
        "h264_hlg.flv",
        "h264_pq.flv",
        "h264_sar_bt709.flv",
        "h264_sar_pq.flv",
    ]
    .iter()
    .map(|n| fixture(n))
    .collect();
    // FFmpeg-made H.264 + AAC: 48 kHz stereo, 44.1 kHz mono, 24 kHz mono, 25 fps and 60 fps, B-frames (default x264 ultrafast has none)
    let made = [
        ("a.flv", "320x240", "25", 48000, 2, 50, None),
        ("b.flv", "640x360", "30", 44100, 2, 60, Some(1)),
        ("c.flv", "320x180", "60", 24000, 2, 120, Some(1)),
        ("d.flv", "1280x720", "30000/1001", 32000, 2, 60, Some(2)),
    ];
    for (name, size, fps, rate, seconds, gop, channels) in made {
        let p = dir.join(name);
        ffmpeg_flv(&p, size, fps, rate, seconds, gop, channels);
        files.push(p);
    }
    let cases: Vec<Value> = files
        .iter()
        .map(|p| json!({ "op": "flv", "path": p.to_str().unwrap() }))
        .collect();
    let node = run_node(NODE_SCRIPT, &Value::Array(cases));
    let node = node.as_array().unwrap();
    let mut compared = 0;
    let (mut configs, mut frames, mut errors, mut audio_configs, mut audio_frames) =
        (0, 0, 0, 0, 0);
    for (p, n) in files.iter().zip(node) {
        let tags = read_flv(p);
        let n = n.as_array().unwrap();
        assert_eq!(tags.len(), n.len(), "{}", p.display());
        let mut ctx: Option<VideoContext> = None;
        for (t, nt) in tags.iter().zip(n) {
            let base =
                json!({ "type": t.kind, "ts": t.ts, "len": t.body.len(), "sha": sha(&t.body) });
            let res = match t.kind {
                9 => {
                    let r = parse_video_tag(&t.body, ctx.as_ref());
                    match &r {
                        Ok(VideoTag::Config { config }) => {
                            ctx = Some(VideoContext::from(config));
                            configs += 1;
                        }
                        Ok(VideoTag::Frame { .. }) => frames += 1,
                        Err(_) => errors += 1,
                        _ => {}
                    }
                    video_tag_json(&r)
                }
                8 => {
                    let r = parse_audio_tag(&t.body, None);
                    match &r {
                        Ok(AudioTag::Config { .. }) => audio_configs += 1,
                        Ok(AudioTag::Frame { .. }) => audio_frames += 1,
                        _ => {}
                    }
                    audio_tag_json(&r)
                }
                _ => Value::Null,
            };
            let mut mine = base;
            mine["res"] = res;
            assert_eq!(&mine, nt, "{} tag type {} ts {}", p.display(), t.kind, t.ts);
            compared += 1;
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!(
        "fixture/ffmpeg tags: {compared} comparisons equal ({configs} video configs, {frames} frames, {errors} errors, {audio_configs} audio configs, {audio_frames} audio frames)"
    );
    assert!(
        configs >= 9 && frames > 100 && errors >= 3 && audio_configs >= 4 && audio_frames > 100
    );
}

// ---- seeded random / mutated inputs ----

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 11) as usize % n
    }
    fn byte(&mut self) -> u8 {
        (self.next() >> 24) as u8
    }
}

/// MSB-first bit writer for ASC generation.
#[derive(Default)]
struct BitWriter {
    bits: Vec<u8>,
}

impl BitWriter {
    fn put(&mut self, v: u64, n: u32) {
        for i in (0..n).rev() {
            self.bits.push(((v >> i) & 1) as u8);
        }
    }
    fn into_bytes(mut self, rng: &mut Rng, pad_random: bool) -> Vec<u8> {
        while self.bits.len() % 8 != 0 {
            let b = if pad_random { rng.byte() & 1 } else { 0 };
            self.bits.push(b);
        }
        self.bits
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |a, b| (a << 1) | b))
            .collect()
    }
}

fn put_aot(w: &mut BitWriter, aot: u64) {
    if aot >= 32 {
        w.put(31, 5);
        w.put(aot - 32, 6);
    } else {
        w.put(aot, 5);
    }
}

fn put_rate(w: &mut BitWriter, rng: &mut Rng) {
    let idx = rng.below(16) as u64;
    w.put(idx, 4);
    if idx == 15 {
        w.put(rng.below(1 << 24) as u64, 24);
    }
}

/// An ASC built from fields (object types with / without GASpecificConfig, hierarchical SBR / PS, backward-compatible SBR / PS).
fn generated_asc(rng: &mut Rng) -> Vec<u8> {
    const AOTS: [u64; 16] = [1, 2, 2, 2, 2, 3, 4, 5, 6, 7, 17, 19, 20, 22, 23, 29];
    let mut w = BitWriter::default();
    let aot = if rng.below(12) == 0 {
        32 + rng.below(40) as u64
    } else {
        AOTS[rng.below(AOTS.len())]
    };
    put_aot(&mut w, aot);
    put_rate(&mut w, rng);
    let chan = if rng.below(8) == 0 {
        rng.below(16)
    } else {
        rng.below(8)
    } as u64;
    w.put(chan, 4);
    let mut core = aot;
    if aot == 5 || aot == 29 {
        put_rate(&mut w, rng);
        core = AOTS[rng.below(AOTS.len())];
        put_aot(&mut w, core);
        if core == 22 {
            w.put(rng.below(16) as u64, 4);
        }
    }
    // GASpecificConfig and the rest: random bits
    for _ in 0..rng.below(40) {
        w.put((rng.byte() & 1) as u64, 1);
    }
    let mut bytes = w.into_bytes(rng, true);
    // backward-compatible SBR / PS signalling after an LC core
    if core == 2 && rng.below(2) == 0 {
        let mut w = BitWriter::default();
        put_aot(&mut w, aot);
        put_rate(&mut w, rng);
        w.put(chan, 4);
        w.put(rng.below(2) as u64, 1); // frameLengthFlag
        let depends = rng.below(2) as u64;
        w.put(depends, 1);
        if depends == 1 {
            w.put(rng.below(1 << 14) as u64, 14);
        }
        w.put(0, 1); // extensionFlag
        w.put(0x2b7, 11);
        put_aot(&mut w, if rng.below(8) == 0 { 2 } else { 5 });
        let sbr = rng.below(4) != 0;
        w.put(u64::from(sbr), 1);
        if sbr {
            put_rate(&mut w, rng);
            if rng.below(2) == 0 {
                w.put(0x548, 11);
                w.put(rng.below(2) as u64, 1);
            }
        }
        bytes = w.into_bytes(rng, true);
    }
    bytes
}

fn mutate(rng: &mut Rng, src: &[u8]) -> Vec<u8> {
    let mut v = src.to_vec();
    match rng.below(5) {
        0 => {
            // flip 1-3 random bytes
            for _ in 0..=rng.below(3) {
                if !v.is_empty() {
                    let i = rng.below(v.len());
                    v[i] = rng.byte();
                }
            }
        }
        1 => v.truncate(rng.below(v.len() + 1)),
        2 => {
            // flip one bit
            if !v.is_empty() {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
        }
        3 if v.len() > 4 => {
            // overwrite a short run
            let i = rng.below(v.len() - 3);
            for k in 0..rng.below(4) {
                v[i + k] = rng.byte();
            }
        }
        _ => {}
    }
    v
}

/// avcC records (and, through them, SPS) of the fixtures, mutated: 4000 cases plus the unmodified records.
#[test]
fn parse_avcc_and_parse_audio_specific_config_equal_node() {
    let mut rng = Rng(0x5eed_0001);
    let mut records: Vec<Vec<u8>> = Vec::new();
    for name in [
        "h264_10_360p.flv",
        "h264_422_10_360p.flv",
        "h264_8_1080p.flv",
        "h264_8_854x480.flv",
        "h264_bt709.flv",
        "h264_hlg.flv",
        "h264_pq.flv",
        "h264_sar_bt709.flv",
        "h264_sar_pq.flv",
    ] {
        for t in fixture_tags(name).iter().filter(|t| t.kind == 9) {
            if t.body[0] == 0x17 && t.body[1] == 0 {
                records.push(t.body[5..].to_vec());
            }
        }
    }
    assert_eq!(records.len(), 9);
    let mut cases: Vec<Case> = records.iter().map(|r| Case::Avcc(r.clone())).collect();
    for _ in 0..4000 {
        let base = records[rng.below(records.len())].clone();
        cases.push(Case::Avcc(mutate(&mut rng, &base)));
    }
    // ASC: random bytes, then generated structures, then mutated generated structures
    for _ in 0..1500 {
        let len = rng.below(10);
        cases.push(Case::Asc((0..len).map(|_| rng.byte()).collect()));
    }
    for _ in 0..3000 {
        cases.push(Case::Asc(generated_asc(&mut rng)));
    }
    for _ in 0..1000 {
        let base = generated_asc(&mut rng);
        cases.push(Case::Asc(mutate(&mut rng, &base)));
    }
    let n = compare(&cases);
    // the generator reaches the interesting outcomes
    let rust: Vec<Value> = cases.iter().map(Case::to_rust).collect();
    let sbr = rust.iter().filter(|r| r["sbr"] == true).count();
    let ps = rust.iter().filter(|r| r["ps"] == true).count();
    let errs = rust.iter().filter(|r| r.get("error").is_some()).count();
    let okv = rust.iter().filter(|r| r["codec"] == "avc1").count();
    eprintln!(
        "avcC / ASC fuzz: {n} comparisons equal (sbr {sbr}, ps {ps}, errors {errs}, avcC ok {okv})"
    );
    assert!(sbr > 100 && ps > 20 && errs > 1000 && okv > 100);
}

/// Seeded random and mutated video / audio tag bodies (legacy H.264 / AAC / other sound formats) with the contexts a connection
/// has: Rust equals Node. Enhanced headers and codec id 12 are not compared (Rust-only rule above) but must give the M1 error.
#[test]
fn video_and_audio_tag_fuzz_equals_node() {
    let mut rng = Rng(0x5eed_0002);
    let tags = fixture_tags("h264_8_854x480.flv");
    let mut vbases: Vec<Vec<u8>> = Vec::new();
    for name in [
        "h264_8_854x480.flv",
        "h264_8_1080p.flv",
        "h264_pq.flv",
        "h264_10_360p.flv",
    ] {
        for t in fixture_tags(name).iter().filter(|t| t.kind == 9) {
            vbases.push(t.body.to_vec());
        }
    }
    assert!(!tags.is_empty());
    let dir = std::env::temp_dir().join(format!("t5a-flvfuzz-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let made = dir.join("a.flv");
    ffmpeg_flv(&made, "320x240", "25", 44100, 2, 50, None);
    let mut abases: Vec<Vec<u8>> = Vec::new();
    for t in read_flv(&made) {
        match t.kind {
            8 => abases.push(t.body.to_vec()),
            9 => vbases.push(t.body.to_vec()),
            _ => {}
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(abases.len() > 50 && vbases.len() > 50);

    let ctxs = [
        None,
        Some(VideoContext {
            codec: VideoCodec::Avc1,
            nal_length_size: Some(4),
        }),
        Some(VideoContext {
            codec: VideoCodec::Avc1,
            nal_length_size: Some(1),
        }),
        Some(VideoContext {
            codec: VideoCodec::Avc1,
            nal_length_size: Some(2),
        }),
        Some(VideoContext {
            codec: VideoCodec::Avc1,
            nal_length_size: Some(3),
        }),
        Some(VideoContext {
            codec: VideoCodec::Avc1,
            nal_length_size: None,
        }),
        Some(VideoContext {
            codec: VideoCodec::Hvc1,
            nal_length_size: Some(4),
        }),
        Some(VideoContext {
            codec: VideoCodec::Av01,
            nal_length_size: None,
        }),
    ];
    let mut cases: Vec<Case> = Vec::new();
    let mut rust_only_video = 0;
    let mut rust_only_audio = 0;
    for _ in 0..4000 {
        let pick = rng.below(vbases.len());
        let mut body = mutate(&mut rng, &vbases[pick]);
        if rng.below(3) == 0 && !body.is_empty() {
            // a random first byte (frame type, codec id, IsExHeader) and packet type
            body[0] = rng.byte();
            if body.len() > 1 && rng.below(2) == 0 {
                body[1] = rng.below(5) as u8;
            }
        }
        let ctx = ctxs[rng.below(ctxs.len())];
        let enhanced_or_hevc = !body.is_empty() && (body[0] & 0x80 != 0 || (body[0] & 0x0f) == 12);
        if enhanced_or_hevc {
            // not comparable with Node (Node parses these); the M1 rule applies
            let r = parse_video_tag(&Bytes::from(body), ctx.as_ref());
            assert_eq!(r.unwrap_err().detail, "unsupported_video_codec");
            rust_only_video += 1;
            continue;
        }
        if rng.below(4) == 0 {
            cases.push(Case::VideoMsg(body, ctx));
        } else {
            cases.push(Case::Video(body, ctx));
        }
    }
    for _ in 0..3000 {
        let pick = rng.below(abases.len());
        let mut body = mutate(&mut rng, &abases[pick]);
        if rng.below(3) == 0 && !body.is_empty() {
            body[0] = rng.byte();
            if body.len() > 1 && rng.below(2) == 0 {
                body[1] = rng.below(3) as u8;
            }
        }
        if !body.is_empty() && body[0] >> 4 == 9 {
            let r = parse_audio_tag(&Bytes::from(body), None);
            assert_eq!(r.unwrap_err().detail, "unsupported_audio_codec");
            rust_only_audio += 1;
            continue;
        }
        if rng.below(4) == 0 {
            cases.push(Case::AudioMsg(body));
        } else {
            cases.push(Case::Audio(body));
        }
    }
    let n = compare(&cases);
    let kinds: Vec<Value> = cases.iter().map(Case::to_rust).collect();
    let count = |k: &str| kinds.iter().filter(|r| r["kind"] == k).count();
    let errs = kinds.iter().filter(|r| r.get("error").is_some()).count();
    eprintln!(
        "tag fuzz: {n} comparisons equal (config {}, frame {}, ignore {}, errors {errs}); {rust_only_video} video / {rust_only_audio} audio inputs with an M1-rule result (Rust-only)",
        count("config"),
        count("frame"),
        count("ignore")
    );
    assert!(count("config") > 50 && count("frame") > 500 && errs > 500);
    assert!(rust_only_video > 100 && rust_only_audio > 50);
}
