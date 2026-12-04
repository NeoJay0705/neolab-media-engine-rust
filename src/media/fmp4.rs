//! Port of `node:src/media/fmp4.ts`: ftyp + moov init segment and moof + mdat parts.
//!
//! Data path (design §4): a part is assembled once into one contiguous `Bytes`.

use bytes::Bytes;

use super::aac::AacConfig;
use super::avc::{VideoCodec, VideoConfig};

pub const VIDEO_TIMESCALE: u32 = 90000;
pub const MOVIE_TIMESCALE: u32 = 1000;
pub const VIDEO_TRACK_ID: u32 = 1;
pub const AUDIO_TRACK_ID: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoSample {
    /// Decode time, 90 kHz ticks.
    pub dts: i64,
    /// Composition time offset (PTS - DTS), 90 kHz ticks, signed.
    pub cts: i64,
    /// 90 kHz ticks; filled in by the cutter when known.
    pub duration: i64,
    pub data: Bytes,
    pub keyframe: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSample {
    /// Decode time in audio-timescale (sample rate) ticks.
    pub dts: i64,
    pub duration: i64,
    pub data: Bytes,
}

// ---- box helpers ----

fn u8b(n: u32) -> Vec<u8> {
    vec![(n & 0xff) as u8]
}
fn u16b(n: u32) -> Vec<u8> {
    (n as u16).to_be_bytes().to_vec()
}
/// `u32(...ns)`: each value modulo 2^32 (`n >>> 0`).
fn u32b(ns: &[u32]) -> Vec<u8> {
    ns.iter().flat_map(|n| n.to_be_bytes()).collect()
}
fn zeros(n: usize) -> Vec<u8> {
    vec![0; n]
}

fn box_(kind: &str, payload: &[&[u8]]) -> Vec<u8> {
    let len: usize = payload.iter().map(|p| p.len()).sum();
    let mut out = Vec::with_capacity(8 + len);
    out.extend_from_slice(&((len + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind.as_bytes()); // Node: latin1, all box types are ASCII
    for p in payload {
        out.extend_from_slice(p);
    }
    out
}

fn full_box(kind: &str, version: u32, flags: u32, payload: &[&[u8]]) -> Vec<u8> {
    let head = u32b(&[((version & 0xff) << 24) | (flags & 0xff_ffff)]);
    let mut all: Vec<&[u8]> = Vec::with_capacity(payload.len() + 1);
    all.push(&head);
    all.extend_from_slice(payload);
    box_(kind, &all)
}

fn matrix() -> Vec<u8> {
    u32b(&[0x00010000, 0, 0, 0, 0x00010000, 0, 0, 0, 0x40000000])
}

// ---- init segment ----

fn descriptor(tag: u32, payload: &[&[u8]]) -> Vec<u8> {
    let body: Vec<u8> = payload.concat();
    let mut len: Vec<u8> = Vec::new();
    let mut n = body.len();
    len.insert(0, (n & 0x7f) as u8);
    loop {
        n >>= 7;
        if n == 0 {
            break;
        }
        len.insert(0, ((n & 0x7f) | 0x80) as u8);
    }
    [u8b(tag), len, body].concat()
}

fn esds(asc: &[u8]) -> Vec<u8> {
    let dec_specific = descriptor(0x05, &[asc]);
    let dec_config = descriptor(
        0x04,
        &[
            &u8b(0x40),  // objectTypeIndication: MPEG-4 audio
            &u8b(0x15),  // streamType audio (5 << 2) | upStream 0 | reserved 1
            &zeros(3),   // bufferSizeDB
            &u32b(&[0]), // maxBitrate
            &u32b(&[0]), // avgBitrate
            &dec_specific,
        ],
    );
    let sl = descriptor(0x06, &[&u8b(2)]);
    full_box(
        "esds",
        0,
        0,
        &[&descriptor(
            0x03,
            &[&u16b(AUDIO_TRACK_ID), &u8b(0), &dec_config, &sl],
        )],
    )
}

fn trak_common(
    track_id: u32,
    timescale: u32,
    video: bool,
    width: u32,
    height: u32,
    stsd_entry: &[u8],
) -> Vec<u8> {
    let tkhd = full_box(
        "tkhd",
        0,
        3, // track_enabled | track_in_movie
        &[
            &u32b(&[0, 0, track_id, 0, 0]),
            &zeros(8),
            &u16b(0),                              // layer
            &u16b(0),                              // alternate_group
            &u16b(if video { 0 } else { 0x0100 }), // volume
            &u16b(0),
            &matrix(),
            &u32b(&[width << 16, height << 16]),
        ],
    );
    let mdhd = full_box(
        "mdhd",
        0,
        0,
        &[&u32b(&[0, 0, timescale, 0]), &u16b(0x55c4), &u16b(0)],
    );
    let hdlr = full_box(
        "hdlr",
        0,
        0,
        &[
            &u32b(&[0]),
            if video { b"vide" } else { b"soun" },
            &zeros(12),
            if video {
                b"VideoHandler\0"
            } else {
                b"SoundHandler\0"
            },
        ],
    );
    let media_header = if video {
        full_box("vmhd", 0, 1, &[&u16b(0), &zeros(6)])
    } else {
        full_box("smhd", 0, 0, &[&u16b(0), &u16b(0)])
    };
    let dinf = box_(
        "dinf",
        &[&full_box(
            "dref",
            0,
            0,
            &[&u32b(&[1]), &full_box("url ", 0, 1, &[])],
        )],
    );
    let stbl = box_(
        "stbl",
        &[
            &full_box("stsd", 0, 0, &[&u32b(&[1]), stsd_entry]),
            &full_box("stts", 0, 0, &[&u32b(&[0])]),
            &full_box("stsc", 0, 0, &[&u32b(&[0])]),
            &full_box("stsz", 0, 0, &[&u32b(&[0, 0])]),
            &full_box("stco", 0, 0, &[&u32b(&[0])]),
        ],
    );
    box_(
        "trak",
        &[
            &tkhd,
            &box_(
                "mdia",
                &[&mdhd, &hdlr, &box_("minf", &[&media_header, &dinf, &stbl])],
            ),
        ],
    )
}

/// What `build_init` needs of a video configuration; `codec` defaults to `Avc1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoInit {
    pub raw: Bytes,
    pub width: u32,
    pub height: u32,
    pub codec: Option<VideoCodec>,
}

impl From<&VideoConfig> for VideoInit {
    fn from(c: &VideoConfig) -> VideoInit {
        VideoInit {
            raw: c.raw.clone(),
            width: c.width,
            height: c.height,
            codec: Some(c.codec),
        }
    }
}

/// Sample entry type and configuration box per codec (ISO/IEC 14496-15, AV1-ISOBMFF).
fn sample_entry(codec: VideoCodec) -> (&'static str, &'static str) {
    match codec {
        VideoCodec::Avc1 => ("avc1", "avcC"),
        VideoCodec::Hvc1 => ("hvc1", "hvcC"),
        VideoCodec::Av01 => ("av01", "av1C"),
    }
}

/// ftyp + moov for one video (track 1: avc1, hvc1 or av01) and one audio (track 2, mp4a) track (design §5.3, P9 D4).
pub fn build_init(video: &VideoInit, audio: &AacConfig) -> Bytes {
    let codec = video.codec.unwrap_or(VideoCodec::Avc1);
    let (entry, config) = sample_entry(codec);
    let ftyp_brands = format!("iso6isom{}mp41", codec.as_str());
    let ftyp = box_("ftyp", &[b"iso6", &u32b(&[1]), ftyp_brands.as_bytes()]);
    let mvhd = full_box(
        "mvhd",
        0,
        0,
        &[
            &u32b(&[0, 0, MOVIE_TIMESCALE, 0, 0x00010000]),
            &u16b(0x0100),
            &u16b(0),
            &zeros(8),
            &matrix(),
            &zeros(24),
            &u32b(&[3]),
        ],
    );
    let video_entry = box_(
        entry,
        &[
            &zeros(6),
            &u16b(1),
            &zeros(16),
            &u16b(video.width),
            &u16b(video.height),
            &u32b(&[0x00480000, 0x00480000, 0]),
            &u16b(1),
            &zeros(32),
            &u16b(0x0018),
            &u16b(0xffff),
            &box_(config, &[&video.raw]),
        ],
    );
    let mp4a = box_(
        "mp4a",
        &[
            &zeros(6),
            &u16b(1),
            &zeros(8),
            &u16b(audio.channels),
            &u16b(16),
            &u16b(0),
            &u16b(0),
            &u32b(&[audio.sample_rate.min(65535) << 16]),
            &esds(&audio.raw),
        ],
    );
    let trex = |id: u32| full_box("trex", 0, 0, &[&u32b(&[id, 1, 0, 0, 0])]);
    let moov = box_(
        "moov",
        &[
            &mvhd,
            &trak_common(
                VIDEO_TRACK_ID,
                VIDEO_TIMESCALE,
                true,
                video.width,
                video.height,
                &video_entry,
            ),
            &trak_common(AUDIO_TRACK_ID, audio.sample_rate, false, 0, 0, &mp4a),
            &box_("mvex", &[&trex(VIDEO_TRACK_ID), &trex(AUDIO_TRACK_ID)]),
        ],
    );
    Bytes::from([ftyp, moov].concat())
}

// ---- part (moof + mdat) ----

const SYNC_FLAGS: u32 = 0x02000000; // sample_depends_on = 2 (no dependencies)
const NON_SYNC_FLAGS: u32 = 0x01010000; // sample_depends_on = 1, sample_is_non_sync_sample

struct TrafSample {
    duration: i64,
    size: usize,
    flags: u32,
    /// `Some` for every sample of a traf or for none (the first sample decides, as in Node).
    cts: Option<i64>,
}

fn traf(track_id: u32, base_dts: i64, data_offset: i64, samples: &[TrafSample]) -> Vec<u8> {
    let has_cts = samples[0].cts.is_some();
    let tfhd = full_box("tfhd", 0, 0x020000, &[&u32b(&[track_id])]); // default-base-is-moof
    let tfdt = full_box("tfdt", 1, 0, &[&(base_dts as u64).to_be_bytes()]);
    // trun flags: data-offset 0x1, duration 0x100, size 0x200, flags 0x400, composition offset 0x800
    let trun_flags = 0x701 | if has_cts { 0x800 } else { 0 };
    let mut entries: Vec<u8> = Vec::with_capacity(samples.len() * 16);
    for s in samples {
        entries.extend_from_slice(&u32b(&[s.duration as u32, s.size as u32, s.flags]));
        if has_cts {
            entries.extend_from_slice(&(s.cts.unwrap_or(0) as i32).to_be_bytes());
        }
    }
    let trun = full_box(
        "trun",
        1,
        trun_flags,
        &[
            &u32b(&[samples.len() as u32]),
            &(data_offset as i32).to_be_bytes(),
            &entries,
        ],
    );
    box_("traf", &[&tfhd, &tfdt, &trun])
}

/// Builds one part: moof (mfhd + one traf per non-empty track) + one mdat. Parts concatenate into a valid
/// segment because every traf uses default-base-is-moof.
pub fn build_part(sequence: u32, video: &[VideoSample], audio: &[AudioSample]) -> Bytes {
    let mfhd = full_box("mfhd", 0, 0, &[&u32b(&[sequence])]);
    let video_bytes: usize = video.iter().map(|s| s.data.len()).sum();
    let audio_bytes: usize = audio.iter().map(|s| s.data.len()).sum();
    let make = |video_offset: i64, audio_offset: i64| -> Vec<u8> {
        let mut trafs: Vec<Vec<u8>> = Vec::new();
        if !video.is_empty() {
            let samples: Vec<TrafSample> = video
                .iter()
                .map(|s| TrafSample {
                    duration: s.duration,
                    size: s.data.len(),
                    flags: if s.keyframe {
                        SYNC_FLAGS
                    } else {
                        NON_SYNC_FLAGS
                    },
                    cts: Some(s.cts),
                })
                .collect();
            trafs.push(traf(VIDEO_TRACK_ID, video[0].dts, video_offset, &samples));
        }
        if !audio.is_empty() {
            let samples: Vec<TrafSample> = audio
                .iter()
                .map(|s| TrafSample {
                    duration: s.duration,
                    size: s.data.len(),
                    flags: SYNC_FLAGS,
                    cts: None,
                })
                .collect();
            trafs.push(traf(AUDIO_TRACK_ID, audio[0].dts, audio_offset, &samples));
        }
        let mut parts: Vec<&[u8]> = vec![&mfhd];
        parts.extend(trafs.iter().map(|t| t.as_slice()));
        box_("moof", &parts)
    };
    let moof_size = make(0, 0).len() as i64;
    let moof = make(moof_size + 8, moof_size + 8 + video_bytes as i64);
    // mdat: the one copy of the sample bytes.
    let mdat_len = 8 + video_bytes + audio_bytes;
    let mut out = Vec::with_capacity(moof.len() + mdat_len);
    out.extend_from_slice(&moof);
    out.extend_from_slice(&(mdat_len as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");
    for s in video {
        out.extend_from_slice(&s.data);
    }
    for s in audio {
        out.extend_from_slice(&s.data);
    }
    Bytes::from(out)
}
