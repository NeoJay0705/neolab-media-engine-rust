//! RO: `src/hls/{store,playlist}.rs` against the Node engine (`$NODE_ENGINE_DIR/dist/hls/{store,playlist}.js`). One `node`
//! subprocess drives the Node `HlsStore` and the Rust store runs in-process; both get the same list of operations, the same
//! fixed fake clock (`now`, moved only by `clock` operations) and the same retention.
//!
//! Operations: pipeline output calls (`init`, `segmentStart`, `part`, `hint`, `segmentEnd`, `end`) on the primary or on an extra
//! rendition, `addRendition`, `removeRendition`, `clock` (set the fake clock) and `sleep` (real time, for the retention timer).
//! After EVERY operation the whole observable output is compared, for connection `c1` (resources of every rendition id,
//! every init version, every part and every segment that any operation of the scenario mentions; Node and Rust are asked all
//! of them, but only the ones the CURRENT Rust window refers to are compared, see below):
//!  - the media playlist text (`renderPlaylist(view)`) of every visible rendition;
//!  - the master playlist text without and with a URI prefix;
//!  - the sha256 of the served bytes of every init / part / segment (`getInit` / `getPart` / `getSegment`), or null;
//!  - `store.size`, whether the connection is visible, whether it has ended, and whether the Node call threw.
//!
//! Retention difference (design DD7 (1), requirement H2): Node keeps a removed segment for 3 x TD, Rust for the H2 deadline
//! rule (`RenditionState`, covered by `hls_http.rs` V2 and the V3 peak test in `store.rs`). So two kinds of lookup leave the
//! comparison: (i) segments and parts that are not in the current Rust window, (ii) init versions no segment of the current
//! Rust window refers to. Every other comparison stays.
//!
//! Scenarios (each run with two `hls` sets, the second with `partTargetMs` 1000; Node-side `extraWindowSegments` is 0 and Rust's `windowSec` is 3 x TD):
//!  - `pipeline_codec_change`: the events of the Rust pipeline for two FFmpeg FLVs (320x240 then 640x360): discontinuity, two
//!    inits; the clock moves 200 ms per operation, so retired segments expire; ended; retention expiry;
//!  - `rig_two_renditions`: the scheduler / rendition rig (primary + delayed follower, two timestamp jumps, the follower joins at
//!    frame 125): `discBefore`, the follower's own msn range, DISCONTINUITY-SEQUENCE; the follower is removed before the end;
//!  - `rig_outage`: a follower in outage (gap parts and gap segments, no hint), then the end;
//!  - `synthetic_*`: seeded random durations (`toFixed(5)` edge cases), byte sizes, frame rates, extra renditions of every role,
//!    ignored calls (unknown segment, part after end, duplicates), closed before ready.
//!
//! The test prints the number of scenarios, operations and comparisons.

mod helpers;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use bytes::Bytes;
use helpers::hlsops::{APPLY_JS, Op, hex, op_json, sha};
use helpers::in_local;
use helpers::media::{
    Ev, create_media_pipeline_with, ffmpeg_flv, hls, pipeline_deps, read_flv, recorder, scratch_dir,
};
use helpers::node::run_node;
use helpers::renditions::{self as rg, Configs, Rig, info_of, make_configs, make_frames};
use neolab_media_engine::config::HlsConfig;
use neolab_media_engine::hls::playlist::{render_master, render_playlist};
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::rendition::{
    InitInfo, PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
    RenditionRole, RenditionSpec, as_pipeline_output,
};
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const NOW: i64 = 1_700_000_000_000;
const CID: &str = "c1";
const SID: &str = "s1";
/// The retention of every scenario: long enough that the state after `end` is compared before it expires.
const RETENTION_MS: u64 = 400;

/// What is asked after every operation.
struct Universe {
    renditions: usize, // ids 0..=renditions
    inits: BTreeSet<u32>,
    parts: BTreeSet<(u64, u32)>,
    segs: BTreeSet<u64>,
}

fn universe(ops: &[Op]) -> Universe {
    let mut u = Universe {
        renditions: 0,
        inits: BTreeSet::new(),
        parts: BTreeSet::new(),
        segs: BTreeSet::new(),
    };
    for op in ops {
        match op {
            Op::AddRendition(_) => u.renditions += 1,
            Op::Call(_, Ev::Init { version, .. }) => {
                u.inits.insert(*version);
            }
            Op::Call(_, Ev::SegmentStart(s)) => {
                u.segs.insert(s.msn);
                u.inits.insert(s.init_version);
            }
            Op::Call(_, Ev::Part(p)) => {
                u.parts.insert((p.msn, p.index));
                u.segs.insert(p.msn);
            }
            Op::Call(_, Ev::Hint(h)) => {
                u.parts.insert((h.msn, h.index));
            }
            Op::Call(_, Ev::SegmentEnd(s)) => {
                u.segs.insert(s.msn);
            }
            _ => {}
        }
    }
    // one that nothing mentions
    u.parts.insert((9999, 0));
    u.segs.insert(9999);
    u.inits.insert(9999);
    u
}

fn universe_json(u: &Universe) -> Value {
    json!({
        "renditions": u.renditions,
        "inits": u.inits, "parts": u.parts.iter().map(|(m, i)| json!([m, i])).collect::<Vec<_>>(),
        "segs": u.segs,
    })
}

fn hls_json(h: &HlsConfig) -> Value {
    json!({
        "partTargetMs": h.part_target_ms, "segmentTargetMs": h.segment_target_ms,
        "maxSegmentDurationSec": h.max_segment_duration_sec, "extraWindowSegments": 0,
        "retentionMs": h.retention_ms,
    })
}

const NODE_BODY: &str = r#"
const { HlsStore } = await import(dir + "/dist/hls/store.js");
const { renderPlaylist, renderMaster } = await import(dir + "/dist/hls/playlist.js");
const { createLogger } = await import(dir + "/dist/log/index.js");
const { createHash } = await import("node:crypto");
const sha = (b) => createHash("sha256").update(b).digest("hex");
const runs = [];
for (const run of input.runs) {
  let now = input.now;
  const store = new HlsStore({ hls: run.hls, now: () => now, logger: createLogger(() => {}) });
  const outs = [store.output("c1", "s1")];
  const ctx = { store, outs, setNow: (n) => { now = n; } };
  const u = run.universe;
  const states = [];
  const state = (threw) => {
    const st = store.get("c1");
    const s = { size: store.size, visible: st !== undefined, ended: st ? st.ended : null, threw, pl: {}, master: null, masterP: null, res: {} };
    if (!st) return s;
    for (let id = 0; id <= u.renditions; id++) {
      const r = st.rendition(String(id));
      if (!r) continue;
      s.pl[id] = renderPlaylist(r.view());
      for (const v of u.inits) { const b = r.getInit(v); if (b) s.res[`${id}/init/${v}`] = sha(b); }
      for (const [m, i] of u.parts) { const b = r.getPart(m, i); if (b) s.res[`${id}/part/${m}.${i}`] = sha(b); }
      for (const m of u.segs) { const b = r.getSegment(m); if (b) s.res[`${id}/seg/${m}`] = sha(b); }
    }
    s.master = renderMaster(st.masterEntries());
    s.masterP = renderMaster(st.masterEntries(), "http://m/");
    return s;
  };
  for (const op of run.ops) {
    let threw = false;
    try {
      await applyOp(op, ctx);
    } catch (e) { threw = true; }
    states.push(state(threw));
  }
  store.close();
  runs.push(states);
}
process.stdout.write(JSON.stringify(runs));
"#;

fn node_script() -> String {
    format!("{}\n{}", APPLY_JS, NODE_BODY)
}

fn po(
    ro: &Rc<dyn neolab_media_engine::media::rendition::RenditionOutput>,
) -> Rc<dyn PipelineOutput> {
    as_pipeline_output(Rc::clone(ro))
}

/// The Rust window of one rendition: its segments and the init versions they refer to (exceptions (i) and (ii)).
fn window_of(r: &neolab_media_engine::hls::store::RenditionState) -> Value {
    r.with_view(|v| {
        json!({
            "segs": v.segments.iter().map(|s| s.msn).collect::<Vec<_>>(),
            "inits": v.segments.iter().map(|s| s.init_version).collect::<BTreeSet<_>>(),
        })
    })
}

/// The Rust store runs `ops` and returns the state after each of them (same form as the Node script's).
async fn run_rust(ops: &[Op], h: &HlsConfig, u: &Universe) -> Vec<Value> {
    let clock = Rc::new(Cell::new(NOW));
    let c2 = Rc::clone(&clock);
    let store = HlsStore::new(StoreOptions {
        hls: h.clone(),
        logger: Some(create_logger(Some(Rc::new(|_: &str| {})), None, None)),
        mono: Some(Rc::new(move || c2.get())),
    });
    let conn = store.output(CID, SID);
    let mut outs: Vec<Rc<dyn PipelineOutput>> = vec![conn.clone()];
    let mut states = Vec::new();
    for op in ops {
        match op {
            Op::Clock(n) => clock.set(*n),
            Op::Sleep(ms) => tokio::time::sleep(std::time::Duration::from_millis(*ms)).await,
            Op::AddRendition(spec) => outs.push(po(&conn.add_rendition(*spec))),
            Op::RemoveRendition(id) => {
                store.remove_rendition(CID, id);
            }
            Op::Call(r, ev) => {
                let o = &outs[*r];
                match ev {
                    Ev::Init {
                        version,
                        bytes,
                        info,
                    } => o.init(*version, bytes.clone(), info.clone()),
                    Ev::SegmentStart(s) => o.segment_start(s.clone()),
                    Ev::Part(p) => o.part(p.clone()),
                    Ev::Hint(x) => o.hint(*x),
                    Ev::SegmentEnd(s) => o.segment_end(s.clone()),
                    Ev::End => o.end(),
                    other => panic!("{other:?}"),
                }
            }
        }
        states.push(state(&store, u));
    }
    store.close();
    states
}

fn state(store: &HlsStore, u: &Universe) -> Value {
    let st = store.get(CID);
    let mut s = json!({
        "size": store.size(), "visible": st.is_some(), "ended": st.as_ref().map(|s| s.ended()),
        "threw": false, "pl": {}, "master": null, "masterP": null, "res": {}, "win": {},
    });
    let Some(st) = st else { return s };
    let mut pl = Map::new();
    let mut res = Map::new();
    let mut win = Map::new();
    for id in 0..=u.renditions {
        let Some(r) = st.rendition(&id.to_string()) else {
            continue;
        };
        win.insert(id.to_string(), window_of(&r));
        pl.insert(id.to_string(), json!(render_playlist(&r.view())));
        for v in &u.inits {
            if let Some(b) = r.get_init(*v) {
                res.insert(format!("{id}/init/{v}"), json!(sha(&b)));
            }
        }
        for (m, i) in &u.parts {
            if let Some(b) = r.get_part(*m, *i) {
                res.insert(format!("{id}/part/{m}.{i}"), json!(sha(&b)));
            }
        }
        for m in &u.segs {
            if let Some(parts) = r.get_segment(*m) {
                let mut hasher = Sha256::new();
                for p in &parts {
                    hasher.update(p);
                }
                res.insert(format!("{id}/seg/{m}"), json!(hex(&hasher.finalize())));
            }
        }
    }
    let entries = st.master_entries();
    s["pl"] = Value::Object(pl);
    s["res"] = Value::Object(res);
    s["win"] = Value::Object(win);
    s["master"] = json!(render_master(&entries, ""));
    s["masterP"] = json!(render_master(&entries, "http://m/"));
    s
}

/// Compares two states; returns the number of comparisons and the differences.
fn compare(
    i: usize,
    op: &Op,
    node: &Value,
    rust: &Value,
    u: &Universe,
    diffs: &mut Vec<String>,
) -> usize {
    let mut n = 0;
    let mut check = |what: String, a: &Value, b: &Value| {
        n += 1;
        if a != b {
            let cut = |v: &Value| {
                let s = v.to_string();
                if s.len() > 600 {
                    format!("{}…", &s[..600])
                } else {
                    s
                }
            };
            diffs.push(format!(
                "op {i} {op:?}: {what}\n  node: {}\n  rust: {}",
                cut(a),
                cut(b)
            ));
        }
    };
    for k in ["size", "visible", "ended", "threw", "master", "masterP"] {
        check(k.into(), &node[k], &rust[k]);
    }
    for id in 0..=u.renditions {
        let k = id.to_string();
        check(
            format!("playlist of rendition {k}"),
            node["pl"].get(&k).unwrap_or(&Value::Null),
            rust["pl"].get(&k).unwrap_or(&Value::Null),
        );
        // Exceptions (ii) and (i): only the inits and segments of the current Rust window are compared.
        let win = &rust["win"][&k];
        let in_win = |what: &str, n: u64| {
            win[what]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x.as_u64() == Some(n)))
        };
        let mut keys: Vec<String> = vec![];
        for v in &u.inits {
            if in_win("inits", u64::from(*v)) {
                keys.push(format!("{id}/init/{v}"));
            }
        }
        for (m, x) in &u.parts {
            if in_win("segs", *m) {
                keys.push(format!("{id}/part/{m}.{x}"));
            }
        }
        for m in &u.segs {
            if in_win("segs", *m) {
                keys.push(format!("{id}/seg/{m}"));
            }
        }
        for key in keys {
            check(
                format!("sha256 of {key}"),
                node["res"].get(&key).unwrap_or(&Value::Null),
                rust["res"].get(&key).unwrap_or(&Value::Null),
            );
        }
    }
    n
}

// ---------------------------------------------------------------- scenarios

fn init_info(codecs: &str, w: u32, h: u32) -> InitInfo {
    InitInfo {
        codecs: codecs.into(),
        width: w,
        height: h,
        channels: 2,
        sample_rate: 48000,
    }
}

/// The events of the Rust pipeline for a.flv then b.flv (codec change), with a clock that moves 200 ms per operation.
fn pipeline_codec_change() -> Vec<Op> {
    let dir = scratch_dir("t6-hls-node");
    ffmpeg_flv(&dir.join("a.flv"), "320x240", "30", 44100, 6, 60, None);
    ffmpeg_flv(&dir.join("b.flv"), "640x360", "30", 48000, 5, 60, None);
    let (a, b) = (read_flv(&dir.join("a.flv")), read_flv(&dir.join("b.flv")));
    let rec = recorder();
    let mut d = pipeline_deps(&rec, hls());
    d.now = Some(Rc::new(|| NOW));
    let sink = create_media_pipeline_with(d, rec.ctl.clone());
    let off = a.iter().map(|t| t.ts).max().unwrap() + 100;
    helpers::media::feed(&sink, &a, 0);
    helpers::media::feed(&sink, &b, off);
    sink.close(CloseReason::Unpublished);
    let mut ops = Vec::new();
    let mut now = NOW;
    for e in rec.events() {
        if matches!(e, Ev::Ready | Ev::Fail(_) | Ev::LimitExceeded(_)) {
            continue;
        }
        let end = matches!(e, Ev::End);
        ops.push(Op::Call(0, e));
        now += 200;
        ops.push(Op::Clock(now));
        if end {
            ops.push(Op::Clock(now + 7000));
            ops.push(Op::Sleep(RETENTION_MS + 300));
        }
    }
    ops
}

fn rig_events(n: &rg::Node, info: &InitInfo) -> Vec<Ev> {
    n.rec
        .events()
        .into_iter()
        .map(|e| match e {
            rg::Ev::Init { version, bytes } => Ev::Init {
                version,
                bytes,
                info: info.clone(),
            },
            rg::Ev::SegmentStart(s) => Ev::SegmentStart(s),
            rg::Ev::Part(p) => Ev::Part(p),
            rg::Ev::Hint(h) => Ev::Hint(h),
            rg::Ev::SegmentEnd(s) => Ev::SegmentEnd(s),
            rg::Ev::End => Ev::End,
        })
        .collect()
}

/// Primary and follower events interleaved (`k` follower events per primary event, both ended at the end), a clock move every
/// 10 operations; `remove_follower_at_end`: the follower is removed (store) before the connection ends.
fn merged(prim: Vec<Ev>, fol: Vec<Ev>, remove_follower_at_end: bool, clock_step: i64) -> Vec<Op> {
    let mut ops = Vec::new();
    let prim_end = prim
        .iter()
        .position(|e| matches!(e, Ev::End))
        .unwrap_or(prim.len());
    let fol_end = fol
        .iter()
        .position(|e| matches!(e, Ev::End))
        .unwrap_or(fol.len());
    let (mut pi, mut fi) = (0, 0);
    let mut added = false;
    let mut now = NOW;
    let mut count = 0;
    let tick = |ops: &mut Vec<Op>, count: &mut i32, now: &mut i64| {
        *count += 1;
        if *count % 10 == 0 {
            *now += clock_step;
            ops.push(Op::Clock(*now));
        }
    };
    while pi < prim_end || fi < fol_end {
        // the follower is created once the primary has produced a third of its events
        if !added && pi >= prim_end / 3 {
            ops.push(Op::AddRendition(RenditionSpec {
                role: RenditionRole::Transcode,
                track: None,
                target_bitrate: Some(800_000),
            }));
            added = true;
        }
        if pi < prim_end && (!added || fi >= fol_end || pi * fol_end.max(1) <= fi * prim_end.max(1))
        {
            ops.push(Op::Call(0, prim[pi].clone()));
            pi += 1;
        } else if added && fi < fol_end {
            ops.push(Op::Call(1, fol[fi].clone()));
            fi += 1;
        } else if !added {
            ops.push(Op::AddRendition(RenditionSpec {
                role: RenditionRole::Transcode,
                track: None,
                target_bitrate: Some(800_000),
            }));
            added = true;
        } else {
            break;
        }
        tick(&mut ops, &mut count, &mut now);
    }
    if remove_follower_at_end {
        ops.push(Op::RemoveRendition("1".into()));
    } else if fol_end < fol.len() {
        ops.push(Op::Call(1, Ev::End));
    }
    ops.push(Op::Call(0, Ev::End));
    now += 100;
    ops.push(Op::Clock(now));
    // events after the end are ignored
    if pi < prim.len() {
        ops.push(Op::Call(0, prim[prim.len() - 1].clone()));
    }
    ops.push(Op::Clock(now + 7000));
    ops.push(Op::Sleep(RETENTION_MS + 300));
    ops
}

fn rig_two_renditions(configs: &Configs) -> Vec<Op> {
    let rig = Rig::new(configs.clone());
    let frames = make_frames(700, &[(100, 500), (175, 500)]);
    let join = 125;
    rig.feed_primary(&frames[..join]);
    rig.at_jump(frames[100].wall);
    rig.run();
    rig.at_jump(frames[175].wall);
    let fol = rig.add_follower(300);
    rig.feed_primary(&frames[join..]);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    let info = info_of(configs);
    merged(
        rig_events(&rig.primary, &info),
        rig_events(&fol, &info),
        true,
        400,
    )
}

fn rig_outage(configs: &Configs) -> Vec<Op> {
    let rig = Rig::new(configs.clone());
    let frames = make_frames(200, &[]);
    let fol = rig.add_follower(300);
    let f1 = fol.r.clone();
    rig.at(2700, move || f1.set_outage(true).unwrap());
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    let info = info_of(configs);
    merged(
        rig_events(&rig.primary, &info),
        rig_events(&fol, &info),
        false,
        300,
    )
}

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn bytes_n(rng: &mut Rng, n: usize) -> Bytes {
    Bytes::from((0..n).map(|_| rng.below(256) as u8).collect::<Vec<u8>>())
}

/// One rendition's random events: `segments` segments from `first_msn`, parts of random duration (many with a 5th decimal at
/// the `toFixed(5)` rounding edge), random sizes (0 bytes included), frame rates, optional discontinuities with a new init
/// version, and a few ignored calls.
fn synthetic_rendition(
    rng: &mut Rng,
    r: usize,
    first_msn: u64,
    segments: u64,
    with_ignored: bool,
    gap_from: Option<u64>,
) -> Vec<Op> {
    const DURS: [f64; 10] = [
        0.5,
        0.333333,
        0.1234549,
        0.1234551,
        1.000005,
        0.0000049,
        0.25,
        0.7000000000000001,
        1e-7,
        2.4999995,
    ];
    let mut ops = Vec::new();
    let call = |ev: Ev| Op::Call(r, ev);
    let mut init_version = 0;
    ops.push(call(Ev::Init {
        version: 0,
        bytes: bytes_n(rng, 40),
        info: init_info("avc1.640028,mp4a.40.2", 1280 + r as u32, 720),
    }));
    for msn in first_msn..first_msn + segments {
        let disc = msn > first_msn && rng.below(5) == 0;
        if disc {
            init_version += 1;
            ops.push(call(Ev::Init {
                version: init_version,
                bytes: bytes_n(rng, 40),
                info: init_info("avc1.4d401f,mp4a.40.2", 640 + init_version, 360),
            }));
        }
        ops.push(call(Ev::SegmentStart(PipelineSegmentStart {
            msn,
            init_version,
            discontinuity: disc || (msn == first_msn && r > 0 && rng.below(2) == 0),
            program_date_time: 1_767_225_600_000 + msn as i64 * 2000 + rng.below(1000) as i64,
            disc_before: if r > 0 && msn == first_msn {
                Some(rng.below(3))
            } else {
                None
            },
        })));
        let gap = gap_from.is_some_and(|g| msn >= g);
        let n = 1 + rng.below(5) as u32;
        let mut total = 0.0;
        for index in 0..n {
            let dur = if rng.below(3) == 0 {
                DURS[rng.below(DURS.len() as u64) as usize]
            } else {
                rng.below(1_500_000) as f64 / 1e6
            };
            total += dur;
            let size = if rng.below(6) == 0 {
                0
            } else {
                rng.below(4000) as usize + 1
            };
            let part_gap = gap || (gap_from.is_none() && rng.below(25) == 0);
            ops.push(call(Ev::Part(PipelinePart {
                msn,
                index,
                duration_sec: dur,
                independent: index == 0 || rng.below(4) == 0,
                bytes: if part_gap {
                    Bytes::new()
                } else {
                    bytes_n(rng, size)
                },
                gap: part_gap,
            })));
            if index + 1 < n && !gap && rng.below(8) != 0 {
                ops.push(call(Ev::Hint(Hint {
                    msn,
                    index: index + 1,
                })));
            }
            if with_ignored && rng.below(10) == 0 {
                // a duplicate part and a part for an unknown segment: both ignored
                ops.push(call(Ev::Part(PipelinePart {
                    msn: msn + 50,
                    index: 0,
                    duration_sec: 0.5,
                    independent: true,
                    bytes: Bytes::from_static(b"x"),
                    gap: false,
                })));
            }
        }
        let frame_rate = [0.0, 24.0, 25.0, 29.97, 30.0, 59.94, 23.976][rng.below(7) as usize];
        if msn + 1 < first_msn + segments || rng.below(2) == 0 {
            ops.push(call(Ev::SegmentEnd(PipelineSegmentEnd {
                msn,
                duration_sec: total,
                frame_rate,
                gap: gap || rng.below(30) == 0,
            })));
        }
        if with_ignored && rng.below(6) == 0 {
            ops.push(call(Ev::SegmentEnd(PipelineSegmentEnd {
                msn: msn + 99,
                duration_sec: 1.0,
                frame_rate: 0.0,
                gap: false,
            })));
            ops.push(call(Ev::Hint(Hint {
                msn: msn + 99,
                index: 3,
            })));
        }
    }
    ops
}

fn synthetic(seed: u64, with_ignored: bool, renditions: &[RenditionSpec]) -> Vec<Op> {
    let mut rng = Rng(seed);
    let mut ops = Vec::new();
    let mut streams: Vec<Vec<Op>> =
        vec![synthetic_rendition(&mut rng, 0, 0, 14, with_ignored, None)];
    for (i, spec) in renditions.iter().enumerate() {
        let gap_from = if spec.role == RenditionRole::Compat {
            Some(6)
        } else {
            None
        };
        streams.push(synthetic_rendition(
            &mut rng,
            i + 1,
            2 + i as u64,
            9,
            with_ignored,
            gap_from,
        ));
    }
    // all renditions are added at the start, then the streams are interleaved at random
    for s in renditions {
        ops.push(Op::AddRendition(*s));
    }
    let mut idx = vec![0usize; streams.len()];
    let mut now = NOW;
    loop {
        let live: Vec<usize> = (0..streams.len())
            .filter(|i| idx[*i] < streams[*i].len())
            .collect();
        if live.is_empty() {
            break;
        }
        let s = live[rng.below(live.len() as u64) as usize];
        ops.push(streams[s][idx[s]].clone());
        idx[s] += 1;
        if rng.below(4) == 0 {
            now += rng.below(2500) as i64;
            ops.push(Op::Clock(now));
        }
    }
    ops.push(Op::Call(
        0,
        Ev::Part(PipelinePart {
            msn: 3,
            index: 0,
            duration_sec: 0.5,
            independent: true,
            bytes: Bytes::from_static(b"late"),
            gap: false,
        }),
    ));
    ops.push(Op::Call(0, Ev::End));
    ops.push(Op::Call(0, Ev::End));
    ops.push(Op::Call(0, Ev::Hint(Hint { msn: 1, index: 1 })));
    ops.push(Op::Clock(now + 100));
    ops.push(Op::Clock(now + 7000));
    ops.push(Op::Sleep(RETENTION_MS + 300));
    ops
}

fn closed_before_ready() -> Vec<Op> {
    vec![
        Op::Call(
            0,
            Ev::Init {
                version: 0,
                bytes: Bytes::from_static(b"i"),
                info: init_info("avc1.640028,mp4a.40.2", 640, 360),
            },
        ),
        Op::AddRendition(RenditionSpec {
            role: RenditionRole::Transcode,
            track: None,
            target_bitrate: Some(1),
        }),
        Op::Call(
            1,
            Ev::Init {
                version: 0,
                bytes: Bytes::from_static(b"i"),
                info: init_info("avc1.640028,mp4a.40.2", 640, 360),
            },
        ),
        Op::Call(1, Ev::End),
        Op::Call(0, Ev::End),
        Op::Call(
            0,
            Ev::Init {
                version: 1,
                bytes: Bytes::from_static(b"j"),
                info: init_info("avc1.640028,mp4a.40.2", 640, 360),
            },
        ),
        Op::Sleep(RETENTION_MS + 300),
    ]
}

#[tokio::test]
async fn hls_store_and_playlists_equal_node_after_every_operation() {
    in_local(async {
        let configs = make_configs();
        let spec = |role, track, target| RenditionSpec { role, track, target_bitrate: target };
        let scenarios: Vec<(&str, Vec<Op>)> = vec![
            ("pipeline_codec_change", pipeline_codec_change()),
            ("rig_two_renditions", rig_two_renditions(&configs)),
            ("rig_outage", rig_outage(&configs)),
            ("synthetic_primary_only", synthetic(1, false, &[])),
            ("synthetic_primary_only_ignored_calls", synthetic(2, true, &[])),
            (
                "synthetic_four_renditions",
                synthetic(
                    3,
                    true,
                    &[
                        spec(RenditionRole::Transcode, None, Some(800_000)),
                        spec(RenditionRole::Track, Some(1), None),
                        spec(RenditionRole::Compat, None, Some(6_000_000)),
                        spec(RenditionRole::Transcode, None, None),
                    ],
                ),
            ),
            ("synthetic_two_renditions_other_seed", synthetic(4, false, &[spec(RenditionRole::Track, Some(2), None), spec(RenditionRole::Compat, None, None)])),
            ("closed_before_ready", closed_before_ready()),
        ];
        let base = hls();
        let sets = [
            HlsConfig { max_segment_duration_sec: 2, window_sec: 6, retention_ms: RETENTION_MS, ..base.clone() },
            HlsConfig { max_segment_duration_sec: 2, window_sec: 6, retention_ms: RETENTION_MS, part_target_ms: 1000, ..base },
        ];
        let mut runs = Vec::new();
        let mut meta = Vec::new();
        for (name, ops) in &scenarios {
            let u = universe(ops);
            for (si, h) in sets.iter().enumerate() {
                runs.push(json!({ "hls": hls_json(h), "universe": universe_json(&u), "ops": ops.iter().map(op_json).collect::<Vec<_>>() }));
                meta.push((*name, si, ops, h, u_clone(&u)));
            }
        }
        let node = run_node(&node_script(), &json!({ "now": NOW, "runs": runs }));
        let node = node.as_array().unwrap();
        assert_eq!(node.len(), meta.len());
        let (mut total_ops, mut total_cmp, mut failures) = (0usize, 0usize, 0usize);
        for (k, (name, si, ops, h, u)) in meta.iter().enumerate() {
            let rust = run_rust(ops, h, u).await;
            let node_states = node[k].as_array().unwrap();
            assert_eq!(node_states.len(), rust.len());
            let mut diffs = Vec::new();
            let mut cmp = 0;
            for (i, op) in ops.iter().enumerate() {
                cmp += compare(i, op, &node_states[i], &rust[i], u, &mut diffs);
            }
            // sanity: the scenario produced real output (a playlist for the primary in at least one state)
            let with_playlist = rust.iter().filter(|s| s["pl"].as_object().is_some_and(|m| !m.is_empty())).count();
            println!("{name} (hls set {si}): {} operations, {cmp} comparisons, {} differences, {with_playlist} states with playlists", ops.len(), diffs.len());
            for d in diffs.iter().take(5) {
                println!("DIFF {d}");
            }
            failures += diffs.len();
            total_ops += ops.len();
            total_cmp += cmp;
        }
        println!("{} runs, {total_ops} operations, {total_cmp} comparisons, {failures} differences", meta.len());
        assert_eq!(failures, 0, "differences between the Rust and the Node store");
    })
    .await;
}

fn u_clone(u: &Universe) -> Universe {
    Universe {
        renditions: u.renditions,
        inits: u.inits.clone(),
        parts: u.parts.clone(),
        segs: u.segs.clone(),
    }
}
