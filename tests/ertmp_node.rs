//! RO: parser parity of the E-RTMP parts of `flv`, and of `hevc`, `av1`, `srcaudio` (M3-T1), against the Node engine's built
//! modules (`$NODE_ENGINE_DIR/dist/media/{flv,hevc,av1,srcaudio}.js`), one `node` subprocess per chunk of cases (pattern of
//! `tests/flv_m1.rs`, `tests/fmp4_node.rs`). The full parse result (configuration fields, frame length / sha / flags, source
//! audio configuration, channel count, per-track results of multitrack messages) or the `MediaError` detail is compared; the
//! expected number of mismatches is 0.
//!
//! Inputs: tags of the Node fixtures and of FFmpeg-made files written here (HEVC 8 / 10-bit through libx265, AV1 8 / 10-bit
//! through libsvtav1, AV1 through libaom, H.264, AAC, and Opus / FLAC / AC-3 packets read back from FFmpeg-made mp4 files),
//! in every packet type, as OneTrack / ManyTracks / ManyTracksManyCodecs messages, ModEx-wrapped, legacy codec id 12, Metadata
//! packets (AMF0 object and ECMA array colorInfo: PQ, HLG, SDR), Command frames, unsupported FourCCs (vp09, vvc1, ec-3, .mp3),
//! and seeded random mutations (truncation, flipped bytes and bits, bad lengths in the header bytes, bad records).

mod helpers;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use bytes::Bytes;
use helpers::codec_vectors::{
    Av1SeqOpts, Av1Timing, ForceScreenContent, HevcRecordOpts, HevcSpsOpts, HevcVui, MtTrack,
    MultitrackKind, RpsDesc, ScalingList, av1_record, build_av1_sequence_header, build_hevc_sps,
    ex_audio, ex_audio_multitrack, ex_video, ex_video_multitrack, fixture_path, hevc_record,
    mod_ex, obu, obu_with,
};
use helpers::media::{FlvTag, read_flv, scratch_dir};
use helpers::node::run_node;
use neolab_media_engine::media::av1::{
    av1_codec_string, parse_av1c, parse_obus, parse_sequence_header, strip_temporal_delimiters,
};
use neolab_media_engine::media::avc::{VideoCodec, VideoConfig};
use neolab_media_engine::media::errors::MediaError;
use neolab_media_engine::media::flv::{
    AudioParseContext, AudioTag, TrackMessage, VideoContext, VideoTag, parse_audio_message,
    parse_audio_tag, parse_video_message, parse_video_tag,
};
use neolab_media_engine::media::hevc::{hevc_codec_string, parse_hevc_sps, parse_hevcc};
use neolab_media_engine::media::srcaudio::{
    SourceAudioCodec, SourceAudioConfig, parse_ac3_frame, parse_flac_header, parse_opus_head,
    same_source_audio, synthesize_opus_head,
};
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, encode};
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

fn aac_config_json(c: &neolab_media_engine::media::aac::AacConfig) -> Value {
    json!({
        "kind": "config", "raw": hex(&c.raw), "objectType": c.object_type, "coreObjectType": c.core_object_type,
        "sampleRate": c.sample_rate, "outputSampleRate": c.output_sample_rate, "channelConfig": c.channel_config,
        "channels": c.channels, "samplesPerFrame": c.samples_per_frame, "sbr": c.sbr, "ps": c.ps,
    })
}

fn src_config_json(c: &SourceAudioConfig) -> Value {
    json!({
        "codec": c.codec.as_str(), "raw": hex(&c.raw), "sampleRate": c.sample_rate, "channels": c.channels,
        "preSkip": c.pre_skip, "synthesized": c.synthesized,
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
        Ok(AudioTag::Config { config }) => aac_config_json(config),
        Ok(AudioTag::SourceConfig { config }) => {
            json!({ "kind": "source_config", "config": src_config_json(config) })
        }
        Ok(AudioTag::Frame { data, source }) => json!({
            "kind": "frame", "len": data.len(), "sha": sha(data),
            "source": source.as_ref().map(|s| json!({
                "codec": s.codec.as_str(), "config": s.config.as_ref().map(src_config_json),
            })),
        }),
        Ok(AudioTag::Ignore {
            channel_count,
            source,
        }) => json!({
            "kind": "ignore", "channelCount": channel_count, "source": source.map(|s| s.as_str()),
        }),
    }
}

fn message_json<T: Clone>(
    r: &Result<TrackMessage<T>, MediaError>,
    tag: impl Fn(&Result<T, MediaError>) -> Value,
) -> Value {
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

fn res<T>(r: Result<T, MediaError>, f: impl Fn(&T) -> Value) -> Value {
    match r {
        Ok(v) => f(&v),
        Err(e) => err_json(&e),
    }
}

// ---- cases ----

/// Audio parse context: `None` = no context, `Some(None)` = `{}`, `Some(Some(n))` = `{ channelCount: n }`.
type ACtx = Option<Option<u32>>;

#[derive(Clone)]
enum Case {
    Video(Vec<u8>, Option<VideoContext>),
    /// The context of even track ids / of odd track ids.
    VideoMsg(Vec<u8>, Option<VideoContext>, Option<VideoContext>),
    Audio(Vec<u8>, ACtx),
    AudioMsg(Vec<u8>, ACtx),
    HevcSps(Vec<u8>),
    /// Only inputs of >= 13 bytes (the documented precondition of `hevcCodecString`).
    HevcStr(Vec<u8>),
    HevcC(Vec<u8>),
    Obus(Vec<u8>),
    Strip(Vec<u8>),
    Seq(Vec<u8>),
    Av1Str(u32, u32, u32, u64),
    Av1C(Vec<u8>),
    Opus(Vec<u8>),
    Synth(u32),
    Flac(Vec<u8>),
    Ac3(Vec<u8>),
    Same(Option<SourceAudioConfig>, SourceAudioConfig),
}

fn actx_json(c: &ACtx) -> Value {
    match c {
        None => Value::Null,
        Some(n) => json!({ "cc": n }),
    }
}

impl Case {
    fn module(&self) -> &'static str {
        match self {
            Case::Video(..) | Case::VideoMsg(..) | Case::Audio(..) | Case::AudioMsg(..) => "flv",
            Case::HevcSps(_) | Case::HevcStr(_) | Case::HevcC(_) => "hevc",
            Case::Obus(_) | Case::Strip(_) | Case::Seq(_) | Case::Av1Str(..) | Case::Av1C(_) => {
                "av1"
            }
            _ => "srcaudio",
        }
    }

    fn to_node(&self) -> Value {
        match self {
            Case::Video(b, c) => json!({ "op": "video", "hex": hex(b), "ctx": ctx_json(c) }),
            Case::VideoMsg(b, c, o) => {
                json!({ "op": "videoMsg", "hex": hex(b), "ctx": ctx_json(c), "ctxOdd": ctx_json(o) })
            }
            Case::Audio(b, c) => json!({ "op": "audio", "hex": hex(b), "actx": actx_json(c) }),
            Case::AudioMsg(b, c) => {
                json!({ "op": "audioMsg", "hex": hex(b), "actx": actx_json(c) })
            }
            Case::HevcSps(b) => json!({ "op": "hevcSps", "hex": hex(b) }),
            Case::HevcStr(b) => json!({ "op": "hevcStr", "hex": hex(b) }),
            Case::HevcC(b) => json!({ "op": "hevcC", "hex": hex(b) }),
            Case::Obus(b) => json!({ "op": "obus", "hex": hex(b) }),
            Case::Strip(b) => json!({ "op": "strip", "hex": hex(b) }),
            Case::Seq(b) => json!({ "op": "seq", "hex": hex(b) }),
            Case::Av1Str(p, l, t, d) => json!({ "op": "av1Str", "a": [p, l, t, d] }),
            Case::Av1C(b) => json!({ "op": "av1C", "hex": hex(b) }),
            Case::Opus(b) => json!({ "op": "opus", "hex": hex(b) }),
            Case::Synth(n) => json!({ "op": "synth", "n": n }),
            Case::Flac(b) => json!({ "op": "flac", "hex": hex(b) }),
            Case::Ac3(b) => json!({ "op": "ac3", "hex": hex(b) }),
            Case::Same(a, b) => json!({
                "op": "same", "a": a.as_ref().map(src_config_json), "b": src_config_json(b),
            }),
        }
    }

    fn to_rust(&self) -> Value {
        let by = |b: &[u8]| Bytes::copy_from_slice(b);
        let actx = |c: &ACtx| c.map(|n| AudioParseContext { channel_count: n });
        match self {
            Case::Video(b, c) => video_tag_json(&parse_video_tag(&by(b), c.as_ref())),
            Case::VideoMsg(b, c, o) => {
                let (even, odd) = (*c, *o);
                let f = move |id: u8| if id % 2 == 0 { even } else { odd };
                message_json(&parse_video_message(&by(b), Some(&f)), video_tag_json)
            }
            Case::Audio(b, c) => audio_tag_json(&parse_audio_tag(&by(b), actx(c).as_ref())),
            Case::AudioMsg(b, c) => message_json(
                &parse_audio_message(&by(b), actx(c).as_ref()),
                audio_tag_json,
            ),
            Case::HevcSps(b) => res(
                parse_hevc_sps(b),
                |i| json!({ "width": i.width, "height": i.height, "bitDepth": i.bit_depth, "transfer": i.transfer }),
            ),
            Case::HevcStr(b) => json!(hevc_codec_string(b)),
            Case::HevcC(b) => res(parse_hevcc(b), video_config_json),
            Case::Obus(b) => res(parse_obus(b), |v| {
                Value::Array(
                    v.iter()
                        .map(|o| json!([o.obu_type, o.start, o.payload_start, o.end]))
                        .collect(),
                )
            }),
            Case::Strip(b) => res(
                strip_temporal_delimiters(&by(b)),
                |v| json!({ "len": v.len(), "sha": sha(v) }),
            ),
            Case::Seq(b) => res(parse_sequence_header(b), |h| {
                json!({
                    "profile": h.profile, "level": h.level, "tier": h.tier, "bitDepth": h.bit_depth,
                    "width": h.width, "height": h.height, "transfer": h.transfer,
                })
            }),
            Case::Av1Str(p, l, t, d) => json!(av1_codec_string(*p, *l, *t, *d)),
            Case::Av1C(b) => res(parse_av1c(b), video_config_json),
            Case::Opus(b) => res(parse_opus_head(b), src_config_json_ref),
            Case::Synth(n) => res(synthesize_opus_head(*n), src_config_json_ref),
            Case::Flac(b) => res(parse_flac_header(b), src_config_json_ref),
            Case::Ac3(b) => res(parse_ac3_frame(b), src_config_json_ref),
            Case::Same(a, b) => json!(same_source_audio(a.as_ref(), b)),
        }
    }
}

fn src_config_json_ref(c: &SourceAudioConfig) -> Value {
    src_config_json(c)
}

const NODE_SCRIPT: &str = r#"
const { parseVideoTag, parseAudioTag, parseVideoMessage, parseAudioMessage } = await import(dir + "/dist/media/flv.js");
const { parseHevcSps, hevcCodecString, parseHevcC } = await import(dir + "/dist/media/hevc.js");
const { parseObus, stripTemporalDelimiters, parseSequenceHeader, av1CodecString, parseAv1C } = await import(dir + "/dist/media/av1.js");
const { parseOpusHead, synthesizeOpusHead, parseFlacHeader, parseAc3Frame, sameSourceAudio } = await import(dir + "/dist/media/srcaudio.js");
const { createHash } = await import("node:crypto");
const hex = (b) => Buffer.from(b).toString("hex");
const sha = (b) => createHash("sha256").update(b).digest("hex");
const cfgV = (c) => ({ kind: "config", codec: c.codec, raw: hex(c.raw), width: c.width, height: c.height, bitDepth: c.bitDepth,
  transfer: c.transfer, codecString: c.codecString, nalLengthSize: c.nalLengthSize ?? null });
const cfgA = (c) => ({ kind: "config", raw: hex(c.raw), objectType: c.objectType, coreObjectType: c.coreObjectType,
  sampleRate: c.sampleRate, outputSampleRate: c.outputSampleRate, channelConfig: c.channelConfig, channels: c.channels,
  samplesPerFrame: c.samplesPerFrame, sbr: c.sbr, ps: c.ps });
const cfgS = (c) => ({ codec: c.codec, raw: hex(c.raw), sampleRate: c.sampleRate, channels: c.channels,
  preSkip: c.preSkip ?? null, synthesized: c.synthesized === true });
const vtag = (t) => t.kind === "config" ? cfgV(t.config) : t.kind === "frame"
  ? { kind: "frame", keyframe: t.keyframe, cts: t.cts, len: t.data.length, sha: sha(t.data) } : { kind: t.kind };
const atag = (t) => t.kind === "config" ? cfgA(t.config)
  : t.kind === "source_config" ? { kind: "source_config", config: cfgS(t.config) }
  : t.kind === "frame" ? { kind: "frame", len: t.data.length, sha: sha(t.data),
      source: t.source ? { codec: t.source.codec, config: t.source.config ? cfgS(t.source.config) : null } : null }
  : { kind: "ignore", channelCount: t.channelCount ?? null, source: t.source ?? null };
const wrap = (f) => { try { return f(); } catch (e) { return e && e.name === "MediaError" ? { error: e.detail } : { thrown: String(e) }; } };
const msg = (m, tag) => ({ multitrack: m.multitrack, tracks: m.tracks.map((t) => ({ trackId: t.trackId, res: t.error ? { error: t.error.detail } : tag(t.tag) })) });
const ctxOf = (c) => (c === null ? undefined : c.nalLengthSize === null ? { codec: c.codec } : c);
const actxOf = (c) => (c === null ? undefined : c.cc === null ? {} : { channelCount: c.cc });
const srcOf = (j) => { if (j === null) return null; const c = { codec: j.codec, raw: Buffer.from(j.raw, "hex"), sampleRate: j.sampleRate, channels: j.channels };
  if (j.preSkip !== null) c.preSkip = j.preSkip; if (j.synthesized) c.synthesized = true; return c; };
const B = (c) => Buffer.from(c.hex, "hex");
const out = input.map((c) => {
  switch (c.op) {
    case "video": return wrap(() => vtag(parseVideoTag(B(c), ctxOf(c.ctx))));
    case "audio": return wrap(() => atag(parseAudioTag(B(c), actxOf(c.actx))));
    case "videoMsg": return wrap(() => msg(parseVideoMessage(B(c), (id) => ctxOf(id % 2 === 0 ? c.ctx : c.ctxOdd)), vtag));
    case "audioMsg": return wrap(() => msg(parseAudioMessage(B(c), actxOf(c.actx)), atag));
    case "hevcSps": return wrap(() => { const i = parseHevcSps(B(c)); return { width: i.width, height: i.height, bitDepth: i.bitDepth, transfer: i.transfer }; });
    case "hevcStr": return wrap(() => hevcCodecString(B(c)));
    case "hevcC": return wrap(() => cfgV(parseHevcC(B(c))));
    case "obus": return wrap(() => parseObus(B(c)).map((o) => [o.type, o.start, o.payloadStart, o.end]));
    case "strip": return wrap(() => { const r = stripTemporalDelimiters(B(c)); return { len: r.length, sha: sha(r) }; });
    case "seq": return wrap(() => { const h = parseSequenceHeader(B(c)); return { profile: h.profile, level: h.level, tier: h.tier, bitDepth: h.bitDepth, width: h.width, height: h.height, transfer: h.transfer }; });
    case "av1Str": return wrap(() => av1CodecString({ profile: c.a[0], level: c.a[1], tier: c.a[2], bitDepth: c.a[3] }));
    case "av1C": return wrap(() => cfgV(parseAv1C(B(c))));
    case "opus": return wrap(() => cfgS(parseOpusHead(B(c))));
    case "synth": return wrap(() => cfgS(synthesizeOpusHead(c.n)));
    case "flac": return wrap(() => cfgS(parseFlacHeader(B(c))));
    case "ac3": return wrap(() => cfgS(parseAc3Frame(B(c))));
    case "same": return wrap(() => sameSourceAudio(srcOf(c.a), srcOf(c.b)));
    default: throw new Error("op " + c.op);
  }
});
process.stdout.write(JSON.stringify(out));
"#;

// ---- the comparison ----

#[derive(Default)]
struct Report {
    /// comparisons per module
    n: BTreeMap<&'static str, usize>,
    mismatches: Vec<String>,
    /// result kinds / error details seen (module: kind -> count)
    seen: BTreeMap<String, usize>,
}

impl Report {
    /// Runs every case in Rust and in Node (one subprocess per chunk) and records the mismatches.
    fn compare(&mut self, cases: &[Case]) {
        for chunk in cases.chunks(3000) {
            let input = Value::Array(chunk.iter().map(Case::to_node).collect());
            let node = run_node(NODE_SCRIPT, &input);
            let node = node.as_array().expect("array");
            assert_eq!(node.len(), chunk.len());
            for (c, n) in chunk.iter().zip(node) {
                let r = c.to_rust();
                *self.n.entry(c.module()).or_default() += 1;
                let key = match (&r["error"], &r["kind"]) {
                    (Value::String(e), _) => format!("{}: error {e}", c.module()),
                    (_, Value::String(k)) => format!("{}: {k}", c.module()),
                    _ => format!("{}: ok", c.module()),
                };
                *self.seen.entry(key).or_default() += 1;
                if &r != n {
                    let text = c.to_node().to_string();
                    let short = &text[..text.len().min(300)];
                    self.mismatches
                        .push(format!("{short}\n  rust: {r}\n  node: {n}"));
                }
            }
        }
    }

    fn finish(&self, seed: u64) {
        let total: usize = self.n.values().sum();
        eprintln!(
            "seed {seed:#x}: {total} comparisons, {} mismatches; per module {:?}",
            self.mismatches.len(),
            self.n
        );
        for (k, v) in &self.seen {
            eprintln!("  {k}: {v}");
        }
        assert!(
            self.mismatches.is_empty(),
            "{} mismatches, first: {}",
            self.mismatches.len(),
            self.mismatches[..self.mismatches.len().min(3)].join("\n---\n")
        );
    }
}

// ---- seeded random ----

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
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.byte()).collect()
    }
}

/// Truncation, flipped bytes / bits, an overwritten run, and (bad lengths, bad records) flips inside the first bytes.
fn mutate(rng: &mut Rng, src: &[u8]) -> Vec<u8> {
    let mut v = src.to_vec();
    match rng.below(7) {
        0 => {
            for _ in 0..=rng.below(3) {
                if !v.is_empty() {
                    let i = rng.below(v.len());
                    v[i] = rng.byte();
                }
            }
        }
        1 => v.truncate(rng.below(v.len() + 1)),
        2 => {
            if !v.is_empty() {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
        }
        3 if v.len() > 4 => {
            let i = rng.below(v.len() - 3);
            for k in 0..rng.below(4) {
                v[i + k] = rng.byte();
            }
        }
        4 => {
            // the header bytes: type nibbles, FourCC, track ids, UI24 sizes, record fields
            let end = v.len().min(40);
            if end > 0 {
                for _ in 0..=rng.below(2) {
                    let i = rng.below(end);
                    v[i] = if rng.below(2) == 0 {
                        rng.byte()
                    } else {
                        [0, 1, 0x7f, 0x80, 0xff][rng.below(5)]
                    };
                }
            }
        }
        5 => {
            // truncate inside the header area
            let end = v.len().min(40);
            v.truncate(rng.below(end + 1));
        }
        _ => {}
    }
    v
}

// ---- FFmpeg-made samples ----

fn run(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.output().expect("spawn");
    assert!(
        out.status.success(),
        "{:?}: {}",
        cmd,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// A one second test-pattern FLV with the given video encoder arguments and AAC audio.
fn make_flv(dir: &Path, name: &str, venc: &[&str]) -> PathBuf {
    let out = dir.join(format!("{name}.flv"));
    run(Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc=size=320x192:rate=10")
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
        ])
        .args(venc)
        .args(["-g", "5", "-c:a", "aac"])
        .arg(&out));
    out
}

/// Packets of an audio codec in an FFmpeg-made mp4 (FFmpeg 6.1 cannot write them into FLV): (configuration, packets).
fn source_audio(dir: &Path, codec: &str, channels: u32) -> (Option<Vec<u8>>, Vec<Vec<u8>>) {
    let enc: &[&str] = match codec {
        "opus" => &["-c:a", "libopus", "-b:a", "96k"],
        "flac" => &["-c:a", "flac"],
        _ => &["-c:a", "ac3", "-b:a", "192k"],
    };
    let path = dir.join(format!("src_{codec}_{channels}.mp4"));
    run(Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("sine=frequency=440:sample_rate=48000")
        .args(["-t", "1"])
        .args(enc)
        .args(["-ac", &channels.to_string()])
        .arg(&path));
    let buf = std::fs::read(&path).unwrap();
    let probe: Value = serde_json::from_slice(&run(Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_packets",
            "-show_entries",
            "packet=pos,size",
            "-of",
            "json",
        ])
        .arg(&path)))
    .unwrap();
    let packets = probe["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let pos: usize = p["pos"].as_str().unwrap().parse().unwrap();
            let size: usize = p["size"].as_str().unwrap().parse().unwrap();
            buf[pos..pos + size].to_vec()
        })
        .collect();
    let config = match codec {
        "opus" => Some(opus_head(channels as u8, 312)),
        "flac" => {
            // `fLaC` + the dfLa box content after its version / flags
            let i = buf.windows(4).position(|w| w == b"dfLa").unwrap();
            let size = u32::from_be_bytes(buf[i - 4..i].try_into().unwrap()) as usize;
            let mut c = b"fLaC".to_vec();
            c.extend_from_slice(&buf[i + 8..i - 4 + size]);
            Some(c)
        }
        _ => None,
    };
    (config, packets)
}

/// OpusHead (RFC 7845 §5.1), mapping family 0.
fn opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
    let mut h = vec![0u8; 19];
    h[..8].copy_from_slice(b"OpusHead");
    h[8] = 1;
    h[9] = channels;
    h[10..12].copy_from_slice(&pre_skip.to_le_bytes());
    h[12..16].copy_from_slice(&48000u32.to_le_bytes());
    h
}

/// An OpusHead with mapping family `family` and a table for `channels`.
fn opus_head_family(channels: u8, family: u8) -> Vec<u8> {
    let mut h = opus_head(channels, 312);
    h[18] = family;
    h.extend([channels, 0]);
    h.extend(0..channels);
    h
}

/// `fLaC` + the STREAMINFO block (last-block flag set, length 34) of the given rate / channels / bit depth.
fn flac_header(rate: u64, channels: u64, bits: u64) -> Vec<u8> {
    let mut info = vec![0u8; 34];
    info[0..2].copy_from_slice(&4096u16.to_be_bytes());
    info[2..4].copy_from_slice(&4096u16.to_be_bytes());
    let packed: u64 = (rate << 44) | ((channels - 1) << 41) | ((bits - 1) << 36);
    info[10..18].copy_from_slice(&packed.to_be_bytes());
    let mut h = b"fLaC".to_vec();
    h.extend([0x80, 0, 0, 34]);
    h.extend(info);
    h
}

/// An AC-3 frame header (syncinfo + BSI up to `lfeon`) followed by filler bytes.
fn ac3_frame(fscod: u8, acmod: u8, lfeon: u8, frmsizecod: u8, bsid: u8) -> Vec<u8> {
    let mut bits: Vec<u8> = Vec::new();
    let mut put = |n: u32, v: u32| {
        for i in 0..n {
            bits.push(((v >> (n - 1 - i)) & 1) as u8);
        }
    };
    put(3, u32::from(acmod));
    if (acmod & 1) != 0 && acmod != 1 {
        put(2, 1);
    }
    if (acmod & 4) != 0 {
        put(2, 1);
    }
    if acmod == 2 {
        put(2, 0);
    }
    put(1, u32::from(lfeon));
    while bits.len() % 8 != 0 || bits.len() < 24 {
        bits.push(0);
    }
    let mut bsi = vec![0u8; bits.len() / 8];
    for (i, b) in bits.iter().enumerate() {
        bsi[i >> 3] |= b << (7 - (i & 7));
    }
    let mut f = vec![0x0b, 0x77, 0, 0, (fscod << 6) | frmsizecod, bsid << 3];
    f.extend(bsi);
    f.extend([0u8; 64]);
    f
}

// ---- the sample set ----

type SrcAudio = (&'static str, Option<Vec<u8>>, Vec<Vec<u8>>);

struct Samples {
    /// (file, tags) of every FLV used
    files: Vec<(String, Vec<FlvTag>)>,
    /// video configuration payloads (body after the 5-byte header) with their FourCC
    records: Vec<(String, Vec<u8>)>,
    /// frame payloads (<= 4096 bytes) with their FourCC: body[5..] and, for SI24 packets, body[8..]
    frames: Vec<(String, Vec<u8>)>,
    aac_asc: Vec<Vec<u8>>,
    aac_frames: Vec<Vec<u8>>,
    /// (FourCC, configuration, packets) of Opus / FLAC / AC-3
    src: Vec<SrcAudio>,
}

const FOURCCS: [&str; 5] = ["avc1", "hvc1", "av01", "vp09", "vvc1"];

fn cc_of(body: &[u8]) -> String {
    if body[0] & 0x80 != 0 && body.len() >= 5 {
        String::from_utf8_lossy(&body[1..5]).into_owned()
    } else if body[0] & 0x0f == 12 {
        "hvc1".into()
    } else {
        "avc1".into()
    }
}

fn samples() -> Samples {
    let dir = scratch_dir("ertmp-node");
    let mut paths: Vec<(String, PathBuf)> = [
        "hevc_8_1080p",
        "hevc_10_480p",
        "hevc_422_10_360p",
        "hevc_bt709",
        "hevc_pq",
        "hevc_hlg",
        "hevc_sar_gop_bt709",
        "av1_8_1080p",
        "av1_10_360p",
        "av1_444_360p",
        "av1_bt709",
        "av1_pq",
        "av1_hlg",
        "h264_8_854x480",
        "h264_10_360p",
        "h264_422_10_360p",
        "h264_pq",
        "h264_hlg",
        "h264_sar_bt709",
    ]
    .iter()
    .map(|n| (n.to_string(), fixture_path(n)))
    .collect();
    let fresh: [(&str, &[&str]); 7] = [
        (
            "x265_8",
            &[
                "-c:v",
                "libx265",
                "-pix_fmt",
                "yuv420p",
                "-x265-params",
                "log-level=error",
            ],
        ),
        (
            "x265_10",
            &[
                "-c:v",
                "libx265",
                "-pix_fmt",
                "yuv420p10le",
                "-x265-params",
                "log-level=error",
            ],
        ),
        ("svtav1_8", &["-c:v", "libsvtav1", "-pix_fmt", "yuv420p"]),
        (
            "svtav1_10",
            &["-c:v", "libsvtav1", "-pix_fmt", "yuv420p10le"],
        ),
        (
            "aom_8",
            &[
                "-c:v",
                "libaom-av1",
                "-cpu-used",
                "8",
                "-pix_fmt",
                "yuv420p",
            ],
        ),
        (
            "x264_8",
            &[
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ],
        ),
        (
            "x264_10",
            &[
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p10le",
            ],
        ),
    ];
    for (name, args) in fresh {
        paths.push((format!("fresh_{name}"), make_flv(&dir, name, args)));
    }
    let mut s = Samples {
        files: Vec::new(),
        records: Vec::new(),
        frames: Vec::new(),
        aac_asc: Vec::new(),
        aac_frames: Vec::new(),
        src: Vec::new(),
    };
    for (name, path) in paths {
        let tags = read_flv(&path);
        let mut nframes = 0;
        for t in tags.iter().filter(|t| t.kind == 9) {
            let b = &t.body;
            if b.len() < 5 {
                continue;
            }
            let cc = cc_of(b);
            let enhanced = b[0] & 0x80 != 0;
            let pt = if enhanced { b[0] & 0x0f } else { b[1] };
            if pt == 0 {
                s.records.push((cc, b[5..].to_vec()));
            } else if nframes < 3 && b.len() <= 4096 && (pt == 1 || pt == 3) {
                nframes += 1;
                s.frames.push((cc.clone(), b[5..].to_vec()));
                if b.len() >= 8 {
                    s.frames.push((cc, b[8..].to_vec()));
                }
            }
        }
        for t in tags.iter().filter(|t| t.kind == 8 && t.body.len() >= 3) {
            if t.body[1] == 0 {
                s.aac_asc.push(t.body[2..].to_vec());
            } else if s.aac_frames.len() < 40 {
                s.aac_frames.push(t.body[2..].to_vec());
            }
        }
        s.files.push((name, tags));
    }
    for (cc, codec, ch) in [
        ("Opus", "opus", 2),
        ("Opus", "opus", 1),
        ("fLaC", "flac", 2),
        ("fLaC", "flac", 1),
        ("ac-3", "ac3", 2),
        ("ac-3", "ac3", 6),
    ] {
        let (config, packets) = source_audio(&dir, codec, ch);
        assert!(!packets.is_empty());
        s.src.push((cc, config, packets));
    }
    s
}

fn vctx_pool() -> Vec<Option<VideoContext>> {
    let c = |codec, n| {
        Some(VideoContext {
            codec,
            nal_length_size: n,
        })
    };
    vec![
        None,
        c(VideoCodec::Avc1, Some(4)),
        c(VideoCodec::Avc1, Some(2)),
        c(VideoCodec::Avc1, None),
        c(VideoCodec::Hvc1, Some(4)),
        c(VideoCodec::Hvc1, Some(1)),
        c(VideoCodec::Hvc1, Some(3)),
        c(VideoCodec::Av01, None),
    ]
}

fn actx_pool() -> Vec<ACtx> {
    vec![
        None,
        Some(None),
        Some(Some(0)),
        Some(Some(1)),
        Some(Some(2)),
        Some(Some(3)),
        Some(Some(6)),
        Some(Some(255)),
        Some(Some(256)),
    ]
}

fn amf_obj(pairs: Vec<(&str, Amf0Value)>) -> Amf0Object {
    let mut o = Amf0Object::new();
    for (k, v) in pairs {
        o.insert(k, v);
    }
    o
}

fn num(n: f64) -> Amf0Value {
    Amf0Value::Number(n)
}

/// AMF0 payloads of Metadata packets: `colorInfo` as an object / ECMA array, wrapped or not, SDR / PQ / HLG, and odd ones.
fn metadata_payloads() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for transfer in [1.0, 16.0, 18.0, 2.0, 0.0, 99.0] {
        let cc = |ecma: bool| {
            let o = amf_obj(vec![
                ("bitDepth", num(10.0)),
                ("colorPrimaries", num(9.0)),
                ("transferCharacteristics", num(transfer)),
                ("matrixCoefficients", num(9.0)),
            ]);
            if ecma {
                Amf0Value::EcmaArray(o)
            } else {
                Amf0Value::Object(o)
            }
        };
        for ecma in [false, true] {
            let info = amf_obj(vec![
                ("colorConfig", cc(ecma)),
                (
                    "hdrCll",
                    Amf0Value::Object(amf_obj(vec![
                        ("maxFall", num(400.0)),
                        ("maxCLL", num(1000.0)),
                    ])),
                ),
            ]);
            let info_v = if ecma {
                Amf0Value::EcmaArray(info.clone())
            } else {
                Amf0Value::Object(info.clone())
            };
            let s = |t: &str| Amf0Value::String(t.to_string());
            out.push(encode(&[s("colorInfo"), info_v.clone()]).unwrap());
            out.push(
                encode(&[
                    s("onMetaData"),
                    Amf0Value::Object(amf_obj(vec![("colorInfo", info_v.clone())])),
                ])
                .unwrap(),
            );
            out.push(
                encode(&[
                    s("colorInfo"),
                    Amf0Value::Object(amf_obj(vec![("colorConfig", cc(ecma))])),
                ])
                .unwrap(),
            );
            out.push(encode(&[s("other"), info_v.clone()]).unwrap());
            out.push(encode(&[info_v]).unwrap());
        }
    }
    let s = |t: &str| Amf0Value::String(t.to_string());
    out.push(encode(&[s("colorInfo"), Amf0Value::Undefined]).unwrap());
    out.push(encode(&[s("colorInfo"), Amf0Value::Null]).unwrap());
    out.push(encode(&[s("colorInfo"), Amf0Value::Object(Amf0Object::new())]).unwrap());
    out.push(encode(&[s("colorInfo"), num(1.0)]).unwrap());
    out.push(encode(&[s("colorInfo"), Amf0Value::Boolean(true)]).unwrap());
    out.push(encode(&[Amf0Value::Null]).unwrap());
    out.push(vec![]);
    out.push(vec![0x07]);
    out.push(vec![0x09]);
    out.push(vec![0x02, 0x00, 0x09, 0x63]);
    out
}

/// A random video packet body of one enhanced shape (a Metadata / Command packet, ModEx wrapped or plain).
fn video_cases(rng: &mut Rng, s: &Samples) -> Vec<Case> {
    let ctxs = vctx_pool();
    let meta = metadata_payloads();
    let mut cases: Vec<Case> = Vec::new();
    let push = |rng: &mut Rng, body: Vec<u8>, cases: &mut Vec<Case>| {
        let ctx = *rng.pick(&ctxs);
        cases.push(if rng.below(5) == 0 {
            let odd = *rng.pick(&ctxs);
            Case::VideoMsg(body, ctx, odd)
        } else {
            Case::Video(body, ctx)
        });
    };

    // 1. the real tags of every file in order, with the context of a connection (and the same as messages), unmutated
    for (_, tags) in &s.files {
        let mut ctx: Option<VideoContext> = None;
        for t in tags.iter().filter(|t| t.kind == 9) {
            cases.push(Case::Video(t.body.to_vec(), ctx));
            cases.push(Case::VideoMsg(t.body.to_vec(), ctx, ctx));
            if let Ok(VideoTag::Config { config }) = parse_video_tag(&t.body, ctx.as_ref()) {
                ctx = Some(VideoContext::from(&config));
            }
        }
    }

    // 2. every frame type x packet type with every payload kind, FourCC mostly the payload's own, ctx random
    let mut payloads: Vec<(String, Vec<u8>)> = s.records.clone();
    payloads.extend(s.frames.iter().cloned());
    payloads.push(("hvc1".into(), vec![]));
    payloads.push(("hvc1".into(), vec![0x2a]));
    for (cc, p) in &payloads {
        for ft in [0u8, 1, 2, 5, 6, 7] {
            for pt in 0u8..16 {
                let cc2 = if rng.below(3) == 0 {
                    rng.pick(&FOURCCS).to_string()
                } else {
                    cc.clone()
                };
                push(rng, ex_video(ft, pt, Some(&cc2), p).to_vec(), &mut cases);
            }
        }
    }
    // Metadata packets (packet type 4) with / without FourCC, every frame type; Command frames (frame type 5)
    for m in &meta {
        for ft in 0u8..8 {
            let cc = rng.pick(&FOURCCS).to_string();
            push(rng, ex_video(ft, 4, Some(&cc), m).to_vec(), &mut cases);
            push(rng, ex_video(ft, 4, None, m).to_vec(), &mut cases);
        }
    }
    for cmd in 0u8..4 {
        for pt in 0u8..16 {
            push(rng, ex_video(5, pt, None, &[cmd]).to_vec(), &mut cases);
            push(rng, ex_video(5, pt, None, &[]).to_vec(), &mut cases);
        }
    }
    // SequenceEnd and CodedFramesX with every FourCC
    for cc in FOURCCS.iter().chain(&["ec-3", ".mp3", "\0\0\0\0", "Opus"]) {
        for ft in [1u8, 2] {
            push(rng, ex_video(ft, 2, Some(cc), &[]).to_vec(), &mut cases);
            push(
                rng,
                ex_video(ft, 3, Some(cc), &[0, 0, 0, 1, 0x65]).to_vec(),
                &mut cases,
            );
        }
    }

    // 3. legacy: H.264 (7) and HEVC (12) and other ids, every AVC packet type
    for (cc, p) in &payloads {
        if cc != "avc1" && cc != "hvc1" {
            continue;
        }
        for id in [7u8, 12, 12, 2, 5, 13] {
            for ft in [1u8, 2, 5] {
                for apt in 0u8..4 {
                    let cts =
                        [0u8, 0, 0, 0xff, 0xff, 0xf6, 0, 0, 0x28][rng.below(3) * 3..][..3].to_vec();
                    let mut b = vec![(ft << 4) | id, apt];
                    b.extend(cts);
                    b.extend(p);
                    push(rng, b, &mut cases);
                }
            }
        }
    }

    // 4. ModEx: TimestampOffsetNano (type 0) of 1..300 data bytes, other ModEx types, nested ModEx, over random packets
    for _ in 0..600 {
        let (cc, p) = rng.pick(&payloads).clone();
        let ft = *rng.pick(&[1u8, 2, 5, 0]);
        let pt = rng.below(8) as u8;
        let n = *rng.pick(&[1usize, 2, 3, 4, 8, 254, 255, 256, 300]);
        let data = rng.bytes(n);
        let ty = *rng.pick(&[0u8, 0, 0, 1, 7, 15]);
        let wrapped = (ty << 4) | pt;
        let mut rest = cc.as_bytes().to_vec();
        rest.extend(&p);
        let body = mod_ex(0x80 | (ft << 4), &data, wrapped, &rest).to_vec();
        push(rng, body, &mut cases);
    }

    // 5. Multitrack: OneTrack / ManyTracks / ManyTracksManyCodecs, inner packet type 0..8, random tracks
    let kinds = [
        MultitrackKind::One,
        MultitrackKind::Many,
        MultitrackKind::ManyCodecs,
    ];
    for _ in 0..1500 {
        let kind = *rng.pick(&kinds);
        let inner = *rng.pick(&[0u8, 1, 1, 2, 3, 3, 4, 5, 6, 7, 8]);
        let ft = *rng.pick(&[1u8, 2, 5, 0, 3]);
        let n = if kind == MultitrackKind::One {
            1
        } else {
            1 + rng.below(4)
        };
        let first = rng.pick(&FOURCCS).to_string();
        let tracks: Vec<MtTrack> = (0..n)
            .map(|i| {
                let (cc, p) = if inner == 4 && rng.below(2) == 0 {
                    (rng.pick(&FOURCCS).to_string(), rng.pick(&meta).clone())
                } else {
                    rng.pick(&payloads).clone()
                };
                let cc = if kind == MultitrackKind::ManyCodecs {
                    cc
                } else {
                    first.clone()
                };
                let id = if rng.below(4) == 0 {
                    rng.byte()
                } else {
                    i as u8
                };
                MtTrack {
                    track_id: id,
                    cc,
                    data: p,
                }
            })
            .collect();
        let modex = if rng.below(4) == 0 {
            {
                let n = 1 + rng.below(4);
                Some(rng.bytes(n))
            }
        } else {
            None
        };
        let body = ex_video_multitrack(ft, inner, kind, &tracks, modex.as_deref()).to_vec();
        push(rng, body, &mut cases);
    }

    // 6. mutations of everything built so far (truncation, bad lengths, bad records) and random first bytes
    let base: Vec<Vec<u8>> = cases
        .iter()
        .filter_map(|c| match c {
            Case::Video(b, _) | Case::VideoMsg(b, ..) => Some(b.clone()),
            _ => None,
        })
        .collect();
    for _ in 0..12000 {
        let src = rng.pick(&base).clone();
        let mut b = mutate(rng, &src);
        if rng.below(6) == 0 && !b.is_empty() {
            b[0] = rng.byte();
            if b.len() > 1 && rng.below(2) == 0 {
                b[1] = rng.below(8) as u8;
            }
        }
        push(rng, b, &mut cases);
    }
    cases
}

fn audio_cases(rng: &mut Rng, s: &Samples) -> Vec<Case> {
    let ctxs = actx_pool();
    let mut cases: Vec<Case> = Vec::new();
    let push = |rng: &mut Rng, body: Vec<u8>, cases: &mut Vec<Case>| {
        let ctx = *rng.pick(&ctxs);
        cases.push(if rng.below(5) == 0 {
            Case::AudioMsg(body, ctx)
        } else {
            Case::Audio(body, ctx)
        });
    };
    // payload pool: (FourCC, payload)
    let mut payloads: Vec<(&str, Vec<u8>)> = Vec::new();
    for a in &s.aac_asc {
        payloads.push(("mp4a", a.clone()));
    }
    for f in s.aac_frames.iter().take(6) {
        payloads.push(("mp4a", f.clone()));
    }
    for (cc, config, packets) in &s.src {
        if let Some(c) = config {
            payloads.push((cc, c.clone()));
        }
        for p in packets.iter().take(3) {
            payloads.push((cc, p.clone()));
        }
    }
    payloads.push(("Opus", vec![]));
    payloads.push(("Opus", opus_head_family(6, 1)));
    payloads.push(("Opus", opus_head_family(3, 255)));
    payloads.push(("Opus", opus_head(1, 0)));
    payloads.push(("fLaC", flac_header(44100, 2, 16)));
    payloads.push(("fLaC", flac_header(96000, 8, 24)));
    payloads.push(("fLaC", vec![]));
    payloads.push(("ac-3", vec![]));
    payloads.push(("ac-3", ac3_frame(1, 7, 1, 10, 8)));
    payloads.push(("ec-3", vec![1, 2, 3]));
    payloads.push((".mp3", vec![1, 2, 3, 4]));
    // MultichannelConfig payloads: order, count, native flags / custom mapping
    for order in 0u8..4 {
        for count in [0u8, 1, 2, 3, 6, 8, 10, 255] {
            let mut p = vec![order, count];
            match order {
                1 => p.extend([0x0f, 0, 0x3f, 0xff][..rng.below(5)].to_vec()),
                2 => p.extend((0..count.min(12)).map(|i| i % 4)),
                _ => {}
            }
            payloads.push(("mp4a", p.clone()));
            payloads.push(("Opus", p));
        }
    }
    const ACCS: [&str; 7] = ["mp4a", "Opus", "fLaC", "ac-3", "ec-3", ".mp3", "\0\0\0\0"];

    // real tags in order, plain
    for (_, tags) in &s.files {
        for t in tags.iter().filter(|t| t.kind == 8) {
            cases.push(Case::Audio(t.body.to_vec(), None));
            cases.push(Case::AudioMsg(t.body.to_vec(), None));
        }
    }
    // every packet type x payload with the payload's own FourCC (and a random other one)
    for (cc, p) in &payloads {
        for pt in 0u8..16 {
            push(rng, ex_audio(pt, cc, p).to_vec(), &mut cases);
            let other = rng.pick(&ACCS);
            push(rng, ex_audio(pt, other, p).to_vec(), &mut cases);
        }
    }
    // the source audio packet sequences of every codec: SequenceStart, CodedFrames, MultichannelConfig, SequenceEnd
    for (cc, config, packets) in &s.src {
        if let Some(c) = config {
            for ctx in &ctxs {
                cases.push(Case::Audio(ex_audio(0, cc, c).to_vec(), *ctx));
            }
        }
        for p in packets {
            cases.push(Case::Audio(ex_audio(1, cc, p).to_vec(), None));
        }
    }
    // ModEx: wrapped packet type, TimestampOffsetNano of 1..300 bytes
    for _ in 0..400 {
        let (cc, p) = rng.pick(&payloads).clone();
        let n = *rng.pick(&[1usize, 2, 3, 4, 254, 255, 256, 300]);
        let ty = *rng.pick(&[0u8, 0, 1, 7, 15]);
        let wrapped = (ty << 4) | rng.below(8) as u8;
        let mut rest = cc.as_bytes().to_vec();
        rest.extend(&p);
        let data = rng.bytes(n);
        push(
            rng,
            mod_ex(0x90, &data, wrapped, &rest).to_vec(),
            &mut cases,
        );
    }
    // Multitrack
    let kinds = [
        MultitrackKind::One,
        MultitrackKind::Many,
        MultitrackKind::ManyCodecs,
    ];
    for _ in 0..1500 {
        let kind = *rng.pick(&kinds);
        let inner = *rng.pick(&[0u8, 1, 1, 2, 3, 4, 4, 5, 6, 7, 8]);
        let n = if kind == MultitrackKind::One {
            1
        } else {
            1 + rng.below(4)
        };
        let first = rng.pick(&ACCS).to_string();
        let tracks: Vec<MtTrack> = (0..n)
            .map(|i| {
                let (cc, p) = rng.pick(&payloads).clone();
                let cc = if kind == MultitrackKind::ManyCodecs {
                    cc.to_string()
                } else {
                    first.clone()
                };
                let id = if rng.below(4) == 0 {
                    rng.byte()
                } else {
                    i as u8
                };
                MtTrack {
                    track_id: id,
                    cc,
                    data: p,
                }
            })
            .collect();
        let modex = if rng.below(4) == 0 {
            {
                let n = 1 + rng.below(4);
                Some(rng.bytes(n))
            }
        } else {
            None
        };
        push(
            rng,
            ex_audio_multitrack(inner, kind, &tracks, modex.as_deref()).to_vec(),
            &mut cases,
        );
    }
    // legacy AAC and other sound formats
    for f in s.aac_frames.iter().take(5) {
        for pt in 0u8..4 {
            for fmt in [10u8, 2, 0, 11, 8, 15] {
                let mut b = vec![(fmt << 4) | 0x0f, pt];
                b.extend(f);
                push(rng, b, &mut cases);
            }
        }
    }
    // mutations
    let base: Vec<Vec<u8>> = cases
        .iter()
        .filter_map(|c| match c {
            Case::Audio(b, _) | Case::AudioMsg(b, _) => Some(b.clone()),
            _ => None,
        })
        .collect();
    for _ in 0..8000 {
        let src = rng.pick(&base).clone();
        let mut b = mutate(rng, &src);
        if rng.below(6) == 0 && !b.is_empty() {
            b[0] = rng.byte();
            if b.len() > 1 && rng.below(2) == 0 {
                b[1] = rng.below(8) as u8;
            }
        }
        push(rng, b, &mut cases);
    }
    cases
}

// ---- hevc / av1 / srcaudio modules ----

/// The first SPS NAL of an HEVC record.
fn record_sps(rec: &[u8]) -> Option<Vec<u8>> {
    let n = *rec.get(22)?;
    let mut pos = 23;
    for _ in 0..n {
        let t = rec.get(pos)? & 0x3f;
        let count = u16::from_be_bytes([*rec.get(pos + 1)?, *rec.get(pos + 2)?]);
        pos += 3;
        for _ in 0..count {
            let len = usize::from(u16::from_be_bytes([*rec.get(pos)?, *rec.get(pos + 1)?]));
            pos += 2;
            if t == 33 {
                return Some(rec.get(pos..pos + len)?.to_vec());
            }
            pos += len;
        }
    }
    None
}

fn random_hevc_sps(rng: &mut Rng) -> HevcSpsOpts {
    let w = 16 * (1 + rng.below(240) as u64);
    let rps = (0..rng.below(4))
        .map(|i| {
            if i == 0 || rng.below(2) == 0 {
                RpsDesc::Explicit {
                    neg: (0..rng.below(3)).map(|_| rng.below(3) as u64).collect(),
                    pos: (0..rng.below(3)).map(|_| rng.below(3) as u64).collect(),
                }
            } else {
                RpsDesc::Inter {
                    sign: rng.below(2) as u64,
                    abs_minus1: rng.below(3) as u64,
                    flags: (0..rng.below(6))
                        .map(|_| (rng.below(2) == 0, Some(rng.below(2) == 0)))
                        .collect(),
                }
            }
        })
        .collect();
    HevcSpsOpts {
        width: w,
        height: 16 * (1 + rng.below(140) as u64),
        conf: if rng.below(2) == 0 {
            Some([
                rng.below(4) as u64,
                rng.below(4) as u64,
                rng.below(4) as u64,
                rng.below(8) as u64,
            ])
        } else {
            None
        },
        chroma_format: Some(rng.below(4) as u64),
        bit_depth: Some(8 + rng.below(5) as u64),
        max_sub_layers_minus1: Some(rng.below(3) as u64),
        sub_layer_ordering_info_present: Some(rng.below(2) == 0),
        scaling_list: match rng.below(3) {
            0 => Some(ScalingList::Default),
            1 => Some(ScalingList::Data),
            _ => None,
        },
        pcm: rng.below(3) == 0,
        rps,
        long_term_lsbs: rng.below(4) as u64,
        vui: if rng.below(2) == 0 {
            Some(HevcVui {
                sar: rng.below(2) == 0,
                overscan: rng.below(2) == 0,
                transfer: [None, Some(1), Some(16), Some(18), Some(2), Some(255)][rng.below(6)],
            })
        } else {
            None
        },
    }
}

fn random_av1_seq(rng: &mut Rng) -> Av1SeqOpts {
    let mut o = Av1SeqOpts::new(16 + rng.below(4000) as u64, 16 + rng.below(2200) as u64);
    o.profile = Some(rng.below(3) as u64);
    o.reduced = rng.below(5) == 0;
    if rng.below(2) == 0 {
        o.still = Some(rng.below(2) == 0);
    }
    let n = 1 + rng.below(3);
    o.levels = Some((0..n).map(|_| rng.below(24) as u64).collect());
    o.tiers = Some((0..n).map(|_| rng.below(2) as u64).collect());
    if rng.below(2) == 0 {
        o.timing = Some(Av1Timing {
            decoder_model: rng.below(2) == 0,
            equal_picture_interval: rng.below(2) == 0,
        });
    }
    o.initial_display_delay = rng.below(3) == 0;
    o.frame_ids = rng.below(3) == 0;
    o.order_hint = if rng.below(2) == 0 {
        Some(rng.below(2) == 0)
    } else {
        None
    };
    o.force_screen_content = match rng.below(4) {
        0 => Some(ForceScreenContent::Choose),
        1 => Some(ForceScreenContent::Zero),
        2 => Some(ForceScreenContent::One),
        _ => None,
    };
    o.high_bitdepth = rng.below(2) == 0;
    o.twelve_bit = rng.below(3) == 0;
    o.mono = rng.below(4) == 0;
    if rng.below(3) != 0 {
        o.color = Some((
            rng.below(23) as u64,
            [1u64, 2, 16, 18, 14, 255][rng.below(6)],
            rng.below(15) as u64,
        ));
    }
    o
}

fn module_cases(rng: &mut Rng, s: &Samples) -> Vec<Case> {
    let mut c: Vec<Case> = Vec::new();

    // ---- hevc ----
    let mut hevc_records: Vec<Vec<u8>> = s
        .records
        .iter()
        .filter(|(cc, p)| cc == "hvc1" && p.len() > 23)
        .map(|(_, p)| p.clone())
        .collect();
    let mut spss: Vec<Vec<u8>> = hevc_records.iter().filter_map(|r| record_sps(r)).collect();
    for _ in 0..300 {
        let sps = build_hevc_sps(&random_hevc_sps(rng));
        let ro = HevcRecordOpts {
            profile_byte: Some(rng.byte()),
            compat: Some(rng.next() as u32),
            constraints: Some([rng.byte(), rng.byte(), 0, 0, rng.byte() & 0xf0, 0]),
            level: Some(rng.byte()),
        };
        hevc_records.push(hevc_record(&sps, &ro));
        spss.push(sps);
    }
    let sps_base = spss.clone();
    for sps in &sps_base {
        for _ in 0..12 {
            spss.push(mutate(rng, sps));
        }
        // every truncation length of the SPS (bad lengths)
        for l in 0..sps.len().min(120) {
            spss.push(sps[..l].to_vec());
        }
    }
    for sps in &spss {
        c.push(Case::HevcSps(sps.clone()));
    }
    let rec_base = hevc_records.clone();
    for r in &rec_base {
        for _ in 0..20 {
            hevc_records.push(mutate(rng, r));
        }
        for l in (0..r.len()).step_by(3) {
            hevc_records.push(r[..l].to_vec());
        }
    }
    for r in &hevc_records {
        c.push(Case::HevcC(r.clone()));
        if r.len() >= 13 {
            c.push(Case::HevcStr(r.clone()));
        }
    }

    // ---- av1 ----
    let mut seqs: Vec<Vec<u8>> = Vec::new();
    let mut tus: Vec<Vec<u8>> = Vec::new();
    let mut av1_records: Vec<Vec<u8>> = Vec::new();
    for (cc, p) in s.records.iter().chain(&s.frames) {
        if cc == "av01" {
            if p.len() > 4 && p[0] == 0x81 {
                av1_records.push(p.clone());
                if let Ok(o) = parse_obus(&p[4..]) {
                    for x in o.iter().filter(|x| x.obu_type == 1) {
                        seqs.push(p[4 + x.payload_start..4 + x.end].to_vec());
                    }
                }
            } else {
                tus.push(p.clone());
            }
        }
    }
    for _ in 0..400 {
        let h = build_av1_sequence_header(&random_av1_seq(rng));
        let ob = obu(1, &h);
        av1_records.push(av1_record(
            &ob,
            Some(rng.below(3) as u8),
            Some(rng.below(32) as u8),
        ));
        tus.push([obu(2, &[]), ob.clone(), obu(6, &[1, 2, 3])].concat());
        seqs.push(h);
    }
    // OBU framing variants: extension header, no size field, TD, padding, tile groups
    for _ in 0..300 {
        let mut tu = Vec::new();
        for _ in 0..1 + rng.below(5) {
            let ty = *rng.pick(&[1u8, 2, 3, 4, 5, 6, 7, 8, 15, 0, 9]);
            let n = rng.below(20);
            let payload = rng.bytes(n);
            tu.extend(obu_with(ty, &payload, rng.below(5) != 0, rng.below(3) == 0));
        }
        tus.push(tu);
    }
    let (seq_base, tu_base, rec_base) = (seqs.clone(), tus.clone(), av1_records.clone());
    for x in &seq_base {
        for _ in 0..15 {
            seqs.push(mutate(rng, x));
        }
        for l in 0..x.len() {
            seqs.push(x[..l].to_vec());
        }
    }
    for x in &tu_base {
        for _ in 0..15 {
            tus.push(mutate(rng, x));
        }
    }
    for x in &rec_base {
        for _ in 0..15 {
            av1_records.push(mutate(rng, x));
        }
    }
    for x in &seqs {
        c.push(Case::Seq(x.clone()));
    }
    for x in &tus {
        c.push(Case::Obus(x.clone()));
        c.push(Case::Strip(x.clone()));
    }
    for x in &av1_records {
        c.push(Case::Av1C(x.clone()));
    }
    for p in 0..4 {
        for l in [0u32, 1, 7, 8, 9, 10, 15, 16, 31, 99, 100] {
            for t in 0..3 {
                for d in [8u64, 10, 12, 0, 9, 100] {
                    c.push(Case::Av1Str(p, l, t, d));
                }
            }
        }
    }

    // ---- srcaudio ----
    let mut opus: Vec<Vec<u8>> = vec![
        opus_head(1, 312),
        opus_head(2, 0),
        opus_head(2, 65535),
        opus_head(3, 312),
        opus_head(0, 312),
        opus_head_family(6, 1),
        opus_head_family(8, 1),
        opus_head_family(3, 255),
        opus_head_family(2, 2),
    ];
    for (cc, config, _) in &s.src {
        if *cc == "Opus" {
            opus.extend(config.clone());
        }
    }
    let mut flac: Vec<Vec<u8>> = vec![
        flac_header(44100, 2, 16),
        flac_header(48000, 1, 24),
        flac_header(96000, 8, 24),
        flac_header(0, 2, 16),
        flac_header(1, 2, 16),
        flac_header((1 << 20) - 1, 3, 8),
    ];
    for (cc, config, _) in &s.src {
        if *cc == "fLaC" {
            flac.extend(config.clone());
        }
    }
    let mut ac3: Vec<Vec<u8>> = Vec::new();
    for fscod in 0..4u8 {
        for acmod in 0..8u8 {
            for lfeon in 0..2u8 {
                for fsc in [0u8, 20, 37, 38, 63] {
                    for bsid in [0u8, 8, 10, 11, 16, 31] {
                        ac3.push(ac3_frame(fscod, acmod, lfeon, fsc, bsid));
                    }
                }
            }
        }
    }
    for (cc, _, packets) in &s.src {
        if *cc == "ac-3" {
            ac3.extend(packets.iter().take(5).cloned());
        }
    }
    let (ob, fb, ab) = (opus.clone(), flac.clone(), ac3.clone());
    for x in &ob {
        for _ in 0..20 {
            opus.push(mutate(rng, x));
        }
        for l in 0..x.len() {
            opus.push(x[..l].to_vec());
        }
    }
    for x in &fb {
        for _ in 0..30 {
            flac.push(mutate(rng, x));
        }
        for l in (0..x.len()).step_by(2) {
            flac.push(x[..l].to_vec());
        }
    }
    for x in ab.iter().step_by(7) {
        for _ in 0..3 {
            ac3.push(mutate(rng, x));
        }
    }
    for x in &opus {
        c.push(Case::Opus(x.clone()));
    }
    for n in 0..12 {
        c.push(Case::Synth(n));
    }
    for x in &flac {
        c.push(Case::Flac(x.clone()));
    }
    for x in &ac3 {
        c.push(Case::Ac3(x.clone()));
    }
    // sameSourceAudio over the parsed configurations
    let mut cfgs: Vec<SourceAudioConfig> = Vec::new();
    for x in opus.iter().take(60) {
        cfgs.extend(parse_opus_head(x));
    }
    for n in 1..3 {
        cfgs.extend(synthesize_opus_head(n));
    }
    for x in flac.iter().take(60) {
        cfgs.extend(parse_flac_header(x));
    }
    for x in ac3.iter().step_by(40) {
        cfgs.extend(parse_ac3_frame(x));
    }
    let mut tweaked = cfgs.clone();
    for t in &mut tweaked {
        match rng.below(4) {
            0 => t.channels += 1,
            1 => t.sample_rate += 1,
            2 => t.raw = Bytes::from(vec![9u8; t.raw.len()]),
            _ => t.codec = SourceAudioCodec::Ac3,
        }
    }
    cfgs.extend(tweaked);
    for a in &cfgs {
        c.push(Case::Same(None, a.clone()));
        for _ in 0..6 {
            let b = rng.pick(&cfgs);
            c.push(Case::Same(Some(a.clone()), b.clone()));
        }
        c.push(Case::Same(Some(a.clone()), a.clone()));
    }
    c
}

/// Every module of this milestone's parsers against Node, seeded.
const SEED: u64 = 0x5eed_0003;

#[test]
fn ertmp_flv_hevc_av1_srcaudio_parsers_equal_node() {
    let s = samples();
    let mut report = Report::default();
    let mut rng = Rng(SEED);
    let video = video_cases(&mut rng, &s);
    report.compare(&video);
    let audio = audio_cases(&mut rng, &s);
    report.compare(&audio);
    let modules = module_cases(&mut rng, &s);
    report.compare(&modules);
    // coverage: the fuzz reaches every outcome
    let seen = |k: &str| report.seen.get(k).copied().unwrap_or(0);
    report.finish(SEED);
    for k in [
        "flv: config",
        "flv: frame",
        "flv: ignore",
        "flv: source_config",
        "flv: error malformed_tag",
        "flv: error unsupported_video_codec",
        "flv: error unsupported_audio_codec",
        "flv: error unsupported_packet_type",
        "flv: error hdr_unsupported",
        "hevc: error malformed_tag",
        "av1: error malformed_tag",
        "srcaudio: error malformed_tag",
    ] {
        assert!(seen(k) > 20, "{k}: only {} cases", seen(k));
    }
}
