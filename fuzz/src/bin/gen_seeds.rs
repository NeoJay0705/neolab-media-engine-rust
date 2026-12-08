//! Seed generator of the fuzz targets: `cargo run --release --manifest-path fuzz/Cargo.toml --bin gen_seeds [-- <name-filter>]`
//! writes `fuzz/corpus/<target>/<name>` (the corpus is not committed).
//!
//! - `rtmp_session`: one complete client byte stream per source (C0 C1 C2, `connect`, `createStream`, `publish`, metadata,
//!   sequence headers, three seconds of frames): AVC + AAC (two variants: Set Chunk Size 4096, and the frames as aggregate
//!   messages), HEVC, AV1 (E-RTMP, video from MP4 packets + AAC), Opus, FLAC, AC-3 (E-RTMP audio next to H.264), E-RTMP
//!   multitrack (OneTrack, ManyTracks, ManyTracksManyCodecs).
//! - `rtmp_publish`: the same sessions without the prefix the target sends (they continue its chunk stream, see
//!   `handshake_publish`).
//! - `rtmp_chunk`: chunk streams with Set Chunk Size, Abort, fmt 0-3 and extended timestamps, in several modes.
//! - `proxy`: PROXY v1 (TCP4, TCP6, UNKNOWN) and v2 (IPv4, IPv6, LOCAL, with TLVs) headers followed by some bytes.
//!
//! The real media comes from FFmpeg (`ffmpeg`, `ffprobe` must be installed) through the helpers of `tests/helpers`, which are
//! included by path.
#![allow(dead_code)]
// the included test helpers are not clippy-clean for the newest lints
#![allow(clippy::manual_is_multiple_of)]

#[path = "../../../tests/helpers/audio_source.rs"]
mod audio_source;
#[path = "../../../tests/helpers/codec_vectors.rs"]
mod codec_vectors;
#[path = "../../../tests/helpers/media.rs"]
mod media;
#[path = "../../../tests/helpers/multitrack.rs"]
mod multitrack;
#[path = "../../../tests/helpers/node.rs"]
mod node;
#[path = "../../../tests/helpers/rtmp_client.rs"]
mod rtmp_client;

use std::path::{Path, PathBuf};
use std::process::Command;

use bytes::Bytes;
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, encode};
use neolab_media_engine::rtmp::chunk::ChunkWriter;
use neolab_media_engine_fuzz::{APP, STREAM_KEY};
use serde_json::Value;

use audio_source::{MessageOpts, SourceAudio, audio_source_messages, build_audio_source};
use codec_vectors::{MultitrackKind, ex_video, si24};
use multitrack::{
    EncodeOptions, StreamOptions, VideoTrackOpts, build_stream, encode_track, load_source,
};
use rtmp_client::{FlvTag, build_aggregate_payload};

const SIZE: &str = "320x180";
const SECONDS: u32 = 3;

/// One message to send: type 8 / 9 / 18 on the audio / video / data chunk stream of the published stream.
#[derive(Clone)]
struct M {
    kind: u8,
    ts: u32,
    body: Vec<u8>,
}

fn s(v: &str) -> Amf0Value {
    Amf0Value::String(v.to_string())
}

fn n(v: f64) -> Amf0Value {
    Amf0Value::Number(v)
}

/// C0 + C1 + C2 and the three commands exactly as `handshake_publish` sends them.
fn session_prefix() -> Vec<u8> {
    let mut out = vec![3u8];
    out.extend_from_slice(&[7u8; 1536]);
    out.extend_from_slice(&[0u8; 1536]);
    out.extend_from_slice(&publish_commands());
    out
}

/// `connect`, `createStream`, `publish` on csid 3 (fmt 0 headers, chunk size 128).
fn publish_commands() -> Vec<u8> {
    let w = ChunkWriter::new();
    let mut o = Amf0Object::new();
    o.insert("app", s(APP));
    o.insert("tcUrl", s(&format!("rtmp://127.0.0.1/{APP}")));
    let mut out = Vec::new();
    for (msid, vals) in [
        (0, vec![s("connect"), n(1.0), Amf0Value::Object(o)]),
        (0, vec![s("createStream"), n(2.0), Amf0Value::Null]),
        (
            1,
            vec![s("publish"), n(0.0), Amf0Value::Null, s(STREAM_KEY), s(APP)],
        ),
    ] {
        out.extend_from_slice(&w.write(3, 20, msid, 0, &encode(&vals).unwrap()).unwrap());
    }
    out
}

/// `@setDataFrame` + `onMetaData` (type 18) for a video of `size`.
fn metadata(width: u32, height: u32) -> M {
    let mut o = Amf0Object::new();
    o.insert("width", n(f64::from(width)));
    o.insert("height", n(f64::from(height)));
    o.insert("framerate", n(25.0));
    o.insert("duration", n(0.0));
    o.insert("encoder", s("gen_seeds"));
    let body = encode(&[s("@setDataFrame"), s("onMetaData"), Amf0Value::Object(o)]).unwrap();
    M {
        kind: 18,
        ts: 0,
        body,
    }
}

/// Chunks the messages: audio on csid 6, video on csid 7, data on csid 4, aggregate on csid 8 (stream id 1), with
/// `chunk_size` (a Set Chunk Size message on csid 2 first when it is not 128).
fn media_bytes(msgs: &[M], chunk_size: usize) -> Vec<u8> {
    let mut w = ChunkWriter::new();
    let mut out = Vec::new();
    if chunk_size != 128 {
        out.extend_from_slice(
            &w.write(2, 1, 0, 0, &(chunk_size as u32).to_be_bytes())
                .unwrap(),
        );
        w.chunk_size = chunk_size;
    }
    for m in msgs {
        let csid = match m.kind {
            8 => 6,
            9 => 7,
            22 => 8,
            _ => 4,
        };
        out.extend_from_slice(&w.write(csid, m.kind, 1, i64::from(m.ts), &m.body).unwrap());
    }
    out
}

struct Seeds {
    root: PathBuf,
    filter: Option<String>,
}

impl Seeds {
    fn want(&self, name: &str) -> bool {
        self.filter
            .as_ref()
            .is_none_or(|f| name.contains(f.as_str()))
    }

    fn write(&self, target: &str, name: &str, bytes: &[u8]) {
        let dir = self.root.join(target);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), bytes).unwrap();
        println!("{target}/{name}: {} bytes", bytes.len());
    }

    /// A publish session as `rtmp_session` (with the handshake and commands) and `rtmp_publish` (media only) seeds.
    fn session(&self, name: &str, msgs: &[M], chunk_size: usize) {
        if !self.want(name) {
            return;
        }
        let media = media_bytes(msgs, chunk_size);
        self.write("rtmp_publish", name, &media);
        let mut full = session_prefix();
        full.extend_from_slice(&media);
        self.write("rtmp_session", name, &full);
    }
}

fn scratch(name: &str) -> PathBuf {
    media::scratch_dir(&format!("seeds-{name}"))
}

fn run(cmd: &str, args: &[String]) {
    let r = Command::new(cmd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{cmd}: {e}"));
    assert!(
        r.status.success(),
        "{cmd} failed: {}",
        String::from_utf8_lossy(&r.stderr)
    );
}

fn tags_to_msgs(tags: &[media::FlvTag]) -> Vec<M> {
    let mut out = Vec::new();
    for t in tags {
        match t.kind {
            8 | 9 => out.push(M {
                kind: t.kind,
                ts: t.ts,
                body: t.body.to_vec(),
            }),
            18 => {
                // an FLV script tag holds `onMetaData`, the publish form has `@setDataFrame` in front
                let mut b = encode(&[s("@setDataFrame")]).unwrap();
                b.extend_from_slice(&t.body);
                out.push(M {
                    kind: 18,
                    ts: t.ts,
                    body: b,
                });
            }
            _ => {}
        }
    }
    out
}

/// The AAC FLV (H.264 + AAC) of the AVC seeds.
fn avc_flv(dir: &Path) -> Vec<media::FlvTag> {
    let p = dir.join("avc.flv");
    media::ffmpeg_flv(&p, SIZE, "25", 48000, SECONDS, 25, None);
    media::read_flv(&p)
}

struct Mp4Video {
    config: Vec<u8>,
    /// (ts ms, cts ms, key, packet)
    frames: Vec<(i64, i64, bool, Vec<u8>)>,
}

fn mp4_box(buf: &[u8], ty: &str) -> Vec<u8> {
    let i = buf
        .windows(4)
        .position(|w| w == ty.as_bytes())
        .filter(|i| *i >= 4)
        .unwrap_or_else(|| panic!("no {ty} box"));
    let size = u32::from_be_bytes([buf[i - 4], buf[i - 3], buf[i - 2], buf[i - 1]]) as usize;
    buf[i + 4..i - 4 + size].to_vec()
}

/// Encodes `codec_args` into an MP4 and reads the video packets (`ffprobe -show_packets`) and the configuration box `cfg_box`.
fn mp4_video(dir: &Path, name: &str, codec_args: &[&str], cfg_box: &str) -> Mp4Video {
    let path = dir.join(format!("{name}.mp4"));
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!("testsrc2=size={SIZE}:rate=25"));
    args.extend(["-t".to_string(), SECONDS.to_string()]);
    args.extend(codec_args.iter().map(|a| a.to_string()));
    args.extend(["-pix_fmt", "yuv420p", "-an"].map(String::from));
    args.push(path.to_str().unwrap().to_string());
    run("ffmpeg", &args);
    let buf = std::fs::read(&path).unwrap();
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_packets",
            "-show_entries",
            "stream=index,time_base:packet=pts,dts,pos,size,flags",
            "-of",
            "json",
        ])
        .arg(&path)
        .output()
        .expect("ffprobe");
    let probe: Value = serde_json::from_slice(&out.stdout).unwrap();
    let tb = {
        let t = probe["streams"][0]["time_base"].as_str().unwrap();
        let (a, b) = t.split_once('/').unwrap();
        a.parse::<f64>().unwrap() / b.parse::<f64>().unwrap()
    };
    let num = |v: &Value| -> f64 {
        v.as_f64()
            .unwrap_or_else(|| v.as_str().unwrap().parse::<f64>().unwrap())
    };
    let ms = |v: &Value| -> i64 { (num(v) * tb * 1000.0 + 0.5).floor() as i64 };
    let mut frames = Vec::new();
    for p in probe["packets"].as_array().unwrap() {
        let (pos, size) = (num(&p["pos"]) as usize, num(&p["size"]) as usize);
        let dts = ms(&p["dts"]);
        frames.push((
            dts,
            ms(&p["pts"]) - dts,
            p["flags"].as_str().unwrap().starts_with('K'),
            buf[pos..pos + size].to_vec(),
        ));
    }
    let shift = frames[0].0;
    for f in &mut frames {
        f.0 -= shift;
    }
    Mp4Video {
        config: mp4_box(&buf, cfg_box),
        frames,
    }
}

/// E-RTMP video (`hvc1` or `av01`) from MP4 packets plus the AAC of `audio` (legacy tags).
fn ertmp_video_msgs(v: &Mp4Video, cc: &str, audio: &[media::FlvTag]) -> Vec<M> {
    let mut out = vec![metadata(320, 180)];
    // keyframe, SequenceStart
    out.push(M {
        kind: 9,
        ts: 0,
        body: ex_video(1, 0, Some(cc), &v.config).to_vec(),
    });
    let mut timed: Vec<(i64, u8, M)> = Vec::new();
    for (ts, cts, key, data) in &v.frames {
        let mut payload = Vec::new();
        if cc == "hvc1" {
            // CodedFrames carries the SI24 composition time for HEVC (AV1 has none)
            payload.extend_from_slice(&si24(*cts as i32));
        }
        payload.extend_from_slice(data);
        timed.push((
            *ts,
            1,
            M {
                kind: 9,
                ts: *ts as u32,
                body: ex_video(if *key { 1 } else { 2 }, 1, Some(cc), &payload).to_vec(),
            },
        ));
    }
    let last = v.frames.last().map_or(0, |f| f.0);
    for t in audio.iter().filter(|t| t.kind == 8) {
        if i64::from(t.ts) <= last {
            timed.push((
                i64::from(t.ts),
                0,
                M {
                    kind: 8,
                    ts: t.ts,
                    body: t.body.to_vec(),
                },
            ));
        }
    }
    // the AAC sequence header (ts 0) sorts first by (ts, kind order 0)
    timed.sort_by_key(|(ts, order, _)| (*ts, *order));
    out.extend(timed.into_iter().map(|(_, _, m)| m));
    out
}

fn gen_sessions(seeds: &Seeds) {
    let dir = scratch("session");

    // AVC + AAC (legacy FLV tags): default chunk size, a big chunk size, and the frames as aggregate messages.
    if seeds.want("avc_aac") {
        let flv = avc_flv(&dir);
        let msgs = tags_to_msgs(&flv);
        seeds.session("avc_aac", &msgs, 128);
        seeds.session("avc_aac_chunk4096", &msgs, 4096);
        // aggregates of eight consecutive audio / video tags
        let mut agg: Vec<M> = msgs.iter().filter(|m| m.kind == 18).cloned().collect();
        let media_tags: Vec<&M> = msgs.iter().filter(|m| m.kind != 18).collect();
        for group in media_tags.chunks(8) {
            let tags: Vec<FlvTag> = group
                .iter()
                .map(|m| FlvTag {
                    type_id: m.kind,
                    ts: m.ts,
                    payload: m.body.clone(),
                })
                .collect();
            agg.push(M {
                kind: 22,
                ts: group[0].ts,
                body: build_aggregate_payload(&tags),
            });
        }
        seeds.session("avc_aac_aggregate", &agg, 128);
    }

    // HEVC (E-RTMP, FourCC hvc1) + AAC
    if seeds.want("hevc") {
        let flv = avc_flv(&dir);
        let v = mp4_video(
            &dir,
            "hevc",
            &[
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "keyint=25:min-keyint=25:log-level=none",
                "-tag:v",
                "hvc1",
            ],
            "hvcC",
        );
        seeds.session("hevc_aac", &ertmp_video_msgs(&v, "hvc1", &flv), 128);
    }

    // AV1 (E-RTMP, FourCC av01) + AAC
    if seeds.want("av1") {
        let flv = avc_flv(&dir);
        let v = mp4_video(
            &dir,
            "av1",
            &["-c:v", "libsvtav1", "-preset", "12", "-g", "25"],
            "av1C",
        );
        seeds.session("av1_aac", &ertmp_video_msgs(&v, "av01", &flv), 128);
    }

    // Opus / FLAC / AC-3 audio (E-RTMP) next to H.264 video
    for (name, codec) in [
        ("opus", SourceAudio::Opus),
        ("flac", SourceAudio::Flac),
        ("ac3", SourceAudio::Ac3),
    ] {
        if !seeds.want(name) {
            continue;
        }
        let src = build_audio_source(
            codec,
            audio_source::AudioSourceOpts {
                seconds: Some(SECONDS),
                size: Some(SIZE),
                ..Default::default()
            },
        );
        let mut msgs = vec![metadata(320, 180)];
        msgs.extend(
            audio_source_messages(&src, MessageOpts::default())
                .into_iter()
                .map(|m| M {
                    kind: m.kind,
                    ts: m.ts,
                    body: m.body.to_vec(),
                }),
        );
        seeds.session(&format!("{name}_h264"), &msgs, 128);
    }

    // E-RTMP multitrack: two video + two audio tracks
    if seeds.want("multitrack") {
        let enc = |name: &str, size: &'static str, bf: u32, freq: u32, channels: u32| {
            let p = dir.join(format!("{name}.flv"));
            encode_track(
                &p,
                &EncodeOptions {
                    size,
                    bf,
                    keys: None,
                    freq,
                    channels,
                },
            );
            load_source(&p)
        };
        let a = enc("mtA", SIZE, 2, 440, 2);
        let b = enc("mtB", SIZE, 0, 880, 1);
        let delay = a.frames[0].cts;
        for (name, kind) in [
            ("multitrack_one", MultitrackKind::One),
            ("multitrack_many", MultitrackKind::Many),
            ("multitrack_manycodecs", MultitrackKind::ManyCodecs),
        ] {
            let msgs: Vec<M> = build_stream(&StreamOptions {
                frames: Some(75),
                ..StreamOptions::new(
                    kind,
                    vec![
                        VideoTrackOpts::new(1, &a),
                        VideoTrackOpts::new(2, &b).cts(delay),
                    ],
                    vec![(1, &a), (2, &b)],
                )
            })
            .into_iter()
            .map(|m| M {
                kind: m.kind,
                ts: m.ts,
                body: m.body.to_vec(),
            })
            .collect();
            seeds.session(name, &msgs, 128);
        }
    }
}

// ---------------------------------------------------------------- rtmp_chunk

/// A basic header (fmt, csid).
fn basic(fmt: u8, csid: u32) -> Vec<u8> {
    if csid < 64 {
        vec![(fmt << 6) | csid as u8]
    } else {
        vec![fmt << 6, (csid - 64) as u8]
    }
}

fn u24(v: u32) -> [u8; 3] {
    [(v >> 16) as u8, (v >> 8) as u8, v as u8]
}

/// Raw chunk builder: every header form of the parser.
#[derive(Default)]
struct Raw(Vec<u8>);

impl Raw {
    #[allow(clippy::too_many_arguments)]
    fn fmt0(&mut self, csid: u32, ts: u32, len: u32, ty: u8, msid: u32, ext: bool, data: &[u8]) {
        self.0.extend(basic(0, csid));
        self.0.extend(u24(if ext { 0xff_ffff } else { ts }));
        self.0.extend(u24(len));
        self.0.push(ty);
        self.0.extend(msid.to_le_bytes());
        if ext {
            self.0.extend(ts.to_be_bytes());
        }
        self.0.extend_from_slice(data);
    }

    fn fmt1(&mut self, csid: u32, delta: u32, len: u32, ty: u8, ext: bool, data: &[u8]) {
        self.0.extend(basic(1, csid));
        self.0.extend(u24(if ext { 0xff_ffff } else { delta }));
        self.0.extend(u24(len));
        self.0.push(ty);
        if ext {
            self.0.extend(delta.to_be_bytes());
        }
        self.0.extend_from_slice(data);
    }

    fn fmt2(&mut self, csid: u32, delta: u32, ext: bool, data: &[u8]) {
        self.0.extend(basic(2, csid));
        self.0.extend(u24(if ext { 0xff_ffff } else { delta }));
        if ext {
            self.0.extend(delta.to_be_bytes());
        }
        self.0.extend_from_slice(data);
    }

    fn fmt3(&mut self, csid: u32, ext_ts: Option<u32>, data: &[u8]) {
        self.0.extend(basic(3, csid));
        if let Some(t) = ext_ts {
            self.0.extend(t.to_be_bytes());
        }
        self.0.extend_from_slice(data);
    }

    fn set_chunk_size(&mut self, size: u32) {
        self.fmt0(2, 0, 4, 1, 0, false, &size.to_be_bytes());
    }

    fn abort(&mut self, csid: u32) {
        self.fmt0(2, 0, 4, 2, 0, false, &csid.to_be_bytes());
    }
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn chunk_streams() -> Vec<(&'static str, Vec<u8>)> {
    let mut out = Vec::new();

    // Set Chunk Size 4096, a 10000-byte video message in three chunks, then fmt 1 / 2 / 3 messages of the same chunk stream.
    let mut r = Raw::default();
    r.set_chunk_size(4096);
    let d = pattern(10000, 1);
    r.fmt0(7, 1000, 10000, 9, 1, false, &d[..4096]);
    r.fmt3(7, None, &d[4096..8192]);
    r.fmt3(7, None, &d[8192..]);
    let d = pattern(300, 2);
    r.fmt1(7, 40, 300, 9, false, &d[..300]);
    let d = pattern(300, 3);
    r.fmt2(7, 40, false, &d[..300]);
    // fmt 3 starting a new message: same header as the previous one
    let d = pattern(300, 4);
    r.fmt3(7, None, &d[..300]);
    out.push(("chunk_size_fmt0_3", r.0));

    // Default chunk size 128: audio and video interleaved on two chunk streams.
    let mut r = Raw::default();
    let a = pattern(400, 5);
    let v = pattern(500, 6);
    r.fmt0(6, 0, 400, 8, 1, false, &a[..128]);
    r.fmt0(7, 0, 500, 9, 1, false, &v[..128]);
    r.fmt3(6, None, &a[128..256]);
    r.fmt3(7, None, &v[128..256]);
    r.fmt3(6, None, &a[256..384]);
    r.fmt3(7, None, &v[256..384]);
    r.fmt3(6, None, &a[384..]);
    r.fmt3(7, None, &v[384..500]);
    out.push(("interleaved", r.0));

    // Extended timestamps: fmt 0 with ts >= 0xffffff, fmt 3 continuations repeating it, fmt 1 / 2 with an extended delta.
    let mut r = Raw::default();
    let d = pattern(300, 7);
    r.fmt0(5, 0x0123_4567, 300, 9, 1, true, &d[..128]);
    r.fmt3(5, Some(0x0123_4567), &d[128..256]);
    r.fmt3(5, Some(0x0123_4567), &d[256..]);
    r.fmt1(5, 0x0100_0000, 200, 9, true, &pattern(128, 8));
    r.fmt3(5, Some(0x0100_0000), &pattern(72, 8));
    r.fmt2(5, 0x00ff_ffff, true, &pattern(128, 9));
    r.fmt3(5, Some(0x00ff_ffff), &pattern(72, 9));
    r.fmt0(5, 0xffff_ff00, 10, 8, 1, true, &pattern(10, 10));
    out.push(("extended_timestamps", r.0));

    // Abort of a half-received message, then a new one on the same chunk stream.
    let mut r = Raw::default();
    r.fmt0(5, 0, 1000, 9, 1, false, &pattern(128, 11));
    r.fmt3(5, None, &pattern(128, 11));
    r.abort(5);
    r.fmt0(5, 40, 200, 9, 1, false, &pattern(128, 12));
    r.fmt3(5, None, &pattern(72, 12));
    out.push(("abort", r.0));

    // The pre-admission limit: Set Chunk Size 65536 and a 70000-byte message (an error in the limited mode, a message after
    // the lift).
    let mut r = Raw::default();
    r.set_chunk_size(65536);
    let d = pattern(70000, 13);
    r.fmt0(7, 0, 70000, 9, 1, false, &d[..65536]);
    r.fmt3(7, None, &d[65536..]);
    out.push(("big_message", r.0));

    // Many small incomplete messages on 20 chunk streams (the incomplete-bytes sum).
    let mut r = Raw::default();
    for csid in 3..23u32 {
        r.fmt0(csid, 0, 9000, 9, 1, false, &pattern(128, csid as u8));
    }
    for csid in 3..23u32 {
        r.fmt3(csid, None, &pattern(128, csid as u8));
    }
    out.push(("incomplete_many", r.0));

    // Aggregate message (type 22) with two tags
    let mut r = Raw::default();
    let agg = build_aggregate_payload(&[
        FlvTag {
            type_id: 9,
            ts: 0,
            payload: vec![0x17, 1, 0, 0, 0, 1, 2, 3],
        },
        FlvTag {
            type_id: 8,
            ts: 5,
            payload: vec![0xaf, 1, 9, 9, 9],
        },
    ]);
    r.fmt0(8, 0, agg.len() as u32, 22, 1, false, &agg);
    out.push(("aggregate", r.0));
    out
}

fn gen_chunk(seeds: &Seeds) {
    // [mode, nsplit, splits..., body]
    let modes: [(&str, u8, Vec<u8>); 4] = [
        ("m0", 0, vec![]),
        ("m1", 1, vec![7, 31, 63]),
        // initial limit, lifted at push 3
        ("m2", 1 | 2 | (2 << 2), vec![7, 31, 63, 255]),
        ("m3", 2, vec![0, 0, 1, 2, 3, 100]),
    ];
    for (name, body) in chunk_streams() {
        for (mname, mode, splits) in &modes {
            let mut v = vec![*mode, splits.len() as u8];
            v.extend_from_slice(splits);
            v.extend_from_slice(&body);
            seeds.write("rtmp_chunk", &format!("{name}_{mname}"), &v);
        }
    }
}

// ---------------------------------------------------------------- proxy

fn proxy_seeds() -> Vec<(&'static str, Vec<u8>)> {
    const SIG: [u8; 12] = [
        0x0d, 0x0a, 0x0d, 0x0a, 0x00, 0x0d, 0x0a, 0x51, 0x55, 0x49, 0x54, 0x0a,
    ];
    let tail: Vec<u8> = {
        let mut t = vec![3u8];
        t.extend_from_slice(&[7u8; 40]);
        t
    };
    let v2 = |ver_cmd: u8, fam: u8, addr: &[u8], tlvs: &[u8]| -> Vec<u8> {
        let mut h = SIG.to_vec();
        h.push(ver_cmd);
        h.push(fam);
        h.extend(((addr.len() + tlvs.len()) as u16).to_be_bytes());
        h.extend_from_slice(addr);
        h.extend_from_slice(tlvs);
        h
    };
    let mut v4 = vec![192, 0, 2, 10, 198, 51, 100, 7];
    v4.extend(51234u16.to_be_bytes());
    v4.extend(1935u16.to_be_bytes());
    let mut v6 = Vec::new();
    v6.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    v6.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    v6.extend(40000u16.to_be_bytes());
    v6.extend(1935u16.to_be_bytes());
    // TLVs: NOOP (0x04) with 3 bytes, ALPN (0x01) "rtmp", an SSL block (0x20)
    let mut tlvs = vec![0x04, 0, 3, 1, 2, 3, 0x01, 0, 4];
    tlvs.extend_from_slice(b"rtmp");
    tlvs.extend_from_slice(&[0x20, 0, 5, 1, 0, 0, 0, 0]);
    let mut all = vec![
        (
            "v1_tcp4",
            b"PROXY TCP4 192.0.2.10 198.51.100.7 51234 1935\r\n".to_vec(),
        ),
        (
            "v1_tcp6",
            b"PROXY TCP6 2001:db8::1 2001:db8::2 40000 1935\r\n".to_vec(),
        ),
        (
            "v1_tcp6_zone",
            b"PROXY TCP6 fe80::1%eth0 2001:db8::2 40000 1935\r\n".to_vec(),
        ),
        ("v1_unknown", b"PROXY UNKNOWN\r\n".to_vec()),
        (
            "v1_unknown_args",
            b"PROXY UNKNOWN ffff::1 ffff::2 1 2\r\n".to_vec(),
        ),
        ("v2_ipv4", v2(0x21, 0x11, &v4, &[])),
        ("v2_ipv6", v2(0x21, 0x21, &v6, &[])),
        ("v2_local", v2(0x20, 0x00, &[], &[])),
        ("v2_ipv4_tlv", v2(0x21, 0x11, &v4, &tlvs)),
        ("v2_ipv6_tlv", v2(0x21, 0x21, &v6, &tlvs)),
        ("v2_local_tlv", v2(0x20, 0x00, &[], &tlvs)),
        ("v2_unix", v2(0x21, 0x31, &[0u8; 216], &[])),
    ];
    for (_, b) in &mut all {
        b.extend_from_slice(&tail);
    }
    all
}

fn gen_proxy(seeds: &Seeds) {
    // [nsplit, splits..., header + bytes]
    for (name, body) in proxy_seeds() {
        let mut v = vec![0u8];
        v.extend_from_slice(&body);
        seeds.write("proxy", &format!("{name}_whole"), &v);
        let mut v = vec![3u8, 4, 9, 20];
        v.extend_from_slice(&body);
        seeds.write("proxy", &format!("{name}_split"), &v);
    }
}

fn main() {
    let filter = std::env::args().nth(1);
    let seeds = Seeds {
        root: Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus"),
        filter,
    };
    if seeds.want("chunk") {
        gen_chunk(&seeds);
    }
    if seeds.want("proxy") {
        gen_proxy(&seeds);
    }
    gen_sessions(&seeds);
    let _ = Bytes::new();
}
