//! Port of `node:src/metadata/messages.ts`: the messages of the metadata stream (design P3 §4.3, protocol version 2).
//! A message is a JSON object (`serde_json::Value`, keys in the order of the Node object literal); lines are written with
//! `crate::jsfmt::json_stringify`.

use serde_json::{Map, Value, json};

use crate::hls::playlist::{init_uri, part_uri, segment_uri};
use crate::hls::store::{RenditionSnapshot, StoreChange, StoreSnapshot};

/// One metadata-stream message.
pub type Message = Value;

/// A JS number as a JSON value (NaN and the infinities are `null`, as `JSON.stringify` writes them).
fn num(v: f64) -> Value {
    serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)
}

/// The connection directory relative to the media origin root (R5.4).
pub fn base_of(connection_id: &str) -> String {
    format!("live/{connection_id}/")
}

/// A rendition's directory relative to the media origin root: the connection directory for "0", else `r<id>/` below it (P9 D12).
pub fn rendition_base_of(connection_id: &str, rendition: &str) -> String {
    if rendition == "0" {
        base_of(connection_id)
    } else {
        format!("{}r{rendition}/", base_of(connection_id))
    }
}

/// Metadata protocol version (design P5 §4.3); changes only for incompatible changes. 2 = renditions (P9 D14).
pub const PROTOCOL_VERSION: u64 = 2;

pub fn hello_message(node_id: &str, boot_id: &str, heartbeat_interval_ms: u64) -> Message {
    json!({"type": "hello", "protocolVersion": PROTOCOL_VERSION, "nodeId": node_id, "bootId": boot_id, "heartbeatIntervalMs": heartbeat_interval_ms})
}

pub fn snapshot_end_message() -> Message {
    json!({"type": "snapshot_end"})
}

pub fn closed_message(connection_id: &str, ver: u64) -> Message {
    json!({"type": "closed", "ver": ver, "connectionId": connection_id})
}

fn rendition_entry(connection_id: &str, r: &RenditionSnapshot) -> Value {
    let v = &r.view;
    let mut m = Map::new();
    m.insert("rendition".into(), json!(r.id));
    m.insert(
        "base".into(),
        json!(rendition_base_of(connection_id, &r.id)),
    );
    m.insert("role".into(), json!(r.role.as_str()));
    if let Some(t) = r.track {
        m.insert("track".into(), json!(t));
    }
    if let Some(t) = r.target_bitrate {
        m.insert("targetBitrate".into(), json!(t));
    }
    m.insert("ended".into(), json!(r.ended));
    if r.removed {
        m.insert("removed".into(), json!(true));
    }
    m.insert("mediaSequence".into(), json!(v.media_sequence));
    m.insert(
        "discontinuitySequence".into(),
        json!(v.discontinuity_sequence),
    );
    m.insert(
        "inits".into(),
        Value::Array(
            r.inits
                .iter()
                .map(|i| {
                    json!({"version": i.version, "uri": init_uri(i.version), "codecs": i.info.codecs, "width": i.info.width, "height": i.info.height, "channels": i.info.channels, "sampleRate": i.info.sample_rate})
                })
                .collect(),
        ),
    );
    m.insert(
        "segments".into(),
        Value::Array(
            v.segments
                .iter()
                .map(|s| {
                    let mut o = Map::new();
                    o.insert("msn".into(), json!(s.msn));
                    o.insert("initVersion".into(), json!(s.init_version));
                    o.insert("discontinuity".into(), json!(s.discontinuity));
                    o.insert("programDateTime".into(), json!(s.program_date_time));
                    o.insert("complete".into(), json!(s.complete));
                    o.insert("durationSec".into(), num(s.duration_sec));
                    if s.complete {
                        o.insert("bitrate".into(), num(s.bitrate.unwrap_or(0.0)));
                        o.insert("frameRate".into(), num(s.frame_rate.unwrap_or(0.0)));
                        o.insert("uri".into(), json!(segment_uri(s.msn)));
                    }
                    o.insert(
                        "parts".into(),
                        Value::Array(
                            s.parts
                                .iter()
                                .map(|p| {
                                    let mut po = Map::new();
                                    po.insert("index".into(), json!(p.index));
                                    po.insert("durationSec".into(), num(p.duration_sec));
                                    po.insert("independent".into(), json!(p.independent));
                                    po.insert("bytes".into(), json!(p.bytes));
                                    if p.gap {
                                        po.insert("gap".into(), json!(true));
                                    }
                                    po.insert("uri".into(), json!(part_uri(s.msn, p.index)));
                                    Value::Object(po)
                                })
                                .collect(),
                        ),
                    );
                    Value::Object(o)
                })
                .collect(),
        ),
    );
    m.insert(
        "hint".into(),
        match &v.hint {
            None => Value::Null,
            Some(h) => json!({"msn": h.msn, "index": h.index, "uri": part_uri(h.msn, h.index)}),
        },
    );
    Value::Object(m)
}

/// The full state of one connection (`stream`): the connection fields and every rendition that has output (P9 D14).
pub fn stream_message(connection_id: &str, snap: &StoreSnapshot) -> Message {
    let primary = &snap.renditions[0].view; // the connection is visible only with its primary
    json!({
        "type": "stream",
        "ver": snap.ver,
        "connectionId": connection_id,
        "streamId": snap.stream_id,
        "base": base_of(connection_id),
        "targetDuration": primary.target_duration,
        "partTarget": num(primary.part_target_sec),
        "ended": snap.ended,
        "renditions": snap.renditions.iter().map(|r| rendition_entry(connection_id, r)).collect::<Vec<_>>(),
    })
}

/// The incremental message of a store change; `ended` becomes `closed`.
pub fn change_message(connection_id: &str, ver: u64, c: &StoreChange) -> Message {
    match c {
        StoreChange::RenditionAdded {
            rendition,
            role,
            track,
            target_bitrate,
            discontinuity_sequence,
        } => {
            let mut m = Map::new();
            m.insert("type".into(), json!("rendition_added"));
            m.insert("ver".into(), json!(ver));
            m.insert("connectionId".into(), json!(connection_id));
            m.insert("rendition".into(), json!(rendition));
            m.insert(
                "base".into(),
                json!(rendition_base_of(connection_id, rendition)),
            );
            m.insert("role".into(), json!(role.as_str()));
            if let Some(t) = track {
                m.insert("track".into(), json!(t));
            }
            if let Some(t) = target_bitrate {
                m.insert("targetBitrate".into(), json!(t));
            }
            m.insert(
                "discontinuitySequence".into(),
                json!(discontinuity_sequence),
            );
            Value::Object(m)
        }
        StoreChange::RenditionRemoved { rendition } => {
            json!({"type": "rendition_removed", "ver": ver, "connectionId": connection_id, "rendition": rendition})
        }
        StoreChange::Init {
            rendition,
            version,
            info,
        } => {
            json!({"type": "init", "ver": ver, "connectionId": connection_id, "rendition": rendition, "version": version, "uri": init_uri(*version), "codecs": info.codecs, "width": info.width, "height": info.height, "channels": info.channels, "sampleRate": info.sample_rate})
        }
        StoreChange::SegmentStart {
            rendition,
            msn,
            init_version,
            discontinuity,
            program_date_time,
        } => {
            json!({"type": "segment_start", "ver": ver, "connectionId": connection_id, "rendition": rendition, "msn": msn, "initVersion": init_version, "discontinuity": discontinuity, "programDateTime": program_date_time})
        }
        StoreChange::Part {
            rendition,
            msn,
            index,
            duration_sec,
            independent,
            bytes,
            gap,
        } => {
            let mut m = Map::new();
            m.insert("type".into(), json!("part"));
            m.insert("ver".into(), json!(ver));
            m.insert("connectionId".into(), json!(connection_id));
            m.insert("rendition".into(), json!(rendition));
            m.insert("msn".into(), json!(msn));
            m.insert("index".into(), json!(index));
            m.insert("durationSec".into(), num(*duration_sec));
            m.insert("independent".into(), json!(independent));
            m.insert("bytes".into(), json!(bytes));
            if *gap {
                m.insert("gap".into(), json!(true));
            }
            m.insert("uri".into(), json!(part_uri(*msn, *index)));
            Value::Object(m)
        }
        StoreChange::Hint {
            rendition,
            msn,
            index,
        } => {
            json!({"type": "hint", "ver": ver, "connectionId": connection_id, "rendition": rendition, "msn": msn, "index": index, "uri": part_uri(*msn, *index)})
        }
        StoreChange::SegmentEnd {
            rendition,
            msn,
            duration_sec,
            bitrate,
            frame_rate,
            media_sequence,
            discontinuity_sequence,
            gap,
        } => {
            let mut m = Map::new();
            m.insert("type".into(), json!("segment_end"));
            m.insert("ver".into(), json!(ver));
            m.insert("connectionId".into(), json!(connection_id));
            m.insert("rendition".into(), json!(rendition));
            m.insert("msn".into(), json!(msn));
            m.insert("durationSec".into(), num(*duration_sec));
            m.insert("bitrate".into(), num(*bitrate));
            m.insert("frameRate".into(), num(*frame_rate));
            if *gap {
                m.insert("gap".into(), json!(true));
            }
            m.insert("uri".into(), json!(segment_uri(*msn)));
            m.insert("mediaSequence".into(), json!(media_sequence));
            m.insert(
                "discontinuitySequence".into(),
                json!(discontinuity_sequence),
            );
            Value::Object(m)
        }
        StoreChange::Ended => closed_message(connection_id, ver),
    }
}

/// `RecordingMessage` of `node:src/recording/recorder.ts:8-23`: the messages the recorder produces (`key` is the full
/// object key, prefix included). M4: the recorder (the producer) is not ported yet; the hub forwards these as Node does.
#[derive(Clone, Debug, PartialEq)]
pub enum RecordingMessage {
    Init {
        connection_id: String,
        stream_id: String,
        rseq: u64,
        rendition: String,
        version: u32,
        key: String,
    },
    Segment {
        connection_id: String,
        stream_id: String,
        rseq: u64,
        rendition: String,
        msn: u64,
        /// `uploaded`, `dropped` or `gap`.
        status: &'static str,
        key: Option<String>,
        init_version: u32,
        discontinuity: bool,
        program_date_time: i64,
        duration_sec: f64,
    },
}

impl RecordingMessage {
    /// The message object, keys in the order of the Node object literals.
    pub fn to_message(&self) -> Message {
        match self {
            RecordingMessage::Init {
                connection_id,
                stream_id,
                rseq,
                rendition,
                version,
                key,
            } => {
                json!({"type": "recording_init", "connectionId": connection_id, "streamId": stream_id, "rseq": rseq, "rendition": rendition, "version": version, "key": key})
            }
            RecordingMessage::Segment {
                connection_id,
                stream_id,
                rseq,
                rendition,
                msn,
                status,
                key,
                init_version,
                discontinuity,
                program_date_time,
                duration_sec,
            } => {
                let mut m = Map::new();
                m.insert("type".into(), json!("recording_segment"));
                m.insert("connectionId".into(), json!(connection_id));
                m.insert("streamId".into(), json!(stream_id));
                m.insert("rseq".into(), json!(rseq));
                m.insert("rendition".into(), json!(rendition));
                m.insert("msn".into(), json!(msn));
                m.insert("status".into(), json!(status));
                if let Some(k) = key {
                    m.insert("key".into(), json!(k));
                }
                m.insert("initVersion".into(), json!(init_version));
                m.insert("discontinuity".into(), json!(discontinuity));
                m.insert("programDateTime".into(), json!(program_date_time));
                m.insert("durationSec".into(), num(*duration_sec));
                Value::Object(m)
            }
        }
    }
}
