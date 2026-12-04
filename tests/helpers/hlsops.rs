//! Operations on a store's pipeline output shared by the Rust-vs-Node comparison tests (`hls_node.rs`, `http_node.rs`): the
//! `Op` list, its JSON form and the Node interpreter of it.

use neolab_media_engine::media::rendition::{RenditionRole, RenditionSpec};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::media::Ev;

#[derive(Clone, Debug)]
pub enum Op {
    Clock(i64),
    Sleep(u64),
    AddRendition(RenditionSpec),
    RemoveRendition(String),
    /// A pipeline output call on rendition `r` (0 = primary; extra renditions in creation order).
    Call(usize, Ev),
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn sha(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

pub fn role_str(r: RenditionRole) -> &'static str {
    r.as_str()
}

pub fn op_json(op: &Op) -> Value {
    match op {
        Op::Clock(n) => json!({ "op": "clock", "now": n }),
        Op::Sleep(ms) => json!({ "op": "sleep", "ms": ms }),
        Op::AddRendition(s) => {
            let mut o = json!({ "op": "addRendition", "role": role_str(s.role) });
            if let Some(t) = s.track {
                o["track"] = json!(t);
            }
            if let Some(t) = s.target_bitrate {
                o["targetBitrate"] = json!(t);
            }
            o
        }
        Op::RemoveRendition(id) => json!({ "op": "removeRendition", "id": id }),
        Op::Call(r, ev) => {
            let mut o = match ev {
                Ev::Init {
                    version,
                    bytes,
                    info,
                } => json!({
                    "op": "init", "version": version, "bytes": hex(bytes),
                    "info": { "codecs": info.codecs, "width": info.width, "height": info.height,
                              "channels": info.channels, "sampleRate": info.sample_rate },
                }),
                Ev::SegmentStart(s) => {
                    let mut o = json!({
                        "op": "segmentStart", "msn": s.msn, "initVersion": s.init_version,
                        "discontinuity": s.discontinuity, "programDateTime": s.program_date_time,
                    });
                    if let Some(d) = s.disc_before {
                        o["discBefore"] = json!(d);
                    }
                    o
                }
                Ev::Part(p) => {
                    let mut o = json!({
                        "op": "part", "msn": p.msn, "index": p.index, "durationSec": p.duration_sec,
                        "independent": p.independent, "bytes": hex(&p.bytes),
                    });
                    if p.gap {
                        o["gap"] = json!(true);
                    }
                    o
                }
                Ev::Hint(h) => json!({ "op": "hint", "msn": h.msn, "index": h.index }),
                Ev::SegmentEnd(s) => {
                    let mut o = json!({ "op": "segmentEnd", "msn": s.msn, "durationSec": s.duration_sec, "frameRate": s.frame_rate });
                    if s.gap {
                        o["gap"] = json!(true);
                    }
                    o
                }
                Ev::End => json!({ "op": "end" }),
                other => panic!("{other:?}"),
            };
            o["r"] = json!(r);
            o
        }
    }
}

/// JavaScript: `applyOp(op, ctx)`, the Node side of `Op` (`ctx`: `{ store, outs, setNow }`; `sleep` is async).
pub const APPLY_JS: &str = r#"
async function applyOp(op, ctx) {
  const o = op.r === undefined ? undefined : ctx.outs[op.r];
  switch (op.op) {
    case "clock": ctx.setNow(op.now); break;
    case "sleep": await new Promise((r) => setTimeout(r, op.ms)); break;
    case "addRendition": { const spec = { role: op.role }; if (op.track !== undefined) spec.track = op.track; if (op.targetBitrate !== undefined) spec.targetBitrate = op.targetBitrate; ctx.outs.push(ctx.outs[0].addRendition(spec)); break; }
    case "removeRendition": ctx.store.removeRendition("c1", op.id); break;
    case "init": o.init(op.version, Buffer.from(op.bytes, "hex"), op.info); break;
    case "segmentStart": { const { op: _o, r: _r, ...s } = op; o.segmentStart(s); break; }
    case "part": { const { op: _o, r: _r, bytes, ...p } = op; o.part({ ...p, bytes: Buffer.from(bytes, "hex") }); break; }
    case "hint": o.hint({ msn: op.msn, index: op.index }); break;
    case "segmentEnd": { const { op: _o, r: _r, ...s } = op; o.segmentEnd(s); break; }
    case "end": o.end(); break;
  }
}
"#;
