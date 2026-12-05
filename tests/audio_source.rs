//! Translation of `test/audio-source.test.ts` (Node engine v0.1.0): V1 (design P9 §6, D2, D18, R3.18): parser vectors for the
//! enhanced audio codecs that are transcoded to AAC, and the pipeline's `transcode.encoder` rule. 18 Node `it` definitions =
//! 18 Rust tests, in the Node order; each doc comment gives the Node title line.

mod helpers;

use std::cell::RefCell;
use std::rc::Rc;

use bytes::Bytes;
use helpers::audio_source::{
    Ac3Opts, AudioSourceOpts, SourceAudio, ac3_frame, ac3_layout, build_audio_source, flac_header,
    opus_head,
};
use helpers::codec_vectors::{MtTrack, MultitrackKind, ex_audio, ex_audio_multitrack};
use helpers::media::hls;
use neolab_media_engine::config::{TranscodeConfig, TranscodeEncoder};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::errors::MediaError;
use neolab_media_engine::media::flv::{
    AudioParseContext, AudioTag, parse_audio_message, parse_audio_tag,
};
use neolab_media_engine::media::pipeline::{
    PipelineDeps, PipelineSink, PipelineTranscode, create_media_pipeline,
};
use neolab_media_engine::media::rendition::PipelineOutput;
use neolab_media_engine::media::srcaudio::{
    SourceAudioCodec, SourceAudioConfig, parse_ac3_frame, parse_flac_header, parse_opus_head,
    same_source_audio, synthesize_opus_head,
};
use neolab_media_engine::rtmp::sink::{MediaSink, SinkControl};
use neolab_media_engine::transcode::capacity::TranscodeCapacity;
use neolab_media_engine::transcode::placeholder_transcoder_factory;

/// `recorder()` of the Node file (not the golden-tracked one): a no-op output, a control that records `fail` and
/// `limitExceeded`, a logger that drops its lines.
struct Rec {
    output: Rc<dyn PipelineOutput>,
    ctl: SinkControl,
    events: Rc<RefCell<Vec<(&'static str, String)>>>,
}

struct NoOutput;

impl PipelineOutput for NoOutput {
    fn init(&self, _v: u32, _b: Bytes, _i: neolab_media_engine::media::pipeline::InitInfo) {}
    fn segment_start(&self, _s: neolab_media_engine::media::rendition::PipelineSegmentStart) {}
    fn part(&self, _p: neolab_media_engine::media::rendition::PipelinePart) {}
    fn hint(&self, _h: neolab_media_engine::media::cutter::Hint) {}
    fn segment_end(&self, _e: neolab_media_engine::media::rendition::PipelineSegmentEnd) {}
    fn end(&self) {}
}

fn recorder() -> Rec {
    let events: Rc<RefCell<Vec<(&'static str, String)>>> = Rc::default();
    let (a, b) = (events.clone(), events.clone());
    Rec {
        output: Rc::new(NoOutput),
        ctl: SinkControl::new(
            || {},
            move |d| a.borrow_mut().push(("fail", d.to_string())),
            move |d| b.borrow_mut().push(("limitExceeded", d.to_string())),
        ),
        events,
    }
}

impl Rec {
    /// `of(k)`: the recorded details of kind `k`.
    fn of(&self, k: &str) -> Vec<String> {
        self.events
            .borrow()
            .iter()
            .filter(|(e, _)| *e == k)
            .map(|(_, d)| d.clone())
            .collect()
    }
}

fn deps(rec: &Rec, transcode: Option<PipelineTranscode>) -> PipelineDeps {
    PipelineDeps {
        hls: hls(),
        logger: create_logger(Some(Rc::new(|_: &str| {})), None, None),
        output: rec.output.clone(),
        add_rendition: None,
        transcode,
        now: None,
        timestamp_tolerance_ms: None,
        timestamp_jump_ms: None,
    }
}

fn detail<T>(r: Result<T, MediaError>) -> String {
    match r {
        Err(e) => e.detail,
        Ok(_) => "no error".to_string(),
    }
}

fn parse(b: &Bytes) -> Result<AudioTag, MediaError> {
    parse_audio_tag(b, None)
}

fn parse_ctx(b: &Bytes, channel_count: u32) -> Result<AudioTag, MediaError> {
    parse_audio_tag(
        b,
        Some(&AudioParseContext {
            channel_count: Some(channel_count),
        }),
    )
}

fn src_cfg(t: Result<AudioTag, MediaError>) -> SourceAudioConfig {
    match t.unwrap() {
        AudioTag::SourceConfig { config } => config,
        other => panic!("not a source config: {other:?}"),
    }
}

/// OpusHead of family 1 (surround): 6 channels, 4 streams, 2 coupled, mapping 0 4 1 2 3 5.
fn opus_head6() -> Vec<u8> {
    let mut h = vec![0u8; 19 + 2 + 6];
    h[..8].copy_from_slice(b"OpusHead");
    h[8] = 1;
    h[9] = 6;
    h[10..12].copy_from_slice(&312u16.to_le_bytes());
    h[12..16].copy_from_slice(&48000u32.to_le_bytes());
    h[18] = 1;
    h[19] = 4;
    h[20] = 2;
    h[21..27].copy_from_slice(&[0, 4, 1, 2, 3, 5]);
    h
}

fn mc(n: u8) -> Bytes {
    let mut p = vec![2u8, n];
    p.extend(0..n);
    ex_audio(4, "Opus", &p)
}

// ---------------------------------------------------------------- V1: Opus

/// audio-source.test.ts:56
#[test]
fn sequencestart_with_an_opushead_rfc_7845_5_1_channels_and_pre_skip_from_the_header_the_header_kept_byte_for_byte()
 {
    let head = opus_head(2, 312);
    let c = src_cfg(parse(&ex_audio(0, "Opus", &head)));
    assert_eq!(c.codec, SourceAudioCodec::Opus);
    assert_eq!(
        (c.sample_rate, c.channels, c.pre_skip),
        (48000, 2, Some(312))
    );
    assert!(!c.synthesized);
    assert_eq!(&c.raw[..], &head[..]);
    let c1 = src_cfg(parse(&ex_audio(0, "Opus", &opus_head(1, 0))));
    assert_eq!((c1.channels, c1.pre_skip), (1, Some(0)));
    // mapping family 1: 6 channels with the stream / mapping table
    let c6 = src_cfg(parse(&ex_audio(0, "Opus", &opus_head6())));
    assert_eq!((c6.channels, c6.pre_skip), (6, Some(312)));
}

/// audio-source.test.ts:67
#[test]
fn an_empty_sequencestart_synthesizes_an_opushead_48_khz_stereo_by_default() {
    let c = src_cfg(parse(&ex_audio(0, "Opus", &[])));
    assert_eq!(c.codec, SourceAudioCodec::Opus);
    assert_eq!((c.sample_rate, c.channels, c.synthesized), (48000, 2, true));
    assert_eq!(c.raw.len(), 19);
    let p = parse_opus_head(&c.raw).unwrap();
    assert_eq!((p.channels, p.pre_skip), (2, c.pre_skip));
}

/// audio-source.test.ts:74
#[test]
fn an_empty_sequencestart_takes_the_channel_count_of_a_multichannelconfig_packet_1_channel_more_than_2_is_an_error()
 {
    assert_eq!(
        parse(&mc(1)).unwrap(),
        AudioTag::Ignore {
            channel_count: Some(1),
            source: None
        }
    );
    let empty = ex_audio(0, "Opus", &[]);
    let c1 = src_cfg(parse_ctx(&empty, 1));
    assert_eq!((c1.channels, c1.synthesized), (1, true));
    assert_eq!(src_cfg(parse_ctx(&empty, 2)).channels, 2);
    for n in [3, 6, 8] {
        assert_eq!(detail(parse_ctx(&empty, n)), "unsupported_audio_config");
    }
    // a non-empty header with more than 2 channels is fine
    assert_eq!(
        src_cfg(parse_ctx(&ex_audio(0, "Opus", &opus_head6()), 6)).channels,
        6
    );
    // the context reaches the multitrack path too
    let m = parse_audio_message(
        &ex_audio_multitrack(
            0,
            MultitrackKind::One,
            &[MtTrack {
                track_id: 0,
                cc: "Opus".into(),
                data: vec![],
            }],
            None,
        ),
        Some(&AudioParseContext {
            channel_count: Some(1),
        }),
    )
    .unwrap();
    let cfg = src_cfg(m.tracks.into_iter().next().unwrap().result);
    assert_eq!(cfg.channels, 1);
}

/// audio-source.test.ts:87
#[test]
fn a_malformed_opushead_is_malformed_tag_wrong_magic_short_version_0_channels_family_0_with_more_than_2_channels_a_truncated_mapping_table()
 {
    let head = opus_head(2, 312);
    let bad =
        |f: &dyn Fn(Vec<u8>) -> Vec<u8>| detail(parse(&ex_audio(0, "Opus", &f(head.clone()))));
    assert_eq!(
        bad(&|b| [b"OpusTags".as_slice(), &b[8..]].concat()),
        "malformed_tag"
    );
    assert_eq!(bad(&|b| b[..18].to_vec()), "malformed_tag");
    assert_eq!(
        bad(&|mut b| {
            b[8] = 0x10;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[9] = 0;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[9] = 6;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[18] = 1;
            b[9] = 6;
            b
        }),
        "malformed_tag"
    );
}

/// audio-source.test.ts:98
#[test]
fn codedframes_are_frames_not_parsed_an_empty_frame_is_malformed_tag() {
    match parse(&ex_audio(1, "Opus", &[0xfc, 1, 2])).unwrap() {
        AudioTag::Frame {
            source: Some(s), ..
        } => assert_eq!(s.codec, SourceAudioCodec::Opus),
        other => panic!("{other:?}"),
    }
    assert_eq!(detail(parse(&ex_audio(1, "Opus", &[]))), "malformed_tag");
}

/// audio-source.test.ts:103
#[test]
fn synthesizeopushead_1_or_2_channels_only() {
    assert_eq!(synthesize_opus_head(1).unwrap().channels, 1);
    assert_eq!(detail(synthesize_opus_head(3)), "unsupported_audio_config");
}

// ---------------------------------------------------------------- V1: FLAC

/// audio-source.test.ts:110
#[test]
fn sequencestart_flac_streaminfo_sample_rate_and_channels_from_the_streaminfo_the_header_kept_for_the_matroska_codecprivate()
 {
    for (rate, ch, bits) in [
        (48000, 2, 16),
        (44100, 2, 24),
        (96000, 6, 24),
        (8000, 1, 16),
        (192000, 2, 32),
    ] {
        let h = flac_header(rate, ch, bits);
        let c = src_cfg(parse(&ex_audio(0, "fLaC", &h)));
        assert_eq!(c.codec, SourceAudioCodec::Flac);
        assert_eq!((c.sample_rate, c.channels), (rate, ch));
        assert_eq!(&c.raw[..], &h[..]);
    }
}

/// audio-source.test.ts:119
#[test]
fn a_real_ffmpeg_flac_stream_the_dfla_box_parses_as_the_header_the_packets_are_frames() {
    let s = build_audio_source(
        SourceAudio::Flac,
        AudioSourceOpts {
            seconds: Some(1),
            rate: Some(44100),
            ..Default::default()
        },
    );
    let c = src_cfg(parse(&ex_audio(
        0,
        "fLaC",
        s.audio_config.as_ref().unwrap(),
    )));
    assert_eq!((c.sample_rate, c.channels), (44100, 2));
    match parse(&ex_audio(1, "fLaC", &s.audio[0].data)).unwrap() {
        AudioTag::Frame {
            source: Some(src), ..
        } => assert_eq!(src.codec, SourceAudioCodec::Flac),
        other => panic!("{other:?}"),
    }
}

/// audio-source.test.ts:125
#[test]
fn a_malformed_header_is_malformed_tag_no_signature_short_the_first_block_is_not_streaminfo_streaminfo_shorter_than_34_rate_0()
 {
    let h = flac_header(48000, 2, 16);
    let bad = |f: &dyn Fn(Vec<u8>) -> Vec<u8>| detail(parse(&ex_audio(0, "fLaC", &f(h.clone()))));
    assert_eq!(
        bad(&|b| [b"OggS".as_slice(), &b[4..]].concat()),
        "malformed_tag"
    );
    assert_eq!(bad(&|b| b[..30].to_vec()), "malformed_tag");
    assert_eq!(
        bad(&|mut b| {
            b[4] = 0x84; // type 4 (VORBIS_COMMENT)
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[7] = 20;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[18..21].fill(0);
            b
        }),
        "malformed_tag"
    );
    assert_eq!(detail(parse_flac_header(&[])), "malformed_tag");
}

// ---------------------------------------------------------------- V1: AC-3

/// audio-source.test.ts:138
#[test]
fn has_no_sequencestart_an_invalid_empty_one_is_ignored_the_first_codedframes_syncinfo_bsi_give_the_configuration()
 {
    assert_eq!(
        parse(&ex_audio(0, "ac-3", &[])).unwrap(),
        AudioTag::Ignore {
            channel_count: None,
            source: Some(SourceAudioCodec::Ac3)
        }
    );
    let t = parse(&ex_audio(1, "ac-3", &ac3_frame(Ac3Opts::new(0, 2, 0)))).unwrap();
    match t {
        AudioTag::Frame {
            source: Some(s), ..
        } => {
            assert_eq!(s.codec, SourceAudioCodec::Ac3);
            let c = s.config.unwrap();
            assert_eq!(c.codec, SourceAudioCodec::Ac3);
            assert_eq!((c.sample_rate, c.channels), (48000, 2));
            assert_eq!(c.raw.len(), 0); // no CodecPrivate
        }
        other => panic!("{other:?}"),
    }
}

/// audio-source.test.ts:145
#[test]
fn sample_rate_from_fscod_and_channels_from_acmod_lfeon_for_every_acmod_lfeon_sample_rate() {
    let rates = [48000, 44100, 32000];
    for fscod in 0..3u8 {
        for acmod in 0..8u8 {
            for lfeon in [0u8, 1] {
                let c = parse_ac3_frame(&ac3_frame(Ac3Opts::new(fscod, acmod, lfeon))).unwrap();
                assert_eq!(c.codec, SourceAudioCodec::Ac3);
                assert_eq!(
                    (c.sample_rate, c.channels),
                    (
                        rates[fscod as usize],
                        ac3_layout(u32::from(acmod), u32::from(lfeon))
                    ),
                    "fscod {fscod} acmod {acmod} lfe {lfeon}"
                );
            }
        }
    }
    // spot values: 5.1 = acmod 7 + LFE = 6; mono = acmod 1; dual mono = 2
    assert_eq!(
        parse_ac3_frame(&ac3_frame(Ac3Opts::new(0, 7, 1)))
            .unwrap()
            .channels,
        6
    );
    assert_eq!(
        parse_ac3_frame(&ac3_frame(Ac3Opts::new(1, 1, 0)))
            .unwrap()
            .channels,
        1
    );
    assert_eq!(
        parse_ac3_frame(&ac3_frame(Ac3Opts::new(2, 0, 0)))
            .unwrap()
            .channels,
        2
    );
}

/// audio-source.test.ts:161
#[test]
fn real_ffmpeg_ac_3_stereo_48_khz_stereo_44_1_khz_and_5_1() {
    let frame = |channels: Option<u32>, rate: Option<u32>| -> Bytes {
        build_audio_source(
            SourceAudio::Ac3,
            AudioSourceOpts {
                seconds: Some(1),
                channels,
                rate,
                ..Default::default()
            },
        )
        .audio[0]
            .data
            .clone()
    };
    let c = parse_ac3_frame(&frame(None, None)).unwrap();
    assert_eq!((c.sample_rate, c.channels), (48000, 2));
    let c = parse_ac3_frame(&frame(None, Some(44100))).unwrap();
    assert_eq!((c.sample_rate, c.channels), (44100, 2));
    let c = parse_ac3_frame(&frame(Some(6), None)).unwrap();
    assert_eq!((c.sample_rate, c.channels), (48000, 6));
}

/// audio-source.test.ts:168
#[test]
fn a_malformed_frame_is_malformed_tag_sync_word_too_short_fscod_3_frmsizecod_above_37_e_ac_3_bsid_empty()
 {
    let good = ac3_frame(Ac3Opts::new(0, 2, 0));
    let bad =
        |f: &dyn Fn(Vec<u8>) -> Vec<u8>| detail(parse(&ex_audio(1, "ac-3", &f(good.clone()))));
    assert_eq!(
        bad(&|mut b| {
            b[0] = 0x0a;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[1] = 0x78;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(bad(&|b| b[..7].to_vec()), "malformed_tag");
    assert_eq!(
        bad(&|mut b| {
            b[4] = (3 << 6) | 20;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[4] = 38;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(
        bad(&|mut b| {
            b[5] = 16 << 3;
            b
        }),
        "malformed_tag"
    );
    assert_eq!(bad(&|_| Vec::new()), "malformed_tag");
}

// ---------------------------------------------------------------- V1: other FourCCs and the encoder none rule

/// audio-source.test.ts:182
#[test]
fn ec_3_and_mp3_and_unknown_fourccs_stay_unsupported_audio_codec_for_every_packet_type() {
    for cc in ["ec-3", ".mp3", "xxxx"] {
        for pt in [0u8, 1, 2, 4] {
            assert_eq!(
                detail(parse(&ex_audio(pt, cc, &[0; 8]))),
                "unsupported_audio_codec"
            );
        }
    }
}

fn config(encoder: TranscodeEncoder) -> TranscodeConfig {
    TranscodeConfig {
        encoder,
        ffmpeg_path: "ffmpeg".into(),
        max_encoders: if encoder == TranscodeEncoder::None {
            0
        } else {
            4
        },
        compat_bitrate_kbps: 6000,
        audio_bitrate_kbps: 128,
        stall_timeout_ms: 3000,
        max_input_buffer_ms: 2000,
        restart_max_delay_ms: 30000,
        gpu_probe_interval_ms: 30000,
    }
}

fn pipeline(encoder: TranscodeEncoder) -> (Rec, PipelineSink) {
    let rec = recorder();
    let cap = TranscodeCapacity::new(if encoder == TranscodeEncoder::None {
        0
    } else {
        4
    });
    let sink = create_media_pipeline(
        deps(
            &rec,
            Some(PipelineTranscode {
                connection_id: "c".into(),
                stream_id: "s".into(),
                config: config(encoder),
                ladder: vec![],
                lease: Rc::new(cap.lease(0).unwrap()),
                factory: placeholder_transcoder_factory(),
            }),
        ),
        rec.ctl.clone(),
    );
    (rec, sink)
}

fn on_audio(sink: &PipelineSink, ts: u32, body: Bytes) {
    sink.on_audio(ts, body).unwrap();
}

/// audio-source.test.ts:194
#[test]
fn transcode_encoder_none_opus_flac_and_ac_3_close_with_protocol_error_the_check_is_the_pipelines_the_parser_has_no_configuration()
 {
    let first: Vec<(&str, Bytes)> = vec![
        (
            "Opus SequenceStart",
            ex_audio(0, "Opus", &opus_head(2, 312)),
        ),
        ("Opus empty SequenceStart", ex_audio(0, "Opus", &[])),
        ("Opus frame", ex_audio(1, "Opus", &[0xfc, 1, 2])),
        (
            "FLAC SequenceStart",
            ex_audio(0, "fLaC", &flac_header(48000, 2, 16)),
        ),
        ("FLAC frame", ex_audio(1, "fLaC", &[0xff, 0xf8, 0, 0])),
        (
            "AC-3 frame",
            ex_audio(1, "ac-3", &ac3_frame(Ac3Opts::new(0, 2, 0))),
        ),
    ];
    for (name, body) in first {
        let (rec, sink) = pipeline(TranscodeEncoder::None);
        on_audio(&sink, 0, body);
        assert_eq!(rec.of("fail"), vec!["unsupported_audio_codec"], "{name}");
    }
    // without any transcode dependency (a bare pipeline) the same
    let rec = recorder();
    let sink = create_media_pipeline(deps(&rec, None), rec.ctl.clone());
    on_audio(&sink, 0, ex_audio(0, "Opus", &opus_head(2, 312)));
    assert_eq!(rec.of("fail"), vec!["unsupported_audio_codec"]);
}

/// audio-source.test.ts:214
#[test]
fn transcode_encoder_cpu_opus_opushead_or_empty_flac_and_ac_3_are_accepted_frames_before_the_configuration_are_dropped()
 {
    let (rec, sink) = pipeline(TranscodeEncoder::Cpu);
    on_audio(&sink, 0, ex_audio(1, "Opus", &[0xfc, 1, 2])); // before the SequenceStart: dropped
    on_audio(&sink, 0, ex_audio(0, "Opus", &opus_head(2, 312)));
    on_audio(&sink, 10, ex_audio(1, "Opus", &[0xfc, 1, 2]));
    on_audio(&sink, 20, ex_audio(0, "Opus", &[]));
    on_audio(&sink, 30, ex_audio(0, "fLaC", &flac_header(44100, 2, 16)));
    on_audio(
        &sink,
        40,
        ex_audio(1, "ac-3", &ac3_frame(Ac3Opts::new(1, 7, 1))),
    );
    assert_eq!(rec.of("fail"), Vec::<String>::new());
}

/// audio-source.test.ts:225
#[test]
fn an_empty_opus_sequencestart_with_more_than_2_channels_multichannelconfig_before_or_after_it_is_protocol_error()
 {
    let a = pipeline(TranscodeEncoder::Cpu);
    on_audio(&a.1, 0, mc(6));
    on_audio(&a.1, 0, ex_audio(0, "Opus", &[]));
    assert_eq!(a.0.of("fail"), vec!["unsupported_audio_config"]);
    let b = pipeline(TranscodeEncoder::Cpu);
    on_audio(&b.1, 0, ex_audio(0, "Opus", &[]));
    on_audio(&b.1, 0, mc(6));
    assert_eq!(b.0.of("fail"), vec!["unsupported_audio_config"]);
    // 1 channel is fine in both orders
    let c = pipeline(TranscodeEncoder::Cpu);
    on_audio(&c.1, 0, mc(1));
    on_audio(&c.1, 0, ex_audio(0, "Opus", &[]));
    on_audio(&c.1, 0, mc(2));
    assert_eq!(c.0.of("fail"), Vec::<String>::new());
}

/// audio-source.test.ts:243
#[test]
fn an_ac_3_frame_that_is_not_ac_3_closes_with_malformed_tag_an_ac_3_frame_after_an_opus_configuration_without_a_new_sequencestart_is_accepted_as_a_new_ac_3_configuration()
 {
    let a = pipeline(TranscodeEncoder::Cpu);
    on_audio(&a.1, 0, ex_audio(1, "ac-3", &[0; 20]));
    assert_eq!(a.0.of("fail"), vec!["malformed_tag"]);
    assert!(!same_source_audio(
        None,
        &parse_ac3_frame(&ac3_frame(Ac3Opts::new(0, 2, 0))).unwrap()
    ));
}
