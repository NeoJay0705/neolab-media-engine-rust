//! Port of `node:src/media/hevc.ts`: HEVC SPS and HEVCDecoderConfigurationRecord parsing (E-RTMP `hvc1` and legacy FLV
//! codec id 12), codec string.

use bytes::Bytes;

use super::avc::{
    SpsInfo, TRANSFER_UNSPECIFIED, VideoCodec, VideoConfig, read_vui_transfer, unescape_rbsp,
};
use super::bits::BitReader;
use super::errors::MediaError;

const NAL_SPS: u8 = 33;

fn bad() -> MediaError {
    MediaError::new("malformed_tag")
}

/// profile_tier_level() is 96 bits for the general part (H.265 7.3.3): 88 profile bits + 8 level bits.
fn skip_profile_tier_level(
    r: &mut BitReader,
    max_sub_layers_minus1: u64,
) -> Result<(), MediaError> {
    r.skip(96)?;
    let mut profile_present: Vec<u64> = Vec::new();
    let mut level_present: Vec<u64> = Vec::new();
    for _ in 0..max_sub_layers_minus1 {
        profile_present.push(r.bit()?);
        level_present.push(r.bit()?);
    }
    if max_sub_layers_minus1 > 0 {
        r.skip(2 * (8 - max_sub_layers_minus1 as usize))?; // reserved_zero_2bits
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if profile_present[i] != 0 {
            r.skip(88)?;
        }
        if level_present[i] != 0 {
            r.skip(8)?;
        }
    }
    Ok(())
}

fn skip_scaling_list_data(r: &mut BitReader) -> Result<(), MediaError> {
    for size_id in 0..4u32 {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0;
        while matrix_id < 6 {
            if r.bit()? == 0 {
                r.ue()?; // scaling_list_pred_matrix_id_delta
            } else {
                let coef_num = 64.min(1u32 << (4 + (size_id << 1)));
                if size_id > 1 {
                    r.se()?; // scaling_list_dc_coef_minus8
                }
                for _ in 0..coef_num {
                    r.se()?;
                }
            }
            matrix_id += step;
        }
    }
    Ok(())
}

/// DeltaPocS0 and DeltaPocS1 (H.265 7.4.8).
struct StRps {
    s0: Vec<i64>,
    s1: Vec<i64>,
}

/// st_ref_pic_set(stRpsIdx) inside an SPS (H.265 7.3.7); returns the derived delta POC lists the next sets predict from.
fn read_st_ref_pic_set(r: &mut BitReader, idx: usize, sets: &[StRps]) -> Result<StRps, MediaError> {
    let inter = if idx != 0 { r.bit()? } else { 0 };
    if inter != 0 {
        // In an SPS delta_idx_minus1 is not present: RefRpsIdx = stRpsIdx - 1.
        let rf = &sets[idx - 1];
        let delta_rps_sign = r.bit()? as i64;
        let abs_delta_rps = r.ue()? as i64 + 1;
        let delta_rps = (1 - 2 * delta_rps_sign) * abs_delta_rps;
        let num_delta_pocs = rf.s0.len() + rf.s1.len();
        let mut use_delta: Vec<bool> = Vec::new();
        for _ in 0..=num_delta_pocs {
            let used = r.bit()?;
            use_delta.push(if used != 0 { true } else { r.bit()? != 0 });
        }
        let ud = |i: usize| use_delta.get(i).copied().unwrap_or(false);
        let mut s0: Vec<i64> = Vec::new();
        let mut s1: Vec<i64> = Vec::new();
        for j in (0..rf.s1.len()).rev() {
            let d = rf.s1[j] + delta_rps;
            if d < 0 && ud(rf.s0.len() + j) {
                s0.push(d);
            }
        }
        if delta_rps < 0 && ud(num_delta_pocs) {
            s0.push(delta_rps);
        }
        for j in 0..rf.s0.len() {
            let d = rf.s0[j] + delta_rps;
            if d < 0 && ud(j) {
                s0.push(d);
            }
        }
        for j in (0..rf.s0.len()).rev() {
            let d = rf.s0[j] + delta_rps;
            if d > 0 && ud(j) {
                s1.push(d);
            }
        }
        if delta_rps > 0 && ud(num_delta_pocs) {
            s1.push(delta_rps);
        }
        for j in 0..rf.s1.len() {
            let d = rf.s1[j] + delta_rps;
            if d > 0 && ud(rf.s0.len() + j) {
                s1.push(d);
            }
        }
        return Ok(StRps { s0, s1 });
    }
    let num_negative = r.ue()?;
    let num_positive = r.ue()?;
    if num_negative > 16 || num_positive > 16 {
        return Err(bad());
    }
    let mut s0: Vec<i64> = Vec::new();
    let mut s1: Vec<i64> = Vec::new();
    let mut poc = 0i64;
    for _ in 0..num_negative {
        poc -= r.ue()? as i64 + 1; // delta_poc_s0_minus1
        r.bit()?; // used_by_curr_pic_s0_flag
        s0.push(poc);
    }
    poc = 0;
    for _ in 0..num_positive {
        poc += r.ue()? as i64 + 1; // delta_poc_s1_minus1
        r.bit()?;
        s1.push(poc);
    }
    Ok(StRps { s0, s1 })
}

/// Parses an HEVC SPS NAL unit (including its 2-byte NAL header, H.265 7.3.2.2): picture size after the conformance
/// window, luma bit depth, and the VUI transfer_characteristics (2 when the VUI has no colour description).
pub fn parse_hevc_sps(nal: &[u8]) -> Result<SpsInfo, MediaError> {
    if nal.len() < 6 || ((nal[0] >> 1) & 0x3f) != NAL_SPS {
        return Err(bad());
    }
    let rbsp = unescape_rbsp(&nal[2..]);
    let mut r = BitReader::new(&rbsp);
    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.u(3)?;
    r.bit()?; // sps_temporal_id_nesting_flag
    skip_profile_tier_level(&mut r, max_sub_layers_minus1)?;
    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc > 3 {
        return Err(bad());
    }
    let separate_colour_plane = if chroma_format_idc == 3 { r.bit()? } else { 0 };
    let pic_width = r.ue()? as i64;
    let pic_height = r.ue()? as i64;
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0i64, 0i64, 0i64, 0i64);
    if r.bit()? != 0 {
        crop_l = r.ue()? as i64;
        crop_r = r.ue()? as i64;
        crop_t = r.ue()? as i64;
        crop_b = r.ue()? as i64;
    }
    let bit_depth = r.ue()? + 8; // bit_depth_luma_minus8
    r.ue()?; // bit_depth_chroma_minus8
    let log2_max_poc_lsb = r.ue()? + 4;
    if log2_max_poc_lsb > 16 {
        return Err(bad());
    }
    let sub_layer_ordering_info_present = r.bit()?;
    let first = if sub_layer_ordering_info_present != 0 {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in first..=max_sub_layers_minus1 {
        r.ue()?; // sps_max_dec_pic_buffering_minus1
        r.ue()?; // sps_max_num_reorder_pics
        r.ue()?; // sps_max_latency_increase_plus1
    }
    r.ue()?; // log2_min_luma_coding_block_size_minus3
    r.ue()?; // log2_diff_max_min_luma_coding_block_size
    r.ue()?; // log2_min_luma_transform_block_size_minus2
    r.ue()?; // log2_diff_max_min_luma_transform_block_size
    r.ue()?; // max_transform_hierarchy_depth_inter
    r.ue()?; // max_transform_hierarchy_depth_intra
    if r.bit()? != 0 {
        // scaling_list_enabled_flag
        if r.bit()? != 0 {
            skip_scaling_list_data(&mut r)?; // sps_scaling_list_data_present_flag
        }
    }
    r.bit()?; // amp_enabled_flag
    r.bit()?; // sample_adaptive_offset_enabled_flag
    if r.bit()? != 0 {
        // pcm_enabled_flag
        r.skip(8)?; // pcm_sample_bit_depth_luma_minus1, pcm_sample_bit_depth_chroma_minus1
        r.ue()?; // log2_min_pcm_luma_coding_block_size_minus3
        r.ue()?; // log2_diff_max_min_pcm_luma_coding_block_size
        r.bit()?; // pcm_loop_filter_disabled_flag
    }
    let num_st_rps = r.ue()?;
    if num_st_rps > 64 {
        return Err(bad());
    }
    let mut sets: Vec<StRps> = Vec::new();
    for i in 0..num_st_rps as usize {
        let s = read_st_ref_pic_set(&mut r, i, &sets)?;
        sets.push(s);
    }
    if r.bit()? != 0 {
        // long_term_ref_pics_present_flag
        let n = r.ue()?; // num_long_term_ref_pics_sps
        if n > 32 {
            return Err(bad());
        }
        for _ in 0..n {
            r.skip(log2_max_poc_lsb as usize)?; // lt_ref_pic_poc_lsb_sps
            r.bit()?; // used_by_curr_pic_lt_sps_flag
        }
    }
    r.bit()?; // sps_temporal_mvp_enabled_flag
    r.bit()?; // strong_intra_smoothing_enabled_flag
    let transfer = if r.bit()? != 0 {
        read_vui_transfer(&mut r)? // vui_parameters_present_flag
    } else {
        TRANSFER_UNSPECIFIED
    };

    let chroma_array_type = if separate_colour_plane != 0 {
        0
    } else {
        chroma_format_idc
    };
    let sub_w = if chroma_array_type == 1 || chroma_array_type == 2 {
        2
    } else {
        1
    };
    let sub_h = if chroma_array_type == 1 { 2 } else { 1 };
    let width = pic_width - sub_w * (crop_l + crop_r);
    let height = pic_height - sub_h * (crop_t + crop_b);
    if width <= 0 || height <= 0 || width > 65535 || height > 65535 {
        return Err(bad());
    }
    Ok(SpsInfo {
        width: width as u32,
        height: height as u32,
        bit_depth,
        transfer,
    })
}

/// RFC 6381 / ISO/IEC 14496-15 Annex E string: `hvc1.<space+profile>.<compat flags reversed, hex>.<L|H><level>.<constraint
/// bytes, trailing zero bytes dropped>`. `record` is an HEVCDecoderConfigurationRecord (>= 13 bytes).
pub fn hevc_codec_string(record: &[u8]) -> String {
    let profile_space = record[1] >> 6;
    let tier = (record[1] >> 5) & 1;
    let profile_idc = record[1] & 0x1f;
    let mut compat = u32::from_be_bytes([record[2], record[3], record[4], record[5]]);
    let mut reversed = 0u32;
    for _ in 0..32 {
        reversed = (reversed << 1) | (compat & 1);
        compat >>= 1;
    }
    let mut constraints: Vec<u8> = record[6..12].to_vec();
    while constraints.last() == Some(&0) {
        constraints.pop();
    }
    let mut parts = vec![
        format!(
            "hvc1.{}{}",
            if profile_space == 0 {
                String::new()
            } else {
                char::from(64 + profile_space).to_string()
            },
            profile_idc
        ),
        format!("{reversed:X}"),
        format!("{}{}", if tier != 0 { "H" } else { "L" }, record[12]),
    ];
    parts.extend(constraints.iter().map(|c| format!("{c:X}")));
    parts.join(".")
}

/// Parses an HEVCDecoderConfigurationRecord (ISO/IEC 14496-15 8.3.3.1; the legacy id 12 / `hvc1` SequenceStart payload).
pub fn parse_hevcc(raw: &[u8]) -> Result<VideoConfig, MediaError> {
    if raw.len() < 23 || raw[0] != 1 {
        return Err(bad());
    }
    let nal_length_size = (raw[21] & 3) + 1;
    let num_arrays = raw[22];
    let mut pos = 23usize;
    let mut sps: Option<&[u8]> = None;
    for _ in 0..num_arrays {
        if pos + 3 > raw.len() {
            return Err(bad());
        }
        let nal_type = raw[pos] & 0x3f;
        let num_nalus = u16::from_be_bytes([raw[pos + 1], raw[pos + 2]]);
        pos += 3;
        for _ in 0..num_nalus {
            if pos + 2 > raw.len() {
                return Err(bad());
            }
            let len = usize::from(u16::from_be_bytes([raw[pos], raw[pos + 1]]));
            pos += 2;
            if len == 0 || pos + len > raw.len() {
                return Err(bad());
            }
            if nal_type == NAL_SPS {
                sps.get_or_insert(&raw[pos..pos + len]);
            }
            pos += len;
        }
    }
    let Some(sps) = sps else {
        return Err(bad());
    };
    let info = parse_hevc_sps(sps)?;
    Ok(VideoConfig {
        codec: VideoCodec::Hvc1,
        raw: Bytes::copy_from_slice(raw),
        width: info.width,
        height: info.height,
        bit_depth: info.bit_depth,
        transfer: info.transfer,
        codec_string: hevc_codec_string(raw),
        nal_length_size: Some(nal_length_size),
    })
}
