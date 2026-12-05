//! Port of `node:src/transcode/command.ts`.
//!
//! FFmpeg arguments of one transcoding session (P9 design D15, with the V11 spike's follow-up for the per-output frame-rate
//! cap). Everything that reaches the argument list is a validated number or a fixed string: no value from the hook or the
//! stream is ever spliced in as text.
//!
//! Numbers are `f64` where Node has `number` and the validation looks at the value (`Number.isInteger`, `Number.isFinite`,
//! ranges), so the checks keep their meaning; numbers are written with the JS rules (`jsfmt`). `encoder` is the config enum
//! (`none` is the "unknown encoder" of `check`).

use std::fmt;

use crate::config::TranscodeEncoder;
use crate::jsfmt::{number_to_string, to_fixed};
use crate::media::avc::VideoCodec;

/// The source as the session sees it. `fps` is the source frame rate measured at session start.
#[derive(Clone, Copy, Debug)]
pub struct CommandSource {
    pub codec: VideoCodec,
    pub width: f64,
    pub height: f64,
    pub fps: f64,
}

#[derive(Clone, Debug)]
pub struct CommandVideoOutput {
    /// Plan key (`compat`, `t0`, ...): returned in `videoOutputs` to map an fd back.
    pub key: String,
    /// Output height in pixels; rounded to an even number.
    pub height: f64,
    /// bit/s
    pub bitrate: f64,
    /// Frame rate cap; `None` = the source frame rate.
    pub max_frame_rate: Option<f64>,
}

/// `CommandOptions.audio`: AAC output of the audio track (T8b): `-map 0:a:0` as an FLV on its own fd.
#[derive(Clone, Copy, Debug)]
pub struct CommandAudio {
    pub bitrate: f64,
}

#[derive(Clone, Debug)]
pub struct CommandOptions {
    /// `cpu` or `gpu`; `none` is rejected like an unknown encoder.
    pub encoder: TranscodeEncoder,
    pub source: CommandSource,
    pub outputs: Vec<CommandVideoOutput>,
    pub audio: Option<CommandAudio>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BuiltVideoOutput {
    pub key: String,
    /// Output fd (the child's stdio index).
    pub fd: u32,
    pub width: u32,
    pub height: u32,
    /// The effective frame rate after the cap (e).
    pub fps: f64,
    /// The `-b:v` given to the encoder (GPU: scaled by source fps / e).
    pub encoder_bitrate: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BuiltCommand {
    pub args: Vec<String>,
    pub video_outputs: Vec<BuiltVideoOutput>,
    pub audio_fd: Option<u32>,
}

/// The `RangeError` of `check`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeError(pub String);

impl fmt::Display for RangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RangeError {}

/// First fd of the outputs (0 stdin, 1 stdout, 2 stderr).
pub const FIRST_OUTPUT_FD: u32 = 3;

/// `Math.round`.
fn js_round(x: f64) -> f64 {
    // Ties toward +Infinity; `f64::round` ties away from zero, which differs for negative halves only.
    let r = x.round();
    if x < 0.0 && (x - x.trunc()).abs() == 0.5 {
        r + 1.0
    } else {
        r
    }
}

/// Output dimensions are even (4:2:0).
fn even(x: f64) -> f64 {
    f64::max(2.0, js_round(x / 2.0) * 2.0)
}

fn check(ok: bool, what: &str, v: impl FnOnce() -> String) -> Result<(), RangeError> {
    if !ok {
        return Err(RangeError(format!(
            "transcode command: invalid {what}: {}",
            v()
        )));
    }
    Ok(())
}

fn is_integer(v: f64) -> bool {
    v.is_finite() && v.fract() == 0.0
}

/// D15: `e = src / ceil(src / maxFrameRate - 0.01)`. The 0.01 absorbs the jitter of a measured rate (a 30.1 fps source with
/// a cap of 30 is not thinned). `maxFrameRate` null or at least the source rate gives `src`.
pub fn effective_frame_rate(src: f64, max_frame_rate: Option<f64>) -> f64 {
    let Some(m) = max_frame_rate else {
        return src;
    };
    let k = f64::max(1.0, (src / m - 0.01).ceil());
    src / k
}

/// Output width: the even height times the source aspect, rounded to even. `(width, height)`.
pub fn output_size(source_width: f64, source_height: f64, height: f64) -> (f64, f64) {
    let h = even(height);
    (even((h * source_width) / source_height), h)
}

/// A decimal that is safe as an argument: integers as they are, others with 3 decimals.
fn num(v: f64) -> String {
    if is_integer(v) {
        number_to_string(v)
    } else {
        to_fixed(v, 3)
    }
}

fn s(a: &str) -> String {
    a.to_string()
}

pub fn build_ffmpeg_args(o: &CommandOptions) -> Result<BuiltCommand, RangeError> {
    let src = &o.source;
    check(
        o.encoder == TranscodeEncoder::Cpu || o.encoder == TranscodeEncoder::Gpu,
        "encoder",
        || o.encoder.as_str().to_string(),
    )?;
    check(
        is_integer(src.width) && (2.0..=16384.0).contains(&src.width),
        "source width",
        || number_to_string(src.width),
    )?;
    check(
        is_integer(src.height) && (2.0..=16384.0).contains(&src.height),
        "source height",
        || number_to_string(src.height),
    )?;
    check(
        src.fps.is_finite() && (1.0..=1000.0).contains(&src.fps),
        "source frame rate",
        || number_to_string(src.fps),
    )?;
    check(
        !o.outputs.is_empty() || o.audio.is_some(),
        "outputs",
        || o.outputs.len().to_string(),
    )?;
    let gpu = o.encoder == TranscodeEncoder::Gpu;
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "warning",
        "-flags",
        "low_delay",
        "-probesize",
        "32",
        "-analyzeduration",
        "1",
    ]
    .iter()
    .map(|a| s(a))
    .collect();
    // CUDA decoding only when some video output uses it: an audio-only session has no video to decode (the input has no video track).
    if gpu && !o.outputs.is_empty() {
        for a in ["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"] {
            args.push(s(a));
        }
    }
    for a in ["-f", "matroska", "-i", "pipe:0", "-copyts"] {
        args.push(s(a));
    }

    let mut video_outputs: Vec<BuiltVideoOutput> = Vec::new();
    let mut fd = FIRST_OUTPUT_FD;
    for r in &o.outputs {
        check(
            is_integer(r.height) && (2.0..=8640.0).contains(&r.height),
            "output height",
            || number_to_string(r.height),
        )?;
        check(
            is_integer(r.bitrate) && (1000.0..=200_000_000.0).contains(&r.bitrate),
            "output bitrate",
            || number_to_string(r.bitrate),
        )?;
        check(
            r.max_frame_rate
                .is_none_or(|m| m.is_finite() && (1.0..=240.0).contains(&m)),
            "maxFrameRate",
            || {
                r.max_frame_rate
                    .map_or("null".to_string(), number_to_string)
            },
        )?;
        let (width, height) = output_size(src.width, src.height, r.height);
        let e = effective_frame_rate(src.fps, r.max_frame_rate);
        let thin = e < src.fps;
        // Keeps every key frame (so every source keyframe has an output keyframe at its PTS) and otherwise a frame once 1/e has passed.
        let select = if thin {
            format!(
                "select='isnan(prev_selected_t)+key+gte(t-prev_selected_t\\,{})',",
                to_fixed(1.0 / e - 0.0008, 4)
            )
        } else {
            String::new()
        };
        let (width_u, height_u) = (width as u32, height as u32);
        args.push(s("-map"));
        args.push(s("0:v:0"));
        args.push(s("-an"));
        if gpu {
            // NVENC takes its rate-control frame rate from the (unthinned) filter graph: the bitrate is scaled to give the target.
            let bitrate = js_round((r.bitrate * src.fps) / e);
            let bitrate_text = number_to_string(bitrate);
            args.push(s("-vf"));
            args.push(format!(
                "{select}scale_cuda={}:{}:format=nv12",
                number_to_string(width),
                number_to_string(height)
            ));
            for a in [
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-tune",
                "ll",
                "-rc",
                "cbr",
                "-b:v",
            ] {
                args.push(s(a));
            }
            args.push(bitrate_text);
            for a in [
                "-bf",
                "0",
                "-rc-lookahead",
                "0",
                "-zerolatency",
                "1",
                "-forced-idr",
                "1",
            ] {
                args.push(s(a));
            }
            video_outputs.push(BuiltVideoOutput {
                key: r.key.clone(),
                fd,
                width: width_u,
                height: height_u,
                fps: e,
                encoder_bitrate: bitrate as u64,
            });
        } else {
            let br = number_to_string(r.bitrate);
            args.push(s("-vf"));
            args.push(format!(
                "{select}scale={}:{}",
                number_to_string(width),
                number_to_string(height)
            ));
            for a in [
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
            ] {
                args.push(s(a));
            }
            args.push(br.clone());
            args.push(s("-maxrate"));
            args.push(br.clone());
            args.push(s("-bufsize"));
            args.push(br);
            video_outputs.push(BuiltVideoOutput {
                key: r.key.clone(),
                fd,
                width: width_u,
                height: height_u,
                fps: e,
                encoder_bitrate: r.bitrate as u64,
            });
        }
        for a in [
            "-force_key_frames",
            "source",
            "-g",
            "100000",
            "-enc_time_base",
            "1/1000",
        ] {
            args.push(s(a));
        }
        if !gpu {
            args.push(s("-x264-params"));
            args.push(format!("fps={}", num(e)));
        }
        for a in [
            "-flush_packets",
            "1",
            "-flvflags",
            "no_duration_filesize",
            "-f",
            "flv",
        ] {
            args.push(s(a));
        }
        args.push(format!("pipe:{fd}"));
        fd += 1;
    }

    let mut audio_fd: Option<u32> = None;
    if let Some(audio) = &o.audio {
        check(
            is_integer(audio.bitrate) && (8000.0..=1_000_000.0).contains(&audio.bitrate),
            "audio bitrate",
            || number_to_string(audio.bitrate),
        )?;
        for a in ["-map", "0:a:0", "-vn", "-c:a", "aac", "-b:a"] {
            args.push(s(a));
        }
        args.push(number_to_string(audio.bitrate));
        for a in [
            "-flush_packets",
            "1",
            "-flvflags",
            "no_duration_filesize",
            "-f",
            "flv",
        ] {
            args.push(s(a));
        }
        args.push(format!("pipe:{fd}"));
        audio_fd = Some(fd);
    }
    Ok(BuiltCommand {
        args,
        video_outputs,
        audio_fd,
    })
}
