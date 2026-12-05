//! RT: `node:test/transcode-command.test.ts` (P9c T8a: FFmpeg arguments from the plan, the config and the measured source
//! rate; D15 and the V11 spike follow-up). 13 cases, same names and expected values.
//!
//! The Node `bad` table (`it.each`, 11 inputs) is the one case "only validated numbers reach the arguments … is rejected";
//! two of its inputs cannot exist in Rust types: the string bitrate (`bitrate` is an `f64`; NaN stands for "not a number")
//! and the unknown encoder `"x"` (the config enum value `none` is rejected by the same check).

use neolab_media_engine::config::TranscodeEncoder;
use neolab_media_engine::media::avc::VideoCodec;
use neolab_media_engine::transcode::command::{
    BuiltCommand, CommandAudio, CommandOptions, CommandSource, CommandVideoOutput,
    build_ffmpeg_args, effective_frame_rate, output_size,
};

fn r(key: &str, height: f64, bitrate: f64, max_frame_rate: Option<f64>) -> CommandVideoOutput {
    CommandVideoOutput {
        key: key.to_string(),
        height,
        bitrate,
        max_frame_rate,
    }
}

fn ladder() -> Vec<CommandVideoOutput> {
    vec![
        r("t0", 720.0, 2_500_000.0, Some(30.0)),
        r("t1", 480.0, 1_200_000.0, Some(30.0)),
        r("t2", 360.0, 700_000.0, Some(30.0)),
    ]
}

fn src(codec: VideoCodec, width: f64, height: f64, fps: f64) -> CommandSource {
    CommandSource {
        codec,
        width,
        height,
        fps,
    }
}

/// `base({ encoder, ...o })`: the default source 1920x1080 at 30 fps and the `LADDER`.
fn base(encoder: TranscodeEncoder) -> CommandOptions {
    CommandOptions {
        encoder,
        source: src(VideoCodec::Avc1, 1920.0, 1080.0, 30.0),
        outputs: ladder(),
        audio: None,
    }
}

fn build(o: &CommandOptions) -> BuiltCommand {
    build_ffmpeg_args(o).unwrap()
}

/// The argument list of output `i` (from its `-map` to its `-f flv pipe:N`).
fn group(args: &[String], i: usize) -> Vec<String> {
    let starts: Vec<usize> = args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "-map")
        .map(|(k, _)| k)
        .collect();
    let s = starts[i];
    let e = s + 1 + args[s + 1..].iter().position(|a| a == "-f").unwrap();
    let flv = e + args[e..].iter().position(|a| a == "flv").unwrap();
    args[s..flv + 2].to_vec()
}

fn after(g: &[String], flag: &str) -> String {
    g[g.iter().position(|a| a == flag).unwrap() + 1].clone()
}

fn strs(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

const SELECT: &str = "select='isnan(prev_selected_t)+key+gte(t-prev_selected_t\\,0.0325)',";

fn has(args: &[String], a: &str) -> bool {
    args.iter().any(|x| x == a)
}

// ---- describe("effective frame rate (D15)") ----

/// transcode-command.test.ts:21
#[test]
fn e_src_ceil_src_maxframerate_0_01() {
    assert_eq!(effective_frame_rate(60.0, Some(30.0)), 30.0);
    assert_eq!(effective_frame_rate(30.0, Some(30.0)), 30.0);
    assert_eq!(effective_frame_rate(30.0, Some(60.0)), 30.0);
    assert_eq!(effective_frame_rate(60.0, Some(60.0)), 60.0);
    assert_eq!(effective_frame_rate(60.0, Some(25.0)), 20.0); // every third frame
    assert_eq!(effective_frame_rate(50.0, Some(30.0)), 25.0);
    assert_eq!(
        effective_frame_rate(30000.0 / 1001.0, Some(30.0)),
        30000.0 / 1001.0
    ); // 29.97 under a 30 cap: not thinned
    // toBeCloseTo(x, 9): |a - b| < 10^-9 / 2
    assert!((effective_frame_rate(60000.0 / 1001.0, Some(30.0)) - 30000.0 / 1001.0).abs() < 0.5e-9);
    assert_eq!(effective_frame_rate(30.2, Some(30.0)), 30.2); // the 0.01 absorbs measurement jitter
    assert_eq!(effective_frame_rate(24.0, None), 24.0);
}

/// transcode-command.test.ts:34
#[test]
fn the_output_size_is_the_even_height_times_the_source_aspect_rounded_to_even_an_odd_source_height_is_made_even()
 {
    assert_eq!(output_size(1920.0, 1080.0, 720.0), (1280.0, 720.0));
    assert_eq!(output_size(1920.0, 1080.0, 360.0), (640.0, 360.0));
    assert_eq!(output_size(1280.0, 721.0, 721.0), (1282.0, 722.0));
    assert_eq!(output_size(854.0, 480.0, 360.0), (640.0, 360.0));
    assert_eq!(output_size(1080.0, 1920.0, 480.0), (270.0, 480.0)); // portrait
}

// ---- describe("CPU command") ----

/// transcode-command.test.ts:44
#[test]
fn cpu_1080p30_with_a_30_fps_cap_no_select_filter_x264_fps_30_the_d15_flags_in_order_fds_3_per_output()
 {
    let b = build(&base(TranscodeEncoder::Cpu));
    assert_eq!(
        b.args[..15],
        strs(&[
            "-hide_banner",
            "-loglevel",
            "warning",
            "-flags",
            "low_delay",
            "-probesize",
            "32",
            "-analyzeduration",
            "1",
            "-f",
            "matroska",
            "-i",
            "pipe:0",
            "-copyts",
            "-map"
        ])[..]
    );
    let outs: Vec<(String, u32, u32, u32, f64)> = b
        .video_outputs
        .iter()
        .map(|o| (o.key.clone(), o.fd, o.width, o.height, o.fps))
        .collect();
    assert_eq!(
        outs,
        vec![
            ("t0".to_string(), 3, 1280, 720, 30.0),
            ("t1".to_string(), 4, 854, 480, 30.0),
            ("t2".to_string(), 5, 640, 360, 30.0)
        ]
    );
    assert_eq!(
        group(&b.args, 0),
        strs(&[
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            "scale=1280:720",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-tune",
            "zerolatency",
            "-bf",
            "0",
            "-sc_threshold",
            "0",
            "-b:v",
            "2500000",
            "-maxrate",
            "2500000",
            "-bufsize",
            "2500000",
            "-force_key_frames",
            "source",
            "-g",
            "100000",
            "-enc_time_base",
            "1/1000",
            "-x264-params",
            "fps=30",
            "-flush_packets",
            "1",
            "-flvflags",
            "no_duration_filesize",
            "-f",
            "flv",
            "pipe:3",
        ])
    );
    assert_eq!(group(&b.args, 2).last().unwrap(), "pipe:5");
    assert_eq!(b.audio_fd, None);
    let joined = b.args.join(" ");
    assert!(!joined.contains("select"));
    assert!(!joined.contains("-fpsmax"));
    assert!(!has(&b.args, "-r"));
    assert!(!has(&b.args, "-hwaccel"));
}

/// transcode-command.test.ts:63
#[test]
fn a_60_fps_source_with_a_30_fps_cap_the_select_filter_before_scale_x264_fps_30_an_uncapped_60_fps_rendition_has_neither()
 {
    let mut o = base(TranscodeEncoder::Cpu);
    o.source = src(VideoCodec::Avc1, 1920.0, 1080.0, 60.0);
    o.outputs = vec![
        r("t0", 720.0, 3_000_000.0, Some(60.0)),
        r("t1", 480.0, 1_200_000.0, Some(30.0)),
    ];
    let b = build(&o);
    let g0 = group(&b.args, 0);
    assert_eq!(after(&g0, "-vf"), "scale=1280:720");
    assert_eq!(after(&g0, "-x264-params"), "fps=60");
    let g1 = group(&b.args, 1);
    assert_eq!(after(&g1, "-vf"), format!("{SELECT}scale=854:480"));
    assert_eq!(after(&g1, "-x264-params"), "fps=30");
    assert_eq!(after(&g1, "-b:v"), "1200000"); // CPU: the target bitrate, not scaled
    assert_eq!(
        b.video_outputs.iter().map(|o| o.fps).collect::<Vec<_>>(),
        vec![60.0, 30.0]
    );
}

/// transcode-command.test.ts:75
#[test]
fn fps_59_94_with_a_cap_of_30_e_29_97_the_select_threshold_1_e_0_0008_and_x264_fps_29_970() {
    let mut o = base(TranscodeEncoder::Cpu);
    o.source = src(VideoCodec::Avc1, 1920.0, 1080.0, 60000.0 / 1001.0);
    o.outputs = vec![r("t0", 480.0, 1_200_000.0, Some(30.0))];
    let b = build(&o);
    let g = group(&b.args, 0);
    assert_eq!(
        after(&g, "-vf"),
        "select='isnan(prev_selected_t)+key+gte(t-prev_selected_t\\,0.0326)',scale=854:480"
    );
    assert_eq!(after(&g, "-x264-params"), "fps=29.970");
}

/// transcode-command.test.ts:82
#[test]
fn the_compatibility_rendition_no_cap_of_an_odd_height_source_even_height_and_width_hevc_and_av1_sources_use_the_same_command()
 {
    for codec in [VideoCodec::Hvc1, VideoCodec::Av01] {
        let b = build(&CommandOptions {
            encoder: TranscodeEncoder::Cpu,
            source: src(codec, 1280.0, 721.0, 25.0),
            outputs: vec![r("compat", 721.0, 6_000_000.0, None)],
            audio: None,
        });
        let o = &b.video_outputs[0];
        assert_eq!((o.width, o.height, o.fps), (1282, 722, 25.0));
        assert_eq!(after(&group(&b.args, 0), "-vf"), "scale=1282:722");
        assert_eq!(after(&group(&b.args, 0), "-x264-params"), "fps=25");
    }
}

/// transcode-command.test.ts:91
#[test]
fn an_audio_output_t8b_is_a_last_aac_flv_on_the_next_fd() {
    let mut o = base(TranscodeEncoder::Cpu);
    o.audio = Some(CommandAudio { bitrate: 128_000.0 });
    let b = build(&o);
    assert_eq!(b.audio_fd, Some(6));
    assert_eq!(
        b.args[b.args.len() - 14..],
        strs(&[
            "-map",
            "0:a:0",
            "-vn",
            "-c:a",
            "aac",
            "-b:a",
            "128000",
            "-flush_packets",
            "1",
            "-flvflags",
            "no_duration_filesize",
            "-f",
            "flv",
            "pipe:6"
        ])[..]
    );
}

// ---- describe("GPU command") ----

/// transcode-command.test.ts:99
#[test]
fn nvdec_decode_scale_cuda_h264_nvenc_cbr_no_libx264_options_and_no_x264_params() {
    let b = build(&base(TranscodeEncoder::Gpu));
    assert_eq!(
        b.args[..13],
        strs(&[
            "-hide_banner",
            "-loglevel",
            "warning",
            "-flags",
            "low_delay",
            "-probesize",
            "32",
            "-analyzeduration",
            "1",
            "-hwaccel",
            "cuda",
            "-hwaccel_output_format",
            "cuda"
        ])[..]
    );
    assert_eq!(
        group(&b.args, 0),
        strs(&[
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            "scale_cuda=1280:720:format=nv12",
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-tune",
            "ll",
            "-rc",
            "cbr",
            "-b:v",
            "2500000",
            "-bf",
            "0",
            "-rc-lookahead",
            "0",
            "-zerolatency",
            "1",
            "-forced-idr",
            "1",
            "-force_key_frames",
            "source",
            "-g",
            "100000",
            "-enc_time_base",
            "1/1000",
            "-flush_packets",
            "1",
            "-flvflags",
            "no_duration_filesize",
            "-f",
            "flv",
            "pipe:3",
        ])
    );
    assert!(!has(&b.args, "-x264-params"));
    assert!(!has(&b.args, "-c:v h264_cuvid"));
}

/// transcode-command.test.ts:113
#[test]
fn an_audio_only_session_has_no_cuda_decode_arguments_no_video_output_to_decode_with_a_video_output_they_stay()
 {
    let mut o = base(TranscodeEncoder::Gpu);
    o.outputs = vec![];
    o.audio = Some(CommandAudio { bitrate: 128_000.0 });
    let audio_only = build(&o);
    assert!(!has(&audio_only.args, "-hwaccel"));
    assert!(!has(&audio_only.args, "-hwaccel_output_format"));
    assert_eq!(
        audio_only.args[..9],
        strs(&[
            "-hide_banner",
            "-loglevel",
            "warning",
            "-flags",
            "low_delay",
            "-probesize",
            "32",
            "-analyzeduration",
            "1"
        ])[..]
    );
    assert_eq!(
        audio_only.args[9..14],
        strs(&["-f", "matroska", "-i", "pipe:0", "-copyts"])[..]
    );
    assert_eq!(audio_only.audio_fd, Some(3));
    let mut o = base(TranscodeEncoder::Gpu);
    o.outputs = vec![r("t0", 720.0, 2_500_000.0, Some(30.0))];
    o.audio = Some(CommandAudio { bitrate: 128_000.0 });
    let with_video = build(&o);
    assert!(has(&with_video.args, "-hwaccel"));
    assert_eq!(with_video.audio_fd, Some(4));
}

/// transcode-command.test.ts:125
#[test]
fn the_bitrate_factor_src_e_60_30_doubles_b_v_nvenc_assumes_the_source_rate_60_60_and_30_30_do_not()
{
    let mut o = base(TranscodeEncoder::Gpu);
    o.source = src(VideoCodec::Hvc1, 3840.0, 2160.0, 60.0);
    o.outputs = vec![
        r("t0", 720.0, 3_000_000.0, Some(60.0)),
        r("t1", 480.0, 1_200_000.0, Some(30.0)),
        r("t2", 360.0, 600_000.0, Some(30.0)),
    ];
    let b = build(&o);
    assert_eq!(
        b.video_outputs
            .iter()
            .map(|o| o.encoder_bitrate)
            .collect::<Vec<_>>(),
        vec![3_000_000, 2_400_000, 1_200_000]
    );
    assert_eq!(after(&group(&b.args, 1), "-b:v"), "2400000");
    assert_eq!(
        after(&group(&b.args, 1), "-vf"),
        format!("{SELECT}scale_cuda=854:480:format=nv12")
    );
    assert_eq!(
        after(&group(&b.args, 0), "-vf"),
        "scale_cuda=1280:720:format=nv12"
    );
    let same = build(&base(TranscodeEncoder::Gpu));
    assert_eq!(
        same.video_outputs
            .iter()
            .map(|o| o.encoder_bitrate)
            .collect::<Vec<_>>(),
        vec![2_500_000, 1_200_000, 700_000]
    );
}

/// transcode-command.test.ts:135
#[test]
fn fps_59_94_to_29_97_gives_a_factor_of_2_rounded_to_an_integer_bit_rate() {
    let mut o = base(TranscodeEncoder::Gpu);
    o.source = src(VideoCodec::Avc1, 1920.0, 1080.0, 60000.0 / 1001.0);
    o.outputs = vec![r("t0", 480.0, 1_200_001.0, Some(30.0))];
    let b = build(&o);
    assert_eq!(b.video_outputs[0].encoder_bitrate, 2_400_002);
}

// ---- describe("only validated numbers reach the arguments") ----

/// transcode-command.test.ts:155 (`it.each(bad)`: 11 inputs; see the file header for the two that Rust types exclude)
#[test]
fn is_rejected() {
    let with_source = |s: CommandSource| CommandOptions {
        source: s,
        ..base(TranscodeEncoder::Cpu)
    };
    let with_outputs = |outs: Vec<CommandVideoOutput>| CommandOptions {
        outputs: outs,
        ..base(TranscodeEncoder::Cpu)
    };
    let a = VideoCodec::Avc1;
    let bad: Vec<(&str, CommandOptions)> = vec![
        (
            "a NaN source rate",
            with_source(src(a, 1920.0, 1080.0, f64::NAN)),
        ),
        (
            "a zero source rate",
            with_source(src(a, 1920.0, 1080.0, 0.0)),
        ),
        (
            "a fractional source width",
            with_source(src(a, 1920.5, 1080.0, 30.0)),
        ),
        (
            "a huge source height",
            with_source(src(a, 1920.0, 100000.0, 30.0)),
        ),
        (
            "a fractional bitrate",
            with_outputs(vec![r("t0", 720.0, 1000.5, Some(30.0))]),
        ),
        (
            // Node: the string "1000000; rm -rf"; a value that is not a number in Rust
            "a string bitrate",
            with_outputs(vec![r("t0", 720.0, f64::NAN, Some(30.0))]),
        ),
        (
            "a height of 1",
            with_outputs(vec![r("t0", 1.0, 1_000_000.0, Some(30.0))]),
        ),
        (
            "an infinite frame cap",
            with_outputs(vec![r("t0", 720.0, 1_000_000.0, Some(f64::INFINITY))]),
        ),
        (
            "a zero cap",
            with_outputs(vec![r("t0", 720.0, 1_000_000.0, Some(0.0))]),
        ),
        (
            // Node: encoder "x"; `none` is not cpu / gpu either
            "an unknown encoder",
            base(TranscodeEncoder::None),
        ),
        ("no output at all", with_outputs(vec![])),
    ];
    assert_eq!(bad.len(), 11);
    for (name, o) in &bad {
        let e = build_ffmpeg_args(o).expect_err(name);
        assert!(
            e.0.starts_with("transcode command: invalid "),
            "{name}: {e}"
        );
    }
}

/// transcode-command.test.ts:159
#[test]
fn every_argument_is_a_fixed_word_a_number_a_size_a_path_of_the_form_pipe_n_or_a_filter_built_from_numbers()
 {
    let mut o = base(TranscodeEncoder::Cpu);
    o.source = src(VideoCodec::Avc1, 1920.0, 1080.0, 60.0);
    o.audio = Some(CommandAudio { bitrate: 96_000.0 });
    let b = build(&o);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let digits_dots = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit() || c == b'.');
    // /^(-?[a-z][a-z0-9_:.-]*|[0-9]+|[0-9]+\/[0-9]+|pipe:[0-9]|0:[va]:0|fps=[0-9.]+|(select=…)?scale=[0-9]+:[0-9]+)$/
    let word = |a: &str| {
        let t = a.strip_prefix('-').unwrap_or(a);
        let mut cs = t.bytes();
        cs.next().is_some_and(|c| c.is_ascii_lowercase())
            && cs.all(|c| {
                c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, b'_' | b':' | b'.' | b'-')
            })
    };
    let ok = |a: &str| {
        if word(a) || digits(a) {
            return true;
        }
        if let Some((x, y)) = a.split_once('/')
            && digits(x)
            && digits(y)
        {
            return true;
        }
        if let Some(n) = a.strip_prefix("pipe:")
            && n.len() == 1
            && digits(n)
        {
            return true;
        }
        if a == "0:v:0" || a == "0:a:0" {
            return true;
        }
        if let Some(n) = a.strip_prefix("fps=")
            && digits_dots(n)
        {
            return true;
        }
        let rest =
            match a.strip_prefix("select='isnan(prev_selected_t)+key+gte(t-prev_selected_t\\,") {
                Some(t) => match t.split_once(")',") {
                    Some((n, rest)) if digits_dots(n) => rest,
                    _ => return false,
                },
                None => a,
            };
        if let Some(sz) = rest.strip_prefix("scale=")
            && let Some((w, h)) = sz.split_once(':')
        {
            return digits(w) && digits(h);
        }
        false
    };
    for a in &b.args {
        assert!(ok(a), "argument {a:?}");
    }
}
