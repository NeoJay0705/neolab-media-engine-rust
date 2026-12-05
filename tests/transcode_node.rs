//! RO (M3-T4a): `src/transcode/mkv.rs` and `src/transcode/command.rs` against the Node engine
//! (`$NODE_ENGINE_DIR/dist/transcode/mkv.js` and `command.js`, built from the unchanged v0.1.0 sources; requirements S2, the
//! FFmpeg contract: byte-for-byte equal FFmpeg input and argument lists). Same pattern as `tests/fmp4_node.rs`: one `node`
//! subprocess per test runs every generated case; the Rust result must equal Node's. `flvreader` has no mutation parity (its
//! input is FFmpeg's own output; `tests/transcode_mkv.rs` covers it).
//!
//! `mkv`: a case is a track set and a block sequence. Compared: the constructor result (or its error text), the length and
//! sha256 of `header()` and of every `block()` result (or its error text). Track sets: video avc1 / hvc1 / av01 with the
//! CodecPrivate of the fixtures (avcC, hvcC, av1C) or random bytes of the length boundaries of the EBML size field (0, 126,
//! 127, 128, 16382, 16383, 16384, 70000, 2^21 - 1 ...), audio Opus (`CodecDelay` / `SeekPreRoll` with random pre-skip, with
//! and without CodecPrivate), FLAC and AC-3, one to three tracks, track numbers at the bounds (0, 1, 126, 127). The audio codec
//! AAC does not exist in `mkv.ts` (`MkvAudioCodec` is opus / flac / ac3). Blocks: the real frames of the HEVC / H.264 / AV1
//! fixtures (timestamps from their DTS + CTS) and random sequences with a base from 0 to 2^50, steps inside and around the
//! 30 000 ms cluster span (both directions), new-cluster and keyframe flags at random, a negative timestamp (error), unknown
//! track numbers, data sizes at the block size boundaries (the largest is 2^21 - 1 bytes of size field value).
//!
//! `command`: a case is the `CommandOptions` of one `buildFfmpegArgs` call. Compared: the argument list, the video outputs
//! (key, fd, width, height, fps, encoderBitrate, as JS strings) and `audioFd`, or the error text. Two sets:
//!  - plans: ladders of 0..8 entries through the ported `plan_transcode` (compat present for HEVC / AV1 sources, absent for
//!    H.264), encoder cpu and gpu, every source audio codec (AAC: no audio output, others: the audio output), source sizes with
//!    odd aspect ratios, source frame rates and `maxFrameRate` caps that do and do not trigger `select`, compat and audio
//!    bitrates at the bounds; every combination of ladder length, encoder, video codec and audio codec at least `PLAN_REPEAT`
//!    times;
//!  - random: values from boundary lists, valid and invalid (NaN, infinities, fractions, below and above every range, the
//!    encoder `none`).
//!
//! Each test prints the seed (`M3_T4A_SEED` overrides it), the numbers of cases and comparisons.

mod helpers;

use bytes::Bytes;
use helpers::codec_vectors::fixture;
use helpers::node::run_node;
use neolab_media_engine::config::TranscodeEncoder;
use neolab_media_engine::jsfmt::number_to_string;
use neolab_media_engine::media::avc::VideoCodec;
use neolab_media_engine::media::flv::{VideoContext, VideoTag, parse_video_tag};
use neolab_media_engine::transcode::command::{
    CommandAudio, CommandOptions, CommandSource, CommandVideoOutput, build_ffmpeg_args,
};
use neolab_media_engine::transcode::mkv::{
    MkvAudioCodec, MkvAudioTrack, MkvTrack, MkvVideoTrack, MkvWriter,
};
use neolab_media_engine::transcode::plan::{AudioCodec, PlanOptions, PlanSource, plan_transcode};
use neolab_media_engine::transcode::types::LadderEntry;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DEFAULT_SEED: u64 = 0x4d33_5434;
const MKV_RANDOM_CASES: usize = 700;
const PLAN_REPEAT: usize = 6;
const RANDOM_COMMAND_CASES: usize = 2000;

fn seed() -> u64 {
    std::env::var("M3_T4A_SEED")
        .ok()
        .map(|s| {
            let s = s.trim();
            match s.strip_prefix("0x") {
                Some(h) => u64::from_str_radix(h, 16).unwrap(),
                None => s.parse().unwrap(),
            }
        })
        .unwrap_or(DEFAULT_SEED)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick<T: Copy>(&mut self, list: &[T]) -> T {
        list[self.below(list.len() as u64) as usize]
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn describe(b: &[u8]) -> String {
    format!("{}:{}", b.len(), hex(&Sha256::digest(b)))
}

/// A JS number as JSON: the non-finite values travel as strings (the Node script turns them back).
fn jn(x: f64) -> Value {
    if x.is_nan() {
        json!("NaN")
    } else if x == f64::INFINITY {
        json!("Infinity")
    } else if x == f64::NEG_INFINITY {
        json!("-Infinity")
    } else {
        json!(x)
    }
}

// ---------------------------------------------------------------- mkv

const MKV_SCRIPT: &str = r#"
const { MkvWriter } = await import(dir + "/dist/transcode/mkv.js");
const { createHash } = await import("node:crypto");
const desc = (b) => `${b.length}:${createHash("sha256").update(b).digest("hex")}`;
const gen = (d) => {
  if (d.hex !== undefined) return Buffer.from(d.hex, "hex");
  const b = Buffer.alloc(d.len);
  for (let i = 0; i < d.len; i++) b[i] = (d.a + i * 7 + (i >> 8)) & 255;
  return b;
};
const out = input.map((c) => {
  const tracks = c.tracks.map((t) => t.kind === "video"
    ? { kind: "video", number: t.number, codec: t.codec, codecPrivate: Buffer.from(t.codecPrivate, "hex"), width: t.width, height: t.height, defaultDurationNs: t.defaultDurationNs }
    : { kind: "audio", number: t.number, codec: t.codec, ...(t.codecPrivate === null ? {} : { codecPrivate: Buffer.from(t.codecPrivate, "hex") }), sampleRate: t.sampleRate, channels: t.channels, ...(t.preSkip === null ? {} : { preSkip: t.preSkip }) });
  let w;
  try { w = new MkvWriter(tracks); } catch (e) { return ["error:" + e.message]; }
  const res = [desc(w.header())];
  for (const o of c.ops) {
    try { res.push(desc(w.block(o.track, o.pts, o.key, gen(o.data), o.newCluster))); } catch (e) { res.push("error:" + e.message); }
  }
  return res;
});
process.stdout.write(JSON.stringify(out));
"#;

#[derive(Clone)]
enum Data {
    Hex(Bytes),
    Gen { len: usize, a: u64 },
}

impl Data {
    fn bytes(&self) -> Vec<u8> {
        match self {
            Data::Hex(b) => b.to_vec(),
            Data::Gen { len, a } => (0..*len as u64)
                .map(|i| ((a + i * 7 + (i >> 8)) & 255) as u8)
                .collect(),
        }
    }
    fn json(&self) -> Value {
        match self {
            Data::Hex(b) => json!({ "hex": hex(b) }),
            Data::Gen { len, a } => json!({ "len": len, "a": a }),
        }
    }
}

#[derive(Clone)]
struct Op {
    track: u32,
    pts: i64,
    key: bool,
    new_cluster: bool,
    data: Data,
}

#[derive(Clone)]
struct MkvCase {
    tracks: Vec<MkvTrack>,
    ops: Vec<Op>,
}

fn codec_name(c: VideoCodec) -> &'static str {
    c.as_str()
}

fn audio_name(c: MkvAudioCodec) -> &'static str {
    match c {
        MkvAudioCodec::Opus => "opus",
        MkvAudioCodec::Flac => "flac",
        MkvAudioCodec::Ac3 => "ac3",
    }
}

impl MkvCase {
    fn json(&self) -> Value {
        let tracks: Vec<Value> = self
            .tracks
            .iter()
            .map(|t| match t {
                MkvTrack::Video(v) => json!({
                    "kind": "video", "number": v.number, "codec": codec_name(v.codec),
                    "codecPrivate": hex(&v.codec_private), "width": v.width, "height": v.height,
                    "defaultDurationNs": jn(v.default_duration_ns),
                }),
                MkvTrack::Audio(a) => json!({
                    "kind": "audio", "number": a.number, "codec": audio_name(a.codec),
                    "codecPrivate": a.codec_private.as_ref().map(|b| hex(b)),
                    "sampleRate": a.sample_rate, "channels": a.channels, "preSkip": a.pre_skip,
                }),
            })
            .collect();
        let ops: Vec<Value> = self
            .ops
            .iter()
            .map(|o| {
                json!({ "track": o.track, "pts": o.pts, "key": o.key, "newCluster": o.new_cluster, "data": o.data.json() })
            })
            .collect();
        json!({ "tracks": tracks, "ops": ops })
    }

    /// The Rust result in the shape of the Node script.
    fn run(&self) -> Vec<String> {
        let mut w = match MkvWriter::new(self.tracks.clone()) {
            Ok(w) => w,
            Err(e) => return vec![format!("error:{e}")],
        };
        let mut res = vec![describe(&w.header())];
        for o in &self.ops {
            res.push(
                match w.block(o.track, o.pts, o.key, &o.data.bytes(), o.new_cluster) {
                    Ok(b) => describe(&b),
                    Err(e) => format!("error:{e}"),
                },
            );
        }
        res
    }
}

/// The sizes at which the EBML size field changes its length (and one on each side).
const SIZE_EDGES: [usize; 14] = [
    0, 1, 125, 126, 127, 128, 255, 16381, 16382, 16383, 16384, 70_000, 200, 19,
];

fn random_bytes(rng: &mut Rng, n: usize) -> Bytes {
    Bytes::from((0..n).map(|_| rng.below(256) as u8).collect::<Vec<u8>>())
}

/// One real stream: the CodecPrivate, the size and the first frames of a fixture (`(ts ms, keyframe, cts ms, data)`).
struct RealStream {
    name: String,
    codec: VideoCodec,
    raw: Bytes,
    width: u32,
    height: u32,
    frames: Vec<(i64, bool, i64, Bytes)>,
}

fn real_streams() -> Vec<RealStream> {
    let mut v = Vec::new();
    for name in [
        "h264_8_1080p",
        "h264_8_854x480",
        "h264_bt709",
        "h264_10_360p",
        "hevc_8_1080p",
        "hevc_bt709",
        "hevc_10_480p",
        "av1_8_1080p",
        "av1_bt709",
        "av1_10_360p",
    ] {
        let f = fixture(name);
        let mut ctx: Option<VideoContext> = None;
        let mut cfg = None;
        let mut frames = Vec::new();
        for t in &f.video {
            match parse_video_tag(&t.body, ctx.as_ref()) {
                Ok(VideoTag::Config { config }) => {
                    ctx = Some(VideoContext::from(&config));
                    cfg = Some(config);
                }
                Ok(VideoTag::Frame {
                    keyframe,
                    cts,
                    data,
                }) if frames.len() < 40 => {
                    frames.push((i64::from(t.ts), keyframe, i64::from(cts), data));
                }
                _ => {}
            }
        }
        let cfg = cfg.unwrap_or_else(|| panic!("{name}: no configuration"));
        assert!(!frames.is_empty(), "{name}");
        v.push(RealStream {
            name: name.to_string(),
            codec: cfg.codec,
            raw: cfg.raw.clone(),
            width: cfg.width,
            height: cfg.height,
            frames,
        });
    }
    v
}

fn audio_track(rng: &mut Rng, number: u32) -> MkvAudioTrack {
    let codec = rng.pick(&[MkvAudioCodec::Opus, MkvAudioCodec::Flac, MkvAudioCodec::Ac3]);
    let codec_private = match (codec, rng.below(4)) {
        (_, 0) => None,
        (_, 1) => Some(Bytes::new()),
        (MkvAudioCodec::Opus, _) => {
            let mut v = b"OpusHead".to_vec();
            v.extend_from_slice(&[1, 2, 0x38, 0x01]);
            v.extend_from_slice(&random_bytes(rng, 11));
            Some(Bytes::from(v))
        }
        (MkvAudioCodec::Flac, _) => {
            let mut v = b"fLaC".to_vec();
            v.extend_from_slice(&[0x80, 0, 0, 34]);
            v.extend_from_slice(&random_bytes(rng, 34));
            Some(Bytes::from(v))
        }
        (MkvAudioCodec::Ac3, _) => {
            let n = rng.below(12) as usize;
            Some(random_bytes(rng, n))
        }
    };
    MkvAudioTrack {
        number,
        codec,
        codec_private,
        sample_rate: rng.pick(&[
            8000, 16000, 22050, 32000, 44100, 48000, 88200, 96000, 192_000,
        ]),
        channels: rng.pick(&[1, 2, 3, 6, 8]),
        pre_skip: match rng.below(4) {
            0 => None,
            1 => Some(0),
            2 => Some(rng.pick(&[312, 356, 3840, 65535])),
            _ => Some(rng.below(70_000) as u32),
        },
    }
}

fn duration_ns(rng: &mut Rng) -> f64 {
    rng.pick(&[
        33_333_333.0,
        33_333_333.33,
        16_666_666.67,
        1e9 / 29.97,
        1e9 / 59.94,
        1e9 / 25.0,
        41_666_666.666,
        0.0,
        0.4,
        0.5,
        1.5,
        2.5,
        -3.5,
        4_294_967_296.0,
        1_099_511_627_776.5,
        1e9 / 30.0,
        1e9 / 144.0,
        255.5,
        256.0,
        65535.5,
    ])
}

fn random_case(rng: &mut Rng, real: &[RealStream]) -> MkvCase {
    // tracks
    let shape = rng.below(10);
    let mut tracks: Vec<MkvTrack> = Vec::new();
    let numbers: Vec<u32> = if rng.chance(15) {
        (0..3)
            .map(|_| rng.pick(&[0, 1, 2, 3, 63, 64, 125, 126, 127, 128, 200]))
            .collect()
    } else if rng.chance(15) {
        (0..3).map(|_| 1 + rng.below(126) as u32).collect()
    } else {
        vec![1, 2, 3]
    };
    let mut video_real: Option<usize> = None;
    let mut video_for_ops: Option<u32> = None;
    if shape != 2 && shape != 9 {
        let n = numbers[0];
        let (codec, raw, w, h) = if rng.chance(45) {
            let i = rng.below(real.len() as u64) as usize;
            video_real = Some(i);
            let r = &real[i];
            (r.codec, r.raw.clone(), r.width, r.height)
        } else {
            let len = rng.pick(&SIZE_EDGES);
            (
                rng.pick(&[VideoCodec::Avc1, VideoCodec::Hvc1, VideoCodec::Av01]),
                random_bytes(rng, len),
                rng.pick(&[
                    2, 16, 320, 640, 1280, 1920, 3840, 8192, 16384, 65535, 65536, 1_000_000,
                ]),
                rng.pick(&[2, 16, 240, 360, 721, 1080, 2160, 4320, 65535, 65536]),
            )
        };
        tracks.push(MkvTrack::Video(MkvVideoTrack {
            number: n,
            codec,
            codec_private: raw,
            width: w,
            height: h,
            default_duration_ns: duration_ns(rng),
        }));
        video_for_ops = Some(n);
    }
    let audio_count = match shape {
        0 | 1 | 3 | 4 => 0,
        2 | 5 | 6 => 1,
        7 | 8 => 1,
        _ => 2,
    };
    for k in 0..audio_count {
        tracks.push(MkvTrack::Audio(audio_track(rng, numbers[1 + k % 2])));
    }
    if shape == 8 && rng.chance(30) {
        tracks.clear(); // "mkv: no tracks"
    }
    let ops = match (video_real, video_for_ops) {
        (Some(i), Some(video)) if rng.chance(70) => real_ops(rng, &real[i], &tracks, video),
        _ => random_ops(rng, &tracks),
    };
    MkvCase { tracks, ops }
}

fn audio_numbers(tracks: &[MkvTrack]) -> Vec<u32> {
    tracks
        .iter()
        .filter_map(|t| match t {
            MkvTrack::Audio(a) => Some(a.number),
            MkvTrack::Video(_) => None,
        })
        .collect()
}

fn real_ops(rng: &mut Rng, r: &RealStream, tracks: &[MkvTrack], video: u32) -> Vec<Op> {
    let audio = audio_numbers(tracks);
    let base = r.frames[0].0 + r.frames[0].2;
    let mut ops = Vec::new();
    for (ts, key, cts, data) in &r.frames {
        // `Math.round((dts + cts - base) / 90)` in 90 kHz ticks of ms values
        let pts = (ts + cts - base).max(0);
        ops.push(Op {
            track: video,
            pts,
            key: *key,
            new_cluster: *key,
            data: Data::Hex(data.clone()),
        });
        if !audio.is_empty() && rng.chance(60) {
            ops.push(Op {
                track: rng.pick(&audio),
                pts: pts + rng.below(25) as i64,
                key: true,
                new_cluster: false,
                data: Data::Gen {
                    len: 1 + rng.below(400) as usize,
                    a: rng.below(256),
                },
            });
        }
    }
    let _ = &r.name;
    ops
}

fn random_ops(rng: &mut Rng, tracks: &[MkvTrack]) -> Vec<Op> {
    let numbers: Vec<u32> = tracks
        .iter()
        .map(|t| match t {
            MkvTrack::Video(v) => v.number,
            MkvTrack::Audio(a) => a.number,
        })
        .collect();
    let n = match rng.below(10) {
        0 => 0,
        1..=5 => 1 + rng.below(30) as usize,
        6..=8 => 30 + rng.below(100) as usize,
        _ => 300,
    };
    let random_start = rng.below(10_000_000) as i64;
    let mut pts: i64 = rng.pick(&[
        0,
        1,
        1000,
        65_535,
        65_536,
        (1i64 << 31) - 1,
        1i64 << 31,
        (1i64 << 32) - 1,
        (1i64 << 32) + 5,
        1i64 << 40,
        (1i64 << 50) + 12_345,
        random_start,
    ]);
    let mut ops = Vec::new();
    for _ in 0..n {
        pts += match rng.below(20) {
            0 => 29_999,
            1 => 30_000,
            2 => 30_001,
            3 => 60_000,
            4 => -29_999,
            5 => -30_000,
            6 => -30_001,
            7 => -(rng.below(40_000) as i64),
            8 => 100_000,
            9 => 0,
            _ => rng.below(120) as i64,
        };
        if pts < 0 && !rng.chance(8) {
            pts = rng.below(50_000) as i64; // mostly valid; some negative timestamps stay (error)
        }
        let track = if numbers.is_empty() || rng.chance(7) {
            rng.pick(&[0, 1, 2, 126, 127, 128, 200, 255])
        } else {
            rng.pick(&numbers)
        };
        let len = if rng.chance(12) {
            // the size field of the block: header 4 bytes + data
            rng.pick(&[
                122usize, 123, 124, 16_379, 16_380, 16_381, 0, 1, 2_097_146, 2_097_147,
            ])
        } else if rng.chance(8) {
            rng.below(70_000) as usize
        } else {
            rng.below(300) as usize
        };
        let len = if len > 1_000_000 && !rng.chance(3) {
            rng.pick(&[122usize, 16_379])
        } else {
            len
        };
        ops.push(Op {
            track,
            pts,
            key: rng.chance(30),
            new_cluster: rng.chance(10),
            data: Data::Gen {
                len,
                a: rng.below(256),
            },
        });
    }
    ops
}

#[test]
fn mkv_output_is_byte_identical_to_node() {
    let seed = seed();
    let mut rng = Rng(seed);
    let real = real_streams();
    let mut cases: Vec<MkvCase> = Vec::new();

    // the real streams, with and without audio tracks
    for (i, r) in real.iter().enumerate() {
        for audio in 0..3 {
            let mut tracks = vec![MkvTrack::Video(MkvVideoTrack {
                number: 1,
                codec: r.codec,
                codec_private: r.raw.clone(),
                width: r.width,
                height: r.height,
                default_duration_ns: rng.pick(&[1e9 / 30.0, 1e9 / 60.0, 1e9 / 29.97, 33_333_333.0]),
            })];
            for k in 0..audio {
                let mut a = audio_track(&mut rng, 2 + k);
                a.codec = [MkvAudioCodec::Opus, MkvAudioCodec::Flac, MkvAudioCodec::Ac3]
                    [(i + k as usize) % 3];
                tracks.push(MkvTrack::Audio(a));
            }
            let ops = real_ops(&mut rng, r, &tracks, 1);
            cases.push(MkvCase { tracks, ops });
        }
    }
    // the size field edges of one element: a CodecPrivate and one block per edge, for each codec
    for &len in &[
        0usize, 126, 127, 128, 16_370, 16_381, 16_382, 16_383, 16_384, 70_000, 2_097_151,
    ] {
        for codec in [VideoCodec::Avc1, VideoCodec::Hvc1, VideoCodec::Av01] {
            let tracks = vec![MkvTrack::Video(MkvVideoTrack {
                number: 1,
                codec,
                codec_private: random_bytes(&mut rng, len),
                width: 1920,
                height: 1080,
                default_duration_ns: 33_333_333.0,
            })];
            let ops = (0..6)
                .map(|k| Op {
                    track: 1,
                    pts: k * 33,
                    key: k == 0,
                    new_cluster: k == 0,
                    data: Data::Gen {
                        len: [122, 123, 124, 16_379, 16_380, 2_097_147][k as usize],
                        a: len as u64 + k as u64,
                    },
                })
                .collect();
            cases.push(MkvCase { tracks, ops });
        }
    }
    // Opus pre-skip values and the audio-only track set
    for pre in [None, Some(0), Some(1), Some(312), Some(3840), Some(65535)] {
        let tracks = vec![MkvTrack::Audio(MkvAudioTrack {
            number: 1,
            codec: MkvAudioCodec::Opus,
            codec_private: Some(Bytes::from_static(b"OpusHead")),
            sample_rate: 48000,
            channels: 2,
            pre_skip: pre,
        })];
        let ops = vec![Op {
            track: 1,
            pts: 0,
            key: true,
            new_cluster: false,
            data: Data::Gen { len: 5, a: 1 },
        }];
        cases.push(MkvCase { tracks, ops });
    }
    for _ in 0..MKV_RANDOM_CASES {
        cases.push(random_case(&mut rng, &real));
    }

    let input = Value::Array(cases.iter().map(MkvCase::json).collect());
    let node = run_node(MKV_SCRIPT, &input);
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), cases.len());
    let (mut compared, mut errors, mut blocks, mut mismatches) = (0usize, 0usize, 0usize, 0usize);
    for (i, (c, n)) in cases.iter().zip(node).enumerate() {
        let want: Vec<String> = n
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect();
        let got = c.run();
        compared += got.len();
        blocks += c.ops.len();
        errors += got.iter().filter(|s| s.starts_with("error:")).count();
        if got != want {
            mismatches += 1;
            if mismatches <= 5 {
                let at = got.iter().zip(&want).position(|(a, b)| a != b);
                eprintln!(
                    "mkv case {i}: first difference at {at:?}: rust {:?} node {:?} (lengths {} / {})",
                    at.map(|k| &got[k]),
                    at.map(|k| &want[k]),
                    got.len(),
                    want.len()
                );
            }
        }
    }
    println!(
        "mkv parity: seed {seed:#x}, {} cases, {blocks} blocks, {compared} outputs compared ({errors} error texts), {mismatches} mismatches",
        cases.len()
    );
    assert_eq!(mismatches, 0);
}

// ---------------------------------------------------------------- command

const COMMAND_SCRIPT: &str = r#"
const { buildFfmpegArgs } = await import(dir + "/dist/transcode/command.js");
const fix = (v) => {
  if (v === "NaN") return NaN;
  if (v === "Infinity") return Infinity;
  if (v === "-Infinity") return -Infinity;
  if (Array.isArray(v)) return v.map(fix);
  if (v !== null && typeof v === "object") return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, fix(x)]));
  return v;
};
const out = input.map((c) => {
  const o = fix(c);
  try {
    const b = buildFfmpegArgs(o);
    return { args: b.args, outputs: b.videoOutputs.map((v) => [v.key, String(v.fd), String(v.width), String(v.height), String(v.fps), String(v.encoderBitrate)]), audioFd: b.audioFd === undefined ? null : String(b.audioFd) };
  } catch (e) {
    return { error: e.name + ":" + e.message };
  }
});
process.stdout.write(JSON.stringify(out));
"#;

fn encoder_name(e: TranscodeEncoder) -> &'static str {
    e.as_str()
}

fn command_json(o: &CommandOptions) -> Value {
    let outputs: Vec<Value> = o
        .outputs
        .iter()
        .map(|r| {
            json!({
                "key": r.key, "height": jn(r.height), "bitrate": jn(r.bitrate),
                "maxFrameRate": r.max_frame_rate.map_or(Value::Null, jn),
            })
        })
        .collect();
    let mut v = json!({
        "encoder": encoder_name(o.encoder),
        "source": {
            "codec": o.source.codec.as_str(), "width": jn(o.source.width),
            "height": jn(o.source.height), "fps": jn(o.source.fps),
        },
        "outputs": outputs,
    });
    if let Some(a) = &o.audio {
        v["audio"] = json!({ "bitrate": jn(a.bitrate) });
    }
    v
}

/// The Rust result in the shape of the Node script.
fn command_result(o: &CommandOptions) -> Value {
    match build_ffmpeg_args(o) {
        Ok(b) => json!({
            "args": b.args,
            "outputs": b.video_outputs.iter().map(|v| json!([
                v.key, v.fd.to_string(), v.width.to_string(), v.height.to_string(),
                number_to_string(v.fps), v.encoder_bitrate.to_string(),
            ])).collect::<Vec<_>>(),
            "audioFd": b.audio_fd.map_or(Value::Null, |f| json!(f.to_string())),
        }),
        Err(e) => json!({ "error": format!("RangeError:{e}") }),
    }
}

const SIZES: [(u32, u32); 18] = [
    (1920, 1080),
    (1280, 720),
    (3840, 2160),
    (2560, 1440),
    (1280, 721),
    (853, 480),
    (1080, 1920),
    (1919, 1081),
    (640, 360),
    (4096, 1716),
    (720, 576),
    (1440, 1080),
    (2, 2),
    (3, 2),
    (2, 16384),
    (16384, 2),
    (1001, 563),
    (426, 240),
];

const SOURCE_FPS: [f64; 20] = [
    1.0, 15.0, 23.976, 24.0, 25.0, 29.97, 30.0, 30.1, 30.2, 47.952, 48.0, 50.0, 59.94, 60.0, 72.0,
    90.0, 120.0, 144.0, 239.76, 1000.0,
];

fn plan_case(
    rng: &mut Rng,
    len: usize,
    enc: TranscodeEncoder,
    vc: VideoCodec,
    ac: AudioCodec,
) -> CommandOptions {
    let (w, h) = rng.pick(&SIZES);
    let fps = if rng.chance(15) {
        // a measured rate: a standard rate plus jitter
        rng.pick(&SOURCE_FPS) * (1.0 + (rng.below(2001) as f64 - 1000.0) / 100_000.0)
    } else {
        rng.pick(&SOURCE_FPS)
    };
    let heights = [
        144u32, 240, 360, 480, 540, 720, 1080, 1440, 2160, 360, 720, 480, 100, 2, 4320,
    ];
    let bitrates = [
        1000u32,
        1001,
        150_000,
        700_000,
        1_200_000,
        2_500_000,
        6_000_000,
        200_000_000,
        123_457,
    ];
    let caps = [1u32, 5, 24, 25, 30, 30, 30, 48, 50, 60, 60, 120, 144, 240];
    let ladder: Vec<LadderEntry> = (0..len)
        .map(|_| LadderEntry {
            height: rng.pick(&heights) & !1,
            bitrate: rng.pick(&bitrates),
            max_frame_rate: rng.pick(&caps),
        })
        .collect();
    let source = PlanSource {
        width: w,
        height: h,
        video_codec: vc,
        audio_codec: ac,
        multitrack: false,
        h264_tracks: vec![],
    };
    let opts = PlanOptions {
        compat_bitrate_kbps: rng.pick(&[1, 800, 3000, 6000, 200_000]),
        audio_bitrate_kbps: rng.pick(&[8, 64, 96, 128, 256, 1000]),
    };
    let plan = plan_transcode(&ladder, &source, &opts);
    // `transcoder.ts:340-346`: no video output: the rate is 30; the audio output exists when the source audio is transcoded
    let audio = plan.audio.transcode;
    CommandOptions {
        encoder: enc,
        source: CommandSource {
            codec: vc,
            width: f64::from(w),
            height: f64::from(h),
            fps: if plan.renditions.is_empty() {
                30.0
            } else {
                fps
            },
        },
        outputs: plan
            .renditions
            .iter()
            .map(|r| CommandVideoOutput {
                key: r.key.clone(),
                height: f64::from(r.height),
                bitrate: r.bitrate as f64,
                max_frame_rate: r.max_frame_rate.map(f64::from),
            })
            .collect(),
        audio: audio.then_some(CommandAudio {
            bitrate: plan.audio.bitrate as f64,
        }),
    }
}

/// A value from `valid`, or (`bad_percent` of the time) one from `invalid`.
fn biased(rng: &mut Rng, valid: &[f64], invalid: &[f64], bad_percent: u64) -> f64 {
    if rng.chance(bad_percent) {
        rng.pick(invalid)
    } else {
        rng.pick(valid)
    }
}

fn random_command_case(rng: &mut Rng) -> CommandOptions {
    // Most cases are valid in all but one field, so that every check and the argument building are reached; 1 in 4 cases
    // has no invalid value at all.
    let bad = if rng.chance(25) { 0 } else { 6 };
    let n = rng.pick(&[0usize, 1, 1, 2, 3, 4, 8, 9]);
    let outputs: Vec<CommandVideoOutput> = (0..n)
        .map(|i| CommandVideoOutput {
            key: format!("t{i}"),
            height: biased(
                rng,
                &[
                    2.0, 3.0, 144.0, 359.0, 360.0, 361.0, 480.0, 721.0, 720.0, 1080.0, 2160.0,
                    8639.0, 8640.0,
                ],
                &[1.0, 8641.0, 720.5, f64::NAN, -2.0, 0.0],
                bad,
            ),
            bitrate: biased(
                rng,
                &[
                    1000.0,
                    1001.0,
                    700_000.0,
                    2_500_000.0,
                    6_000_000.0,
                    199_999_999.0,
                    200_000_000.0,
                    123_457.0,
                ],
                &[
                    999.0,
                    200_000_001.0,
                    1000.5,
                    f64::NAN,
                    f64::INFINITY,
                    0.0,
                    -1000.0,
                ],
                bad,
            ),
            max_frame_rate: if rng.chance(25) {
                None
            } else {
                Some(biased(
                    rng,
                    &[
                        1.0, 24.0, 25.0, 29.97, 30.0, 30.0, 48.0, 59.94, 60.0, 120.0, 240.0,
                    ],
                    &[0.99, 240.5, f64::NAN, f64::INFINITY, 0.0, -1.0],
                    bad,
                ))
            },
        })
        .collect();
    CommandOptions {
        encoder: if rng.chance(bad) {
            TranscodeEncoder::None
        } else {
            rng.pick(&[TranscodeEncoder::Cpu, TranscodeEncoder::Gpu])
        },
        source: CommandSource {
            codec: rng.pick(&[VideoCodec::Avc1, VideoCodec::Hvc1, VideoCodec::Av01]),
            width: biased(
                rng,
                &[
                    2.0, 3.0, 853.0, 1280.0, 1919.0, 1920.0, 3840.0, 16383.0, 16384.0,
                ],
                &[1.0, 16385.0, 1920.5, -2.0, 0.0, f64::NAN, f64::INFINITY],
                bad,
            ),
            height: biased(
                rng,
                &[
                    2.0, 3.0, 480.0, 720.0, 721.0, 1080.0, 1081.0, 2160.0, 16384.0,
                ],
                &[1.0, 16385.0, 100_000.0, 1080.5, -2.0, 0.0, f64::NAN],
                bad,
            ),
            fps: biased(
                rng,
                &SOURCE_FPS,
                &[
                    0.99,
                    1000.5,
                    1001.0,
                    0.0,
                    -5.0,
                    f64::NAN,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                ],
                bad,
            ),
        },
        outputs,
        audio: if rng.chance(40) {
            Some(CommandAudio {
                bitrate: biased(
                    rng,
                    &[8000.0, 8001.0, 64_000.0, 128_000.0, 999_999.0, 1_000_000.0],
                    &[7999.0, 1_000_001.0, 96_000.5, f64::NAN, 0.0],
                    bad,
                ),
            })
        } else {
            None
        },
    }
}

fn compare_commands(label: &str, cases: &[CommandOptions]) -> (usize, usize) {
    let input = Value::Array(cases.iter().map(command_json).collect());
    let node = run_node(COMMAND_SCRIPT, &input);
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), cases.len());
    let (mut errors, mut mismatches) = (0usize, 0usize);
    for (i, (c, n)) in cases.iter().zip(node).enumerate() {
        let got = command_result(c);
        if got.get("error").is_some() {
            errors += 1;
        }
        if &got != n {
            mismatches += 1;
            if mismatches <= 5 {
                eprintln!(
                    "{label} case {i}: rust {got}\n  node {n}\n  options {:?}",
                    c
                );
            }
        }
    }
    (errors, mismatches)
}

#[test]
fn command_arguments_are_equal_to_node() {
    let seed = seed();
    let mut rng = Rng(seed ^ 0xc0de);
    // plans: every combination of ladder length 0..8, encoder, video codec and source audio codec, PLAN_REPEAT times
    let mut plans = Vec::new();
    for len in 0..=8usize {
        for enc in [TranscodeEncoder::Cpu, TranscodeEncoder::Gpu] {
            for vc in [VideoCodec::Avc1, VideoCodec::Hvc1, VideoCodec::Av01] {
                for ac in [
                    AudioCodec::Aac,
                    AudioCodec::Opus,
                    AudioCodec::Flac,
                    AudioCodec::Ac3,
                ] {
                    for _ in 0..PLAN_REPEAT {
                        plans.push(plan_case(&mut rng, len, enc, vc, ac));
                    }
                }
            }
        }
    }
    let with_select = plans
        .iter()
        .flat_map(|c| &c.outputs)
        .filter(|o| o.max_frame_rate.is_some())
        .count();
    let (plan_errors, plan_mismatches) = compare_commands("plan", &plans);
    let ok_plans = plans.len() - plan_errors;
    let selects = plans
        .iter()
        .filter(|c| {
            build_ffmpeg_args(c).is_ok_and(|b| b.args.iter().any(|a| a.starts_with("select=")))
        })
        .count();
    let mut random = Vec::new();
    for _ in 0..RANDOM_COMMAND_CASES {
        random.push(random_command_case(&mut rng));
    }
    let (rand_errors, rand_mismatches) = compare_commands("random", &random);
    println!(
        "command parity: seed {seed:#x}, plans: {} cases ({ok_plans} built, {plan_errors} error texts, {selects} with a select filter, {with_select} capped outputs), {plan_mismatches} mismatches; random: {} cases ({} built, {rand_errors} error texts), {rand_mismatches} mismatches",
        plans.len(),
        random.len(),
        random.len() - rand_errors,
    );
    assert!(
        selects > 100,
        "the plan set must exercise the select filter"
    );
    assert_eq!(plan_mismatches + rand_mismatches, 0);
}
