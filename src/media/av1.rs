//! Port of `node:src/media/av1.ts`: AV1 OBU framing, sequence header and AV1CodecConfigurationRecord parsing (E-RTMP `av01`).

use bytes::Bytes;

use super::avc::{TRANSFER_UNSPECIFIED, VideoCodec, VideoConfig};
use super::bits::BitReader;
use super::errors::MediaError;

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;

fn bad() -> MediaError {
    MediaError::new("malformed_tag")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Obu {
    pub obu_type: u8,
    /// Offset of the OBU header byte in the parsed buffer.
    pub start: usize,
    /// Offset of the payload and one past its last byte.
    pub payload_start: usize,
    pub end: usize,
}

/// Splits `data` into OBUs of the low-overhead format (AV1 5.2, AV1-ISOBMFF 2.4) and validates the framing: forbidden
/// bit 0, a well-formed leb128 size that fits, and `obu_has_size_field` = 0 only on the last OBU (it then extends to the end).
pub fn parse_obus(data: &[u8]) -> Result<Vec<Obu>, MediaError> {
    let mut obus = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let start = pos;
        let header = data[pos];
        pos += 1;
        if header & 0x80 != 0 {
            return Err(bad()); // obu_forbidden_bit
        }
        let obu_type = (header >> 3) & 0x0f;
        if header & 0x04 != 0 {
            pos += 1; // obu_extension_flag
        }
        if pos > data.len() {
            return Err(bad());
        }
        let size: usize = if header & 0x02 != 0 {
            // obu_has_size_field: leb128, at most 8 bytes
            let mut s = 0u64;
            let mut i = 0u32;
            loop {
                if pos >= data.len() || i >= 8 {
                    return Err(bad());
                }
                let b = data[pos];
                pos += 1;
                s += u64::from(b & 0x7f) << (7 * i);
                i += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
            if s > (data.len() - pos) as u64 {
                return Err(bad());
            }
            s as usize
        } else {
            data.len() - pos
        };
        obus.push(Obu {
            obu_type,
            start,
            payload_start: pos,
            end: pos + size,
        });
        pos += size;
    }
    Ok(obus)
}

/// Removes temporal-delimiter OBUs from a temporal unit (AV1-ISOBMFF 2.4: they must not be stored in samples) after
/// validating the OBU framing. Returns an empty buffer when nothing else remains. Without a delimiter the input is returned
/// as it is (no copy).
pub fn strip_temporal_delimiters(tu: &Bytes) -> Result<Bytes, MediaError> {
    let obus = parse_obus(tu)?;
    if obus.is_empty() {
        return Err(bad());
    }
    if !obus.iter().any(|o| o.obu_type == OBU_TEMPORAL_DELIMITER) {
        return Ok(tu.clone());
    }
    let mut out = Vec::with_capacity(tu.len());
    for o in obus.iter().filter(|o| o.obu_type != OBU_TEMPORAL_DELIMITER) {
        out.extend_from_slice(&tu[o.start..o.end]);
    }
    Ok(Bytes::from(out))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceHeader {
    pub profile: u32,
    /// seq_level_idx[0] and seq_tier[0].
    pub level: u32,
    pub tier: u32,
    pub bit_depth: u64,
    pub width: u32,
    pub height: u32,
    pub transfer: u32,
}

/// Parses a sequence header OBU payload (AV1 5.5), through color_config() (5.5.2).
pub fn parse_sequence_header(payload: &[u8]) -> Result<SequenceHeader, MediaError> {
    let mut r = BitReader::new(payload);
    let profile = r.u(3)? as u32;
    if profile > 2 {
        return Err(bad());
    }
    r.bit()?; // still_picture
    let reduced = r.bit()? != 0;
    let mut tier = 0u32;
    let level: u32 = if reduced {
        r.u(5)? as u32
    } else {
        let timing_info_present = r.bit()? != 0;
        let mut decoder_model_info_present = false;
        let mut buffer_delay_length = 0usize;
        if timing_info_present {
            r.skip(32 + 32)?; // num_units_in_display_tick, time_scale
            if r.bit()? != 0 {
                r.uvlc()?; // equal_picture_interval, num_ticks_per_picture_minus_1
            }
            decoder_model_info_present = r.bit()? != 0;
            if decoder_model_info_present {
                buffer_delay_length = r.u(5)? as usize + 1;
                r.skip(32)?; // num_units_in_decoding_tick
                r.skip(5 + 5)?; // buffer_removal_time_length_minus_1, frame_presentation_time_length_minus_1
            }
        }
        let initial_display_delay_present = r.bit()? != 0;
        let op_count = r.u(5)? + 1;
        let mut first_level = 0u32;
        for i in 0..op_count {
            r.skip(12)?; // operating_point_idc
            let lvl = r.u(5)? as u32;
            let t = if lvl > 7 { r.bit()? as u32 } else { 0 };
            if i == 0 {
                first_level = lvl;
                tier = t;
            }
            if decoder_model_info_present && r.bit()? != 0 {
                r.skip(2 * buffer_delay_length + 1)?; // operating_parameters_info
            }
            if initial_display_delay_present && r.bit()? != 0 {
                r.skip(4)?;
            }
        }
        first_level
    };
    let width_bits = r.u(4)? as u32 + 1;
    let height_bits = r.u(4)? as u32 + 1;
    let width = r.u(width_bits)? as u32 + 1;
    let height = r.u(height_bits)? as u32 + 1;
    if !reduced && r.bit()? != 0 {
        r.skip(4 + 3)?; // frame_id_numbers_present_flag: delta_frame_id_length_minus_2, additional_frame_id_length_minus_1
    }
    r.skip(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    if !reduced {
        r.skip(4)?; // enable_interintra_compound, enable_masked_compound, enable_warped_motion, enable_dual_filter
        let enable_order_hint = r.bit()? != 0;
        if enable_order_hint {
            r.skip(2)?; // enable_jnt_comp, enable_ref_frame_mvs
        }
        let force_screen_content_tools = if r.bit()? != 0 { 2 } else { r.bit()? }; // seq_choose_screen_content_tools
        if force_screen_content_tools > 0 && r.bit()? == 0 {
            r.bit()?; // seq_choose_integer_mv, seq_force_integer_mv
        }
        if enable_order_hint {
            r.skip(3)?; // order_hint_bits_minus_1
        }
    }
    r.skip(3)?; // enable_superres, enable_cdef, enable_restoration
    // color_config()
    let high_bitdepth = r.bit()? != 0;
    let mut bit_depth = if high_bitdepth { 10 } else { 8 };
    if profile == 2 && high_bitdepth {
        bit_depth = if r.bit()? != 0 { 12 } else { 10 };
    }
    if profile != 1 {
        r.bit()?; // mono_chrome
    }
    let mut transfer = TRANSFER_UNSPECIFIED;
    if r.bit()? != 0 {
        // color_description_present_flag
        r.skip(8)?; // color_primaries
        transfer = r.u(8)? as u32;
    }
    Ok(SequenceHeader {
        profile,
        level,
        tier,
        bit_depth,
        width,
        height,
        transfer,
    })
}

/// "av01.<profile>.<level, 2 digits><M|H>.<bit depth, 2 digits>" (AV1-ISOBMFF Annex / RFC 6381, mandatory fields only).
pub fn av1_codec_string(profile: u32, level: u32, tier: u32, bit_depth: u64) -> String {
    format!(
        "av01.{}.{:02}{}.{:02}",
        profile,
        level,
        if tier != 0 { "H" } else { "M" },
        bit_depth
    )
}

/// Parses an AV1CodecConfigurationRecord (AV1-ISOBMFF 2.3): its configOBUs must hold a sequence header OBU.
pub fn parse_av1c(raw: &[u8]) -> Result<VideoConfig, MediaError> {
    if raw.len() < 5 || raw[0] != 0x81 {
        return Err(bad()); // marker 1, version 1
    }
    let config = &raw[4..];
    let seq = parse_obus(config)?
        .into_iter()
        .find(|o| o.obu_type == OBU_SEQUENCE_HEADER)
        .ok_or_else(bad)?;
    let h = parse_sequence_header(&config[seq.payload_start..seq.end])?;
    Ok(VideoConfig {
        codec: VideoCodec::Av01,
        raw: Bytes::copy_from_slice(raw),
        width: h.width,
        height: h.height,
        bit_depth: h.bit_depth,
        transfer: h.transfer,
        codec_string: av1_codec_string(h.profile, h.level, h.tier, h.bit_depth),
        nal_length_size: None,
    })
}
