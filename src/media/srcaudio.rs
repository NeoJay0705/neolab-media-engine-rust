//! Port of `node:src/media/srcaudio.ts`: source audio that is not AAC (E-RTMP enhanced audio `Opus`, `fLaC`, `ac-3`; design
//! P9 D2, D18). It is only ever transcoded to AAC, so the configuration is what the transcoder's Matroska input track needs (D15).

use bytes::Bytes;

use super::errors::MediaError;

/// `SourceAudioCodec`: `"opus" | "flac" | "ac3"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceAudioCodec {
    Opus,
    Flac,
    Ac3,
}

impl SourceAudioCodec {
    /// The Node string.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceAudioCodec::Opus => "opus",
            SourceAudioCodec::Flac => "flac",
            SourceAudioCodec::Ac3 => "ac3",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAudioConfig {
    pub codec: SourceAudioCodec,
    /// Matroska CodecPrivate: the OpusHead, `fLaC` + metadata blocks (STREAMINFO first), none (empty) for AC-3.
    pub raw: Bytes,
    /// Hz. Opus: 48000 (the decoder output rate; the header's input rate is informational).
    pub sample_rate: u32,
    pub channels: u32,
    /// Opus: pre-skip in 48 kHz samples (`None` for the other codecs).
    pub pre_skip: Option<u32>,
    /// Opus: the OpusHead was synthesized (empty SequenceStart): a later MultichannelConfig may still change `channels`.
    /// (Node: `synthesized?: boolean`; absent = false.)
    pub synthesized: bool,
}

/// libopus' default encoder look-ahead at 48 kHz (6.5 ms): used when the header is synthesized.
const DEFAULT_PRE_SKIP: u32 = 312;

fn bad() -> MediaError {
    MediaError::new("malformed_tag")
}

/// RFC 7845 §5.1 ID header. Magic `OpusHead`, version (major nibble 0), channels, pre-skip, rate, gain, mapping family (+ table).
pub fn parse_opus_head(raw: &[u8]) -> Result<SourceAudioConfig, MediaError> {
    if raw.len() < 19 || &raw[..8] != b"OpusHead" {
        return Err(bad());
    }
    if raw[8] >> 4 != 0 {
        return Err(bad()); // unsupported major version
    }
    let channels = u32::from(raw[9]);
    if channels < 1 {
        return Err(bad());
    }
    let family = raw[18];
    if family == 0 {
        if channels > 2 {
            return Err(bad());
        }
    } else if raw.len() < 21 + channels as usize {
        return Err(bad()); // stream count, coupled count, channel mapping table
    }
    Ok(SourceAudioConfig {
        codec: SourceAudioCodec::Opus,
        raw: Bytes::copy_from_slice(raw),
        sample_rate: 48000,
        channels,
        pre_skip: Some(u32::from(u16::from_le_bytes([raw[10], raw[11]]))),
        synthesized: false,
    })
}

/// The OpusHead of an empty SequenceStart: mapping family 0, 1 or 2 channels (more need a real header).
pub fn synthesize_opus_head(channels: u32) -> Result<SourceAudioConfig, MediaError> {
    if channels != 1 && channels != 2 {
        return Err(MediaError::new("unsupported_audio_config")); // > 2 channels need the mapping of a real header
    }
    let mut head = [0u8; 19];
    head[..8].copy_from_slice(b"OpusHead");
    head[8] = 1;
    head[9] = channels as u8;
    head[10..12].copy_from_slice(&(DEFAULT_PRE_SKIP as u16).to_le_bytes());
    head[12..16].copy_from_slice(&48000u32.to_le_bytes());
    Ok(SourceAudioConfig {
        codec: SourceAudioCodec::Opus,
        raw: Bytes::copy_from_slice(&head),
        sample_rate: 48000,
        channels,
        pre_skip: Some(DEFAULT_PRE_SKIP),
        synthesized: true,
    })
}

/// FLAC SequenceStart: `fLaC`, then the STREAMINFO metadata block (type 0, 34 bytes) first (FLAC format §7, §8.2).
pub fn parse_flac_header(raw: &[u8]) -> Result<SourceAudioConfig, MediaError> {
    if raw.len() < 4 + 4 + 34 || &raw[..4] != b"fLaC" {
        return Err(bad());
    }
    let block_len = (usize::from(raw[5]) << 16) | (usize::from(raw[6]) << 8) | usize::from(raw[7]);
    if (raw[4] & 0x7f) != 0 || block_len < 34 {
        return Err(bad()); // STREAMINFO is the first block
    }
    // STREAMINFO: min/max block size (2+2), min/max frame size (3+3), then 20 bits sample rate, 3 bits channels - 1, 5 bits bps - 1.
    let s = 8 + 10;
    let sample_rate =
        (u32::from(raw[s]) << 12) | (u32::from(raw[s + 1]) << 4) | (u32::from(raw[s + 2]) >> 4);
    let channels = u32::from((raw[s + 2] >> 1) & 7) + 1;
    if sample_rate < 1 {
        return Err(bad());
    }
    Ok(SourceAudioConfig {
        codec: SourceAudioCodec::Flac,
        raw: Bytes::copy_from_slice(raw),
        sample_rate,
        channels,
        pre_skip: None,
        synthesized: false,
    })
}

const AC3_RATES: [u32; 3] = [48000, 44100, 32000];
/// Channels of `acmod` without the LFE: 1+1 (dual mono), 1/0, 2/0, 3/0, 2/1, 3/1, 2/2, 3/2.
const AC3_ACMOD_CHANNELS: [u32; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
/// Frame size codes run to 37 (ATSC A/52 table 4.13).
const AC3_MAX_FRMSIZECOD: u8 = 37;

/// AC-3 has no SequenceStart (design D18): the first frame's syncinfo and BSI (ATSC A/52 §5.3, §5.4) are the configuration:
/// the sample rate from `fscod`, the channels from `acmod` and `lfeon`. A frame that does not parse is `malformed_tag`.
pub fn parse_ac3_frame(frame: &[u8]) -> Result<SourceAudioConfig, MediaError> {
    // syncword (2), crc1 (2), fscod/frmsizecod (1), bsid/bsmod (1), acmod ... lfeon (up to 2 bytes)
    if frame.len() < 8 || frame[0] != 0x0b || frame[1] != 0x77 {
        return Err(bad());
    }
    let fscod = frame[4] >> 6;
    let frmsizecod = frame[4] & 0x3f;
    let bsid = frame[5] >> 3;
    if fscod > 2 || frmsizecod > AC3_MAX_FRMSIZECOD || bsid > 10 {
        return Err(bad()); // bsid 16 is E-AC-3
    }
    let bits = (u32::from(frame[6]) << 8) | u32::from(frame[7]); // acmod and what follows, MSB first
    let mut pos = 0u32;
    let mut take = |n: u32| -> u32 {
        let v = (bits >> (16 - pos - n)) & ((1 << n) - 1);
        pos += n;
        v
    };
    let acmod = take(3);
    if (acmod & 1) != 0 && acmod != 1 {
        take(2); // cmixlev
    }
    if (acmod & 4) != 0 {
        take(2); // surmixlev
    }
    if acmod == 2 {
        take(2); // dsurmod
    }
    let lfeon = take(1);
    Ok(SourceAudioConfig {
        codec: SourceAudioCodec::Ac3,
        raw: Bytes::new(),
        sample_rate: AC3_RATES[usize::from(fscod)],
        channels: AC3_ACMOD_CHANNELS[acmod as usize] + lfeon,
        pre_skip: None,
        synthesized: false,
    })
}

/// True when both describe the same input (the transcoder needs no new session).
pub fn same_source_audio(a: Option<&SourceAudioConfig>, b: &SourceAudioConfig) -> bool {
    match a {
        Some(a) => {
            a.codec == b.codec
                && a.sample_rate == b.sample_rate
                && a.channels == b.channels
                && a.raw == b.raw
        }
        None => false,
    }
}
