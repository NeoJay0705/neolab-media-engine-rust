//! Port of `node:src/media/flv.ts`: FLV video tag bodies (legacy H.264 codec id 7 and HEVC codec id 12, E-RTMP enhanced
//! `avc1` / `hvc1` / `av01` with ModEx, Metadata `colorInfo` HDR check, Command frames and Multitrack) and audio tag bodies
//! (legacy AAC, E-RTMP enhanced `mp4a`, `Opus`, `fLaC`, `ac-3`, MultichannelConfig, Multitrack).
//!
//! NAL units, AV1 temporal units and AAC frames are slices of the message (`Bytes::slice`, no copy; design §4), except an AV1
//! temporal unit that holds temporal delimiters: it is rebuilt without them, as in Node (`Buffer.concat`).

use bytes::Bytes;

use super::aac::{AacConfig, parse_audio_specific_config};
use super::av1::{parse_av1c, strip_temporal_delimiters};
use super::avc::{VideoCodec, VideoConfig, parse_avcc, reject_hdr, validate_avcc};
use super::errors::MediaError;
use super::hevc::parse_hevcc;
use super::srcaudio::{
    SourceAudioCodec, SourceAudioConfig, parse_ac3_frame, parse_flac_header, parse_opus_head,
    synthesize_opus_head,
};
use crate::rtmp::amf0::{Amf0Object, Amf0Value, decode_all};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoTag {
    Config {
        config: VideoConfig,
    },
    Frame {
        keyframe: bool,
        /// Composition time offset, ms, signed.
        cts: i32,
        data: Bytes,
    },
    Ignore,
}

/// `source` of an audio `frame` tag: a frame of non-AAC audio. AC-3 has no SequenceStart: `config` is parsed from the frame (D18).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameSource {
    pub codec: SourceAudioCodec,
    pub config: Option<SourceAudioConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioTag {
    Config {
        config: AacConfig,
    },
    /// Enhanced `Opus` / `fLaC` SequenceStart (design P9 D18): the configuration of audio that is transcoded to AAC.
    SourceConfig {
        config: SourceAudioConfig,
    },
    Frame {
        data: Bytes,
        source: Option<FrameSource>,
    },
    /// Nothing to do; `channel_count` is set by an enhanced MultichannelConfig packet (design P9 D2); `source`: the packet
    /// belongs to non-AAC audio (an AC-3 SequenceStart: AC-3 has none).
    Ignore {
        channel_count: Option<u32>,
        source: Option<SourceAudioCodec>,
    },
}

impl AudioTag {
    /// `{ kind: "ignore" }`.
    pub const IGNORE: AudioTag = AudioTag::Ignore {
        channel_count: None,
        source: None,
    };
}

/// The codec configuration the frames are parsed against: frames of another codec are a protocol violation.
/// (`Pick<VideoConfig, "codec" | "nalLengthSize">`.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoContext {
    pub codec: VideoCodec,
    pub nal_length_size: Option<u8>,
}

impl From<&VideoConfig> for VideoContext {
    fn from(c: &VideoConfig) -> VideoContext {
        VideoContext {
            codec: c.codec,
            nal_length_size: c.nal_length_size,
        }
    }
}

// Enhanced RTMP (Veovera E-RTMP v2) packet types.
const PT_SEQUENCE_START: u8 = 0;
const PT_CODED_FRAMES: u8 = 1;
const PT_SEQUENCE_END: u8 = 2;
const PT_CODED_FRAMES_X: u8 = 3;
const PT_METADATA: u8 = 4;
const PT_MULTITRACK_VIDEO: u8 = 6;
const PT_MODEX: u8 = 7;
const AUDIO_PT_MULTICHANNEL_CONFIG: u8 = 4;
const AUDIO_PT_MULTITRACK: u8 = 5;

const FRAME_TYPE_COMMAND: u8 = 5;
const MODEX_TIMESTAMP_OFFSET_NANO: u8 = 0;

const FOURCC_AAC: &[u8; 4] = b"mp4a";

fn video_codec_of(cc: &[u8; 4]) -> Option<VideoCodec> {
    match cc {
        b"avc1" => Some(VideoCodec::Avc1),
        b"hvc1" => Some(VideoCodec::Hvc1),
        b"av01" => Some(VideoCodec::Av01),
        _ => None,
    }
}

/// Enhanced audio FourCCs that are accepted when transcoded to AAC (P9 D18).
fn source_audio_of(cc: &[u8; 4]) -> Option<SourceAudioCodec> {
    match cc {
        b"Opus" => Some(SourceAudioCodec::Opus),
        b"fLaC" => Some(SourceAudioCodec::Flac),
        b"ac-3" => Some(SourceAudioCodec::Ac3),
        _ => None,
    }
}

/// Context of the audio parsers: the channel count of the last MultichannelConfig packet (an empty Opus SequenceStart uses it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioParseContext {
    pub channel_count: Option<u32>,
}

fn malformed() -> MediaError {
    MediaError::new("malformed_tag")
}

fn config_for(codec: VideoCodec, record: &[u8]) -> Result<VideoConfig, MediaError> {
    let config = match codec {
        VideoCodec::Avc1 => parse_avcc(record)?,
        VideoCodec::Hvc1 => parse_hevcc(record)?,
        VideoCodec::Av01 => parse_av1c(record)?,
    };
    reject_hdr(config.transfer)?; // R3.21
    Ok(config)
}

/// Validates the coded data of one frame and returns the sample bytes (AV1: without temporal delimiters).
fn frame_data(
    codec: VideoCodec,
    data: Bytes,
    current: Option<&VideoContext>,
) -> Result<Bytes, MediaError> {
    if let Some(c) = current {
        if c.codec != codec {
            return Err(malformed()); // codec switch without a SequenceStart
        }
    }
    if codec == VideoCodec::Av01 {
        return strip_temporal_delimiters(&data);
    }
    match current.and_then(|c| c.nal_length_size) {
        Some(n) => validate_avcc(&data, n)?,
        None => {
            if data.is_empty() {
                return Err(malformed());
            }
        }
    }
    Ok(data)
}

/// Skips ModEx packets (E-RTMP v2): each carries 1..65536 bytes of modifier data and a byte holding the ModEx type
/// (high nibble) and the wrapped packet type (low nibble). Returns the wrapped packet type and the new position.
/// `TimestampOffsetNano` is parsed and ignored (the sub-millisecond offset has no effect on the 90 kHz timeline here).
fn skip_mod_ex(body: &[u8], mut pos: usize) -> Result<(u8, usize), MediaError> {
    let mut packet_type = PT_MODEX;
    while packet_type == PT_MODEX {
        if pos >= body.len() {
            return Err(malformed());
        }
        let mut size = usize::from(body[pos]) + 1;
        pos += 1;
        if size == 256 {
            if pos + 2 > body.len() {
                return Err(malformed());
            }
            size = usize::from(u16::from_be_bytes([body[pos], body[pos + 1]])) + 1;
            pos += 2;
        }
        if pos + size + 1 > body.len() {
            return Err(malformed());
        }
        pos += size;
        let mod_ex_type = body[pos] >> 4;
        packet_type = body[pos] & 0x0f;
        pos += 1;
        if mod_ex_type != MODEX_TIMESTAMP_OFFSET_NANO {
            return Err(malformed()); // unknown ModEx type
        }
        if size < 3 {
            return Err(malformed()); // TimestampOffsetNano carries a UI24
        }
    }
    Ok((packet_type, pos))
}

/// `asObject`: an ECMA array's or a plain object's entries (not arrays, dates, primitives).
fn as_object(v: &Amf0Value) -> Option<&Amf0Object> {
    match v {
        Amf0Value::EcmaArray(o) | Amf0Value::Object(o) => Some(o),
        _ => None,
    }
}

/// Finds `colorInfo.colorConfig.transferCharacteristics` (AMF0 object or ECMA array at each level) in a Metadata packet.
fn metadata_transfer(values: &[Amf0Value]) -> Option<f64> {
    let from_color_info = |color_info: Option<&Amf0Value>| -> Option<f64> {
        let info = as_object(color_info?)?;
        let config = as_object(info.get("colorConfig")?)?;
        match config.get("transferCharacteristics") {
            Some(Amf0Value::Number(t)) => Some(*t),
            _ => None,
        }
    };
    for (i, v) in values.iter().enumerate() {
        if matches!(v, Amf0Value::String(s) if s == "colorInfo") {
            if let Some(t) = from_color_info(values.get(i + 1)) {
                return Some(t);
            }
        } else {
            // The pair can also arrive wrapped in one object (e.g. after an "onMetaData"-style name).
            if let Some(t) = from_color_info(as_object(v).and_then(|o| o.get("colorInfo"))) {
                return Some(t);
            }
        }
    }
    None
}

/// VideoPacketType.Metadata body: AMF0 name/value pairs; HDR colorInfo is rejected (design P9 D5).
fn parse_video_metadata(body: &[u8]) -> Result<VideoTag, MediaError> {
    let values = match decode_all(body) {
        Ok(v) => v,
        Err(_) => return Err(malformed()), // Amf0Error
    };
    if let Some(t) = metadata_transfer(&values) {
        if t == 16.0 || t == 18.0 {
            reject_hdr(t as u32)?;
        }
    }
    Ok(VideoTag::Ignore)
}

/// The enhanced video header after any ModEx packets: frame type, packet type and the position of what follows.
fn enhanced_video_header(body: &[u8]) -> Result<(u8, u8, usize), MediaError> {
    let frame_type = (body[0] >> 4) & 7;
    let mut packet_type = body[0] & 0x0f;
    let mut pos = 1;
    if packet_type == PT_MODEX {
        (packet_type, pos) = skip_mod_ex(body, pos)?;
    }
    Ok((frame_type, packet_type, pos))
}

/// One track's video packet from its FourCC and the data after it (everything the packet type defines).
fn video_packet(
    frame_type: u8,
    packet_type: u8,
    cc: &[u8; 4],
    data: Bytes,
    current: Option<&VideoContext>,
) -> Result<VideoTag, MediaError> {
    if packet_type == PT_METADATA {
        return parse_video_metadata(&data); // inside Multitrack: FourCC, trackId, size, then the AMF0 body
    }
    if packet_type > PT_CODED_FRAMES_X {
        return Err(MediaError::new("unsupported_packet_type")); // 5 = MPEG2TSSequenceStart, reserved
    }
    let Some(codec) = video_codec_of(cc) else {
        return Err(MediaError::new("unsupported_video_codec"));
    };
    match packet_type {
        PT_SEQUENCE_START => {
            // FFmpeg 6.1 (libaom, librav1e) announces AV1 with an empty av1C before the first packet and repeats the
            // SequenceStart with the sequence header once it exists: an av1C without configOBUs is not a configuration yet.
            if codec == VideoCodec::Av01
                && (data.is_empty() || (data.len() == 4 && data[0] == 0x81))
            {
                return Ok(VideoTag::Ignore);
            }
            Ok(VideoTag::Config {
                config: config_for(codec, &data)?,
            })
        }
        PT_SEQUENCE_END => Ok(VideoTag::Ignore),
        PT_CODED_FRAMES | PT_CODED_FRAMES_X => {
            if !(1..=4).contains(&frame_type) {
                return Err(malformed());
            }
            let mut cts = 0i32;
            let mut pos = 0usize;
            if packet_type == PT_CODED_FRAMES && codec != VideoCodec::Av01 {
                if pos + 3 > data.len() {
                    return Err(malformed());
                }
                cts = si24(data[pos], data[pos + 1], data[pos + 2]); // SI24
                pos += 3;
            }
            let frame = frame_data(codec, data.slice(pos..), current)?;
            if frame.is_empty() {
                return Ok(VideoTag::Ignore); // AV1 temporal unit holding only a temporal delimiter
            }
            Ok(VideoTag::Frame {
                keyframe: frame_type == 1,
                cts,
                data: frame,
            })
        }
        _ => Err(MediaError::new("unsupported_packet_type")),
    }
}

/// `(readUIntBE(pos, 3) << 8) >> 8`: a signed 24-bit value.
fn si24(a: u8, b: u8, c: u8) -> i32 {
    (((u32::from(a) << 16 | u32::from(b) << 8 | u32::from(c)) << 8) as i32) >> 8
}

fn cc_at(body: &[u8], pos: usize) -> [u8; 4] {
    [body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]
}

fn parse_enhanced_video_tag(
    body: &Bytes,
    current: Option<&VideoContext>,
) -> Result<VideoTag, MediaError> {
    let (frame_type, packet_type, after_header) = enhanced_video_header(body)?;
    let mut pos = after_header;
    if packet_type == PT_METADATA {
        // The frame type is ignored. The FourCC (spec pseudo-code) precedes the AMF0 body; an AMF0 body never starts with
        // a byte of a FourCC (it starts with the string marker 0x02), so a sender that leaves it out is accepted too.
        if body.get(pos) != Some(&0x02) {
            pos += 4;
        }
        if pos > body.len() {
            return Err(malformed());
        }
        return parse_video_metadata(&body[pos..]);
    }
    if frame_type == FRAME_TYPE_COMMAND {
        if pos + 1 > body.len() {
            return Err(malformed()); // video command byte, no FourCC and no body
        }
        return Ok(VideoTag::Ignore);
    }
    if packet_type == PT_MULTITRACK_VIDEO {
        return Err(MediaError::new("unsupported_multitrack")); // parse_video_message splits it
    }
    if packet_type > PT_CODED_FRAMES_X {
        return Err(MediaError::new("unsupported_packet_type"));
    }
    if pos + 4 > body.len() {
        return Err(malformed());
    }
    video_packet(
        frame_type,
        packet_type,
        &cc_at(body, pos),
        body.slice(pos + 4..),
        current,
    )
}

/// One track of an E-RTMP multitrack packet (design P9 D11): its id and the FourCC and data of its packet.
struct RawTrack {
    track_id: u8,
    cc: [u8; 4],
    data: Bytes,
}

const MT_ONE_TRACK: u8 = 0;
#[allow(dead_code)] // as in Node: the kind is the "not OneTrack, not ManyTracksManyCodecs" case
const MT_MANY_TRACKS: u8 = 1;
const MT_MANY_TRACKS_MANY_CODECS: u8 = 2;

/// Splits the body of a multitrack packet (`pos` = after the AvMultitrackType / packet type byte): the shared FourCC
/// (not for ManyTracksManyCodecs), then per track [FourCC (ManyTracksManyCodecs)] trackId UI8 [size UI24 (not OneTrack)]
/// and its data. OneTrack's data is the rest of the message; a size that does not fit, a truncated field or no track at
/// all is `malformed_tag`.
fn split_tracks(
    body: &Bytes,
    mut pos: usize,
    multitrack_type: u8,
) -> Result<Vec<RawTrack>, MediaError> {
    if multitrack_type > MT_MANY_TRACKS_MANY_CODECS {
        return Err(MediaError::new("unsupported_multitrack")); // 3..15 reserved
    }
    let mut shared_cc = [0u8; 4];
    if multitrack_type != MT_MANY_TRACKS_MANY_CODECS {
        if pos + 4 > body.len() {
            return Err(malformed());
        }
        shared_cc = cc_at(body, pos);
        pos += 4;
    }
    let mut tracks = Vec::new();
    loop {
        let mut cc = shared_cc;
        if multitrack_type == MT_MANY_TRACKS_MANY_CODECS {
            if pos + 4 > body.len() {
                return Err(malformed());
            }
            cc = cc_at(body, pos);
            pos += 4;
        }
        if pos + 1 > body.len() {
            return Err(malformed());
        }
        let track_id = body[pos];
        pos += 1;
        let mut end = body.len();
        if multitrack_type != MT_ONE_TRACK {
            if pos + 3 > body.len() {
                return Err(malformed());
            }
            let size = (usize::from(body[pos]) << 16)
                | (usize::from(body[pos + 1]) << 8)
                | usize::from(body[pos + 2]);
            pos += 3;
            end = pos + size;
            if end > body.len() {
                return Err(malformed());
            }
        }
        tracks.push(RawTrack {
            track_id,
            cc,
            data: body.slice(pos..end),
        });
        pos = end;
        if !(multitrack_type != MT_ONE_TRACK && pos < body.len()) {
            break;
        }
    }
    Ok(tracks)
}

/// What one track of a message carries: its tag, or the error its own packet has (the caller decides whether that ends the connection).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackResult<T> {
    pub track_id: u8,
    pub result: Result<T, MediaError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackMessage<T> {
    /// The message was a Multitrack packet (design P9 D11). Otherwise there is exactly one entry, track 0.
    pub multitrack: bool,
    pub tracks: Vec<TrackResult<T>>,
}

fn per_track<T>(
    tracks: Vec<RawTrack>,
    mut parse: impl FnMut(&RawTrack) -> Result<T, MediaError>,
) -> Vec<TrackResult<T>> {
    tracks
        .iter()
        .map(|t| TrackResult {
            track_id: t.track_id,
            result: parse(t),
        })
        .collect()
}

/// Parses an FLV video tag body into its per-track tags (design P9 D11, R3.19): a Multitrack packet (OneTrack, ManyTracks,
/// ManyTracksManyCodecs) gives one entry per track, anything else one entry for track 0. A violation in the packet
/// structure (header, sizes, ModEx) is an `Err`; a violation inside one track's packet (codec, framing, HDR)
/// is that entry's `result`.
/// `context_for` is the current configuration of a track (see `parse_video_tag`).
pub fn parse_video_message(
    body: &Bytes,
    context_for: Option<&dyn Fn(u8) -> Option<VideoContext>>,
) -> Result<TrackMessage<VideoTag>, MediaError> {
    if body.is_empty() {
        return Err(malformed());
    }
    if body[0] & 0x80 != 0 {
        let (frame_type, packet_type, pos) = enhanced_video_header(body)?;
        if packet_type == PT_MULTITRACK_VIDEO && frame_type != FRAME_TYPE_COMMAND {
            if pos >= body.len() {
                return Err(malformed());
            }
            let multitrack_type = body[pos] >> 4;
            let inner = body[pos] & 0x0f;
            if inner == PT_MULTITRACK_VIDEO {
                return Err(malformed()); // the packet type fetch "MUST NOT result in Multitrack"
            }
            if inner == PT_MODEX || inner > PT_METADATA {
                return Err(MediaError::new("unsupported_packet_type"));
            }
            let tracks = split_tracks(body, pos + 1, multitrack_type)?;
            return Ok(TrackMessage {
                multitrack: true,
                tracks: per_track(tracks, |t| {
                    let current = context_for.and_then(|f| f(t.track_id));
                    video_packet(frame_type, inner, &t.cc, t.data.clone(), current.as_ref())
                }),
            });
        }
    }
    let current = context_for.and_then(|f| f(0));
    Ok(TrackMessage {
        multitrack: false,
        tracks: vec![TrackResult {
            track_id: 0,
            result: Ok(parse_video_tag(body, current.as_ref())?),
        }],
    })
}

/// Parses an FLV video tag body: legacy H.264 (codec id 7) and HEVC (codec id 12), or an E-RTMP enhanced header
/// (design §5.1, P9 D1, R3.3, R3.17).
/// `current`: the current configuration; its NAL length prefix size validates NAL framing (unknown: not validated).
pub fn parse_video_tag(
    body: &Bytes,
    current: Option<&VideoContext>,
) -> Result<VideoTag, MediaError> {
    if body.is_empty() {
        return Err(malformed());
    }
    let b0 = body[0];
    if b0 & 0x80 != 0 {
        return parse_enhanced_video_tag(body, current); // IsExHeader
    }
    let frame_type = b0 >> 4;
    let codec_id = b0 & 0x0f;
    if codec_id != 7 && codec_id != 12 {
        return Err(MediaError::new("unsupported_video_codec"));
    }
    let codec = if codec_id == 7 {
        VideoCodec::Avc1
    } else {
        VideoCodec::Hvc1
    };
    if frame_type == 5 {
        return Ok(VideoTag::Ignore); // video info / command frame
    }
    if !(1..=4).contains(&frame_type) {
        return Err(malformed());
    }
    if body.len() < 5 {
        return Err(malformed());
    }
    let packet_type = body[1];
    if packet_type == 0 {
        return Ok(VideoTag::Config {
            config: config_for(codec, &body[5..])?,
        });
    }
    if packet_type == 1 {
        // signed 24-bit composition time
        let cts = si24(body[2], body[3], body[4]);
        let data = frame_data(codec, body.slice(5..), current)?;
        return Ok(VideoTag::Frame {
            keyframe: frame_type == 1,
            cts,
            data,
        });
    }
    if packet_type == 2 {
        return Ok(VideoTag::Ignore); // end of sequence
    }
    Err(malformed())
}

fn audio_packet(
    packet_type: u8,
    cc: &[u8; 4],
    data: Bytes,
    ctx: Option<&AudioParseContext>,
) -> Result<AudioTag, MediaError> {
    if packet_type != PT_SEQUENCE_START
        && packet_type != PT_CODED_FRAMES
        && packet_type != PT_SEQUENCE_END
        && packet_type != AUDIO_PT_MULTICHANNEL_CONFIG
    {
        return Err(MediaError::new("unsupported_packet_type")); // 3 and 6 reserved, 8..15 unknown
    }
    let source = source_audio_of(cc);
    if cc != FOURCC_AAC && source.is_none() {
        return Err(MediaError::new("unsupported_audio_codec")); // ec-3, .mp3, ...
    }
    match packet_type {
        PT_SEQUENCE_START => match source {
            Some(SourceAudioCodec::Opus) => Ok(AudioTag::SourceConfig {
                config: if data.is_empty() {
                    synthesize_opus_head(ctx.and_then(|c| c.channel_count).unwrap_or(2))?
                } else {
                    parse_opus_head(&data)?
                },
            }),
            Some(SourceAudioCodec::Flac) => Ok(AudioTag::SourceConfig {
                config: parse_flac_header(&data)?,
            }),
            // AC-3 has no SequenceStart (a sender that adds one is accepted)
            Some(SourceAudioCodec::Ac3) => Ok(AudioTag::Ignore {
                channel_count: None,
                source,
            }),
            None => Ok(AudioTag::Config {
                config: parse_audio_specific_config(&data)?,
            }),
        },
        PT_CODED_FRAMES => {
            if data.is_empty() {
                return Err(malformed());
            }
            match source {
                Some(SourceAudioCodec::Ac3) => {
                    let config = parse_ac3_frame(&data)?;
                    Ok(AudioTag::Frame {
                        data,
                        source: Some(FrameSource {
                            codec: SourceAudioCodec::Ac3,
                            config: Some(config),
                        }),
                    })
                }
                Some(codec) => Ok(AudioTag::Frame {
                    data,
                    source: Some(FrameSource {
                        codec,
                        config: None,
                    }),
                }),
                None => Ok(AudioTag::Frame { data, source: None }),
            }
        }
        PT_SEQUENCE_END => Ok(AudioTag::IGNORE),
        _ => {
            // MultichannelConfig: AudioChannelOrder UI8 (2 = Custom, 1 = Native), channelCount UI8, mapping[count] | UI32 flags.
            if data.len() < 2 {
                return Err(malformed());
            }
            let order = data[0];
            let channel_count = data[1];
            let rest = data.len() - 2;
            if order == 2 && rest < usize::from(channel_count) {
                return Err(malformed());
            }
            if order == 1 && rest < 4 {
                return Err(malformed());
            }
            Ok(AudioTag::Ignore {
                channel_count: Some(u32::from(channel_count)),
                source: None,
            })
        }
    }
}

fn is_audio_packet_type(t: u8) -> bool {
    t == PT_SEQUENCE_START
        || t == PT_CODED_FRAMES
        || t == PT_SEQUENCE_END
        || t == AUDIO_PT_MULTICHANNEL_CONFIG
}

fn parse_enhanced_audio_tag(
    body: &Bytes,
    ctx: Option<&AudioParseContext>,
) -> Result<AudioTag, MediaError> {
    let mut packet_type = body[0] & 0x0f;
    let mut pos = 1;
    if packet_type == PT_MODEX {
        (packet_type, pos) = skip_mod_ex(body, pos)?;
    }
    if packet_type == AUDIO_PT_MULTITRACK {
        return Err(MediaError::new("unsupported_multitrack")); // parse_audio_message splits it
    }
    if !is_audio_packet_type(packet_type) {
        return Err(MediaError::new("unsupported_packet_type")); // 3 and 6 reserved, 8..15 unknown
    }
    if pos + 4 > body.len() {
        return Err(malformed());
    }
    audio_packet(packet_type, &cc_at(body, pos), body.slice(pos + 4..), ctx)
}

/// Parses an FLV audio tag body into its per-track tags (design P9 D11): see `parse_video_message`. The caller uses track 0
/// only; an error inside another track's packet is that entry's `result`.
pub fn parse_audio_message(
    body: &Bytes,
    ctx: Option<&AudioParseContext>,
) -> Result<TrackMessage<AudioTag>, MediaError> {
    if body.is_empty() {
        return Err(malformed());
    }
    if body[0] >> 4 == 9 {
        let mut packet_type = body[0] & 0x0f;
        let mut pos = 1;
        if packet_type == PT_MODEX {
            (packet_type, pos) = skip_mod_ex(body, pos)?;
        }
        if packet_type == AUDIO_PT_MULTITRACK {
            if pos >= body.len() {
                return Err(malformed());
            }
            let multitrack_type = body[pos] >> 4;
            let inner = body[pos] & 0x0f;
            if inner == AUDIO_PT_MULTITRACK {
                return Err(malformed());
            }
            if inner == PT_MODEX {
                return Err(MediaError::new("unsupported_packet_type"));
            }
            let tracks = split_tracks(body, pos + 1, multitrack_type)?;
            return Ok(TrackMessage {
                multitrack: true,
                tracks: per_track(tracks, |t| audio_packet(inner, &t.cc, t.data.clone(), ctx)),
            });
        }
    }
    Ok(TrackMessage {
        multitrack: false,
        tracks: vec![TrackResult {
            track_id: 0,
            result: Ok(parse_audio_tag(body, ctx)?),
        }],
    })
}

/// Parses an FLV audio tag body: legacy AAC (sound format 10) or E-RTMP ExAudioTagHeader (9) with `mp4a`, `Opus`, `fLaC` or
/// `ac-3` (design §5.1, P9 D2, D18). Whether the non-AAC codecs are accepted at all (`transcode.encoder`) is the caller's decision.
pub fn parse_audio_tag(
    body: &Bytes,
    ctx: Option<&AudioParseContext>,
) -> Result<AudioTag, MediaError> {
    if body.is_empty() {
        return Err(malformed());
    }
    let sound_format = body[0] >> 4;
    if sound_format == 9 {
        return parse_enhanced_audio_tag(body, ctx);
    }
    if sound_format != 10 {
        return Err(MediaError::new("unsupported_audio_codec"));
    }
    if body.len() < 2 {
        return Err(malformed());
    }
    let packet_type = body[1];
    if packet_type == 0 {
        return Ok(AudioTag::Config {
            config: parse_audio_specific_config(&body[2..])?,
        });
    }
    if packet_type == 1 {
        if body.len() < 3 {
            return Err(malformed());
        }
        return Ok(AudioTag::Frame {
            data: body.slice(2..),
            source: None,
        });
    }
    Err(malformed())
}
