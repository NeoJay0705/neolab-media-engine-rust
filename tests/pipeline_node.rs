//! RO: `src/media/pipeline.rs` (+ `rendition.rs`, cutter, scheduler, timeline, fmp4) against the Node engine
//! (`$NODE_ENGINE_DIR/dist/media/pipeline.js` `createMediaPipeline`): for the same tag sequence the full ordered event list of
//! the Rust pipeline must equal Node's. One `node` subprocess runs every case.
//!
//! Compared, in order, per event (a log line is one entry at its position among the events):
//!  - `init`: version, sha256 of the bytes, info (codecs, width, height, channels, sampleRate);
//!  - `segmentStart`: msn, initVersion, discontinuity, programDateTime (discBefore / gap where present);
//!  - `part`: msn, index, durationSec as JS number text, independent, sha256 of the bytes (gap where present);
//!  - `hint`, `segmentEnd` (msn, durationSec and frameRate as JS number text), `end`, `ready`, `fail`, `limitExceeded`;
//!  - the log lines (msg and fields, `ts` removed).
//!
//! Both sides use the recorder's SinkControl, the fixed clock `now = 1_700_000_000_000` and no transcode / add_rendition deps.
//! Inputs, each run with two `hls` sets (`HLS` of `test/helpers/media.ts`, and `partTargetMs` 1000 / `segmentTargetMs` 4000):
//!  - every `h264_*` fixture of `$NODE_ENGINE_DIR/test/fixtures`, raw (file order) and combined with real AAC frames
//!    (the pattern of `test/codec-config.test.ts:417`); the HDR ones (`h264_pq`, `h264_hlg`, `h264_sar_pq`) fail on both sides;
//!  - FFmpeg FLVs of 11 s: 25, 29.97, 30 and 60 fps, several GOP lengths, 44.1 and 48 kHz, mono and stereo;
//!  - sequences transformed from one of them (30 fps, GOP 30, 44.1 kHz stereo, 12 s): 32-bit timestamp wrap, backward step
//!    within tolerance (-40) and beyond it (-150), forward jump (+30000, and +3000 below the jump limit), video-only jump,
//!    AVC / AAC config re-send (same, at ts 0 and at the current ts; changed, mid-stream and as a concatenation with a
//!    640x360 / 48 kHz stream), a 0.8 s video gap, audio first and video later, video only, audio only, an early close and
//!    an empty stream.
//!
//! The test prints the number of cases, runs and events compared.

mod helpers;

use std::path::PathBuf;

use bytes::Bytes;
use helpers::media::{
    Ev, FlvTag, create_media_pipeline_with, ffmpeg_flv, hls, pipeline_deps, read_flv, recorder,
    scratch_dir,
};
use helpers::node::{node_dir, run_node};
use neolab_media_engine::config::HlsConfig;
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const NOW: i64 = 1_700_000_000_000;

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
    const out = {
      init: (version, bytes, info) => events.push({ e: "init", version, sha256: sha(bytes), info }),
      segmentStart: (s) => events.push({ e: "segmentStart", ...s }),
      part: (p) => events.push({ e: "part", msn: p.msn, index: p.index, durationSec: String(p.durationSec), independent: p.independent, sha256: sha(p.bytes), ...(p.gap ? { gap: true } : {}) }),
      hint: (n) => events.push({ e: "hint", ...n }),
      segmentEnd: (s) => events.push({ e: "segmentEnd", msn: s.msn, durationSec: String(s.durationSec), frameRate: String(s.frameRate), ...(s.gap ? { gap: true } : {}) }),
      end: () => events.push({ e: "end" }),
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
    const sink = createMediaPipeline({ hls, logger, output: out, now: () => input.now }, ctl);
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

/// The Rust pipeline's events and log lines in the comparison form.
fn run_rust(tags: &[FlvTag], h: &HlsConfig) -> Vec<Value> {
    let rec = recorder();
    let mut d = pipeline_deps(&rec, h.clone());
    d.now = Some(std::rc::Rc::new(|| NOW));
    let sink = create_media_pipeline_with(d, rec.ctl.clone());
    let mut thrown = 0;
    for t in tags {
        let r = if t.kind == 9 {
            sink.on_video(t.ts, t.body.clone())
        } else {
            sink.on_audio(t.ts, t.body.clone())
        };
        if r.is_err() {
            thrown += 1;
        }
    }
    sink.close(CloseReason::Unpublished);
    assert_eq!(thrown, 0, "a tag call returned an error");
    let events = rec.events();
    let logs = rec.logs_at();
    let mut out = Vec::new();
    let mut li = 0;
    for (i, e) in events.iter().enumerate() {
        while li < logs.len() && logs[li].0 == i {
            out.push(log_entry(&logs[li].1));
            li += 1;
        }
        out.push(canon(e));
    }
    for l in &logs[li..] {
        out.push(log_entry(&l.1));
    }
    out
}

fn log_entry(line: &Value) -> Value {
    let mut line = line.clone();
    line.as_object_mut().unwrap().remove("ts");
    json!({ "e": "log", "line": line })
}

fn canon(e: &Ev) -> Value {
    match e {
        Ev::Init {
            version,
            bytes,
            info,
        } => json!({
            "e": "init", "version": version, "sha256": sha(bytes),
            "info": { "codecs": info.codecs, "width": info.width, "height": info.height,
                      "channels": info.channels, "sampleRate": info.sample_rate },
        }),
        Ev::SegmentStart(s) => {
            let mut v = json!({
                "e": "segmentStart", "msn": s.msn, "initVersion": s.init_version,
                "discontinuity": s.discontinuity, "programDateTime": s.program_date_time,
            });
            if let Some(d) = s.disc_before {
                v["discBefore"] = json!(d);
            }
            v
        }
        Ev::Part(p) => {
            let mut v = json!({
                "e": "part", "msn": p.msn, "index": p.index, "durationSec": js_number(p.duration_sec),
                "independent": p.independent, "sha256": sha(&p.bytes),
            });
            if p.gap {
                v["gap"] = json!(true);
            }
            v
        }
        Ev::Hint(h) => json!({ "e": "hint", "msn": h.msn, "index": h.index }),
        Ev::SegmentEnd(s) => {
            let mut v = json!({
                "e": "segmentEnd", "msn": s.msn, "durationSec": js_number(s.duration_sec),
                "frameRate": js_number(s.frame_rate),
            });
            if s.gap {
                v["gap"] = json!(true);
            }
            v
        }
        Ev::End => json!({ "e": "end" }),
        Ev::Ready => json!({ "e": "ready" }),
        Ev::Fail(d) => json!({ "e": "fail", "detail": d }),
        Ev::LimitExceeded(d) => json!({ "e": "limitExceeded", "detail": d }),
    }
}

struct Case {
    name: String,
    tags: Vec<FlvTag>,
}

fn tag(kind: u8, ts: u32, body: &Bytes) -> FlvTag {
    FlvTag {
        kind,
        ts,
        body: body.clone(),
    }
}

fn av_only(tags: Vec<FlvTag>) -> Vec<FlvTag> {
    tags.into_iter()
        .filter(|t| t.kind == 8 || t.kind == 9)
        .collect()
}

fn is_cfg(t: &FlvTag) -> bool {
    t.body.len() > 1 && t.body[1] == 0
}

fn cfg(tags: &[FlvTag], kind: u8) -> Bytes {
    tags.iter()
        .find(|t| t.kind == kind && is_cfg(t))
        .unwrap()
        .body
        .clone()
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(node_dir()).join("test/fixtures")
}

fn cases() -> Vec<Case> {
    let dir = scratch_dir("t5b-pipeline-node");
    let mut cases: Vec<Case> = Vec::new();

    // ---- a real AAC stream for the fixture combinations (codec-config.test.ts:361)
    ffmpeg_flv(&dir.join("aac.flv"), "64x64", "10", 44100, 2, 10, Some(2));
    let aac: Vec<FlvTag> = read_flv(&dir.join("aac.flv"))
        .into_iter()
        .filter(|t| t.kind == 8)
        .collect();

    // ---- every h264_* fixture
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("h264_") && n.ends_with(".flv"))
        .map(|n| n.trim_end_matches(".flv").to_string())
        .collect();
    names.sort();
    assert!(names.len() >= 8, "{names:?}");
    for n in &names {
        let tags = av_only(read_flv(&fixtures_dir().join(format!("{n}.flv"))));
        let video: Vec<FlvTag> = tags.iter().filter(|t| t.kind == 9).cloned().collect();
        cases.push(Case {
            name: format!("fixture {n} (file order)"),
            tags,
        });
        let mut combo = vec![tag(8, 0, &aac[0].body)];
        for (i, t) in video.iter().enumerate() {
            combo.push(tag(9, if i == 0 { 0 } else { i as u32 * 600 }, &t.body));
        }
        for (i, t) in aac[1..40].iter().enumerate() {
            combo.push(tag(8, i as u32 * 23, &t.body));
        }
        cases.push(Case {
            name: format!("fixture {n} + AAC"),
            tags: combo,
        });
    }

    // ---- FFmpeg FLVs: fps x GOP x rate x channels, 11 s
    let matrix: [(&str, u32, u32, u32); 10] = [
        ("25", 50, 44100, 2),
        ("25", 25, 48000, 1),
        ("30000/1001", 60, 48000, 1),
        ("30000/1001", 150, 44100, 2),
        ("30", 30, 44100, 1),
        ("30", 90, 48000, 2),
        ("30", 45, 44100, 2),
        ("60", 120, 48000, 2),
        ("60", 60, 44100, 1),
        ("60", 240, 48000, 1),
    ];
    for (fps, gop, rate, ch) in matrix {
        let f = dir.join(format!(
            "ff-{}-{gop}-{rate}-{ch}.flv",
            fps.replace('/', "_")
        ));
        ffmpeg_flv(&f, "320x240", fps, rate, 11, gop, Some(ch));
        cases.push(Case {
            name: format!("ffmpeg {fps} fps, GOP {gop}, {rate} Hz, {ch} ch, 11 s"),
            tags: av_only(read_flv(&f)),
        });
    }

    // ---- transformed sequences of one FLV (and a second one with another configuration)
    ffmpeg_flv(
        &dir.join("base.flv"),
        "320x240",
        "30",
        44100,
        12,
        30,
        Some(2),
    );
    ffmpeg_flv(
        &dir.join("other.flv"),
        "640x360",
        "30",
        48000,
        4,
        30,
        Some(2),
    );
    let base = av_only(read_flv(&dir.join("base.flv")));
    let other = av_only(read_flv(&dir.join("other.flv")));
    let vcfg = cfg(&base, 9);
    let acfg = cfg(&base, 8);
    let max_ts = base.iter().map(|t| t.ts).max().unwrap();
    let map = |f: &dyn Fn(usize, &FlvTag) -> FlvTag| -> Vec<FlvTag> {
        base.iter().enumerate().map(|(i, t)| f(i, t)).collect()
    };
    let mut add = |name: &str, tags: Vec<FlvTag>| {
        cases.push(Case {
            name: format!("transform: {name}"),
            tags,
        });
    };

    add(
        "32-bit wrap",
        map(&|_, t| FlvTag {
            ts: t.ts.wrapping_add(u32::MAX - 4999),
            ..t.clone()
        }),
    );
    // the 100th video frame (not a config) / the 200th audio frame is stepped back
    let nth = |kind: u8, n: usize| -> usize {
        base.iter()
            .enumerate()
            .filter(|(_, t)| t.kind == kind && !is_cfg(t))
            .nth(n)
            .unwrap()
            .0
    };
    for (delta, label) in [(40u32, "within tolerance"), (150, "beyond tolerance")] {
        let (vi, ai) = (nth(9, 100), nth(8, 200));
        add(
            &format!("video backward step -{delta} ({label})"),
            map(&|i, t| {
                if i == vi {
                    FlvTag {
                        ts: t.ts - delta,
                        ..t.clone()
                    }
                } else {
                    t.clone()
                }
            }),
        );
        add(
            &format!("audio backward step -{delta} ({label})"),
            map(&|i, t| {
                if i == ai {
                    FlvTag {
                        ts: t.ts - delta,
                        ..t.clone()
                    }
                } else {
                    t.clone()
                }
            }),
        );
    }
    add(
        "forward jump +30000 (both tracks, from 5 s)",
        map(&|_, t| {
            if t.ts >= 5000 {
                FlvTag {
                    ts: t.ts + 30000,
                    ..t.clone()
                }
            } else {
                t.clone()
            }
        }),
    );
    add(
        "forward step +3000 (below the jump limit)",
        map(&|_, t| {
            if t.ts >= 5000 {
                FlvTag {
                    ts: t.ts + 3000,
                    ..t.clone()
                }
            } else {
                t.clone()
            }
        }),
    );
    add(
        "forward jump +30000 (video only)",
        map(&|_, t| {
            if t.kind == 9 && t.ts >= 5000 {
                FlvTag {
                    ts: t.ts + 30000,
                    ..t.clone()
                }
            } else {
                t.clone()
            }
        }),
    );
    add(
        "forward jump +30000 (audio only)",
        map(&|_, t| {
            if t.kind == 8 && t.ts >= 5000 {
                FlvTag {
                    ts: t.ts + 30000,
                    ..t.clone()
                }
            } else {
                t.clone()
            }
        }),
    );
    add(
        "jump back to 0 (both tracks, from 6 s)",
        map(&|_, t| {
            if t.ts >= 6000 {
                FlvTag {
                    ts: t.ts - 6000,
                    ..t.clone()
                }
            } else {
                t.clone()
            }
        }),
    );

    // config re-send: same configs, at ts 0 and at the current ts, every 40th tag
    for (label, at_zero) in [("at ts 0", true), ("at the current ts", false)] {
        let mut v = Vec::new();
        for (i, t) in base.iter().enumerate() {
            v.push(t.clone());
            if (i + 1) % 40 == 0 {
                let ts = if at_zero { 0 } else { t.ts };
                v.push(tag(9, ts, &vcfg));
                v.push(tag(8, ts, &acfg));
            }
        }
        add(&format!("AVC / AAC config re-sent unchanged {label}"), v);
    }
    // changed configs (the other stream's) injected mid-stream: video only, audio only, both
    let ocfg_v = cfg(&other, 9);
    let ocfg_a = cfg(&other, 8);
    for (label, v, a) in [
        ("video", true, false),
        ("audio", false, true),
        ("both", true, true),
    ] {
        let mut out = Vec::new();
        for t in &base {
            if t.ts >= 5000 && !out.iter().any(|x: &FlvTag| x.ts == 5000 && x.kind == 7) {
                if v {
                    out.push(tag(9, t.ts, &ocfg_v));
                }
                if a {
                    out.push(tag(8, t.ts, &ocfg_a));
                }
                out.push(FlvTag {
                    kind: 7,
                    ts: 5000,
                    body: Bytes::new(),
                }); // marker, removed below
            }
            out.push(t.clone());
        }
        out.retain(|t| t.kind != 7);
        add(
            &format!("AVC / AAC config changed mid-stream ({label})"),
            out,
        );
    }
    // a then b (the test pattern of media-pipeline.test.ts:187) and the reverse
    let mut concat = base.clone();
    concat.extend(other.iter().map(|t| FlvTag {
        ts: t.ts + max_ts + 100,
        ..t.clone()
    }));
    add("config changed: stream a then stream b", concat);
    let omax = other.iter().map(|t| t.ts).max().unwrap();
    let mut rev = other.clone();
    rev.extend(base.iter().map(|t| FlvTag {
        ts: t.ts + omax + 100,
        ..t.clone()
    }));
    add("config changed: stream b then stream a", rev);

    add(
        "0.8 s video gap (5.0-5.8 s)",
        base.iter()
            .filter(|t| !(t.kind == 9 && !is_cfg(t) && (5000..5800).contains(&t.ts)))
            .cloned()
            .collect(),
    );
    add(
        "audio first, video from the keyframe at 1 s",
        base.iter()
            .filter(|t| !(t.kind == 9 && !is_cfg(t) && t.ts < 1000))
            .cloned()
            .collect(),
    );
    add(
        "audio first, video from the keyframe at 3 s",
        base.iter()
            .filter(|t| !(t.kind == 9 && !is_cfg(t) && t.ts < 3000))
            .cloned()
            .collect(),
    );
    add(
        "video only",
        base.iter().filter(|t| t.kind == 9).cloned().collect(),
    );
    add(
        "audio only",
        base.iter().filter(|t| t.kind == 8).cloned().collect(),
    );
    add(
        "early close (300 ms)",
        base.iter().filter(|t| t.ts <= 300).cloned().collect(),
    );
    add(
        "early close (1300 ms)",
        base.iter().filter(|t| t.ts <= 1300).cloned().collect(),
    );
    add("empty stream", Vec::new());
    cases
}

#[test]
fn pipeline_events_are_identical_to_node() {
    let cases = cases();
    let sets = hls_sets();
    let input = json!({
        "now": NOW,
        "hls": sets.iter().map(hls_json).collect::<Vec<_>>(),
        "cases": cases.iter().map(|c| json!({
            "name": c.name,
            "tags": c.tags.iter().map(|t| json!([t.kind, t.ts, hex(&t.body)])).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    let node = run_node(NODE_SCRIPT, &input);
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), cases.len() * sets.len());

    let (mut runs, mut events, mut media_events, mut failures) =
        (0usize, 0usize, 0usize, Vec::new());
    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
    for (ci, c) in cases.iter().enumerate() {
        for (si, h) in sets.iter().enumerate() {
            let want = node[ci * sets.len() + si].as_array().unwrap();
            let got = run_rust(&c.tags, h);
            runs += 1;
            events += want.len();
            media_events += want.iter().filter(|e| e["e"] != "log").count();
            for e in want {
                let mut k = e["e"].as_str().unwrap().to_string();
                if k == "segmentStart" && e["discontinuity"] == true {
                    k = "segmentStart(discontinuity)".into();
                }
                *kinds.entry(k).or_default() += 1;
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
        "pipeline parity: {} cases x {} hls sets = {runs} runs, {events} events compared ({media_events} pipeline/control events, {} log lines)",
        cases.len(),
        sets.len(),
        events - media_events
    );
    println!("events by kind: {kinds:?}");
    assert!(
        failures.is_empty(),
        "{} runs differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
