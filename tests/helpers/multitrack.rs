//! Port of `test/helpers/multitrack.ts` (V4 helpers): FFmpeg encodes of one synthetic source and their packaging as E-RTMP
//! multitrack messages.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use bytes::Bytes;

use super::codec_vectors::{
    MtTrack, MultitrackKind, ex_audio_multitrack, ex_video_multitrack, si24,
};
use super::media::read_flv;

pub const FRAME_MS: i64 = 40; // 25 fps
pub const SECONDS: u32 = 6;

pub struct EncodeOptions {
    pub size: &'static str,
    /// B-frames (`-bf`).
    pub bf: u32,
    /// `-force_key_frames` argument; default: a keyframe every second (the same frames in every aligned encode).
    pub keys: Option<&'static str>,
    /// Test tone frequency / AAC channel count of the track's audio.
    pub freq: u32,
    pub channels: u32,
}

pub const ALIGNED_KEYS: &str = "expr:gte(t,n_forced*1)";

/// The FFmpeg command line of one encode (video + AAC audio, FLV).
pub fn encode_args(out: &str, o: &EncodeOptions) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push(format!("testsrc=size={}:rate=25", o.size));
    a.extend(["-f", "lavfi", "-i"].map(String::from));
    a.push(format!("sine=frequency={}:sample_rate=48000", o.freq));
    a.extend(["-t".to_string(), SECONDS.to_string()]);
    a.extend(
        [
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-bf",
        ]
        .map(String::from),
    );
    a.push(o.bf.to_string());
    a.extend(["-g", "1000", "-force_key_frames"].map(String::from));
    a.push(o.keys.unwrap_or(ALIGNED_KEYS).to_string());
    a.extend(["-sc_threshold", "0", "-c:a", "aac", "-ac"].map(String::from));
    a.push(o.channels.to_string());
    a.extend(["-f".to_string(), "flv".to_string(), out.to_string()]);
    a
}

pub fn encode_track(out: &Path, o: &EncodeOptions) {
    let r = Command::new("ffmpeg")
        .args(encode_args(out.to_str().unwrap(), o))
        .output()
        .expect("ffmpeg");
    if !r.status.success() {
        panic!("ffmpeg failed: {}", String::from_utf8_lossy(&r.stderr));
    }
}

#[derive(Clone, Debug)]
pub struct SourceFrame {
    pub dts: i64,
    pub cts: i32,
    pub key: bool,
    /// AVCC NAL units.
    pub nals: Bytes,
}

#[derive(Clone, Debug)]
pub struct AacSample {
    pub ts: i64,
    pub data: Bytes,
}

/// The packets of an FFmpeg-written FLV (legacy H.264 / AAC tags).
#[derive(Clone, Debug, Default)]
pub struct Source {
    pub avc_c: Bytes,
    pub asc: Bytes,
    pub frames: Vec<SourceFrame>,
    pub aac: Vec<AacSample>,
}

pub fn load_source(path: &Path) -> Source {
    let mut src = Source::default();
    for t in read_flv(path) {
        if t.kind == 9 {
            if t.body[1] == 0 {
                src.avc_c = t.body.slice(5..);
            } else if t.body[1] == 1 {
                let raw = (i32::from(t.body[2]) << 16)
                    | (i32::from(t.body[3]) << 8)
                    | i32::from(t.body[4]);
                src.frames.push(SourceFrame {
                    dts: i64::from(t.ts),
                    cts: (raw << 8) >> 8,
                    key: t.body[0] >> 4 == 1,
                    nals: t.body.slice(5..),
                });
            }
        } else if t.kind == 8 {
            if t.body[1] == 0 {
                src.asc = t.body.slice(2..);
            } else if t.body[1] == 1 {
                src.aac.push(AacSample {
                    ts: i64::from(t.ts),
                    data: t.body.slice(2..),
                });
            }
        }
    }
    // FFmpeg's FLV muxer starts the timestamps at the earliest packet (the audio priming): the video starts at 0 here
    let shift = src.frames.first().map_or(0, |f| f.dts);
    for f in &mut src.frames {
        f.dts -= shift;
    }
    for a in &mut src.aac {
        a.ts = (a.ts - shift).max(0);
    }
    src
}

pub fn key_indexes(s: &Source) -> Vec<usize> {
    s.frames
        .iter()
        .enumerate()
        .filter_map(|(i, f)| f.key.then_some(i))
        .collect()
}

#[derive(Clone, Debug)]
pub struct Msg {
    /// 8 audio, 9 video.
    pub kind: u8,
    pub ts: u32,
    pub body: Bytes,
}

pub struct VideoTrackOpts<'a> {
    pub id: u8,
    pub src: &'a Source,
    /// Added to every composition time: gives an encode without B-frames the PTS of one with (equal keyframe PTS).
    pub cts_offset_ms: i32,
    /// Replaces a frame's packet timestamp (index -> ms relative to the stream start): misbehaving encoders.
    pub ts_override: HashMap<usize, i64>,
}

impl<'a> VideoTrackOpts<'a> {
    pub fn new(id: u8, src: &'a Source) -> Self {
        VideoTrackOpts {
            id,
            src,
            cts_offset_ms: 0,
            ts_override: HashMap::new(),
        }
    }
    pub fn cts(mut self, ms: i32) -> Self {
        self.cts_offset_ms = ms;
        self
    }
    pub fn ts_override(mut self, i: usize, ms: i64) -> Self {
        self.ts_override.insert(i, ms);
        self
    }
}

pub struct StreamOptions<'a> {
    /// How the tracks of one timestamp are packed: `One` = a OneTrack message each; `Many` / `ManyCodecs` = one message for
    /// all tracks.
    pub kind: MultitrackKind,
    pub video: Vec<VideoTrackOpts<'a>>,
    pub audio: Vec<(u8, &'a Source)>,
    /// Added to every RTMP timestamp (mod 2^32).
    pub ts_base: u64,
    /// `One`: a secondary track's frame is sent before the primary's frame of the same timestamp.
    pub second_first: bool,
    /// Number of video frames to send (default: all).
    pub frames: Option<usize>,
}

impl<'a> StreamOptions<'a> {
    pub fn new(
        kind: MultitrackKind,
        video: Vec<VideoTrackOpts<'a>>,
        audio: Vec<(u8, &'a Source)>,
    ) -> Self {
        StreamOptions {
            kind,
            video,
            audio,
            ts_base: 0,
            second_first: false,
            frames: None,
        }
    }
}

/// The message sequence of a multitrack stream: configurations, then video frames (all tracks at one timestamp together for
/// `Many` / `ManyCodecs`) interleaved with audio frames by timestamp. Track frames at the same index share DTS; the frame
/// type of a message is the first track's (the tracks of a "many" message must agree on keyframes).
pub fn build_stream(o: &StreamOptions) -> Vec<Msg> {
    let at = |ms: i64| -> u32 { ((o.ts_base as i64 + ms) as u64 & 0xffff_ffff) as u32 };
    let mut out: Vec<Msg> = Vec::new();
    let cfg_v: Vec<MtTrack> = o
        .video
        .iter()
        .map(|v| MtTrack {
            track_id: v.id,
            cc: "avc1".to_string(),
            data: v.src.avc_c.to_vec(),
        })
        .collect();
    let cfg_a: Vec<MtTrack> = o
        .audio
        .iter()
        .map(|(id, s)| MtTrack {
            track_id: *id,
            cc: "mp4a".to_string(),
            data: s.asc.to_vec(),
        })
        .collect();
    let pack = |kind: MultitrackKind, tracks: Vec<MtTrack>| -> Vec<Vec<MtTrack>> {
        if kind == MultitrackKind::One {
            tracks.into_iter().map(|t| vec![t]).collect()
        } else {
            vec![tracks]
        }
    };
    for t in pack(o.kind, cfg_a) {
        out.push(Msg {
            kind: 8,
            ts: at(0),
            body: ex_audio_multitrack(0, o.kind, &t, None),
        });
    }
    for t in pack(o.kind, cfg_v) {
        out.push(Msg {
            kind: 9,
            ts: at(0),
            body: ex_video_multitrack(1, 0, o.kind, &t, None),
        });
    }

    struct Timed {
        ms: i64,
        order: u8,
        msg: Msg,
    }
    let n = o.frames.unwrap_or(o.video[0].src.frames.len());
    let mut timed: Vec<Timed> = Vec::new();
    for i in 0..n {
        let dts = o.video[0].src.frames[i].dts;
        let per_track: Vec<(&VideoTrackOpts, &SourceFrame, MtTrack)> = o
            .video
            .iter()
            .map(|v| {
                let f = &v.src.frames[i];
                if f.dts != dts {
                    panic!("frame {i}: DTS {} != {dts}", f.dts);
                }
                let mut data = si24(f.cts + v.cts_offset_ms).to_vec();
                data.extend_from_slice(&f.nals);
                (
                    v,
                    f,
                    MtTrack {
                        track_id: v.id,
                        cc: "avc1".to_string(),
                        data,
                    },
                )
            })
            .collect();
        if o.kind != MultitrackKind::One && per_track.iter().any(|t| t.1.key != per_track[0].1.key)
        {
            panic!("frame {i}: tracks of one message disagree on the keyframe");
        }
        if o.kind == MultitrackKind::One {
            let order: Vec<usize> = if o.second_first {
                (1..per_track.len()).chain(std::iter::once(0)).collect()
            } else {
                (0..per_track.len()).collect()
            };
            for k in order {
                let (v, f, track) = &per_track[k];
                let ts = v.ts_override.get(&i).copied().unwrap_or(dts);
                timed.push(Timed {
                    ms: dts,
                    order: 0,
                    msg: Msg {
                        kind: 9,
                        ts: at(ts),
                        body: ex_video_multitrack(
                            if f.key { 1 } else { 2 },
                            1,
                            MultitrackKind::One,
                            std::slice::from_ref(track),
                            None,
                        ),
                    },
                });
            }
        } else {
            let tracks: Vec<MtTrack> = per_track
                .iter()
                .map(|t| MtTrack {
                    track_id: t.2.track_id,
                    cc: t.2.cc.clone(),
                    data: t.2.data.clone(),
                })
                .collect();
            timed.push(Timed {
                ms: dts,
                order: 0,
                msg: Msg {
                    kind: 9,
                    ts: at(dts),
                    body: ex_video_multitrack(
                        if per_track[0].1.key { 1 } else { 2 },
                        1,
                        o.kind,
                        &tracks,
                        None,
                    ),
                },
            });
        }
    }
    let frames = o.audio.first().map_or(0, |a| a.1.aac.len());
    let last_ms = timed.last().map_or(0, |t| t.ms);
    for j in 0..frames {
        let ts = o.audio[0].1.aac[j].ts;
        if ts > last_ms {
            break;
        }
        let tracks: Vec<MtTrack> = o
            .audio
            .iter()
            .map(|(id, s)| MtTrack {
                track_id: *id,
                cc: "mp4a".to_string(),
                data: s.aac[j].data.to_vec(),
            })
            .collect();
        for t in pack(o.kind, tracks) {
            timed.push(Timed {
                ms: ts,
                order: 1,
                msg: Msg {
                    kind: 8,
                    ts: at(ts),
                    body: ex_audio_multitrack(1, o.kind, &t, None),
                },
            });
        }
    }
    timed.sort_by(|a, b| a.ms.cmp(&b.ms).then(a.order.cmp(&b.order))); // stable
    out.extend(timed.into_iter().map(|t| t.msg));
    out
}
