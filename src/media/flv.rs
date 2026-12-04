//! Port of `node:src/media/flv.ts`, M1 subset: legacy FLV video (H.264, codec id 7) and audio (AAC, sound format 10).
//!
//! The only intentional differences from Node (design §5, until M3), each marked `// M3:` with the Node lines it replaces:
//! - an enhanced video header (`IsExHeader`) and legacy HEVC (codec id 12) give `MediaError("unsupported_video_codec")`;
//! - ExAudioTagHeader (sound format 9) gives `MediaError("unsupported_audio_codec")`;
//! - multitrack is never produced: `parse_video_message` / `parse_audio_message` always return one entry for track 0.
//!
//! NAL units and AAC frames are slices of the message (`Bytes::slice`, no copy; design §4).

use bytes::Bytes;

use super::aac::{AacConfig, parse_audio_specific_config};
use super::avc::{VideoCodec, VideoConfig, parse_avcc, reject_hdr, validate_avcc};
use super::errors::MediaError;

// M3: flv.ts:1,3,6,7 import `amf0` (E-RTMP Metadata), `av1`, `hevc`, `srcaudio`.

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

// M3: flv.ts:16-21 `AudioTag` also has `source_config` (enhanced Opus / fLaC SequenceStart), `frame.source` (a frame of
// non-AAC audio) and `ignore { channelCount, source }`; none is produced for H.264 + AAC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioTag {
    Config { config: AacConfig },
    Frame { data: Bytes },
    Ignore,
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

/// Context of the audio parsers: the channel count of the last MultichannelConfig packet (an empty Opus SequenceStart uses it).
// M3: only the enhanced audio parser (flv.ts:329,348) reads / sets it; the M1 parsers ignore it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioParseContext {
    pub channel_count: Option<u32>,
}

// M3: flv.ts:26-43 (E-RTMP packet types, FourCC tables).

fn config_for(codec: VideoCodec, record: &[u8]) -> Result<VideoConfig, MediaError> {
    // M3: flv.ts:51 also parses `hvc1` (parseHevcC) and `av01` (parseAv1C); legacy codec id 7 is always avc1.
    debug_assert_eq!(codec, VideoCodec::Avc1);
    let config = parse_avcc(record)?;
    reject_hdr(config.transfer)?; // R3.21
    Ok(config)
}

/// Validates the coded data of one frame and returns the sample bytes (M3: AV1 without temporal delimiters).
fn frame_data(
    codec: VideoCodec,
    data: Bytes,
    current: Option<&VideoContext>,
) -> Result<Bytes, MediaError> {
    if let Some(c) = current {
        if c.codec != codec {
            return Err(MediaError::new("malformed_tag")); // codec switch without a SequenceStart
        }
    }
    // M3: flv.ts:59 `if (codec === "av01") return stripTemporalDelimiters(data)`.
    match current.and_then(|c| c.nal_length_size) {
        Some(n) => validate_avcc(&data, n)?,
        None => {
            if data.is_empty() {
                return Err(MediaError::new("malformed_tag"));
            }
        }
    }
    Ok(data)
}

// M3: flv.ts:65-89 `skipModEx`, 91-133 `asObject` / `metadataTransfer` / `parseVideoMetadata` (HDR colorInfo of the
// enhanced Metadata packet), 135-176 `enhancedVideoHeader` / `videoPacket`, 178-196 `parseEnhancedVideoTag`,
// 198-245 `splitTracks` (multitrack).

/// What one track of a message carries: its tag, or the error its own packet has (the caller decides whether that ends the connection).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackResult<T> {
    pub track_id: u8,
    pub result: Result<T, MediaError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackMessage<T> {
    /// The message was a Multitrack packet (design P9 D11). Otherwise there is exactly one entry, track 0.
    /// M1: always `false`.
    pub multitrack: bool,
    pub tracks: Vec<TrackResult<T>>,
}

// M3: flv.ts:256-265 `perTrack`.

/// Parses an FLV video tag body into its per-track tags (design P9 D11, R3.19). M1: one entry for track 0.
/// `context_for` is the current configuration of a track (see `parse_video_tag`).
pub fn parse_video_message(
    body: &Bytes,
    context_for: Option<&dyn Fn(u8) -> Option<VideoContext>>,
) -> Result<TrackMessage<VideoTag>, MediaError> {
    if body.is_empty() {
        return Err(MediaError::new("malformed_tag"));
    }
    // M3: flv.ts:276-287 splits a Multitrack packet (IsExHeader, packet type 6) into one entry per track.
    let current = context_for.and_then(|f| f(0));
    Ok(TrackMessage {
        multitrack: false,
        tracks: vec![TrackResult {
            track_id: 0,
            result: Ok(parse_video_tag(body, current.as_ref())?),
        }],
    })
}

/// Parses an FLV video tag body: legacy H.264 (codec id 7).
/// `current`: the current configuration; its NAL length prefix size validates NAL framing (unknown: not validated).
pub fn parse_video_tag(
    body: &Bytes,
    current: Option<&VideoContext>,
) -> Result<VideoTag, MediaError> {
    if body.is_empty() {
        return Err(MediaError::new("malformed_tag"));
    }
    let b0 = body[0];
    if b0 & 0x80 != 0 {
        // IsExHeader
        // M3: flv.ts:299 `return parseEnhancedVideoTag(body, current)`.
        return Err(MediaError::new("unsupported_video_codec"));
    }
    let frame_type = b0 >> 4;
    let codec_id = b0 & 0x0f;
    // M3: flv.ts:302-303 also accepts codec id 12 (HEVC, `hvc1`).
    if codec_id != 7 {
        return Err(MediaError::new("unsupported_video_codec"));
    }
    let codec = VideoCodec::Avc1;
    if frame_type == 5 {
        return Ok(VideoTag::Ignore); // video info / command frame
    }
    if !(1..=4).contains(&frame_type) {
        return Err(MediaError::new("malformed_tag"));
    }
    if body.len() < 5 {
        return Err(MediaError::new("malformed_tag"));
    }
    let packet_type = body[1];
    if packet_type == 0 {
        return Ok(VideoTag::Config {
            config: config_for(codec, &body[5..])?,
        });
    }
    if packet_type == 1 {
        // signed 24-bit composition time
        let cts = (((u32::from(body[2]) << 16 | u32::from(body[3]) << 8 | u32::from(body[4])) << 8)
            as i32)
            >> 8;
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
    Err(MediaError::new("malformed_tag"))
}

// M3: flv.ts:321-351 `audioPacket`, 353-363 `parseEnhancedAudioTag` (enhanced `mp4a`, `Opus`, `fLaC`, `ac-3`,
// MultichannelConfig, Multitrack).

/// Parses an FLV audio tag body into its per-track tags (design P9 D11): see `parse_video_message`. M1: one entry for track 0.
pub fn parse_audio_message(
    body: &Bytes,
    ctx: Option<&AudioParseContext>,
) -> Result<TrackMessage<AudioTag>, MediaError> {
    if body.is_empty() {
        return Err(MediaError::new("malformed_tag"));
    }
    // M3: flv.ts:371-384 splits an enhanced Multitrack audio packet into one entry per track.
    Ok(TrackMessage {
        multitrack: false,
        tracks: vec![TrackResult {
            track_id: 0,
            result: Ok(parse_audio_tag(body, ctx)?),
        }],
    })
}

/// Parses an FLV audio tag body: legacy AAC (sound format 10).
pub fn parse_audio_tag(
    body: &Bytes,
    _ctx: Option<&AudioParseContext>,
) -> Result<AudioTag, MediaError> {
    if body.is_empty() {
        return Err(MediaError::new("malformed_tag"));
    }
    let sound_format = body[0] >> 4;
    if sound_format == 9 {
        // M3: flv.ts:395 `return parseEnhancedAudioTag(body, ctx)` (ExAudioTagHeader).
        return Err(MediaError::new("unsupported_audio_codec"));
    }
    if sound_format != 10 {
        return Err(MediaError::new("unsupported_audio_codec"));
    }
    if body.len() < 2 {
        return Err(MediaError::new("malformed_tag"));
    }
    let packet_type = body[1];
    if packet_type == 0 {
        return Ok(AudioTag::Config {
            config: parse_audio_specific_config(&body[2..])?,
        });
    }
    if packet_type == 1 {
        if body.len() < 3 {
            return Err(MediaError::new("malformed_tag"));
        }
        return Ok(AudioTag::Frame {
            data: body.slice(2..),
        });
    }
    Err(MediaError::new("malformed_tag"))
}
