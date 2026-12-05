//! RO (M3-T2): `src/media/pipeline.rs` with the multitrack / HEVC / AV1 paths against the Node engine
//! (`$NODE_ENGINE_DIR/dist/media/pipeline.js` `createMediaPipeline`, built from the unchanged v0.1.0 sources), created without
//! the `transcode` dependency. Same pattern as `tests/pipeline_node.rs`: one `node` subprocess runs every case, the full ordered
//! event list of the Rust pipeline must equal Node's, with all payload bytes (sha256 of every init / part).
//!
//! Compared in order: `init`, `segmentStart`, `part`, `hint`, `segmentEnd`, `end`, `ready`, `fail`, `limitExceeded` and the log
//! lines (`ts` removed) as in `pipeline_node.rs`; the events of an extra rendition carry its id in `r` and the factory call is an
//! `addRendition` event (role, track). Both sides use the fixed clock `now = 1_700_000_000_000` and an `addRendition` factory
//! that records ("1", "2", ... in creation order); a call that throws is an event `throw`.
//!
//! Inputs, each run with two `hls` sets (`HLS` of `test/helpers/media.ts`, and `partTargetMs` 1000 / `segmentTargetMs` 4000):
//!  - every `hevc_*` (hvc1) and `av1_*` (av01) fixture of `$NODE_ENGINE_DIR/test/fixtures`, raw (the HDR ones fail on both sides:
//!    `codec-config.test.ts:139`) and combined with real AAC (`codec-config.test.ts:385,400`);
//!  - the metadata packet with a truncated colorInfo (`codec-config.test.ts:190`) and the stream of `ertmp-parse.test.ts:269`;
//!  - multitrack sequences from three FFmpeg encodes (A 640x360 with B-frames, B 320x180, C 320x180 with shifted keyframes), see
//!    `cases_multitrack`: held frames up to and beyond MAX_HELD_FRAMES (1000), a backlog beyond `maxSegmentDurationSec`, a secondary
//!    track whose 32-bit timestamp wraps, a decreasing DTS (removal), a misaligned track (removal), late tracks, an unsupported
//!    codec track, ManyTracksManyCodecs with an HEVC secondary track;
//!  - `RANDOM_CASES` randomly perturbed multitrack streams from a fixed seed (`M3_PARITY_SEED` overrides it): secondary frames
//!    sent earlier or later than their timestamp (holds, late frames), dropped and duplicated frames.
//!
//! The test prints the seed, the number of cases, runs and events compared.

mod helpers;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use bytes::Bytes;
use helpers::codec_vectors::{
    MtTrack, MultitrackKind, ex_audio, ex_video, ex_video_multitrack, fixture, si24,
};
use helpers::media::{FlvTag, ffmpeg_flv, hls, read_flv, scratch_dir};
use helpers::multitrack::{
    EncodeOptions, Msg, Source, StreamOptions, VideoTrackOpts, build_stream, encode_track,
    load_source,
};
use helpers::node::{node_dir, run_node};
use neolab_media_engine::config::HlsConfig;
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::pipeline::{InitInfo, PipelineDeps, create_media_pipeline};
use neolab_media_engine::media::rendition::{
    PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart, RenditionFactory,
    RenditionOutput, RenditionSpec,
};
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value, encode};
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink, SinkControl};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const NOW: i64 = 1_700_000_000_000;
const DEFAULT_SEED: u64 = 0x4d33_5432;
const RANDOM_CASES: usize = 40;

const NODE_SCRIPT: &str = r#"
const { createMediaPipeline } = await import(dir + "/dist/media/pipeline.js");
const { createLogger } = await import(dir + "/dist/log/index.js");
const { createHash } = await import("node:crypto");
const sha = (b) => createHash("sha256").update(b).digest("hex");
const runs = [];
for (const c of input.cases) {
  const tags = c.tags.map(([kind, ts, hex]) => [kind, ts, Buffer.from(hex, "hex")]);
  for (const hls of input.hls) {
    const events = [];
    const mk = (r) => {
      const push = (o) => events.push(r === undefined ? o : { ...o, r });
      return {
        init: (version, bytes, info) => push({ e: "init", version, sha256: sha(bytes), info }),
        segmentStart: (s) => push({ e: "segmentStart", ...s }),
        part: (p) => push({ e: "part", msn: p.msn, index: p.index, durationSec: String(p.durationSec), independent: p.independent, sha256: sha(p.bytes), ...(p.gap ? { gap: true } : {}) }),
        hint: (n) => push({ e: "hint", ...n }),
        segmentEnd: (s) => push({ e: "segmentEnd", msn: s.msn, durationSec: String(s.durationSec), frameRate: String(s.frameRate), ...(s.gap ? { gap: true } : {}) }),
        end: () => push({ e: "end" }),
      };
    };
    let n = 0;
    const addRendition = (spec) => {
      const r = String(++n);
      events.push({ e: "addRendition", role: spec.role, ...(spec.track === undefined ? {} : { track: spec.track }), ...(spec.targetBitrate === undefined ? {} : { targetBitrate: spec.targetBitrate }) });
      return { id: r, ...mk(r) };
    };
    const ctl = {
      ready: () => events.push({ e: "ready" }),
      fail: (detail) => events.push({ e: "fail", detail }),
      limitExceeded: (detail) => events.push({ e: "limitExceeded", detail }),
    };
    const logger = createLogger((l) => {
      const line = JSON.parse(l);
      delete line.ts;
      events.push({ e: "log", line });
    });
    const sink = createMediaPipeline({ hls, logger, output: mk(undefined), addRendition, now: () => input.now }, ctl);
    for (const [kind, ts, body] of tags) {
      try {
        if (kind === 9) sink.onVideo(ts, body);
        else sink.onAudio(ts, body);
      } catch (e) {
        events.push({ e: "throw" });
      }
    }
    sink.close("unpublished");
    runs.push(events);
  }
}
process.stdout.write(JSON.stringify(runs));
"#;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

/// JS `String(number)` for the values the pipeline produces (plain decimal range).
fn js_number(x: f64) -> String {
    assert!(x == 0.0 || (x.abs() >= 1e-6 && x.abs() < 1e21), "{x}");
    format!("{x}")
}

fn hls_json(h: &HlsConfig) -> Value {
    json!({
        "partTargetMs": h.part_target_ms, "segmentTargetMs": h.segment_target_ms,
        "maxSegmentDurationSec": h.max_segment_duration_sec, "extraWindowSegments": h.extra_window_segments,
        "retentionMs": h.retention_ms,
    })
}

fn hls_sets() -> Vec<HlsConfig> {
    let alt = HlsConfig {
        part_target_ms: 1000,
        segment_target_ms: 4000,
        ..hls()
    };
    vec![hls(), alt]
}

// ---------------------------------------------------------------- the Rust recorder

type Events = Rc<RefCell<Vec<Value>>>;

/// A pipeline output (`r` None) or the output of an extra rendition (`r` its id): every call is an event in the shared list.
struct Out {
    r: Option<String>,
    ev: Events,
}

impl Out {
    fn push(&self, mut v: Value) {
        if let Some(r) = &self.r {
            v["r"] = json!(r);
        }
        self.ev.borrow_mut().push(v);
    }
}

impl PipelineOutput for Out {
    fn init(&self, version: u32, bytes: Bytes, info: InitInfo) {
        self.push(json!({
            "e": "init", "version": version, "sha256": sha(&bytes),
            "info": { "codecs": info.codecs, "width": info.width, "height": info.height,
                      "channels": info.channels, "sampleRate": info.sample_rate },
        }));
    }
    fn segment_start(&self, s: PipelineSegmentStart) {
        let mut v = json!({
            "e": "segmentStart", "msn": s.msn, "initVersion": s.init_version,
            "discontinuity": s.discontinuity, "programDateTime": s.program_date_time,
        });
        if let Some(d) = s.disc_before {
            v["discBefore"] = json!(d);
        }
        self.push(v);
    }
    fn part(&self, p: PipelinePart) {
        let mut v = json!({
            "e": "part", "msn": p.msn, "index": p.index, "durationSec": js_number(p.duration_sec),
            "independent": p.independent, "sha256": sha(&p.bytes),
        });
        if p.gap {
            v["gap"] = json!(true);
        }
        self.push(v);
    }
    fn hint(&self, h: Hint) {
        self.push(json!({ "e": "hint", "msn": h.msn, "index": h.index }));
    }
    fn segment_end(&self, s: PipelineSegmentEnd) {
        let mut v = json!({
            "e": "segmentEnd", "msn": s.msn, "durationSec": js_number(s.duration_sec),
            "frameRate": js_number(s.frame_rate),
        });
        if s.gap {
            v["gap"] = json!(true);
        }
        self.push(v);
    }
    fn end(&self) {
        self.push(json!({ "e": "end" }));
    }
}

impl RenditionOutput for Out {
    fn id(&self) -> String {
        self.r.clone().unwrap()
    }
}

fn run_rust(msgs: &[Msg], h: &HlsConfig) -> Vec<Value> {
    let ev: Events = Rc::default();
    let n = Rc::new(Cell::new(0u32));
    let factory: RenditionFactory = {
        let (ev, n) = (ev.clone(), n.clone());
        Rc::new(move |spec: RenditionSpec| {
            n.set(n.get() + 1);
            let mut v = json!({ "e": "addRendition", "role": spec.role.as_str() });
            if let Some(t) = spec.track {
                v["track"] = json!(t);
            }
            if let Some(b) = spec.target_bitrate {
                v["targetBitrate"] = json!(b);
            }
            ev.borrow_mut().push(v);
            Rc::new(Out {
                r: Some(n.get().to_string()),
                ev: ev.clone(),
            }) as Rc<dyn RenditionOutput>
        })
    };
    let ctl = {
        let (a, b, c) = (ev.clone(), ev.clone(), ev.clone());
        SinkControl::new(
            move || a.borrow_mut().push(json!({ "e": "ready" })),
            move |d| b.borrow_mut().push(json!({ "e": "fail", "detail": d })),
            move |d| {
                c.borrow_mut()
                    .push(json!({ "e": "limitExceeded", "detail": d }))
            },
        )
    };
    let logger = {
        let ev = ev.clone();
        create_logger(
            Some(Rc::new(move |l: &str| {
                let mut line: Value = serde_json::from_str(l).unwrap();
                line.as_object_mut().unwrap().remove("ts");
                ev.borrow_mut().push(json!({ "e": "log", "line": line }));
            })),
            None,
            None,
        )
    };
    let sink = create_media_pipeline(
        PipelineDeps {
            hls: h.clone(),
            logger,
            output: Rc::new(Out {
                r: None,
                ev: ev.clone(),
            }),
            add_rendition: Some(factory),
            transcode: None,
            now: Some(Rc::new(|| NOW)),
            timestamp_tolerance_ms: None,
            timestamp_jump_ms: None,
        },
        ctl,
    );
    for m in msgs {
        let r = if m.kind == 9 {
            sink.on_video(m.ts, m.body.clone())
        } else {
            sink.on_audio(m.ts, m.body.clone())
        };
        if r.is_err() {
            ev.borrow_mut().push(json!({ "e": "throw" }));
        }
    }
    sink.close(CloseReason::Unpublished);
    ev.borrow().clone()
}

// ---------------------------------------------------------------- the inputs

struct Case {
    name: String,
    msgs: Vec<Msg>,
}

fn msg(kind: u8, ts: u32, body: &Bytes) -> Msg {
    Msg {
        kind,
        ts,
        body: body.clone(),
    }
}

fn from_flv(tags: Vec<FlvTag>) -> Vec<Msg> {
    tags.into_iter()
        .filter(|t| t.kind == 8 || t.kind == 9)
        .map(|t| Msg {
            kind: t.kind,
            ts: t.ts,
            body: t.body,
        })
        .collect()
}

fn fixtures_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(node_dir()).join("test/fixtures")
}

fn cases_fixtures(cases: &mut Vec<Case>) {
    let dir = scratch_dir("m3t2-parity");
    // codec-config.test.ts:380 (the AAC of the run() helper of lines 385 / 400)
    ffmpeg_flv(&dir.join("aac.flv"), "64x64", "10", 44100, 2, 10, Some(2));
    let aac: Vec<FlvTag> = read_flv(&dir.join("aac.flv"))
        .into_iter()
        .filter(|t| t.kind == 8)
        .collect();
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| (n.starts_with("hevc_") || n.starts_with("av1_")) && n.ends_with(".flv"))
        .map(|n| n.trim_end_matches(".flv").to_string())
        .collect();
    names.sort();
    assert!(names.len() >= 15, "{names:?}");
    for n in &names {
        let f = fixture(n);
        // codec-config.test.ts:139: the video tags of the fixture, in file order (HDR: fail)
        cases.push(Case {
            name: format!("fixture {n}: video tags"),
            msgs: f
                .video
                .iter()
                .map(|t| Msg {
                    kind: 9,
                    ts: t.ts,
                    body: t.body.clone(),
                })
                .collect(),
        });
        cases.push(Case {
            name: format!("fixture {n}: file order"),
            msgs: from_flv(read_flv(&fixtures_dir().join(format!("{n}.flv")))),
        });
        // codec-config.test.ts:385 / 400: AAC config, the video, 40 AAC frames
        let mut combo = vec![msg(8, 0, &aac[0].body)];
        for (i, t) in f.video.iter().enumerate() {
            combo.push(msg(9, if i == 0 { 0 } else { i as u32 * 600 }, &t.body));
        }
        for (i, t) in aac[1..40].iter().enumerate() {
            combo.push(msg(8, i as u32 * 23, &t.body));
        }
        cases.push(Case {
            name: format!("fixture {n} + AAC"),
            msgs: combo,
        });
    }
}

fn number(o: &mut Amf0Object, k: &str, v: f64) {
    o.insert(k, Amf0Value::Number(v));
}

/// `colorInfo(transfer)` of `codec-config.test.ts:150`.
fn color_info(transfer: f64) -> Amf0Object {
    let mut cc = Amf0Object::new();
    number(&mut cc, "bitDepth", 10.0);
    number(&mut cc, "colorPrimaries", 9.0);
    number(&mut cc, "transferCharacteristics", transfer);
    number(&mut cc, "matrixCoefficients", 9.0);
    let mut o = Amf0Object::new();
    o.insert("colorConfig", Amf0Value::Object(cc));
    let mut cll = Amf0Object::new();
    number(&mut cll, "maxFall", 400.0);
    number(&mut cll, "maxCLL", 1000.0);
    o.insert("hdrCll", Amf0Value::Object(cll));
    o
}

fn cases_codec_vectors(cases: &mut Vec<Case>) {
    let hevc = fixture("hevc_8_1080p");
    let hvc_c = hevc.video[0].body.slice(5..);
    let hevc_nals = hevc.video[1].body.slice(5..); // CodedFrameX: no composition time
    let meta = |transfer: f64| {
        encode(&[
            Amf0Value::String("colorInfo".into()),
            Amf0Value::Object(color_info(transfer)),
        ])
        .unwrap()
    };
    // codec-config.test.ts:190: a truncated metadata packet fails the connection (malformed_tag)
    let good = meta(1.0);
    cases.push(Case {
        name: "metadata: truncated colorInfo (codec-config.test.ts:190)".into(),
        msgs: vec![Msg {
            kind: 9,
            ts: 0,
            body: ex_video(0, 4, Some("hvc1"), &good[..10]),
        }],
    });
    // the metadata packet in front of / inside a stream: SDR ignored, HDR fails
    for (label, transfer) in [("SDR", 1.0), ("PQ", 16.0), ("HLG", 18.0)] {
        cases.push(Case {
            name: format!("metadata: {label} colorInfo inside an HEVC stream"),
            msgs: vec![
                Msg {
                    kind: 9,
                    ts: 0,
                    body: ex_video(1, 0, Some("hvc1"), &hvc_c),
                },
                Msg {
                    kind: 9,
                    ts: 0,
                    body: ex_video(0, 4, Some("hvc1"), &meta(transfer)),
                },
                Msg {
                    kind: 9,
                    ts: 0,
                    body: ex_video(1, 3, Some("hvc1"), &hevc_nals),
                },
            ],
        });
    }
    // ertmp-parse.test.ts:269: enhanced and legacy paths mix
    cases.push(Case {
        name: "enhanced hvc1 video + enhanced mp4a audio (ertmp-parse.test.ts:269)".into(),
        msgs: vec![
            Msg {
                kind: 8,
                ts: 0,
                body: ex_audio(0, "mp4a", &[0x12, 0x10]),
            },
            Msg {
                kind: 9,
                ts: 0,
                body: ex_video(1, 0, Some("hvc1"), &hvc_c),
            },
            Msg {
                kind: 9,
                ts: 0,
                body: Bytes::from_static(&[0x80 | (5 << 4) | 1, 0]), // Command frame: ignored
            },
            Msg {
                kind: 9,
                ts: 0,
                body: ex_video(
                    0,
                    4,
                    Some("hvc1"),
                    &encode(&[
                        Amf0Value::String("colorInfo".into()),
                        Amf0Value::Object(Amf0Object::new()),
                    ])
                    .unwrap(),
                ), // Metadata: ignored
            },
            Msg {
                kind: 9,
                ts: 0,
                body: ex_video(1, 1, Some("hvc1"), &[&si24(0)[..], &hevc_nals[..]].concat()),
            },
            Msg {
                kind: 8,
                ts: 10,
                body: ex_audio(2, "mp4a", &[]), // SequenceEnd of the audio: ignored
            },
            Msg {
                kind: 8,
                ts: 10,
                body: ex_audio(1, "mp4a", &[0x21, 0x00]),
            },
            Msg {
                kind: 9,
                ts: 600,
                body: ex_video(2, 3, Some("hvc1"), &hevc_nals),
            },
        ],
    });
}

/// The two FFmpeg encodes of one synthetic source with equal keyframe times (A with B-frames) and the one with shifted keyframes.
struct Enc {
    a: Source,
    b: Source,
    c: Source,
    delay: i32,
}

fn encodes() -> Enc {
    let dir = scratch_dir("m3t2-parity-mt");
    let e = |name: &str, size, bf, keys, freq, channels| {
        encode_track(
            &dir.join(name),
            &EncodeOptions {
                size,
                bf,
                keys,
                freq,
                channels,
            },
        );
        load_source(&dir.join(name))
    };
    let a = e("A.flv", "640x360", 2, None, 440, 2);
    let b = e("B.flv", "320x180", 0, None, 880, 1);
    let c = e(
        "C.flv",
        "320x180",
        0,
        Some("0,1.48,2.48,3.48,4.48,5.48"),
        880,
        1,
    );
    let delay = a.frames[0].cts;
    Enc { a, b, c, delay }
}

/// `(logical ms, message)` lists.
type Timed = Vec<(i64, Msg)>;

const WRAP_BASE: u64 = (1u64 << 32) - 2000;

/// `(logical ms, message)`: the logical time orders the merge of separately built streams (`ts_base` undone).
fn timed(msgs: Vec<Msg>, base: u64) -> Vec<(i64, Msg)> {
    msgs.into_iter()
        .map(|m| {
            let ms = i64::from(m.ts.wrapping_sub(base as u32));
            (ms, m)
        })
        .collect()
}

/// Stable merge by logical time, `first` before `second` at equal times.
fn merge(first: Vec<(i64, Msg)>, second: Vec<(i64, Msg)>) -> Vec<(i64, Msg)> {
    let mut all: Vec<(i64, u8, usize, Msg)> = Vec::new();
    for (i, (t, m)) in first.into_iter().enumerate() {
        all.push((t, 0, i, m));
    }
    for (i, (t, m)) in second.into_iter().enumerate() {
        all.push((t, 1, i, m));
    }
    all.sort_by_key(|x| (x.0, x.1, x.2));
    all.into_iter().map(|x| (x.0, x.3)).collect()
}

fn plain(v: Vec<(i64, Msg)>) -> Vec<Msg> {
    v.into_iter().map(|x| x.1).collect()
}

/// The multitrack message of one video frame of track `id` (OneTrack, avc1).
fn one_frame(id: u8, key: bool, cts: i32, nals: &Bytes) -> Bytes {
    let mut d = si24(cts).to_vec();
    d.extend_from_slice(nals);
    ex_video_multitrack(
        if key { 1 } else { 2 },
        1,
        MultitrackKind::One,
        &[MtTrack {
            track_id: id,
            cc: "avc1".into(),
            data: d,
        }],
        None,
    )
}

fn cases_multitrack(cases: &mut Vec<Case>) -> (Enc, Timed, Timed) {
    let en = encodes();
    let (a, b, c, delay) = (&en.a, &en.b, &en.c, en.delay);
    let one = MultitrackKind::One;
    let mut add = |name: &str, msgs: Vec<Msg>| {
        cases.push(Case {
            name: format!("multitrack: {name}"),
            msgs,
        });
    };

    // ---- single streams through build_stream
    let st = |kind, video: Vec<VideoTrackOpts>, audio, tweak: &dyn Fn(&mut StreamOptions)| {
        let mut o = StreamOptions::new(kind, video, audio);
        tweak(&mut o);
        build_stream(&o)
    };
    let nt = |_: &mut StreamOptions| {};
    for kind in [
        MultitrackKind::One,
        MultitrackKind::Many,
        MultitrackKind::ManyCodecs,
    ] {
        add(
            &format!("{} two tracks (A, B)", kind.name()),
            st(
                kind,
                vec![
                    VideoTrackOpts::new(0, a),
                    VideoTrackOpts::new(1, b).cts(delay),
                ],
                vec![(0, a), (1, b)],
                &nt,
            ),
        );
        add(
            &format!("{} three tracks (A, B, B)", kind.name()),
            st(
                kind,
                vec![
                    VideoTrackOpts::new(0, a),
                    VideoTrackOpts::new(1, b).cts(delay),
                    VideoTrackOpts::new(2, b).cts(delay),
                ],
                vec![(0, a)],
                &nt,
            ),
        );
        add(
            &format!("{} B-frame encode as secondary (B, A)", kind.name()),
            st(
                kind,
                vec![
                    VideoTrackOpts::new(0, b).cts(delay),
                    VideoTrackOpts::new(1, a),
                ],
                vec![(0, b)],
                &nt,
            ),
        );
        add(
            &format!("{} only track 1 (no track 0)", kind.name()),
            st(
                kind,
                vec![VideoTrackOpts::new(1, b).cts(delay)],
                vec![(0, a)],
                &nt,
            ),
        );
        add(
            &format!("{} single track (A), 30 frames", kind.name()),
            st(kind, vec![VideoTrackOpts::new(0, a)], vec![(0, a)], &|o| {
                o.frames = Some(30)
            }),
        );
    }
    add(
        "one: secondary frame before the primary's of the same timestamp",
        st(
            one,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, b).cts(delay),
            ],
            vec![(0, a)],
            &|o| o.second_first = true,
        ),
    );
    add(
        "one: both tracks' timestamps wrap at 2^32",
        st(
            one,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, b).cts(delay),
            ],
            vec![(0, a)],
            &|o| o.ts_base = WRAP_BASE,
        ),
    );
    add(
        "many: both tracks' timestamps wrap at 2^32",
        st(
            MultitrackKind::Many,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, b).cts(delay),
            ],
            vec![(0, a), (1, b)],
            &|o| o.ts_base = WRAP_BASE,
        ),
    );
    add(
        "one: decreasing DTS on track 1 (frame 60, -100 ms)",
        st(
            one,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, b)
                    .cts(delay)
                    .ts_override(60, 60 * 40 - 100),
            ],
            vec![(0, a)],
            &nt,
        ),
    );
    add(
        "one: decreasing DTS on track 1 (frame 3, -1 ms)",
        st(
            one,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, b)
                    .cts(delay)
                    .ts_override(3, 3 * 40 - 41),
            ],
            vec![(0, a)],
            &nt,
        ),
    );
    add(
        "one: equal DTS twice on track 1 (not removed)",
        st(
            one,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, b)
                    .cts(delay)
                    .ts_override(61, 60 * 40),
            ],
            vec![(0, a)],
            &nt,
        ),
    );
    add(
        "one: misaligned track 2 (C, shifted keyframes)",
        st(
            one,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, b).cts(delay),
                VideoTrackOpts::new(2, c).cts(delay),
            ],
            vec![(0, a), (1, b)],
            &nt,
        ),
    );
    add(
        "one: misaligned track 1 (C) and aligned track 2 (B)",
        st(
            one,
            vec![
                VideoTrackOpts::new(0, a),
                VideoTrackOpts::new(1, c).cts(delay),
                VideoTrackOpts::new(2, b).cts(delay),
            ],
            vec![(0, a)],
            &nt,
        ),
    );
    add(
        "one: primary C, secondary B (the primary's keyframes are the shifted ones)",
        st(
            one,
            vec![VideoTrackOpts::new(0, c), VideoTrackOpts::new(1, b)],
            vec![(0, c)],
            &nt,
        ),
    );

    // ---- separately built primary and secondary streams, merged by logical time
    let p_one = st(one, vec![VideoTrackOpts::new(0, a)], vec![(0, a)], &nt);
    let s_one = st(one, vec![VideoTrackOpts::new(1, b).cts(delay)], vec![], &nt);
    let s2_one = st(one, vec![VideoTrackOpts::new(2, b).cts(delay)], vec![], &nt);
    let p = timed(p_one.clone(), 0);
    let s = timed(s_one.clone(), 0);
    add(
        "merged: primary + track 1 (reference)",
        plain(merge(p.clone(), s.clone())),
    );
    // the secondary's frames only (its configuration at 0, nothing before ts 2000 / 3000)
    let late = |from: i64, cfg_at: Option<i64>| -> Vec<(i64, Msg)> {
        let mut out = Vec::new();
        for (i, (t, m)) in s.iter().enumerate() {
            if i == 0 {
                // the first message of the secondary stream is its configuration
                out.push((cfg_at.unwrap_or(0), m.clone()));
            } else if *t >= from {
                out.push((*t, m.clone()));
            }
        }
        out.sort_by_key(|x| x.0);
        out
    };
    add(
        "late track: configuration and frames from 2000 ms (keyframe)",
        plain(merge(p.clone(), late(2000, Some(2000)))),
    );
    add(
        "late track: configuration at 0, frames from 3000 ms (keyframe)",
        plain(merge(p.clone(), late(3000, None))),
    );
    add(
        "late track: frames from 0, the configuration only at 1500 ms (earlier frames ignored)",
        plain(merge(p.clone(), {
            let mut v = late(0, Some(1500));
            v.sort_by_key(|x| x.0);
            v
        })),
    );
    add(
        "late track: frames from 2040 ms (not a keyframe first)",
        plain(merge(p.clone(), late(2040, None))),
    );
    add(
        "late track 2 after track 1 was removed",
        plain(merge(
            merge(
                p.clone(),
                timed(
                    st(
                        one,
                        vec![
                            VideoTrackOpts::new(1, b)
                                .cts(delay)
                                .ts_override(30, 30 * 40 - 100),
                        ],
                        vec![],
                        &nt,
                    ),
                    0,
                ),
            ),
            timed(s2_one.clone(), 0)
                .into_iter()
                .filter(|(t, m)| *t >= 3000 || m.ts == 0)
                .collect(),
        )),
    );
    // only the secondary's timestamps wrap (it is 2000 ms behind the primary at its first frame)
    let s_wrap = timed(
        st(
            one,
            vec![VideoTrackOpts::new(1, b).cts(delay)],
            vec![],
            &|o| o.ts_base = WRAP_BASE,
        ),
        WRAP_BASE,
    );
    add(
        "secondary timestamps wrap at 2^32 (primary does not)",
        plain(merge(p.clone(), s_wrap)),
    );
    let p_wrap = timed(
        st(one, vec![VideoTrackOpts::new(0, a)], vec![(0, a)], &|o| {
            o.ts_base = WRAP_BASE
        }),
        WRAP_BASE,
    );
    add(
        "primary timestamps wrap at 2^32 (secondary does not)",
        plain(merge(p_wrap, s.clone())),
    );

    // ---- held frames: N secondary frames (5 ms apart, keyframe every 1000 ms) arrive before the primary's first frame
    let key_nals = b.frames.iter().find(|f| f.key).unwrap().nals.clone();
    let inter_nals = b.frames.iter().find(|f| !f.key).unwrap().nals.clone();
    let cfg_msgs: Vec<Msg> = p_one[..2].to_vec();
    assert!(cfg_msgs.iter().all(|m| m.ts == 0));
    let held = |n: usize, spacing: u32, key_every: usize| -> Vec<Msg> {
        let mut v = cfg_msgs.clone();
        v.push(s_one[0].clone()); // track 1's configuration
        for i in 0..n {
            let key = i % key_every == 0;
            v.push(Msg {
                kind: 9,
                ts: i as u32 * spacing,
                body: one_frame(1, key, delay, if key { &key_nals } else { &inter_nals }),
            });
        }
        v.extend(p_one[2..].iter().cloned());
        v
    };
    for n in [1usize, 999, 1000, 1001, 1002, 1500] {
        add(
            &format!(
                "{n} secondary frames held before the primary's first (5 ms apart): MAX_HELD_FRAMES is 1000"
            ),
            held(n, 5, 200),
        );
    }
    add(
        "121 secondary frames held (100 ms apart, 12.0 s: not beyond maxSegmentDurationSec)",
        held(121, 100, 10),
    );
    add(
        "122 secondary frames held (100 ms apart, 12.1 s: backlog)",
        held(122, 100, 10),
    );
    // held after the primary has started: the secondary runs ahead by 5 s, then by more than MAX_HELD_FRAMES
    for n in [1000usize, 1001] {
        let mut v = cfg_msgs.clone();
        v.push(s_one[0].clone());
        // the primary's first 25 frames (1 s), then n secondary frames with ts from 1000 ms at 4 ms spacing, then the rest
        let (head, tail): (Vec<_>, Vec<_>) = p_one[2..].iter().cloned().partition(|m| m.ts < 1000);
        v.extend(head);
        for i in 0..n {
            let key = i % 250 == 0; // every 1000 ms: the keyframes of the primary
            v.push(Msg {
                kind: 9,
                ts: 1000 + i as u32 * 4,
                body: one_frame(1, key, delay, if key { &key_nals } else { &inter_nals }),
            });
        }
        v.extend(tail);
        add(
            &format!(
                "{n} secondary frames (4 ms apart) sent 1 s into the stream, ahead of the primary"
            ),
            v,
        );
    }

    // ---- an unsupported codec in a secondary track (removed) and a configuration change in one
    {
        let mut v = plain(merge(p.clone(), s.clone()));
        let at = v.len() / 2;
        v.insert(
            at,
            Msg {
                kind: 9,
                ts: 2000,
                body: ex_video_multitrack(
                    1,
                    1,
                    MultitrackKind::ManyCodecs,
                    &[MtTrack {
                        track_id: 4,
                        cc: "vp09".into(),
                        data: vec![0; 8],
                    }],
                    None,
                ),
            },
        );
        add(
            "unsupported codec (vp09) in track 4 in the middle of the stream",
            v,
        );
        let mut v = plain(merge(p.clone(), s.clone()));
        let at = v.len() / 3;
        v.insert(
            at,
            Msg {
                kind: 9,
                ts: v[at].ts,
                body: s_one[0].body.clone(),
            },
        );
        add("track 1's identical configuration re-sent", v);
        let mut v = plain(merge(p.clone(), s.clone()));
        let at = v.len() / 3;
        let ts = v[at].ts;
        let cfg = vec![MtTrack {
            track_id: 1,
            cc: "avc1".into(),
            data: c.avc_c.to_vec(),
        }];
        v.insert(
            at,
            Msg {
                kind: 9,
                ts,
                body: ex_video_multitrack(1, 0, one, &cfg, None),
            },
        );
        add("track 1's configuration changed (C's) mid-stream", v);
    }

    // ---- ManyTracksManyCodecs with an HEVC secondary track
    let hevc = fixture("hevc_8_1080p");
    let hvc_c = hevc.video[0].body.slice(5..);
    let h_key = hevc.video[1].body.slice(5..);
    let h_inter = hevc.video[2].body.slice(5..);
    let many_codecs =
        |hevc_every: usize, hevc_cts: i32, skip_hevc_from: Option<usize>| -> Vec<Msg> {
            let mut out: Vec<(i64, Msg)> = Vec::new();
            // audio of the primary stream (kind 8: the configuration and the frames)
            let audio: Vec<(i64, Msg)> =
                timed(p_one.iter().filter(|m| m.kind == 8).cloned().collect(), 0);
            out.push((
                0,
                Msg {
                    kind: 9,
                    ts: 0,
                    body: ex_video_multitrack(
                        1,
                        0,
                        MultitrackKind::ManyCodecs,
                        &[
                            MtTrack {
                                track_id: 0,
                                cc: "avc1".into(),
                                data: a.avc_c.to_vec(),
                            },
                            MtTrack {
                                track_id: 1,
                                cc: "hvc1".into(),
                                data: hvc_c.to_vec(),
                            },
                        ],
                        None,
                    ),
                },
            ));
            for (i, f) in a.frames.iter().enumerate() {
                let key = f.key;
                let mut d0 = si24(f.cts).to_vec();
                d0.extend_from_slice(&f.nals);
                let mut tracks = vec![MtTrack {
                    track_id: 0,
                    cc: "avc1".into(),
                    data: d0,
                }];
                if skip_hevc_from.is_none_or(|k| i < k) {
                    let mut d1 = si24(hevc_cts).to_vec();
                    d1.extend_from_slice(if key || i % hevc_every == 0 {
                        &h_key
                    } else {
                        &h_inter
                    });
                    tracks.push(MtTrack {
                        track_id: 1,
                        cc: "hvc1".into(),
                        data: d1,
                    });
                }
                out.push((
                    f.dts,
                    Msg {
                        kind: 9,
                        ts: f.dts as u32,
                        body: ex_video_multitrack(
                            if key { 1 } else { 2 },
                            1,
                            MultitrackKind::ManyCodecs,
                            &tracks,
                            None,
                        ),
                    },
                ));
            }
            out.sort_by_key(|x| x.0); // the configuration (0) stays first: stable
            plain(merge(out, audio))
        };
    add(
        "ManyTracksManyCodecs: avc1 primary + hvc1 secondary (equal keyframes)",
        many_codecs(1000, delay, None),
    );
    add(
        "ManyTracksManyCodecs: avc1 primary + hvc1 secondary (same composition time as the primary)",
        many_codecs(1000, 0, None),
    );
    add(
        "ManyTracksManyCodecs: hvc1 secondary stops after frame 60",
        many_codecs(1000, delay, Some(60)),
    );
    add(
        "ManyTracksManyCodecs: hvc1 secondary with keyframes inside the GOPs",
        many_codecs(7, delay, None),
    );
    (en, p, s)
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Randomly perturbed primary + secondary streams: after the first second each secondary message is sent earlier or later than
/// its position (up to 800 ms), some are dropped or duplicated; one or two secondary tracks; the secondary timestamps may be
/// offset by a few ms from the first second on.
fn cases_random(cases: &mut Vec<Case>, en: &Enc, p: &[(i64, Msg)], s: &[(i64, Msg)], seed: u64) {
    let mut rng = Rng(seed);
    let one = MultitrackKind::One;
    let s2 = timed(
        build_stream(&StreamOptions::new(
            one,
            vec![VideoTrackOpts::new(2, &en.b).cts(en.delay)],
            vec![],
        )),
        0,
    );
    for k in 0..RANDOM_CASES {
        let two = rng.below(3) == 0;
        let spread = [0i64, 40, 120, 400, 800, 2000][rng.below(6) as usize];
        let drop_pct = [0u64, 0, 2, 10][rng.below(4) as usize];
        let dup_pct = [0u64, 0, 3][rng.below(3) as usize];
        let offset_ms = [0i64, 0, 0, 0, 7, -13, 40][rng.below(7) as usize];
        let mut groups: Vec<Vec<(i64, Msg)>> = vec![s.to_vec()];
        if two {
            groups.push(s2.clone());
        }
        let mut sends: Vec<(i64, u8, usize, Msg)> = Vec::new();
        for (i, (t, m)) in p.iter().enumerate() {
            sends.push((*t, 0, i, m.clone()));
        }
        for (g, sec) in groups.into_iter().enumerate() {
            // the send time follows the timestamp with a random walk of the delay (|delay| <= spread), never going back
            // within the track: the order of one track's frames is kept
            let (mut delay, mut last) = (0i64, i64::MIN);
            for (i, (t, m)) in sec.into_iter().enumerate() {
                if t < 1000 {
                    // the first second (configuration, first keyframe) stays intact
                    sends.push((t, 1 + g as u8, i, m));
                    continue;
                }
                let key = (m.body[0] >> 4) & 7 == 1;
                if !key && drop_pct > 0 && rng.below(100) < drop_pct {
                    continue;
                }
                if spread > 0 {
                    delay = (delay + rng.below(2 * spread as u64 / 4 + 1) as i64 - spread / 4)
                        .clamp(-spread, spread);
                }
                let at = (t + delay).max(last);
                last = at;
                let m = Msg {
                    ts: (i64::from(m.ts) + offset_ms).max(0) as u32,
                    ..m
                };
                if !key && dup_pct > 0 && rng.below(100) < dup_pct {
                    sends.push((at, 1 + g as u8, i, m.clone()));
                }
                sends.push((at, 1 + g as u8, i, m));
            }
        }
        sends.sort_by_key(|x| (x.0, x.1, x.2));
        cases.push(Case {
            name: format!(
                "random {k}: {} secondary tracks, spread {spread} ms, drop {drop_pct}%, dup {dup_pct}%, ts offset {offset_ms} ms",
                if two { 2 } else { 1 }
            ),
            msgs: sends.into_iter().map(|x| x.3).collect(),
        });
    }
}

#[test]
fn pipeline_m3_events_are_identical_to_node() {
    let seed = std::env::var("M3_PARITY_SEED")
        .ok()
        .map(|s| s.parse::<u64>().unwrap())
        .unwrap_or(DEFAULT_SEED);
    let mut cases: Vec<Case> = Vec::new();
    cases_fixtures(&mut cases);
    cases_codec_vectors(&mut cases);
    let (en, p, s) = cases_multitrack(&mut cases);
    cases_random(&mut cases, &en, &p, &s, seed);

    let sets = hls_sets();
    let input = json!({
        "now": NOW,
        "hls": sets.iter().map(hls_json).collect::<Vec<_>>(),
        "cases": cases.iter().map(|c| json!({
            "name": c.name,
            "tags": c.msgs.iter().map(|t| json!([t.kind, t.ts, hex(&t.body)])).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    let node = run_node(NODE_SCRIPT, &input);
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), cases.len() * sets.len());

    let (mut runs, mut events, mut media_events, mut failures) =
        (0usize, 0usize, 0usize, Vec::new());
    let mut kinds: BTreeMap<String, usize> = Default::default();
    for (ci, c) in cases.iter().enumerate() {
        for (si, h) in sets.iter().enumerate() {
            let want = node[ci * sets.len() + si].as_array().unwrap();
            let got = run_rust(&c.msgs, h);
            runs += 1;
            events += want.len();
            media_events += want.iter().filter(|e| e["e"] != "log").count();
            for e in want {
                let mut k = e["e"].as_str().unwrap().to_string();
                if e.get("r").is_some() {
                    k = format!("rendition {k}");
                }
                if e["e"] == "log" {
                    k = format!("log {}", e["line"]["msg"].as_str().unwrap_or("?"));
                    if e["line"]["msg"] == "track_removed" {
                        k = format!("{k}: {}", e["line"]["reason"].as_str().unwrap_or("?"));
                    }
                }
                *kinds.entry(k).or_default() += 1;
            }
            if std::env::var("M3_PARITY_VERBOSE").is_ok() && si == 0 {
                let rs: Vec<String> = want
                    .iter()
                    .filter(|e| e["line"]["msg"] == "track_removed")
                    .map(|e| format!("{}:{}", e["line"]["track"], e["line"]["reason"]))
                    .collect();
                let rr = want
                    .iter()
                    .filter(|e| e["e"] == "part" && e.get("r").is_some())
                    .count();
                println!(
                    "{}: removed {rs:?}, rendition parts {rr}, events {}",
                    c.name,
                    want.len()
                );
            }
            let first = (0..want.len().max(got.len())).find(|&i| want.get(i) != got.get(i));
            if let Some(i) = first {
                failures.push(format!(
                    "{} [part {}ms]: event {i} of {} (node) / {} (rust)\n  node: {}\n  rust: {}",
                    c.name,
                    h.part_target_ms,
                    want.len(),
                    got.len(),
                    want.get(i).map_or("-".into(), Value::to_string),
                    got.get(i).map_or("-".into(), Value::to_string),
                ));
            }
        }
    }
    println!(
        "pipeline M3 parity: seed {seed}, {} cases x {} hls sets = {runs} runs, {events} events compared ({media_events} pipeline/control events, {} log lines), {} mismatches",
        cases.len(),
        sets.len(),
        events - media_events,
        failures.len()
    );
    println!("events by kind: {kinds:?}");
    assert!(
        failures.is_empty(),
        "{} runs differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
