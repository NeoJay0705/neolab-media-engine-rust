//! Port of `node:src/media/avc.ts` (including `VideoCodec` and `VideoConfig`, shared with the later HEVC / AV1 parsers).

use bytes::Bytes;

use super::bits::BitReader;
use super::errors::MediaError;

/// `node:src/media/avc.ts:4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    Avc1,
    Hvc1,
    Av01,
}

impl VideoCodec {
    /// The Node string: `"avc1" | "hvc1" | "av01"`.
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::Avc1 => "avc1",
            VideoCodec::Hvc1 => "hvc1",
            VideoCodec::Av01 => "av01",
        }
    }
}

/// A parsed video codec configuration (design P9 D3); the same shape for H.264, HEVC and AV1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    /// The raw configuration record (avcC / hvcC / av1C payload), copied byte-for-byte into the init segment.
    pub raw: Bytes,
    /// Coded picture size, cropping / conformance window applied.
    pub width: u32,
    pub height: u32,
    /// Luma bit depth.
    pub bit_depth: u64,
    /// transfer_characteristics (ISO/IEC 23091-4); 2 = unspecified. 16 = PQ, 18 = HLG.
    pub transfer: u32,
    /// RFC 6381 string of the video track, e.g. "avc1.64001f".
    pub codec_string: String,
    /// Size in bytes of the NAL length prefix (1..4); `None` for AV1.
    pub nal_length_size: Option<u8>,
}

/// Transfer characteristics value "unspecified" (H.273).
pub const TRANSFER_UNSPECIFIED: u32 = 2;

/// Design P9 D5 / R3.21: PQ (16) and HLG (18) are HDR and rejected.
pub fn reject_hdr(transfer: u32) -> Result<(), MediaError> {
    if transfer == 16 || transfer == 18 {
        return Err(MediaError::new("hdr_unsupported"));
    }
    Ok(())
}

/// Reads vui_parameters() up to transfer_characteristics (shared by H.264 E.1.1 and HEVC E.2.1 up to that point).
pub fn read_vui_transfer(r: &mut BitReader) -> Result<u32, MediaError> {
    if r.bit()? == 1 {
        // aspect_ratio_info_present_flag
        if r.u(8)? == 255 {
            r.skip(32)?; // EXTENDED_SAR: sar_width, sar_height
        }
    }
    if r.bit()? == 1 {
        r.bit()?; // overscan_info_present_flag, overscan_appropriate_flag
    }
    if r.bit()? == 1 {
        // video_signal_type_present_flag
        r.skip(3 + 1)?; // video_format, video_full_range_flag
        if r.bit()? == 1 {
            r.skip(8)?; // colour_primaries
            return Ok(r.u(8)? as u32); // transfer_characteristics
        }
    }
    Ok(TRANSFER_UNSPECIFIED)
}

/// Removes emulation-prevention bytes (00 00 03 -> 00 00).
pub fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u32;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn is_high_profile(p: u64) -> bool {
    matches!(
        p,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    )
}

fn skip_scaling_list(r: &mut BitReader, size: usize) -> Result<(), MediaError> {
    let mut last = 8i64;
    let mut next = 8i64;
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpsInfo {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u64,
    pub transfer: u32,
}

/// Parses a SPS NAL unit (including its 1-byte NAL header) into the coded picture size, cropping applied (H.264 7.3.2.1.1).
pub fn parse_sps(nal: &[u8]) -> Result<(u32, u32), MediaError> {
    let i = parse_sps_info(nal)?;
    Ok((i.width, i.height))
}

/// As `parse_sps`, plus the luma bit depth and the VUI transfer_characteristics (2 when absent or unreadable).
pub fn parse_sps_info(nal: &[u8]) -> Result<SpsInfo, MediaError> {
    if nal.len() < 5 || (nal[0] & 0x1f) != 7 {
        return Err(MediaError::new("malformed_tag"));
    }
    let rbsp = unescape_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.u(8)?;
    r.u(8)?; // constraint flags + reserved
    r.u(8)?; // level_idc
    r.ue()?; // seq_parameter_set_id
    let mut chroma_format_idc = 1u64;
    let mut separate_colour_plane = 0u64;
    let mut bit_depth = 8u64;
    if is_high_profile(profile_idc) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc > 3 {
            return Err(MediaError::new("malformed_tag"));
        }
        if chroma_format_idc == 3 {
            separate_colour_plane = r.bit()?;
        }
        bit_depth = r.ue()? + 8; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? == 1 {
            let lists = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..lists {
                if r.bit()? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let poc_type = r.ue()?;
    if poc_type == 0 {
        r.ue()?;
    } else if poc_type == 1 {
        r.bit()?;
        r.se()?;
        r.se()?;
        let n = r.ue()?;
        if n > 255 {
            return Err(MediaError::new("malformed_tag"));
        }
        for _ in 0..n {
            r.se()?;
        }
    } else if poc_type != 2 {
        return Err(MediaError::new("malformed_tag"));
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed_flag
    let w_mbs = r.ue()? as i64 + 1;
    let h_map_units = r.ue()? as i64 + 1;
    let frame_mbs_only = r.bit()? as i64;
    if frame_mbs_only == 0 {
        r.bit()?; // mb_adaptive_frame_field_flag
    }
    r.bit()?; // direct_8x8_inference_flag
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0i64, 0i64, 0i64, 0i64);
    if r.bit()? == 1 {
        crop_l = r.ue()? as i64;
        crop_r = r.ue()? as i64;
        crop_t = r.ue()? as i64;
        crop_b = r.ue()? as i64;
    }
    // vui_parameters_present_flag: a truncated VUI is tolerated (legacy streams were never checked), transfer is then unspecified.
    let mut transfer = TRANSFER_UNSPECIFIED;
    if let Ok(1) = r.bit() {
        if let Ok(t) = read_vui_transfer(&mut r) {
            transfer = t;
        }
    }
    // Node catches only MediaError here, and `BitReader` throws nothing else, so every error is swallowed.
    let chroma_array_type = if separate_colour_plane == 1 {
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
    let crop_unit_x = if chroma_array_type == 0 { 1 } else { sub_w };
    let crop_unit_y = (if chroma_array_type == 0 { 1 } else { sub_h }) * (2 - frame_mbs_only);
    let width = w_mbs * 16 - crop_unit_x * (crop_l + crop_r);
    let height = (2 - frame_mbs_only) * h_map_units * 16 - crop_unit_y * (crop_t + crop_b);
    if width <= 0 || height <= 0 || width > 65535 || height > 65535 {
        return Err(MediaError::new("malformed_tag"));
    }
    Ok(SpsInfo {
        width: width as u32,
        height: height as u32,
        bit_depth,
        transfer,
    })
}

/// Parses an AVCDecoderConfigurationRecord (the AVC packet type 0 payload).
pub fn parse_avcc(raw: &[u8]) -> Result<VideoConfig, MediaError> {
    let bad = || MediaError::new("malformed_tag");
    if raw.len() < 7 || raw[0] != 1 {
        return Err(bad());
    }
    let nal_length_size = (raw[4] & 3) + 1;
    let num_sps = raw[5] & 0x1f;
    if num_sps < 1 {
        return Err(bad());
    }
    let mut pos = 6usize;
    let mut sps: Option<&[u8]> = None;
    for _ in 0..num_sps {
        if pos + 2 > raw.len() {
            return Err(bad());
        }
        let len = usize::from(u16::from_be_bytes([raw[pos], raw[pos + 1]]));
        pos += 2;
        if len == 0 || pos + len > raw.len() {
            return Err(bad());
        }
        sps.get_or_insert(&raw[pos..pos + len]);
        pos += len;
    }
    if pos >= raw.len() {
        return Err(bad());
    }
    let num_pps = raw[pos];
    pos += 1;
    for _ in 0..num_pps {
        if pos + 2 > raw.len() {
            return Err(bad());
        }
        let len = usize::from(u16::from_be_bytes([raw[pos], raw[pos + 1]]));
        pos += 2 + len;
        if pos > raw.len() {
            return Err(bad());
        }
    }
    let info = parse_sps_info(sps.expect("numSps >= 1"))?;
    let mut codec_string = String::from("avc1.");
    for b in &raw[1..4] {
        codec_string.push_str(&format!("{b:02x}"));
    }
    Ok(VideoConfig {
        codec: VideoCodec::Avc1,
        raw: Bytes::copy_from_slice(raw),
        width: info.width,
        height: info.height,
        bit_depth: info.bit_depth,
        transfer: info.transfer,
        codec_string,
        nal_length_size: Some(nal_length_size),
    })
}

/// Checks that `data` is a sequence of complete length-prefixed NAL units.
pub fn validate_avcc(data: &[u8], nal_length_size: u8) -> Result<(), MediaError> {
    let n = usize::from(nal_length_size);
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < data.len() {
        if pos + n > data.len() {
            return Err(MediaError::new("malformed_tag"));
        }
        let mut len = 0usize;
        for i in 0..n {
            len = len * 256 + usize::from(data[pos + i]);
        }
        pos += n + len;
        if pos > data.len() {
            return Err(MediaError::new("malformed_tag"));
        }
        count += 1;
    }
    if count == 0 {
        return Err(MediaError::new("malformed_tag"));
    }
    Ok(())
}
