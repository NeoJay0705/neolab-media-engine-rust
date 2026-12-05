//! Port of `test/helpers/codec-vectors.ts`: `fixture` (M1), `BitWriter`, `escapeRbsp`, the HEVC / AV1 parameter-set builders, the
//! OBU builders and the E-RTMP packet builders (M3-T1). Builders return `Vec<u8>` (parameter sets, OBUs) or `Bytes` (tag
//! bodies, which the parsers take). `Buffer.concat` is `cat`.

use std::path::PathBuf;

use bytes::Bytes;

use super::media::{FlvTag, read_flv};
use super::node::node_dir;

/// `Fixture`: FLV tag bodies in file order (video: the SequenceStart first, then the frames).
pub struct Fixture {
    pub video: Vec<FlvTag>,
    pub audio: Vec<FlvTag>,
}

/// `fixture(name)`: `$NODE_ENGINE_DIR/test/fixtures/<name>.flv`.
pub fn fixture(name: &str) -> Fixture {
    let tags = read_flv(&fixture_path(name));
    Fixture {
        video: tags.iter().filter(|t| t.kind == 9).cloned().collect(),
        audio: tags.iter().filter(|t| t.kind == 8).cloned().collect(),
    }
}

pub fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(node_dir())
        .join("test/fixtures")
        .join(format!("{name}.flv"))
}

// ---- the rest of `test/helpers/codec-vectors.ts` (M3-T1): synthetic parameter sets and E-RTMP packet builders ----

/// `BitWriter`: MSB-first bit writer for building synthetic parameter sets.
#[derive(Default)]
pub struct BitWriter {
    bits: Vec<u8>,
}

impl BitWriter {
    pub fn new() -> BitWriter {
        BitWriter::default()
    }
    pub fn u(&mut self, n: u32, v: u64) -> &mut Self {
        for i in (0..n).rev() {
            self.bits.push(((v >> i) & 1) as u8);
        }
        self
    }
    pub fn bit(&mut self, v: bool) -> &mut Self {
        self.u(1, u64::from(v))
    }
    pub fn ue(&mut self, v: u64) -> &mut Self {
        let x = v + 1;
        let len = 63 - x.leading_zeros();
        self.u(len, 0).u(len + 1, x)
    }
    pub fn se(&mut self, v: i64) -> &mut Self {
        self.ue(if v > 0 {
            (2 * v - 1) as u64
        } else {
            (-2 * v) as u64
        })
    }
    pub fn uvlc(&mut self, v: u64) -> &mut Self {
        self.ue(v)
    }
    pub fn zeros(&mut self, n: u32) -> &mut Self {
        self.u(n, 0)
    }
    /// rbsp_trailing_bits / trailing_bits: a one bit, then zero bits up to the byte boundary.
    pub fn finish(&mut self) -> Vec<u8> {
        self.bit(true);
        while self.bits.len() % 8 != 0 {
            self.bits.push(0);
        }
        let mut out = vec![0u8; self.bits.len() / 8];
        for (i, b) in self.bits.iter().enumerate() {
            out[i >> 3] |= b << (7 - (i & 7));
        }
        out
    }
}

/// Inserts emulation-prevention bytes (00 00 0x -> 00 00 03 0x).
pub fn escape_rbsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// `RpsDesc`.
pub enum RpsDesc {
    Explicit {
        neg: Vec<u64>,
        pos: Vec<u64>,
    },
    Inter {
        sign: u64,
        abs_minus1: u64,
        /// (used, useDelta; `None` = true)
        flags: Vec<(bool, Option<bool>)>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScalingList {
    Default,
    Data,
}

#[derive(Default)]
pub struct HevcVui {
    pub sar: bool,
    pub overscan: bool,
    pub transfer: Option<u64>,
}

/// `HevcSpsOpts`.
#[derive(Default)]
pub struct HevcSpsOpts {
    pub width: u64,
    pub height: u64,
    pub conf: Option<[u64; 4]>,
    pub chroma_format: Option<u64>,
    pub bit_depth: Option<u64>,
    pub max_sub_layers_minus1: Option<u64>,
    pub sub_layer_ordering_info_present: Option<bool>,
    pub scaling_list: Option<ScalingList>,
    pub pcm: bool,
    pub rps: Vec<RpsDesc>,
    pub long_term_lsbs: u64,
    pub vui: Option<HevcVui>,
}

/// A complete HEVC SPS NAL unit (2-byte header, emulation prevention applied) per H.265 7.3.2.2.
pub fn build_hevc_sps(o: &HevcSpsOpts) -> Vec<u8> {
    let mut w = BitWriter::new();
    let max_sub = o.max_sub_layers_minus1.unwrap_or(0);
    w.u(4, 0).u(3, max_sub).bit(true);
    // profile_tier_level(1, maxSub)
    fn general(w: &mut BitWriter) {
        w.u(2, 0).bit(false).u(5, 1);
        for i in 0..32 {
            w.bit(i == 1 || i == 2);
        }
        w.bit(true)
            .bit(false)
            .bit(false)
            .bit(true)
            .zeros(43)
            .bit(false);
    }
    general(&mut w);
    w.u(8, 93);
    for i in 0..max_sub {
        w.bit(i == 0).bit(i == 0); // sub_layer_profile_present, sub_layer_level_present
    }
    if max_sub > 0 {
        w.zeros(2 * (8 - max_sub as u32));
    }
    for i in 0..max_sub {
        if i == 0 {
            general(&mut w); // 88 bits of sub-layer profile
            w.u(8, 90); // sub_layer_level_idc
        }
    }
    w.ue(0); // sps_seq_parameter_set_id
    let chroma = o.chroma_format.unwrap_or(1);
    w.ue(chroma);
    if chroma == 3 {
        w.bit(false);
    }
    w.ue(o.width).ue(o.height);
    if let Some(conf) = o.conf {
        w.bit(true);
        for v in conf {
            w.ue(v);
        }
    } else {
        w.bit(false);
    }
    let bd = o.bit_depth.unwrap_or(8);
    w.ue(bd - 8).ue(bd - 8).ue(4); // luma, chroma, log2_max_pic_order_cnt_lsb_minus4 (8 bits)
    let ordering = o.sub_layer_ordering_info_present.unwrap_or(true);
    w.bit(ordering);
    for _ in (if ordering { 0 } else { max_sub })..=max_sub {
        w.ue(4).ue(2).ue(0);
    }
    w.ue(0).ue(3).ue(0).ue(3).ue(1).ue(1);
    match o.scaling_list {
        Some(sl) => {
            w.bit(true);
            if sl == ScalingList::Default {
                w.bit(false);
            } else {
                w.bit(true);
                for size_id in 0..4 {
                    let mut m = 0;
                    while m < 6 {
                        if size_id == 0 && m == 0 {
                            w.bit(true); // scaling_list_pred_mode_flag: explicit coefficients
                            for i in 0..16 {
                                w.se(if i % 3 == 0 { -2 } else { 3 });
                            }
                        } else if size_id == 2 && m == 1 {
                            w.bit(true);
                            w.se(-1); // scaling_list_dc_coef_minus8
                            for i in 0..64 {
                                w.se(if i % 2 == 0 { 1 } else { -1 });
                            }
                        } else {
                            w.bit(false).ue(0); // scaling_list_pred_matrix_id_delta
                        }
                        m += if size_id == 3 { 3 } else { 1 };
                    }
                }
            }
        }
        None => {
            w.bit(false);
        }
    }
    w.bit(true).bit(true); // amp, sao
    if o.pcm {
        w.bit(true).u(4, 7).u(4, 7).ue(0).ue(2).bit(true);
    } else {
        w.bit(false);
    }
    w.ue(o.rps.len() as u64);
    for (idx, s) in o.rps.iter().enumerate() {
        if idx != 0 {
            w.bit(matches!(s, RpsDesc::Inter { .. }));
        }
        match s {
            RpsDesc::Inter {
                sign,
                abs_minus1,
                flags,
            } => {
                w.bit(*sign != 0).ue(*abs_minus1);
                for (used, use_delta) in flags {
                    w.bit(*used);
                    if !used {
                        w.bit(use_delta.unwrap_or(true));
                    }
                }
            }
            RpsDesc::Explicit { neg, pos } => {
                w.ue(neg.len() as u64).ue(pos.len() as u64);
                for d in neg {
                    w.ue(*d).bit(true);
                }
                for d in pos {
                    w.ue(*d).bit(true);
                }
            }
        }
    }
    if o.long_term_lsbs != 0 {
        w.bit(true).ue(o.long_term_lsbs);
        for i in 0..o.long_term_lsbs {
            w.u(8, 5 + i).bit(true);
        }
    } else {
        w.bit(false);
    }
    w.bit(true).bit(true); // sps_temporal_mvp_enabled_flag, strong_intra_smoothing_enabled_flag
    if let Some(vui) = &o.vui {
        w.bit(true);
        if vui.sar {
            w.bit(true).u(8, 255).u(16, 27).u(16, 32);
        } else {
            w.bit(true).u(8, 1);
        }
        if vui.overscan {
            w.bit(true).bit(true);
        } else {
            w.bit(false);
        }
        if let Some(t) = vui.transfer {
            w.bit(true)
                .u(3, 5)
                .bit(false)
                .bit(true)
                .u(8, 9)
                .u(8, t)
                .u(8, 9);
        } else {
            w.bit(false);
        }
        // chroma_loc_info, neutral_chroma, field_seq, frame_field_info, default_display_window, timing_info, bitstream_restriction
        w.zeros(7);
    } else {
        w.bit(false);
    }
    w.bit(false); // sps_extension_present_flag
    let mut out = vec![0x42, 0x01];
    out.extend(escape_rbsp(&w.finish()));
    out
}

/// `hevcRecord` options.
#[derive(Default)]
pub struct HevcRecordOpts {
    pub profile_byte: Option<u8>,
    pub compat: Option<u32>,
    pub constraints: Option<[u8; 6]>,
    pub level: Option<u8>,
}

/// An HEVCDecoderConfigurationRecord holding the given SPS (and a stub VPS / PPS), 4-byte NAL lengths.
pub fn hevc_record(sps: &[u8], o: &HevcRecordOpts) -> Vec<u8> {
    let mut head = [0u8; 23];
    head[0] = 1;
    head[1] = o.profile_byte.unwrap_or(0x01);
    head[2..6].copy_from_slice(&o.compat.unwrap_or(0x6000_0000).to_be_bytes());
    head[6..12].copy_from_slice(&o.constraints.unwrap_or([0x90, 0, 0, 0, 0, 0]));
    head[12] = o.level.unwrap_or(93);
    head[13] = 0xf0;
    head[15] = 0xfc;
    head[16] = 0xfd;
    head[17] = 0xf8;
    head[18] = 0xf8;
    head[21] = 0x0f; // lengthSizeMinusOne = 3
    head[22] = 3;
    let arr = |t: u8, nal: &[u8]| -> Vec<u8> {
        let mut h = vec![0x80 | t, 0, 1];
        h.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        h.extend_from_slice(nal);
        h
    };
    let mut out = head.to_vec();
    out.extend(arr(32, &[0x40, 0x01, 0xaa]));
    out.extend(arr(33, sps));
    out.extend(arr(34, &[0x44, 0x01, 0xbb]));
    out
}

#[derive(Clone, Copy)]
pub struct Av1Timing {
    pub decoder_model: bool,
    pub equal_picture_interval: bool,
}

/// `forceScreenContent`: `"choose" | 0 | 1`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ForceScreenContent {
    Choose,
    Zero,
    One,
}

/// `Av1SeqOpts`.
pub struct Av1SeqOpts {
    pub profile: Option<u64>,
    pub still: Option<bool>,
    pub reduced: bool,
    /// seq_level_idx per operating point; seq_tier is written (as `tiers`) when the level is above 7.
    pub levels: Option<Vec<u64>>,
    pub tiers: Option<Vec<u64>>,
    pub timing: Option<Av1Timing>,
    pub initial_display_delay: bool,
    pub width: u64,
    pub height: u64,
    pub frame_ids: bool,
    pub order_hint: Option<bool>,
    pub force_screen_content: Option<ForceScreenContent>,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub mono: bool,
    /// (cp, tc, mc)
    pub color: Option<(u64, u64, u64)>,
}

impl Av1SeqOpts {
    pub fn new(width: u64, height: u64) -> Av1SeqOpts {
        Av1SeqOpts {
            profile: None,
            still: None,
            reduced: false,
            levels: None,
            tiers: None,
            timing: None,
            initial_display_delay: false,
            width,
            height,
            frame_ids: false,
            order_hint: None,
            force_screen_content: None,
            high_bitdepth: false,
            twelve_bit: false,
            mono: false,
            color: None,
        }
    }
}

/// `Math.max(1, Math.ceil(Math.log2(n)))`.
fn bits_for(n: u64) -> u32 {
    let c = if n <= 1 {
        0
    } else {
        64 - (n - 1).leading_zeros()
    };
    c.max(1)
}

/// Sequence header OBU payload (AV1 5.5), without the OBU header.
pub fn build_av1_sequence_header(o: &Av1SeqOpts) -> Vec<u8> {
    let mut w = BitWriter::new();
    let profile = o.profile.unwrap_or(0);
    let reduced = o.reduced;
    w.u(3, profile).bit(o.still.unwrap_or(reduced)).bit(reduced);
    let levels = o.levels.clone().unwrap_or_else(|| vec![8]);
    if reduced {
        w.u(5, levels[0]);
    } else {
        w.bit(o.timing.is_some());
        let dm = o.timing.is_some_and(|t| t.decoder_model);
        if let Some(t) = o.timing {
            w.u(32, 1001).u(32, 60000);
            if t.equal_picture_interval {
                w.bit(true).uvlc(0);
            } else {
                w.bit(false);
            }
            w.bit(dm);
            if dm {
                w.u(5, 9).u(32, 1).u(5, 9).u(5, 4);
            }
        }
        w.bit(o.initial_display_delay);
        w.u(5, levels.len() as u64 - 1);
        for (i, lvl) in levels.iter().enumerate() {
            w.u(12, if i == 0 { 0 } else { 0x101 }).u(5, *lvl);
            if *lvl > 7 {
                w.bit(
                    o.tiers
                        .as_ref()
                        .and_then(|t| t.get(i))
                        .copied()
                        .unwrap_or(0)
                        != 0,
                );
            }
            if dm {
                w.bit(true); // decoder_model_present_for_this_op
                w.u(10, 3).u(10, 4).bit(false); // buffer_delay_length = 10
            }
            if o.initial_display_delay {
                w.bit(true).u(4, 5);
            }
        }
    }
    let wb = bits_for(o.width);
    let hb = bits_for(o.height);
    w.u(4, u64::from(wb) - 1)
        .u(4, u64::from(hb) - 1)
        .u(wb, o.width - 1)
        .u(hb, o.height - 1);
    if !reduced {
        w.bit(o.frame_ids);
        if o.frame_ids {
            w.u(4, 5).u(3, 2);
        }
    }
    w.bit(true).bit(true).bit(true); // 128x128 superblock, filter intra, intra edge filter
    if !reduced {
        w.bit(true).bit(true).bit(true).bit(true); // interintra, masked, warped, dual filter
        let oh = o.order_hint.unwrap_or(true);
        w.bit(oh);
        if oh {
            w.bit(true).bit(true);
        }
        let sc = o.force_screen_content.unwrap_or(ForceScreenContent::Choose);
        match sc {
            ForceScreenContent::Choose => {
                w.bit(true);
            }
            ForceScreenContent::Zero => {
                w.bit(false).bit(false);
            }
            ForceScreenContent::One => {
                w.bit(false).bit(true);
            }
        }
        if sc == ForceScreenContent::Choose || sc == ForceScreenContent::One {
            w.bit(false).bit(true); // seq_choose_integer_mv = 0, seq_force_integer_mv = 1
        }
        if oh {
            w.u(3, 6);
        }
    }
    w.bit(true).bit(true).bit(true); // superres, cdef, restoration
    // color_config()
    let hbd = o.high_bitdepth;
    w.bit(hbd);
    if profile == 2 && hbd {
        w.bit(o.twelve_bit);
    }
    if profile != 1 {
        w.bit(o.mono);
    }
    if let Some((cp, tc, mc)) = o.color {
        w.bit(true).u(8, cp).u(8, tc).u(8, mc);
    } else {
        w.bit(false);
    }
    // The rest of color_config() and the sequence header (not parsed by the engine; written so that FFmpeg accepts it).
    if o.mono {
        w.bit(false); // color_range
    } else if matches!(o.color, Some((1, 13, 0))) {
        w.bit(true).bit(false); // color_range, separate_uv_delta_q
    } else {
        w.bit(false); // color_range
        if profile == 2 && o.high_bitdepth && o.twelve_bit {
            w.bit(true).bit(false); // subsampling_x = 1, subsampling_y = 0
        }
        if profile == 0 {
            w.u(2, 0); // chroma_sample_position (only when both axes are subsampled: profile 0)
        }
        w.bit(false); // separate_uv_delta_q
    }
    w.bit(false); // film_grain_params_present
    w.finish()
}

pub fn leb128(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (n & 0x7f) as u8;
        n /= 128;
        if n > 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
    out
}

/// An OBU with obu_has_size_field = 1 (or 0 when `sized` is false).
pub fn obu_with(obu_type: u8, payload: &[u8], sized: bool, extension: bool) -> Vec<u8> {
    let mut out = vec![(obu_type << 3) | if extension { 4 } else { 0 } | if sized { 2 } else { 0 }];
    if extension {
        out.push(0x20);
    }
    if sized {
        out.extend(leb128(payload.len() as u64));
    }
    out.extend_from_slice(payload);
    out
}

/// `obu(type, payload)`: sized, no extension.
pub fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    obu_with(obu_type, payload, true, false)
}

/// An AV1CodecConfigurationRecord with the given configOBUs (profile / level fields are filled from the header opts).
pub fn av1_record(config_obus: &[u8], profile: Option<u8>, level: Option<u8>) -> Vec<u8> {
    let mut out = vec![
        0x81,
        (profile.unwrap_or(0) << 5) | level.unwrap_or(8),
        0x0c,
        0x00,
    ];
    out.extend_from_slice(config_obus);
    out
}

// ---- E-RTMP packet builders ----

/// `Buffer.concat`.
pub fn cat(parts: &[&[u8]]) -> Bytes {
    Bytes::from(parts.concat())
}

/// Enhanced video tag body: IsExHeader | frame type | packet type, FourCC, payload.
pub fn ex_video(frame_type: u8, packet_type: u8, cc: Option<&str>, payload: &[u8]) -> Bytes {
    cat(&[
        &[0x80 | (frame_type << 4) | packet_type],
        cc.map(str::as_bytes).unwrap_or(&[]),
        payload,
    ])
}

/// ModEx-wrapped packet: `modExData` bytes (TimestampOffsetNano = UI24 ns), then the wrapped packet type. `prefix` already
/// holds the first byte's high bits (0x80 | frame type << 4 for video, 0x90 for audio) and packet type ModEx (7).
pub fn mod_ex(prefix: u8, mod_ex_data: &[u8], wrapped: u8, rest: &[u8]) -> Bytes {
    let size = mod_ex_data.len() - 1;
    let size_bytes: Vec<u8> = if size < 255 {
        vec![size as u8]
    } else {
        vec![255, (size >> 8) as u8, (size & 0xff) as u8]
    };
    cat(&[&[prefix | 7], &size_bytes, mod_ex_data, &[wrapped], rest])
}

/// `si24(n)`: the low 24 bits of `n`, big-endian.
pub fn si24(n: i32) -> [u8; 3] {
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// Enhanced audio tag body: sound format 9 | packet type, FourCC, payload.
pub fn ex_audio(packet_type: u8, cc: &str, payload: &[u8]) -> Bytes {
    cat(&[&[0x90 | packet_type], cc.as_bytes(), payload])
}

/// `MultitrackKind`: AvMultitrackType 0 OneTrack, 1 ManyTracks, 2 ManyTracksManyCodecs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultitrackKind {
    One,
    Many,
    ManyCodecs,
}

impl MultitrackKind {
    /// The Node name: `"one" | "many" | "manycodecs"`.
    pub fn name(self) -> &'static str {
        match self {
            MultitrackKind::One => "one",
            MultitrackKind::Many => "many",
            MultitrackKind::ManyCodecs => "manycodecs",
        }
    }
}

pub struct MtTrack {
    pub track_id: u8,
    /// FourCC: shared by all tracks for One / Many (the first track's is used), per track for ManyCodecs.
    pub cc: String,
    /// The packet data after the FourCC (SI24 + NALUs for a CodedFrames packet, a configuration record, ...).
    pub data: Vec<u8>,
}

pub fn track(track_id: u8, cc: &str, data: &[u8]) -> MtTrack {
    MtTrack {
        track_id,
        cc: cc.to_string(),
        data: data.to_vec(),
    }
}

fn ui24(n: usize) -> [u8; 3] {
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// The bytes after the packet type: [type << 4 | inner packet type], [FourCC], per track [FourCC] trackId [UI24 size] data.
pub fn multitrack_body(kind: MultitrackKind, inner: u8, tracks: &[MtTrack]) -> Vec<u8> {
    let ty = match kind {
        MultitrackKind::One => 0,
        MultitrackKind::Many => 1,
        MultitrackKind::ManyCodecs => 2,
    };
    assert!(
        kind != MultitrackKind::One || tracks.len() == 1,
        "OneTrack carries one track"
    );
    let mut out = vec![(ty << 4) | inner];
    if kind != MultitrackKind::ManyCodecs {
        out.extend_from_slice(tracks[0].cc.as_bytes());
    }
    for t in tracks {
        if kind == MultitrackKind::ManyCodecs {
            out.extend_from_slice(t.cc.as_bytes());
        }
        out.push(t.track_id);
        if kind != MultitrackKind::One {
            out.extend_from_slice(&ui24(t.data.len()));
        }
        out.extend_from_slice(&t.data);
    }
    out
}

/// Multitrack video tag body; `mod_ex_data` wraps the packet in a ModEx packet (TimestampOffsetNano).
pub fn ex_video_multitrack(
    frame_type: u8,
    inner: u8,
    kind: MultitrackKind,
    tracks: &[MtTrack],
    mod_ex_data: Option<&[u8]>,
) -> Bytes {
    let rest = multitrack_body(kind, inner, tracks);
    match mod_ex_data {
        None => cat(&[&[0x80 | (frame_type << 4) | 6], &rest]),
        Some(d) => mod_ex(0x80 | (frame_type << 4), d, 6, &rest),
    }
}

/// Multitrack audio tag body.
pub fn ex_audio_multitrack(
    inner: u8,
    kind: MultitrackKind,
    tracks: &[MtTrack],
    mod_ex_data: Option<&[u8]>,
) -> Bytes {
    let rest = multitrack_body(kind, inner, tracks);
    match mod_ex_data {
        None => cat(&[&[0x90 | 5], &rest]),
        Some(d) => mod_ex(0x90, d, 5, &rest),
    }
}
