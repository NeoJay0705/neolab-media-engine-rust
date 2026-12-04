//! Port of `node:src/media/aac.ts`.

use bytes::Bytes;

use super::bits::BitReader;
use super::errors::MediaError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AacConfig {
    /// The raw AudioSpecificConfig, copied byte-for-byte into esds.
    pub raw: Bytes,
    /// The first signalled audio object type (5 / 29 for hierarchical SBR / PS).
    pub object_type: u32,
    /// The core codec's audio object type (differs from `object_type` for hierarchical SBR / PS).
    pub core_object_type: u32,
    /// Core sampling rate: the rate of the AAC core, used for fMP4 timing.
    pub sample_rate: u32,
    /// Output rate: the SBR extension rate when SBR is signalled, else the core rate.
    pub output_sample_rate: u32,
    /// channelConfiguration from the ASC (0 = defined by a PCE).
    pub channel_config: u32,
    /// Output channel count: 2 with PS, else from the channel configuration (PCE falls back to 2).
    pub channels: u32,
    /// Core samples per access unit: 960 when frameLengthFlag = 1, else 1024.
    pub samples_per_frame: u32,
    pub sbr: bool,
    pub ps: bool,
}

const SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];
/// Index 0 (PCE) falls back to 2.
const CHANNELS: [u32; 8] = [2, 1, 2, 3, 4, 5, 6, 8];

/// Object types with a GASpecificConfig (ISO/IEC 14496-3 1.6.2.1).
fn is_ga_type(t: u32) -> bool {
    matches!(t, 1 | 2 | 3 | 4 | 6 | 7 | 17 | 19 | 20 | 21 | 22 | 23)
}

fn audio_object_type(r: &mut BitReader) -> Result<u32, MediaError> {
    let t = r.u(5)? as u32;
    Ok(if t == 31 { 32 + r.u(6)? as u32 } else { t })
}

fn sampling_frequency(r: &mut BitReader) -> Result<u32, MediaError> {
    let idx = r.u(4)? as usize;
    let rate = if idx == 15 {
        r.u(24)? as u32
    } else if idx < SAMPLE_RATES.len() {
        SAMPLE_RATES[idx]
    } else {
        0
    };
    if rate == 0 {
        return Err(MediaError::new("malformed_tag"));
    }
    Ok(rate)
}

/// Parses an AudioSpecificConfig (ISO/IEC 14496-3 1.6.2.1, 4.4.1), including explicit SBR / PS signalling.
pub fn parse_audio_specific_config(raw: &[u8]) -> Result<AacConfig, MediaError> {
    if raw.len() < 2 {
        return Err(MediaError::new("malformed_tag"));
    }
    let mut r = BitReader::new(raw);
    let object_type = audio_object_type(&mut r)?;
    let sample_rate = sampling_frequency(&mut r)?;
    let channel_config = r.u(4)? as u32;
    let mut core_object_type = object_type;
    let mut output_sample_rate = sample_rate;
    let mut sbr = false;
    let mut ps = false;
    let mut hierarchical = false;
    if object_type == 5 || object_type == 29 {
        hierarchical = true;
        sbr = true;
        ps = object_type == 29;
        output_sample_rate = sampling_frequency(&mut r)?;
        core_object_type = audio_object_type(&mut r)?;
        if core_object_type == 22 {
            r.u(4)?; // extensionChannelConfiguration
        }
    }
    let mut samples_per_frame = 1024;
    if is_ga_type(core_object_type) {
        // GASpecificConfig (4.4.1)
        if r.bit()? == 1 {
            samples_per_frame = 960; // frameLengthFlag
        }
        if r.bit()? == 1 {
            r.u(14)?; // dependsOnCoreCoder -> coreCoderDelay
        }
        let extension_flag = r.bit()?;
        // channelConfig 0: the program_config_element follows; it is not parsed (extensions are not searched then).
        if channel_config != 0 {
            if core_object_type == 6 || core_object_type == 20 {
                r.u(3)?; // layerNr
            }
            if extension_flag == 1 {
                if core_object_type == 22 {
                    r.u(16)?; // numOfSubFrame (5) + layer_length (11)
                }
                if matches!(core_object_type, 17 | 19 | 20 | 23) {
                    r.u(3)?; // resilience flags
                }
                r.bit()?; // extensionFlag3
            }
        }
    }
    // Backward-compatible SBR / PS signalling after an AAC-LC core.
    if core_object_type == 2
        && !hierarchical
        && channel_config != 0
        && r.remaining() >= 16
        && r.u(11)? == 0x2b7
        && audio_object_type(&mut r)? == 5
    {
        sbr = r.bit()? == 1;
        if sbr {
            output_sample_rate = sampling_frequency(&mut r)?;
            if r.remaining() >= 12 && r.u(11)? == 0x548 {
                ps = r.bit()? == 1;
            }
        }
    }
    let channels = if ps {
        2
    } else if channel_config <= 7 {
        CHANNELS[channel_config as usize]
    } else {
        2
    };
    Ok(AacConfig {
        raw: Bytes::copy_from_slice(raw),
        object_type,
        core_object_type,
        sample_rate,
        output_sample_rate,
        channel_config,
        channels,
        samples_per_frame,
        sbr,
        ps,
    })
}
