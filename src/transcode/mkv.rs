//! Port of `node:src/transcode/mkv.ts`.
//!
//! Live Matroska writer for the FFmpeg input (P9 design D15; the layout was verified by the V11 spike): EBML header, a
//! Segment and Clusters of unknown size (1-byte `0xFF`), Tracks before the first Cluster, a `Timecode` per Cluster and
//! SimpleBlocks in decode order whose timestamp is the PTS in ms. Time unit 1 ms (`TimecodeScale` 1 000 000).
//!
//! Types: Node's `Buffer` results are `Vec<u8>`; the integer timestamps (`Number.isInteger` is a type here) are `i64`; a
//! `throw new Error(…)` is an `Err(MkvError)` with the same text.

use std::fmt;

use bytes::Bytes;

use crate::media::avc::VideoCodec;

/// `MkvAudioCodec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MkvAudioCodec {
    Opus,
    Flac,
    Ac3,
}

/// `MkvVideoTrack`.
#[derive(Clone, Debug)]
pub struct MkvVideoTrack {
    pub number: u32,
    pub codec: VideoCodec,
    /// avcC / hvcC / av1C record (mandatory for H.264 and HEVC).
    pub codec_private: Bytes,
    pub width: u32,
    pub height: u32,
    /// The source frame duration, ns (sets the frame rate of FFmpeg's filter graph and encoder).
    pub default_duration_ns: f64,
}

/// The audio input track (T8b fills `codecPrivate`: OpusHead / `fLaC` + STREAMINFO block / none for AC-3).
#[derive(Clone, Debug)]
pub struct MkvAudioTrack {
    pub number: u32,
    pub codec: MkvAudioCodec,
    pub codec_private: Option<Bytes>,
    pub sample_rate: u32,
    pub channels: u32,
    /// Opus only: pre-skip in 48 kHz samples (`CodecDelay`; `SeekPreRoll` is 80 ms).
    pub pre_skip: Option<u32>,
}

/// `MkvTrack` (`kind: "video" | "audio"`).
#[derive(Clone, Debug)]
pub enum MkvTrack {
    Video(MkvVideoTrack),
    Audio(MkvAudioTrack),
}

impl MkvTrack {
    fn number(&self) -> u32 {
        match self {
            MkvTrack::Video(t) => t.number,
            MkvTrack::Audio(t) => t.number,
        }
    }
}

/// The `Error` the writer throws (`mkv: no tracks`, `mkv: bad track number`, `mkv: bad timestamp <n>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MkvError(pub String);

impl fmt::Display for MkvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MkvError {}

fn video_codec_id(c: VideoCodec) -> &'static str {
    match c {
        VideoCodec::Avc1 => "V_MPEG4/ISO/AVC",
        VideoCodec::Hvc1 => "V_MPEGH/ISO/HEVC",
        VideoCodec::Av01 => "V_AV1",
    }
}

fn audio_codec_id(c: MkvAudioCodec) -> &'static str {
    match c {
        MkvAudioCodec::Opus => "A_OPUS",
        MkvAudioCodec::Flac => "A_FLAC",
        MkvAudioCodec::Ac3 => "A_AC3",
    }
}

/// Element IDs (they include their length marker bits): Node's `ID`.
pub mod id {
    pub const EBML: u32 = 0x1a45dfa3;
    pub const EBML_VERSION: u32 = 0x4286;
    pub const EBML_READ_VERSION: u32 = 0x42f7;
    pub const EBML_MAX_ID_LENGTH: u32 = 0x42f2;
    pub const EBML_MAX_SIZE_LENGTH: u32 = 0x42f3;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const DOC_TYPE_VERSION: u32 = 0x4287;
    pub const DOC_TYPE_READ_VERSION: u32 = 0x4285;
    pub const SEGMENT: u32 = 0x18538067;
    pub const INFO: u32 = 0x1549a966;
    pub const TIMECODE_SCALE: u32 = 0x2ad7b1;
    pub const MUXING_APP: u32 = 0x4d80;
    pub const WRITING_APP: u32 = 0x5741;
    pub const TRACKS: u32 = 0x1654ae6b;
    pub const TRACK_ENTRY: u32 = 0xae;
    pub const TRACK_NUMBER: u32 = 0xd7;
    pub const TRACK_UID: u32 = 0x73c5;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_LACING: u32 = 0x9c;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63a2;
    pub const DEFAULT_DURATION: u32 = 0x23e383;
    pub const CODEC_DELAY: u32 = 0x56aa;
    pub const SEEK_PRE_ROLL: u32 = 0x56bb;
    pub const VIDEO: u32 = 0xe0;
    pub const PIXEL_WIDTH: u32 = 0xb0;
    pub const PIXEL_HEIGHT: u32 = 0xba;
    pub const AUDIO: u32 = 0xe1;
    pub const SAMPLING_FREQUENCY: u32 = 0xb5;
    pub const CHANNELS: u32 = 0x9f;
    pub const CLUSTER: u32 = 0x1f43b675;
    pub const TIMECODE: u32 = 0xe7;
    pub const SIMPLE_BLOCK: u32 = 0xa3;
}

const UNKNOWN_SIZE: [u8; 1] = [0xff];

fn id_buf(id: u32) -> Vec<u8> {
    let n = if id > 0xffffff {
        4
    } else if id > 0xffff {
        3
    } else if id > 0xff {
        2
    } else {
        1
    };
    let mut b = vec![0u8; n];
    for i in 0..n {
        b[n - 1 - i] = ((id >> (8 * i)) & 0xff) as u8;
    }
    b
}

/// EBML variable-length size, minimal length (all-ones is reserved for "unknown").
pub fn size_buf(n: u64) -> Vec<u8> {
    let mut len = 1usize;
    while n >= (1u64 << (7 * len)) - 1 {
        len += 1;
    }
    let mut b = vec![0u8; len];
    let mut v = n;
    for i in (0..len).rev() {
        b[i] = (v % 256) as u8;
        v /= 256;
    }
    b[0] |= (0x80u32 >> (len - 1)) as u8;
    b
}

fn el(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = id_buf(id);
    out.extend_from_slice(&size_buf(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

fn uint(v: u64) -> Vec<u8> {
    let mut n = 1usize;
    while n < 8 && v >= (1u64 << (8 * n)) {
        n += 1;
    }
    let mut b = vec![0u8; n];
    let mut x = v;
    for i in (0..n).rev() {
        b[i] = (x % 256) as u8;
        x /= 256;
    }
    b
}

fn e_uint(id: u32, v: u64) -> Vec<u8> {
    el(id, &uint(v))
}

fn e_str(id: u32, s: &str) -> Vec<u8> {
    // `Buffer.from(s, "latin1")`: every string here is ASCII.
    let bytes: Vec<u8> = s.chars().map(|c| c as u32 as u8).collect();
    el(id, &bytes)
}

fn e_float(id: u32, v: f64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

/// A new Cluster starts after this much relative time (the block offset is a signed 16 bit ms value).
const MAX_CLUSTER_SPAN_MS: i64 = 30_000;

/// `Math.round` for a value that is used as a non-negative integer.
fn js_round_u64(x: f64) -> u64 {
    x.round() as u64
}

pub struct MkvWriter {
    tracks: Vec<MkvTrack>,
    cluster_ms: Option<i64>,
}

impl MkvWriter {
    /// `new MkvWriter(tracks)`.
    pub fn new(tracks: Vec<MkvTrack>) -> Result<MkvWriter, MkvError> {
        if tracks.is_empty() {
            return Err(MkvError("mkv: no tracks".into()));
        }
        for t in &tracks {
            if t.number() < 1 || t.number() > 126 {
                return Err(MkvError("mkv: bad track number".into()));
            }
        }
        Ok(MkvWriter {
            tracks,
            cluster_ms: None,
        })
    }

    /// EBML header, the Segment start and the Tracks (written once, first).
    pub fn header(&self) -> Vec<u8> {
        let mut ebml_payload = Vec::new();
        ebml_payload.extend(e_uint(id::EBML_VERSION, 1));
        ebml_payload.extend(e_uint(id::EBML_READ_VERSION, 1));
        ebml_payload.extend(e_uint(id::EBML_MAX_ID_LENGTH, 4));
        ebml_payload.extend(e_uint(id::EBML_MAX_SIZE_LENGTH, 8));
        ebml_payload.extend(e_str(id::DOC_TYPE, "matroska"));
        ebml_payload.extend(e_uint(id::DOC_TYPE_VERSION, 4));
        ebml_payload.extend(e_uint(id::DOC_TYPE_READ_VERSION, 2));
        let ebml = el(id::EBML, &ebml_payload);

        let mut info_payload = Vec::new();
        info_payload.extend(e_uint(id::TIMECODE_SCALE, 1_000_000));
        info_payload.extend(e_str(id::MUXING_APP, "neolab-media-engine"));
        info_payload.extend(e_str(id::WRITING_APP, "neolab-media-engine"));
        let info = el(id::INFO, &info_payload);

        let mut entries = Vec::new();
        for t in &self.tracks {
            let (number, is_video, codec_id) = match t {
                MkvTrack::Video(v) => (v.number, true, video_codec_id(v.codec)),
                MkvTrack::Audio(a) => (a.number, false, audio_codec_id(a.codec)),
            };
            let mut p: Vec<u8> = Vec::new();
            p.extend(e_uint(id::TRACK_NUMBER, u64::from(number)));
            p.extend(e_uint(id::TRACK_UID, u64::from(number)));
            p.extend(e_uint(id::TRACK_TYPE, if is_video { 1 } else { 2 }));
            p.extend(e_uint(id::FLAG_LACING, 0));
            p.extend(e_str(id::CODEC_ID, codec_id));
            let private: Option<&Bytes> = match t {
                MkvTrack::Video(v) => Some(&v.codec_private),
                MkvTrack::Audio(a) => a.codec_private.as_ref(),
            };
            if let Some(cp) = private
                && !cp.is_empty()
            {
                p.extend(el(id::CODEC_PRIVATE, cp));
            }
            match t {
                MkvTrack::Video(v) => {
                    p.extend(e_uint(
                        id::DEFAULT_DURATION,
                        js_round_u64(v.default_duration_ns).max(1),
                    ));
                    let mut dims = Vec::new();
                    dims.extend(e_uint(id::PIXEL_WIDTH, u64::from(v.width)));
                    dims.extend(e_uint(id::PIXEL_HEIGHT, u64::from(v.height)));
                    p.extend(el(id::VIDEO, &dims));
                }
                MkvTrack::Audio(a) => {
                    if a.codec == MkvAudioCodec::Opus {
                        p.extend(e_uint(
                            id::CODEC_DELAY,
                            js_round_u64((f64::from(a.pre_skip.unwrap_or(0)) * 1e9) / 48000.0),
                        ));
                        p.extend(e_uint(id::SEEK_PRE_ROLL, 80_000_000));
                    }
                    let mut audio = Vec::new();
                    audio.extend(e_float(id::SAMPLING_FREQUENCY, f64::from(a.sample_rate)));
                    audio.extend(e_uint(id::CHANNELS, u64::from(a.channels)));
                    p.extend(el(id::AUDIO, &audio));
                }
            }
            entries.extend(el(id::TRACK_ENTRY, &p));
        }
        let mut out = ebml;
        out.extend(id_buf(id::SEGMENT));
        out.extend_from_slice(&UNKNOWN_SIZE);
        out.extend(info);
        out.extend(el(id::TRACKS, &entries));
        out
    }

    /// One SimpleBlock. `pts_ms` is the integer PTS in ms rebased to the session base. `keyframe`: a video IDR (audio: always
    /// true). `new_cluster`: video keyframes start a new Cluster (the first block of the stream always does).
    pub fn block(
        &mut self,
        track_number: u32,
        pts_ms: i64,
        keyframe: bool,
        data: &[u8],
        new_cluster: bool,
    ) -> Result<Vec<u8>, MkvError> {
        if pts_ms < 0 {
            return Err(MkvError(format!("mkv: bad timestamp {pts_ms}")));
        }
        let mut out: Vec<u8> = Vec::new();
        let cluster_ms = match self.cluster_ms {
            Some(c)
                if !new_cluster
                    && pts_ms - c <= MAX_CLUSTER_SPAN_MS
                    && c - pts_ms <= MAX_CLUSTER_SPAN_MS =>
            {
                c
            }
            _ => {
                self.cluster_ms = Some(pts_ms);
                out.extend(id_buf(id::CLUSTER));
                out.extend_from_slice(&UNKNOWN_SIZE);
                out.extend(e_uint(id::TIMECODE, pts_ms as u64));
                pts_ms
            }
        };
        let rel = pts_ms - cluster_ms;
        let mut hdr = size_buf(u64::from(track_number));
        hdr.extend_from_slice(&[
            ((rel >> 8) & 0xff) as u8,
            (rel & 0xff) as u8,
            if keyframe { 0x80 } else { 0 },
        ]);
        out.extend(id_buf(id::SIMPLE_BLOCK));
        out.extend(size_buf((hdr.len() + data.len()) as u64));
        out.extend(hdr);
        out.extend_from_slice(data);
        Ok(out)
    }
}
