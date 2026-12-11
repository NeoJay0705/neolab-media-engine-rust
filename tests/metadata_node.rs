//! RO: `src/metadata/{hub,messages,filter}.rs` against the Node engine (`$NODE_ENGINE_DIR/dist/metadata/hub.js` on a Node
//! `HlsStore`). One `node` subprocess runs a scripted store-event sequence into the Node store + `MetadataHub`; the Rust store +
//! hub run the same sequence in-process. Both use the same fixed store clock (`now`, a constant) and the same configuration
//! (batch N=100, T=2 ms, heartbeat 60 s, retention 150 ms, threshold 65536).
//!
//! Subscribers (each a response of the hub; the same list on both sides):
//!  - `all` (`{"shard":{"k":0,"n":1}}`, the "no filter" case: matches every stream), `s2` (`streamIds` of one stream), `s13`
//!    (`streamIds` of two, one of them never used), `shard0` and `shard1` (`{"shard":{"k":0|1,"n":2}}`): subscribed BEFORE any
//!    stream exists; `late` (shard 0/1) after two connections with renditions exist; `after` (shard 0/1) after the retention
//!    removed an ended connection; invalid bodies (`{}`, `[]`, empty `streamIds`, bad shard, not JSON), a 413 body, a 503 after
//!    `close`;
//!  - two slow subscribers: `slow` (shard 0/1) does not read from the start: 60 connections with 1500-character ids (the
//!    snapshot and incremental messages carry the id) push its backlog over the threshold, so it coalesces; changes (parts, an
//!    end, a recording message) arrive while it coalesces; it reads again later and receives the coalesced `stream` / `closed`
//!    messages; `slow2` (shard 0/1) coalesces like `slow` but never reads again; `stuck` (`streamIds` s2) never reads and has no backlog; both are
//!    destroyed by `close(deadline)` (the first while coalescing).
//!
//! Store events: two connections with the same streamId (`c1`, `c3` on `s1`), one on `s2`, renditions (compat, track) added and
//! removed, parts with hints, segments, a codec change (discontinuity, second init), an `end` of two connections (the retention
//! removes them), and recording messages (`recording_init`, `recording_segment` with and without `key`; M4 has the recorder).
//!
//! Compared per subscriber, in order: every message (JSON text of the wire, so key order and number text count; `hello`,
//! `stream`, `snapshot_end`, `change`, `closed`, `recording_*`, ...), the response status and the headers the hub sets, whether
//! the response ended / was destroyed, and, at checkpoints, `stats()` of every subscription (filter, queued, known, dirty,
//! pendingClosed, coalescing; `writableLength` is the transport's, not compared) and `subscriptionCount`. The Node side stands in
//! for the response with a controllable object (`blocked`: the write queue grows while the client does not read, `write` returns
//! false from 64 KiB on, `drain` on unblock); the Rust side uses a real `H1Server` response over an in-memory connection of 1
//! byte capacity (`Pipe::subscribe_with(.., 1, false)`), which is what the 1-byte difference of `writableLength` in the
//! coalescing threshold is chosen against (it was checked that no message of the scenario sits on the edge).
//!
//! The test prints the number of comparisons.

mod helpers;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use bytes::Bytes;
use helpers::hlsops::op_json;
use helpers::in_local;
use helpers::media::{Ev, hls};
use helpers::metadata::{Pipe, logger_to, metadata_config, settle, sleep};
use helpers::node::run_node;
use neolab_media_engine::config::HlsConfig;
use neolab_media_engine::hls::store::{HlsStore, StoreOptions};
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::rendition::{
    InitInfo, PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
    RenditionRole, RenditionSpec, as_pipeline_output,
};
use neolab_media_engine::metadata::hub::{MetadataHub, MetadataHubOptions};
use neolab_media_engine::metadata::messages::RecordingMessage;
use serde_json::{Value, json};

const NOW: i64 = 1_700_000_000_000;
const THRESHOLD: u64 = 65536;

#[derive(Clone, Debug)]
enum M {
    Out(String, String),
    Add(String, RenditionSpec),
    Rm(String, String),
    Call(String, usize, Ev),
    /// name, body, blocked (does not read)
    Sub(&'static str, String, bool),
    Unblock(&'static str),
    /// JSON in the TypeScript key order (the Node input) and the Rust value.
    Rec(Value, RecordingMessage),
    Sleep(u64),
    Stats(&'static str),
    /// `hub.close(ms)`
    Close(u64),
}

fn info(w: u32, codecs: &str) -> InitInfo {
    InitInfo {
        codecs: codecs.into(),
        width: w,
        height: 360,
        channels: 2,
        sample_rate: 48000,
    }
}

/// Segment `msn` of rendition `r` of `c` with `parts` parts and a hint after each but the last, then the segment end.
#[allow(clippy::too_many_arguments)]
fn segment(
    c: &str,
    r: usize,
    msn: u64,
    init_version: u32,
    parts: u32,
    pdt: i64,
    discontinuity: bool,
    end: bool,
) -> Vec<M> {
    let mut v = vec![M::Call(
        c.into(),
        r,
        Ev::SegmentStart(PipelineSegmentStart {
            msn,
            init_version,
            discontinuity,
            program_date_time: pdt,
            disc_before: if r == 0 { None } else { Some(0) },
        }),
    )];
    for i in 0..parts {
        v.push(M::Call(
            c.into(),
            r,
            Ev::Part(PipelinePart {
                msn,
                index: i,
                duration_sec: 0.5,
                independent: i == 0,
                bytes: Bytes::from(vec![(msn as u8).wrapping_add(i as u8); 30 + i as usize]),
                gap: false,
            }),
        ));
        if i + 1 < parts {
            v.push(M::Call(c.into(), r, Ev::Hint(Hint { msn, index: i + 1 })));
        }
    }
    if end {
        v.push(M::Call(
            c.into(),
            r,
            Ev::SegmentEnd(PipelineSegmentEnd {
                msn,
                duration_sec: 0.5 * parts as f64,
                frame_rate: 30.0,
                gap: false,
            }),
        ));
    }
    v
}

fn init(c: &str, r: usize, version: u32, w: u32) -> M {
    M::Call(
        c.into(),
        r,
        Ev::Init {
            version,
            bytes: Bytes::from(vec![version as u8 + 1; 40]),
            info: info(w, "avc1.64001f,mp4a.40.2"),
        },
    )
}

fn sub(name: &'static str, body: &str) -> M {
    M::Sub(name, body.into(), false)
}

fn rec_init(c: &str, s: &str, rseq: u64, rendition: &str, version: u32) -> M {
    let key = format!("rec/{c}/{rendition}/init-{version}.mp4");
    M::Rec(
        json!({"type": "recording_init", "connectionId": c, "streamId": s, "rseq": rseq, "rendition": rendition, "version": version, "key": key}),
        RecordingMessage::Init {
            connection_id: c.into(),
            stream_id: s.into(),
            rseq,
            rendition: rendition.into(),
            version,
            key,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn rec_segment(
    c: &str,
    s: &str,
    rseq: u64,
    rendition: &str,
    msn: u64,
    status: &'static str,
    with_key: bool,
) -> M {
    let key = with_key.then(|| format!("rec/{c}/{rendition}/seg-{msn}.m4s"));
    let mut j = json!({"type": "recording_segment", "connectionId": c, "streamId": s, "rseq": rseq, "rendition": rendition, "msn": msn, "status": status});
    if let Some(k) = &key {
        j["key"] = json!(k);
    }
    for (k, v) in [
        ("initVersion", json!(0)),
        ("discontinuity", json!(false)),
        ("programDateTime", json!(NOW + 1000)),
        ("durationSec", json!(1.5)),
    ] {
        j[k] = v;
    }
    M::Rec(
        j,
        RecordingMessage::Segment {
            connection_id: c.into(),
            stream_id: s.into(),
            rseq,
            rendition: rendition.into(),
            msn,
            status,
            key,
            init_version: 0,
            discontinuity: false,
            program_date_time: NOW + 1000,
            duration_sec: 1.5,
        },
    )
}

fn scenario() -> Vec<M> {
    let compat = RenditionSpec {
        role: RenditionRole::Compat,
        track: None,
        target_bitrate: Some(800_000),
    };
    let track = RenditionSpec {
        role: RenditionRole::Track,
        track: Some(2),
        target_bitrate: None,
    };
    let mut v: Vec<M> = vec![
        sub("all", r#"{"shard":{"k":0,"n":1}}"#),
        sub("s2", r#"{"streamIds":["s2"]}"#),
        sub("s13", r#"{"streamIds":["s1","s3"]}"#),
        sub("shard0", r#"{"shard":{"k":0,"n":2}}"#),
        sub("shard1", r#"{"shard":{"k":1,"n":2}}"#),
        M::Sub("slow", r#"{"shard":{"k":0,"n":1}}"#.into(), true),
        M::Sub("slow2", r#"{"shard":{"k":0,"n":1}}"#.into(), true),
        M::Sub("stuck", r#"{"streamIds":["s2"]}"#.into(), true),
        sub("bad_empty_object", "{}"),
        sub("bad_array", "[]"),
        sub("bad_empty_ids", r#"{"streamIds":[]}"#),
        sub("bad_shard", r#"{"shard":{"k":2,"n":2}}"#),
        sub("bad_json", "not json"),
        sub(
            "bad_two_keys",
            r#"{"streamIds":["s1"],"shard":{"k":0,"n":1}}"#,
        ),
        sub(
            "too_large",
            &format!("{{\"streamIds\":[\"{}\"]}}", "x".repeat(70_000)),
        ),
        M::Stats("subscribed"),
        // c1 / s1: a connection that is not visible before its first segment, then two segments with renditions
        M::Out("c1".into(), "s1".into()),
        init("c1", 0, 0, 640),
        M::Sleep(6),
    ];
    v.extend(segment("c1", 0, 0, 0, 3, NOW, false, true));
    v.push(M::Sleep(6));
    v.push(M::Add("c1".into(), compat));
    v.push(init("c1", 1, 0, 480));
    v.extend(segment("c1", 1, 0, 0, 2, NOW, false, true));
    v.push(M::Sleep(6));
    v.extend(segment("c1", 0, 1, 0, 2, NOW + 1500, false, false));
    v.push(M::Sleep(6));
    // c2 / s2
    v.push(M::Out("c2".into(), "s2".into()));
    v.push(init("c2", 0, 0, 1280));
    v.extend(segment("c2", 0, 0, 0, 2, NOW + 10, false, true));
    v.push(M::Add("c2".into(), track));
    v.push(init("c2", 1, 0, 320));
    v.extend(segment("c2", 1, 0, 0, 1, NOW + 10, false, true));
    v.push(M::Sleep(6));
    v.push(rec_init("c1", "s1", 1, "0", 0));
    v.push(rec_segment("c1", "s1", 2, "0", 0, "uploaded", true));
    v.push(rec_segment("c2", "s2", 1, "0", 0, "dropped", false));
    v.push(M::Sleep(6));
    v.push(M::Stats("two_connections"));
    // late subscribers: the snapshot has two connections with renditions
    v.push(sub("late", r#"{"shard":{"k":0,"n":1}}"#));
    v.push(sub("late_s1", r#"{"streamIds":["s1"]}"#));
    v.push(M::Sleep(6));
    // same streamId as c1, a codec change on c1, a rendition removed
    v.push(M::Out("c3".into(), "s1".into()));
    v.push(init("c3", 0, 0, 800));
    v.extend(segment("c3", 0, 0, 0, 2, NOW + 20, false, true));
    v.push(M::Sleep(6));
    v.push(init("c1", 0, 1, 1920));
    v.extend(segment("c1", 0, 2, 1, 2, NOW + 3000, true, true));
    v.push(M::Sleep(6));
    v.push(M::Rm("c1".into(), "1".into()));
    v.push(M::Sleep(6));
    v.extend(segment("c3", 0, 1, 0, 3, NOW + 1000, false, true));
    v.push(M::Sleep(6));
    // the slow subscriber: 60 big connections push the backlog over the threshold
    for i in 0..60 {
        let c = format!("big{i:02}-{}", "x".repeat(1500));
        v.push(M::Out(c.clone(), "sbig".into()));
        v.push(init(&c, 0, 0, 100));
        v.extend(segment(&c, 0, 0, 0, 1, NOW, false, false));
        v.push(M::Sleep(5));
    }
    v.push(M::Stats("coalescing"));
    // while it coalesces: changes of known and unknown connections, an end, a recording message (dropped for it)
    let c0 = format!("big00-{}", "x".repeat(1500));
    v.extend(segment(&c0, 0, 0, 0, 1, NOW, false, true));
    v.extend(segment("c3", 0, 2, 0, 2, NOW + 4000, false, true));
    v.push(M::Call(c0.clone(), 0, Ev::End));
    v.push(M::Out("c4".into(), "s2".into()));
    v.push(init("c4", 0, 0, 640));
    v.extend(segment("c4", 0, 0, 0, 1, NOW + 30, false, true));
    v.push(rec_segment("c3", "s1", 3, "0", 2, "gap", false));
    v.push(M::Sleep(10));
    v.push(M::Stats("coalescing_changes"));
    // ends of two connections: retention (150 ms) removes them
    v.push(M::Call("c2".into(), 0, Ev::End));
    v.push(M::Call("c3".into(), 0, Ev::End));
    v.push(M::Sleep(60));
    v.push(M::Unblock("slow"));
    v.push(M::Sleep(40));
    v.push(M::Stats("slow_read"));
    v.push(M::Sleep(250));
    v.push(sub("after", r#"{"shard":{"k":0,"n":1}}"#));
    v.push(M::Sleep(20));
    v.extend(segment("c1", 0, 3, 1, 2, NOW + 5000, false, true));
    v.push(rec_segment("c1", "s1", 4, "0", 3, "uploaded", true));
    v.push(M::Sleep(20));
    v.push(M::Stats("end"));
    v.push(M::Close(150));
    v.push(sub("closing", r#"{"shard":{"k":0,"n":1}}"#));
    v.push(M::Stats("closed"));
    v
}

fn m_json(m: &M) -> Value {
    match m {
        M::Out(c, s) => json!({"op": "output", "c": c, "s": s}),
        M::Add(c, spec) => {
            let mut o = op_json(&helpers::hlsops::Op::AddRendition(*spec));
            o["c"] = json!(c);
            o
        }
        M::Rm(c, id) => json!({"op": "removeRendition", "c": c, "id": id}),
        M::Call(c, r, ev) => {
            let mut o = op_json(&helpers::hlsops::Op::Call(*r, ev.clone()));
            o["c"] = json!(c);
            o
        }
        M::Sub(name, body, blocked) => {
            json!({"op": "sub", "name": name, "body": body, "blocked": blocked})
        }
        M::Unblock(name) => json!({"op": "unblock", "name": name}),
        M::Rec(j, _) => json!({"op": "rec", "msg": j}),
        M::Sleep(ms) => json!({"op": "sleep", "ms": ms}),
        M::Stats(l) => json!({"op": "stats", "label": l}),
        M::Close(ms) => json!({"op": "close", "ms": ms}),
    }
}

const NODE_BODY: &str = r#"
const { HlsStore } = await import(dir + "/dist/hls/store.js");
const { MetadataHub } = await import(dir + "/dist/metadata/hub.js");
const { createLogger } = await import(dir + "/dist/log/index.js");
const { EventEmitter } = await import("node:events");
const { Readable } = await import("node:stream");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

class Res extends EventEmitter {
  constructor(blocked) { super(); this.status = 0; this.headers = {}; this.chunks = []; this.held = []; this.destroyed = false;
    this.writableEnded = false; this.writableNeedDrain = false; this.writableLength = 0; this.blocked = blocked; this.finished = false; }
  writeHead(s, h = {}) { this.status = s; this.headers = Object.fromEntries(Object.entries(h).map(([k, v]) => [k.toLowerCase(), String(v)])); return this; }
  write(c) {
    const s = String(c);
    if (this.blocked) {
      this.held.push(s); this.writableLength += Buffer.byteLength(s);
      if (this.writableLength >= 65536) this.writableNeedDrain = true;
      return !this.writableNeedDrain;
    }
    this.chunks.push(s); return true;
  }
  end(c) {
    if (c !== undefined) this.write(c);
    this.writableEnded = true;
    if (!this.blocked) queueMicrotask(() => { this.emit("finish"); this.emit("close"); });
    return this;
  }
  destroy() { this.destroyed = true; this.held = []; queueMicrotask(() => this.emit("close")); return this; }
  unblock() {
    this.blocked = false; this.chunks.push(...this.held); this.held = []; this.writableLength = 0;
    const was = this.writableNeedDrain; this.writableNeedDrain = false;
    if (was) this.emit("drain");
    if (this.writableEnded) queueMicrotask(() => { this.emit("finish"); this.emit("close"); });
  }
}

const now = input.now;
const store = new HlsStore({ hls: input.hls, now: () => now, logger: createLogger(() => {}) });
const hub = new MetadataHub({
  nodeId: "node-test", bootId: "boot-test", metadata: input.metadata, store, logger: createLogger(() => {}),
  backlogThresholdBytes: input.threshold,
});
store.setObserver(hub);
const conns = new Map();
const subs = new Map();
const stats = [];
for (const op of input.ops) {
  const o = op.r === undefined ? undefined : conns.get(op.c)[op.r];
  switch (op.op) {
    case "output": conns.set(op.c, [store.output(op.c, op.s)]); break;
    case "addRendition": { const spec = { role: op.role }; if (op.track !== undefined) spec.track = op.track; if (op.targetBitrate !== undefined) spec.targetBitrate = op.targetBitrate; const l = conns.get(op.c); l.push(l[0].addRendition(spec)); break; }
    case "removeRendition": store.removeRendition(op.c, op.id); break;
    case "init": o.init(op.version, Buffer.from(op.bytes, "hex"), op.info); break;
    case "segmentStart": { const { op: _o, r: _r, c: _c, ...s } = op; o.segmentStart(s); break; }
    case "part": { const { op: _o, r: _r, c: _c, bytes, ...p } = op; o.part({ ...p, bytes: Buffer.from(bytes, "hex") }); break; }
    case "hint": o.hint({ msn: op.msn, index: op.index }); break;
    case "segmentEnd": { const { op: _o, r: _r, c: _c, ...s } = op; o.segmentEnd(s); break; }
    case "end": o.end(); break;
    case "sub": {
      const res = new Res(op.blocked);
      subs.set(op.name, res);
      const req = Readable.from([Buffer.from(op.body)]);
      await hub.handleSubscribe(req, res);
      break;
    }
    case "unblock": subs.get(op.name).unblock(); break;
    case "rec": hub.recording(op.msg.connectionId, op.msg.streamId, op.msg); break;
    case "sleep": await sleep(op.ms); break;
    case "stats": await sleep(1); stats.push({ label: op.label, count: hub.subscriptionCount, subs: hub.stats().map(({ writableLength, writableNeedDrain, ...s }) => s) }); break;
    case "close": await hub.close(op.ms); break;
  }
  await Promise.resolve();
}
await sleep(10);
const out = {};
for (const [name, r] of subs) {
  const rec = { status: r.status, headers: {}, ended: r.writableEnded, destroyed: r.destroyed && (!r.writableEnded || r.blocked) };
  for (const k of ["content-type", "cache-control", "content-length"]) if (r.headers[k] !== undefined) rec.headers[k] = r.headers[k];
  if (r.status !== 200) { if (r.status === 413) rec.headers.connection = r.headers.connection ?? null; rec.body = r.chunks.join(""); }
  else if (!r.blocked) rec.msgs = r.chunks.join("").split("\n").filter((l) => l !== "").flatMap((l) => JSON.parse(l).map((m) => JSON.stringify(m)));
  out[name] = rec;
}
store.close();
process.stdout.write(JSON.stringify({ subs: out, stats }), () => process.exit(0));
"#;

type Outs = HashMap<
    String,
    (
        Rc<neolab_media_engine::hls::store::ConnectionOutput>,
        Vec<Rc<dyn PipelineOutput>>,
    ),
>;

fn call(o: &dyn PipelineOutput, ev: &Ev) {
    match ev {
        Ev::Init {
            version,
            bytes,
            info,
        } => o.init(*version, bytes.clone(), info.clone()),
        Ev::SegmentStart(s) => o.segment_start(s.clone()),
        Ev::Part(p) => o.part(p.clone()),
        Ev::Hint(h) => o.hint(*h),
        Ev::SegmentEnd(s) => o.segment_end(s.clone()),
        Ev::End => o.end(),
        other => panic!("{other:?}"),
    }
}

fn stats_json(hub: &MetadataHub, label: &str) -> Value {
    let subs: Vec<Value> = hub
        .stats()
        .iter()
        .map(|s| {
            json!({"filter": s.filter, "queued": s.queued, "known": s.known, "dirty": s.dirty,
                   "pendingClosed": s.pending_closed, "coalescing": s.coalescing})
        })
        .collect();
    json!({"label": label, "count": hub.subscription_count(), "subs": subs})
}

async fn run_rust(ops: &[M], hls: &HlsConfig) -> Value {
    let logs: Rc<RefCell<Vec<String>>> = Rc::default();
    let store = HlsStore::new(StoreOptions {
        hls: hls.clone(),
        logger: Some(logger_to(&logs)),
        mono: Some(Rc::new(|| NOW)),
    });
    let hub = MetadataHub::new(MetadataHubOptions {
        node_id: "node-test".into(),
        boot_id: "boot-test".into(),
        metadata: metadata_config(100, 2, 30000, 60000),
        store: Rc::new(store.clone()),
        logger: logger_to(&logs),
        backlog_threshold_bytes: Some(THRESHOLD),
        mono: None,
    })
    .unwrap();
    store.set_observer(Rc::new(hub.clone())).unwrap();
    let mut conns: Outs = HashMap::new();
    let mut pipes: Vec<(&'static str, Pipe, bool)> = vec![];
    let mut stats = vec![];
    for op in ops {
        match op {
            M::Out(c, sid) => {
                let o = store.output(c, sid);
                conns.insert(c.clone(), (o.clone(), vec![o as Rc<dyn PipelineOutput>]));
            }
            M::Add(c, spec) => {
                let e = conns.get_mut(c).unwrap();
                let r = e.0.add_rendition(*spec);
                e.1.push(as_pipeline_output(r));
            }
            M::Rm(c, id) => {
                store.remove_rendition(c, id);
            }
            M::Call(c, r, ev) => call(conns[c].1[*r].as_ref(), ev),
            M::Sub(name, body, blocked) => {
                let p = Pipe::subscribe_gated(&hub, body, *blocked).await;
                pipes.push((name, p, *blocked));
            }
            M::Unblock(name) => {
                let e = pipes.iter_mut().find(|e| e.0 == *name).unwrap();
                e.1.set_reading(true);
                e.2 = false;
            }
            M::Rec(_, m) => hub.recording(m_conn(m), m_stream(m), m),
            M::Sleep(ms) => sleep(*ms).await,
            M::Stats(l) => {
                sleep(1).await;
                stats.push(stats_json(&hub, l));
            }
            M::Close(ms) => hub.close(*ms).await,
        }
        settle().await;
    }
    sleep(10).await;
    let mut subs = serde_json::Map::new();
    for (name, p, blocked) in &pipes {
        let res = p.response();
        let status = p.status();
        let mut headers = serde_json::Map::new();
        for k in ["content-type", "cache-control", "content-length"] {
            if let Some(v) = p.header(k) {
                headers.insert(k.into(), json!(v));
            }
        }
        // `destroyed` of a response that ended is the transport's (true once the connection closed), not the hub's, unless the
        // client never read (`stuck`: the hub destroys it at the close deadline)
        let ended = res.writable_ended();
        let mut rec = json!({"status": status, "ended": ended, "destroyed": res.destroyed() && (!ended || *blocked)});
        if status != 200 {
            if status == 413 {
                headers.insert("connection".into(), json!(p.header("connection")));
            }
            rec["body"] = json!(String::from_utf8_lossy(&p.raw_body()));
        } else if !blocked {
            rec["msgs"] = json!(p.flat().iter().map(|m| m.to_string()).collect::<Vec<_>>());
        }
        rec["headers"] = Value::Object(headers);
        subs.insert((*name).into(), rec);
    }
    store.close();
    json!({"subs": subs, "stats": stats})
}

fn m_conn(m: &RecordingMessage) -> &str {
    match m {
        RecordingMessage::Init { connection_id, .. }
        | RecordingMessage::Segment { connection_id, .. } => connection_id,
    }
}
fn m_stream(m: &RecordingMessage) -> &str {
    match m {
        RecordingMessage::Init { stream_id, .. } | RecordingMessage::Segment { stream_id, .. } => {
            stream_id
        }
    }
}

fn cut(v: &Value) -> String {
    let s = v.to_string();
    if s.len() > 300 {
        format!("{}…", &s[..300])
    } else {
        s
    }
}

/// Compares two JSON values; counts a comparison per leaf-level item (message, field) and records the differences.
fn compare(path: &str, node: &Value, rust: &Value, n: &mut usize, diffs: &mut Vec<String>) {
    match (node, rust) {
        (Value::Object(a), Value::Object(b)) => {
            let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                compare(
                    &format!("{path}.{k}"),
                    a.get(k).unwrap_or(&Value::Null),
                    b.get(k).unwrap_or(&Value::Null),
                    n,
                    diffs,
                );
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            *n += 1;
            if a.len() != b.len() {
                diffs.push(format!("{path}: length node {} rust {}", a.len(), b.len()));
            }
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                compare(&format!("{path}[{i}]"), x, y, n, diffs);
            }
        }
        _ => {
            *n += 1;
            if node != rust {
                diffs.push(format!(
                    "{path}:\n  node: {}\n  rust: {}",
                    cut(node),
                    cut(rust)
                ));
            }
        }
    }
}

/// RO: the metadata hub of Rust and of Node, fed the same store events, send the same messages to every subscriber.
#[tokio::test]
async fn metadata_hub_matches_node() {
    in_local(async {
        let mut cfg = hls();
        cfg.max_segment_duration_sec = 1;
        cfg.window_sec = 3;
        cfg.retention_ms = 150;
        let ops = scenario();
        let input = json!({
            "now": NOW,
            "hls": {"partTargetMs": cfg.part_target_ms, "segmentTargetMs": cfg.segment_target_ms,
                    "maxSegmentDurationSec": cfg.max_segment_duration_sec, "extraWindowSegments": 0,
                    "retentionMs": cfg.retention_ms},
            "metadata": {"batchMaxMessages": 100, "batchMaxWaitMs": 2, "noProgressTimeoutMs": 30000, "heartbeatIntervalMs": 60000},
            "threshold": THRESHOLD,
            "ops": ops.iter().map(m_json).collect::<Vec<_>>(),
        });
        let node = run_node(NODE_BODY, &input);
        let rust = run_rust(&ops, &cfg).await;
        let (mut n, mut diffs) = (0, vec![]);
        compare("", &node, &rust, &mut n, &mut diffs);
        let total_msgs: usize = node["subs"].as_object().unwrap().values().map(|s| s["msgs"].as_array().map_or(0, Vec::len)).sum();
        println!("metadata_node: {n} comparisons, {total_msgs} messages, {} subscribers, {} stats checkpoints", node["subs"].as_object().unwrap().len(), node["stats"].as_array().unwrap().len());
        for (name, s) in node["subs"].as_object().unwrap() {
            println!("  {name}: status {} messages {} ended {} destroyed {}", s["status"], s["msgs"].as_array().map_or(0, Vec::len), s["ended"], s["destroyed"]);
        }
        for s in node["stats"].as_array().unwrap() {
            println!("  stats {}: count {} coalescing {:?}", s["label"], s["count"], s["subs"].as_array().unwrap().iter().map(|x| x["coalescing"].as_bool().unwrap()).collect::<Vec<_>>());
        }
        assert!(diffs.is_empty(), "{} differences:\n{}", diffs.len(), diffs.iter().take(15).cloned().collect::<Vec<_>>().join("\n"));
    })
    .await;
}
