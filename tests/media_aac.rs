//! RT: translation of `test/media-aac.test.ts` of the Node engine (32 `it` cases, all translated one to one: 29 AudioSpecificConfig
//! cases in the describe at line 25 (the nested describes at lines 98 and 186 included) and 3 `buildInit` cases in the describe
//! at line 237). No title is templated. Each doc comment gives the exact Node title and its line in `test/media-aac.test.ts`.

use neolab_media_engine::media::aac::{AacConfig, parse_audio_specific_config};
use neolab_media_engine::media::fmp4::{VideoInit, build_init};
use neolab_media_engine::media::pipeline::codec_string;

/// `bits(...fields)`: packs [value, bitWidth] fields MSB-first into bytes, zero-padded at the end.
fn bits(fields: &[(u64, u32)]) -> Vec<u8> {
    let mut s = String::new();
    for &(v, w) in fields {
        assert!(v < 1u64 << w, "field {v} does not fit {w} bits");
        s.push_str(&format!("{v:0width$b}", width = w as usize));
    }
    while s.len() % 8 != 0 {
        s.push('0');
    }
    s.as_bytes()
        .chunks(8)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 2).unwrap())
        .collect()
}

type F = (u64, u32);

// Field helpers (ISO/IEC 14496-3 1.6.2.1 / 4.4.1). [value, width]:
fn aot(t: u64) -> F {
    (t, 5)
}
/// 3 = 48000, 4 = 44100, 6 = 24000
fn freq(i: u64) -> F {
    (i, 4)
}
fn ch(c: u64) -> F {
    (c, 4)
}
/// frameLengthFlag, dependsOnCoreCoder, extensionFlag
fn ga(frame_length: u64) -> [F; 3] {
    [(frame_length, 1), (0, 1), (0, 1)]
}
/// syncExtensionType, extensionAudioObjectType = SBR
fn sync_sbr() -> [F; 2] {
    [(0x2b7, 11), aot(5)]
}
const SYNC_PS: F = (0x548, 11);

/// Concatenates field groups (the spread of the Node helpers).
fn cat(parts: &[&[F]]) -> Vec<F> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

fn asc_of(parts: &[&[F]]) -> Vec<u8> {
    bits(&cat(parts))
}

const AVC_RAW: [u8; 6] = [1, 0x64, 0, 0x1f, 0xff, 0xe1];

fn cs(asc: &[u8]) -> String {
    let cfg = parse_audio_specific_config(asc).unwrap();
    codec_string(None, &AVC_RAW, &cfg)
        .split(',')
        .nth(1)
        .unwrap()
        .to_string()
}

/// `toMatchObject`: the fields that are `Some` must be equal.
#[derive(Default)]
struct Want {
    object_type: Option<u32>,
    core_object_type: Option<u32>,
    sample_rate: Option<u32>,
    output_sample_rate: Option<u32>,
    channel_config: Option<u32>,
    channels: Option<u32>,
    samples_per_frame: Option<u32>,
    sbr: Option<bool>,
    ps: Option<bool>,
}

fn matches(asc: &[u8], w: Want) {
    let c: AacConfig = parse_audio_specific_config(asc).unwrap();
    macro_rules! chk {
        ($f:ident) => {
            if let Some(v) = w.$f {
                assert_eq!(c.$f, v, stringify!($f));
            }
        };
    }
    chk!(object_type);
    chk!(core_object_type);
    chk!(sample_rate);
    chk!(output_sample_rate);
    chk!(channel_config);
    chk!(channels);
    chk!(samples_per_frame);
    chk!(sbr);
    chk!(ps);
}

/// `media-aac.test.ts:26` "AAC-LC 44.1 kHz stereo: 0x12 0x10, unchanged result"
#[test]
fn aac_lc_44_1_khz_stereo_0x12_0x10_unchanged_result() {
    // 00010 (AOT 2) 0100 (44100) 0010 (2 ch) 0 (frameLength 1024) 0 (!dependsOnCoreCoder) 0 (!extensionFlag)
    let asc = asc_of(&[&[aot(2), freq(4), ch(2)], &ga(0)]);
    assert_eq!(asc, vec![0x12, 0x10]);
    matches(
        &asc,
        Want {
            object_type: Some(2),
            core_object_type: Some(2),
            sample_rate: Some(44100),
            output_sample_rate: Some(44100),
            channel_config: Some(2),
            channels: Some(2),
            samples_per_frame: Some(1024),
            sbr: Some(false),
            ps: Some(false),
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.2");
}

/// `media-aac.test.ts:37` "hierarchical type 5: core 24 kHz, output 48 kHz, codec mp4a.40.5; no sync extension is searched afterwards"
#[test]
fn hierarchical_type_5_core_24_khz_output_48_khz_codec_mp4a_40_5_no_sync_extension_is_searched_afterwards()
 {
    // 00101 (AOT 5 = SBR) 0110 (core 24000) 0010 (2 ch) 0011 (extension rate 48000) 00010 (core AOT 2) 000 (GASpecificConfig)
    // then, ignored: 0x2b7 + AOT 5 + sbrPresent 1 + rate 3 + 0x548 + psPresent 1
    let asc = asc_of(&[
        &[aot(5), freq(6), ch(2), freq(3), aot(2)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(3), SYNC_PS, (1, 1)],
    ]);
    matches(
        &asc,
        Want {
            object_type: Some(5),
            core_object_type: Some(2),
            sample_rate: Some(24000),
            output_sample_rate: Some(48000),
            channel_config: Some(2),
            channels: Some(2),
            samples_per_frame: Some(1024),
            sbr: Some(true),
            ps: Some(false),
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.5");
}

/// `media-aac.test.ts:48` "hierarchical type 5 with an explicit 24-bit extension rate"
#[test]
fn hierarchical_type_5_with_an_explicit_24_bit_extension_rate() {
    // 00101 0110 0010 | 1111 + 000000001011101110000000 (48000 = 0x00BB80) | 00010 | 000
    let asc = asc_of(&[
        &[aot(5), freq(6), ch(2), (15, 4), (48000, 24), aot(2)],
        &ga(0),
    ]);
    matches(
        &asc,
        Want {
            sample_rate: Some(24000),
            output_sample_rate: Some(48000),
            sbr: Some(true),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:54` "hierarchical type 29 (PS): core 24 kHz mono, output 48 kHz, channels 2, codec mp4a.40.29"
#[test]
fn hierarchical_type_29_ps_core_24_khz_mono_output_48_khz_channels_2_codec_mp4a_40_29() {
    // 11101 (AOT 29 = PS) 0110 (core 24000) 0001 (1 ch: the mono core) 0011 (48000) 00010 (core AOT 2) 000
    let asc = asc_of(&[&[aot(29), freq(6), ch(1), freq(3), aot(2)], &ga(0)]);
    matches(
        &asc,
        Want {
            object_type: Some(29),
            core_object_type: Some(2),
            sample_rate: Some(24000),
            output_sample_rate: Some(48000),
            channel_config: Some(1),
            channels: Some(2),
            samples_per_frame: Some(1024),
            sbr: Some(true),
            ps: Some(true),
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.29");
}

/// `media-aac.test.ts:64` "backward-compatible 0x2b7 SBR: AAC-LC 24 kHz core, extension rate 48 kHz, codec mp4a.40.5"
#[test]
fn backward_compatible_0x2b7_sbr_aac_lc_24_khz_core_extension_rate_48_khz_codec_mp4a_40_5() {
    // 00010 0110 0010 000 | 01010110111 (0x2b7) 00101 (extension AOT 5) 1 (sbrPresentFlag) 0011 (48000)
    let asc = asc_of(&[
        &[aot(2), freq(6), ch(2)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(3)],
    ]);
    matches(
        &asc,
        Want {
            object_type: Some(2),
            sample_rate: Some(24000),
            output_sample_rate: Some(48000),
            channels: Some(2),
            samples_per_frame: Some(1024),
            sbr: Some(true),
            ps: Some(false),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.5");
}

/// `media-aac.test.ts:73` "0x2b7 with sbrPresentFlag = 0: plain AAC-LC"
#[test]
fn x0x2b7_with_sbr_present_flag_0_plain_aac_lc() {
    let asc = asc_of(&[&[aot(2), freq(4), ch(2)], &ga(0), &sync_sbr(), &[(0, 1)]]);
    matches(
        &asc,
        Want {
            sample_rate: Some(44100),
            output_sample_rate: Some(44100),
            sbr: Some(false),
            ps: Some(false),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.2");
}

/// `media-aac.test.ts:79` "an unknown sync extension type is ignored"
#[test]
fn an_unknown_sync_extension_type_is_ignored() {
    let asc = asc_of(&[
        &[aot(2), freq(4), ch(2)],
        &ga(0),
        &[(0x123, 11), aot(5), (1, 1), freq(3)],
    ]);
    matches(
        &asc,
        Want {
            output_sample_rate: Some(44100),
            sbr: Some(false),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:84` "0x2b7 SBR + 0x548 PS: mono core, channels 2, codec mp4a.40.29"
#[test]
fn x0x2b7_sbr_0x548_ps_mono_core_channels_2_codec_mp4a_40_29() {
    // 00010 0110 0001 000 | 0x2b7 00101 1 0011 | 10101001000 (0x548) 1 (psPresentFlag)
    let asc = asc_of(&[
        &[aot(2), freq(6), ch(1)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(3), SYNC_PS, (1, 1)],
    ]);
    matches(
        &asc,
        Want {
            sample_rate: Some(24000),
            output_sample_rate: Some(48000),
            channel_config: Some(1),
            channels: Some(2),
            sbr: Some(true),
            ps: Some(true),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.29");
}

/// `media-aac.test.ts:93` "0x548 with psPresentFlag = 0 keeps the channel configuration"
#[test]
fn x0x548_with_ps_present_flag_0_keeps_the_channel_configuration() {
    let asc = asc_of(&[
        &[aot(2), freq(6), ch(1)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(3), SYNC_PS, (0, 1)],
    ]);
    matches(
        &asc,
        Want {
            channels: Some(1),
            sbr: Some(true),
            ps: Some(false),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.5");
}

// describe("only 12-15 bits left for 0x548") at line 98: dependsOnCoreCoder = 1 (+14 bits coreCoderDelay) and extensionFlag = 1
// (+1 bit extensionFlag3 for AAC-LC) pad the fixed part so that the bytes end right after psPresentFlag (12 bits) or one bit
// later (13 bits).
fn ga_pad(ext_flag: u64) -> Vec<F> {
    let mut v = vec![(0, 1), (1, 1), (0x1234, 14), (ext_flag, 1)];
    if ext_flag != 0 {
        v.push((0, 1));
    }
    v
}

fn head(ext_flag: u64) -> Vec<F> {
    cat(&[
        &[aot(2), freq(6), ch(1)],
        &ga_pad(ext_flag),
        &sync_sbr(),
        &[(1, 1), freq(3)],
    ])
}

/// `media-aac.test.ts:105` "exactly 12 bits left (0x548 + psPresentFlag) -> PS" (describe "only 12-15 bits left for 0x548")
#[test]
fn exactly_12_bits_left_0x548_ps_present_flag_ps() {
    // 5+4+4 + (1+1+14+1+1) + 11+5+1+4 = 52 bits, + 12 = 64 bits: 12 bits remain after the extension rate
    let asc = bits(&cat(&[&head(1), &[SYNC_PS, (1, 1)]]));
    assert_eq!(asc.len() * 8 - 12, 52);
    matches(
        &asc,
        Want {
            sbr: Some(true),
            ps: Some(true),
            channels: Some(2),
            output_sample_rate: Some(48000),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:112` "13 bits left (one padding bit) -> PS" (describe "only 12-15 bits left for 0x548")
#[test]
fn x13_bits_left_one_padding_bit_ps() {
    // 5+4+4 + (1+1+14+1) + 11+5+1+4 = 51 bits, + 12 = 63 bits, padded to 64: 13 bits remain
    let asc = bits(&cat(&[&head(0), &[SYNC_PS, (1, 1)]]));
    assert_eq!(asc.len() * 8 - 13, 51);
    matches(
        &asc,
        Want {
            sbr: Some(true),
            ps: Some(true),
            channels: Some(2),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:119` "11 bits left (no room for psPresentFlag) -> no PS" (describe "only 12-15 bits left for 0x548")
#[test]
fn x11_bits_left_no_room_for_ps_present_flag_no_ps() {
    // 37 bits + 11 = 48 bits
    let asc = asc_of(&[
        &[aot(2), freq(6), ch(1)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(3), SYNC_PS],
    ]);
    assert_eq!(asc.len() * 8 - 11, 37);
    matches(
        &asc,
        Want {
            sbr: Some(true),
            ps: Some(false),
            channels: Some(1),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:126` "12 bits left but not 0x548 -> no PS" (describe "only 12-15 bits left for 0x548")
#[test]
fn x12_bits_left_but_not_0x548_no_ps() {
    let asc = bits(&cat(&[&head(1), &[(0x549, 11), (1, 1)]]));
    matches(
        &asc,
        Want {
            sbr: Some(true),
            ps: Some(false),
            channels: Some(1),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:132` "frameLengthFlag = 1: 960 samples per frame, rate stays the core rate"
#[test]
fn frame_length_flag_1_960_samples_per_frame_rate_stays_the_core_rate() {
    // 00010 0011 0010 1 (frameLengthFlag) 0 0
    let asc = asc_of(&[&[aot(2), freq(3), ch(2)], &ga(1)]);
    matches(
        &asc,
        Want {
            sample_rate: Some(48000),
            output_sample_rate: Some(48000),
            channels: Some(2),
            samples_per_frame: Some(960),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.2");
}

/// `media-aac.test.ts:139` "frameLengthFlag = 1 inside a hierarchical config"
#[test]
fn frame_length_flag_1_inside_a_hierarchical_config() {
    let asc = asc_of(&[&[aot(5), freq(6), ch(2), freq(3), aot(2)], &ga(1)]);
    matches(
        &asc,
        Want {
            samples_per_frame: Some(960),
            sbr: Some(true),
            sample_rate: Some(24000),
            output_sample_rate: Some(48000),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:144` "dependsOnCoreCoder = 1: coreCoderDelay (14 bits) is consumed, so a following SBR extension is still found"
#[test]
fn depends_on_core_coder_1_core_coder_delay_14_bits_is_consumed_so_a_following_sbr_extension_is_still_found()
 {
    // 00010 0011 0010 0 1 (dependsOnCoreCoder) 00010010001101 (coreCoderDelay) 0 | 0x2b7 00101 1 0011
    let asc = asc_of(&[
        &[aot(2), freq(3), ch(2), (0, 1), (1, 1), (0x48d, 14), (0, 1)],
        &sync_sbr(),
        &[(1, 1), freq(3)],
    ]);
    matches(
        &asc,
        Want {
            sample_rate: Some(48000),
            output_sample_rate: Some(48000),
            sbr: Some(true),
            samples_per_frame: Some(1024),
            ..Want::default()
        },
    );
}

/// `media-aac.test.ts:150` "channel configuration 0 (PCE): channels fall back to 2 and extensions are not searched"
#[test]
fn channel_configuration_0_pce_channels_fall_back_to_2_and_extensions_are_not_searched() {
    // 00010 0100 0000 000 | bytes that would be a valid 0x2b7 SBR + rate 48000, but are PCE data here
    let asc = asc_of(&[
        &[aot(2), freq(4), ch(0)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(3)],
    ]);
    matches(
        &asc,
        Want {
            sample_rate: Some(44100),
            output_sample_rate: Some(44100),
            channel_config: Some(0),
            channels: Some(2),
            sbr: Some(false),
            ps: Some(false),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.2");
}

/// `media-aac.test.ts:159` "channel configuration table"
#[test]
fn channel_configuration_table() {
    let chn = |c: u64| -> u32 {
        parse_audio_specific_config(&asc_of(&[&[aot(2), freq(4), ch(c)], &ga(0)]))
            .unwrap()
            .channels
    };
    let got: Vec<u32> = [1, 2, 3, 4, 5, 6, 7].iter().map(|&c| chn(c)).collect();
    assert_eq!(got, vec![1, 2, 3, 4, 5, 6, 8]);
}

/// `media-aac.test.ts:164` "escaped non-GA object type: 11111 001010 (32 + 10 = 42), 44.1 kHz, 2 channels"
#[test]
fn escaped_non_ga_object_type_11111_001010_32_10_42_44_1_khz_2_channels() {
    let asc = bits(&[(31, 5), (10, 6), freq(4), ch(2)]);
    assert_eq!(asc, vec![0xf9, 0x48, 0x40]);
    matches(
        &asc,
        Want {
            object_type: Some(42),
            sample_rate: Some(44100),
            output_sample_rate: Some(44100),
            channels: Some(2),
            samples_per_frame: Some(1024),
            sbr: Some(false),
            ps: Some(false),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.42");
}

/// `media-aac.test.ts:173` "AAC scalable (type 6): layerNr is consumed; no SBR search for non-LC core"
#[test]
fn aac_scalable_type_6_layer_nr_is_consumed_no_sbr_search_for_non_lc_core() {
    let asc = asc_of(&[
        &[aot(6), freq(4), ch(2)],
        &ga(0),
        &[(0, 3)],
        &sync_sbr(),
        &[(1, 1), freq(3)],
    ]);
    matches(
        &asc,
        Want {
            object_type: Some(6),
            sbr: Some(false),
            output_sample_rate: Some(44100),
            ..Want::default()
        },
    );
    assert_eq!(cs(&asc), "mp4a.40.6");
}

/// `media-aac.test.ts:179` "explicit 24-bit core rate"
#[test]
fn explicit_24_bit_core_rate() {
    let asc = asc_of(&[&[aot(2), (15, 4), (44100, 24), ch(2)], &ga(0)]);
    matches(
        &asc,
        Want {
            sample_rate: Some(44100),
            output_sample_rate: Some(44100),
            channels: Some(2),
            ..Want::default()
        },
    );
}

/// `bad(b)` of the describe "malformed -> MediaError(malformed_tag)" at line 185.
fn bad(b: &[u8]) {
    let e = parse_audio_specific_config(b).unwrap_err();
    assert_eq!(e.detail, "malformed_tag");
}

/// `media-aac.test.ts:188` "too short" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn too_short() {
    bad(&[]);
    bad(&[0x12]);
}

/// `media-aac.test.ts:192` "reserved / invalid sampling frequency index (13, 14)" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn reserved_invalid_sampling_frequency_index_13_14() {
    bad(&asc_of(&[&[aot(2), freq(13), ch(2)], &ga(0)]));
    bad(&asc_of(&[&[aot(2), freq(14), ch(2)], &ga(0)]));
}

/// `media-aac.test.ts:196` "invalid extension rate index in a hierarchical config" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn invalid_extension_rate_index_in_a_hierarchical_config() {
    bad(&asc_of(&[
        &[aot(5), freq(6), ch(2), freq(13), aot(2)],
        &ga(0),
    ]));
}

/// `media-aac.test.ts:199` "explicit rate 0" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn explicit_rate_0() {
    bad(&asc_of(&[&[aot(2), (15, 4), (0, 24), ch(2)], &ga(0)]));
}

/// `media-aac.test.ts:202` "truncated hierarchical config" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn truncated_hierarchical_config() {
    bad(&bits(&[aot(5), freq(6), ch(2), (3, 3)]));
}

/// `media-aac.test.ts:205` "truncated coreCoderDelay" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn truncated_core_coder_delay() {
    bad(&bits(&[aot(2), freq(4), ch(2), (0, 1), (1, 1), (0, 2)]));
}

/// `media-aac.test.ts:208` "truncated sync extension rate" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn truncated_sync_extension_rate() {
    bad(&asc_of(&[
        &[aot(2), freq(4), ch(2)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), (15, 4), (0, 8)],
    ]));
}

/// `media-aac.test.ts:211` "invalid sync extension rate index" (describe "malformed -> MediaError(malformed_tag)")
#[test]
fn invalid_sync_extension_rate_index() {
    bad(&asc_of(&[
        &[aot(2), freq(4), ch(2)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(14)],
    ]));
}

/// `findBox(buf, type, start, end, skip)`: walks ISO BMFF boxes: the payload range of the `skip`-th box of `type` within
/// [start, end).
fn find_box(buf: &[u8], kind: &str, start: usize, end: usize, skip: usize) -> (usize, usize) {
    let mut seen = 0;
    let mut p = start;
    while p + 8 <= end {
        let size = u32::from_be_bytes(buf[p..p + 4].try_into().unwrap()) as usize;
        if &buf[p + 4..p + 8] == kind.as_bytes() {
            if seen == skip {
                return (p + 8, p + size);
            }
            seen += 1;
        }
        p += size;
    }
    panic!("box {kind} not found");
}

struct Built {
    channels: u32,
    mp4a_rate: u32,
    mdhd_timescale: u32,
    init: Vec<u8>,
}

/// `build(asc)` of the describe "V4: buildInit with HE-AAC v2 (24 -> 48 kHz, PS)" at line 237.
fn build(asc: &[u8]) -> Built {
    let video = VideoInit {
        raw: bytes::Bytes::from_static(&AVC_RAW),
        width: 320,
        height: 240,
        codec: None,
    };
    let init = build_init(&video, &parse_audio_specific_config(asc).unwrap()).to_vec();
    let moov = find_box(&init, "moov", 0, init.len(), 0);
    let trak = find_box(&init, "trak", moov.0, moov.1, 1); // audio track
    let mdia = find_box(&init, "mdia", trak.0, trak.1, 0);
    let mdhd = find_box(&init, "mdhd", mdia.0, mdia.1, 0);
    let minf = find_box(&init, "minf", mdia.0, mdia.1, 0);
    let stbl = find_box(&init, "stbl", minf.0, minf.1, 0);
    let stsd = find_box(&init, "stsd", stbl.0, stbl.1, 0);
    let mp4a = find_box(&init, "mp4a", stsd.0 + 8, stsd.1, 0);
    let u16_at = |p: usize| u32::from(u16::from_be_bytes([init[p], init[p + 1]]));
    let u32_at = |p: usize| u32::from_be_bytes(init[p..p + 4].try_into().unwrap());
    Built {
        channels: u16_at(mp4a.0 + 16),
        mp4a_rate: u32_at(mp4a.0 + 24) >> 16,
        mdhd_timescale: u32_at(mdhd.0 + 12),
        init,
    }
}

/// `media-aac.test.ts:248` "mp4a channel count = 2 (PS), mp4a rate and mdhd timescale = core rate 24000"
#[test]
fn mp4a_channel_count_2_ps_mp4a_rate_and_mdhd_timescale_core_rate_24000() {
    let asc = asc_of(&[&[aot(29), freq(6), ch(1), freq(3), aot(2)], &ga(0)]);
    let r = build(&asc);
    assert_eq!(r.channels, 2);
    assert_eq!(r.mp4a_rate, 24000);
    assert_eq!(r.mdhd_timescale, 24000);
    // esds still carries the raw ASC
    assert!(r.init.windows(asc.len()).any(|w| w == asc.as_slice()));
}

/// `media-aac.test.ts:257` "backward-compatible SBR config: core rate in mdhd, mono stays mono"
#[test]
fn backward_compatible_sbr_config_core_rate_in_mdhd_mono_stays_mono() {
    let r = build(&asc_of(&[
        &[aot(2), freq(6), ch(1)],
        &ga(0),
        &sync_sbr(),
        &[(1, 1), freq(3)],
    ]));
    assert_eq!(
        (r.channels, r.mp4a_rate, r.mdhd_timescale),
        (1, 24000, 24000)
    );
}

/// `media-aac.test.ts:262` "AAC-LC 44.1 kHz stereo: unchanged"
#[test]
fn aac_lc_44_1_khz_stereo_unchanged() {
    let r = build(&[0x12, 0x10]);
    assert_eq!(
        (r.channels, r.mp4a_rate, r.mdhd_timescale),
        (2, 44100, 44100)
    );
}
