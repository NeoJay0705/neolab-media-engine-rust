//! Port of the media helpers of `test/helpers/media.ts`: `readFlv`, `ffmpegFlv` (T5a); `HLS`, `recorder`, `digest`, `feed`,
//! `ffprobeStreams`, `ffmpegDecode` (T5b).

use std::path::Path;
use std::process::Command;

use bytes::Bytes;

/// `FlvTag`: `type` is the FLV tag type (8 audio, 9 video, 18 script data).
#[derive(Clone, Debug)]
pub struct FlvTag {
    pub kind: u8,
    pub ts: u32,
    pub body: Bytes,
}

/// Reads an FLV file into its tags (header and PreviousTagSize fields skipped).
pub fn read_flv(path: &Path) -> Vec<FlvTag> {
    let buf = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&buf[0..3], b"FLV", "not an FLV file");
    let mut pos = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize + 4;
    let mut tags = Vec::new();
    while pos + 11 <= buf.len() {
        let kind = buf[pos];
        let size = (usize::from(buf[pos + 1]) << 16)
            | (usize::from(buf[pos + 2]) << 8)
            | usize::from(buf[pos + 3]);
        let ts = (u32::from(buf[pos + 4]) << 16)
            | (u32::from(buf[pos + 5]) << 8)
            | u32::from(buf[pos + 6])
            | (u32::from(buf[pos + 7]) << 24);
        let end = (pos + 11 + size).min(buf.len());
        let body = Bytes::copy_from_slice(&buf[pos + 11..end]);
        tags.push(FlvTag { kind, ts, body });
        pos += 11 + size + 4;
    }
    tags
}

/// `ffmpegFlv(out, { size, fps, rate, seconds, gop, channels })`: a test-pattern H.264 + sine AAC FLV.
pub fn ffmpeg_flv(
    out: &Path,
    size: &str,
    fps: &str,
    rate: u32,
    seconds: u32,
    gop: u32,
    channels: Option<u32>,
) {
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(format!("testsrc=size={size}:rate={fps}"));
    args.extend(["-f", "lavfi", "-i"].map(String::from));
    args.push(format!("sine=frequency=440:sample_rate={rate}"));
    args.extend(["-t".to_string(), seconds.to_string()]);
    args.extend(
        [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
        ]
        .map(String::from),
    );
    args.push(gop.to_string());
    args.extend(["-sc_threshold", "0", "-c:a", "aac"].map(String::from));
    if let Some(c) = channels {
        args.extend(["-ac".to_string(), c.to_string()]);
    }
    args.extend([
        "-f".to_string(),
        "flv".to_string(),
        out.to_str().unwrap().to_string(),
    ]);
    let r = Command::new("ffmpeg").args(&args).output().expect("ffmpeg");
    assert!(
        r.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&r.stderr)
    );
}

// ---- T5b: the pipeline recorder and the remaining helpers of `test/helpers/media.ts` ----

use std::cell::RefCell;
use std::rc::Rc;

use neolab_media_engine::config::HlsConfig;
use neolab_media_engine::log::{Logger, create_logger};
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::pipeline::{
    InitInfo, PipelineDeps, PipelineSink, create_media_pipeline,
};
use neolab_media_engine::media::rendition::{
    PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
};
use neolab_media_engine::rtmp::sink::{MediaSink, SinkControl};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// `HLS` of `test/helpers/media.ts`: `partTargetMs` 500, `segmentTargetMs` 2000, `maxSegmentDurationSec` 12,
/// `retentionMs` 60000 (no `holdTimeoutMs`); `window_sec` is 3 x `max_segment_duration_sec`.
pub fn hls() -> HlsConfig {
    HlsConfig {
        part_target_ms: 500,
        segment_target_ms: 2000,
        max_segment_duration_sec: 12,
        window_sec: 36,
        hold_timeout_ms: None,
        retention_ms: 60000,
    }
}

/// `Ev` of `test/helpers/media.ts`: one entry per `PipelineOutput` / `SinkControl` call.
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    Init {
        version: u32,
        bytes: Bytes,
        info: InitInfo,
    },
    SegmentStart(PipelineSegmentStart),
    Part(PipelinePart),
    Hint(Hint),
    SegmentEnd(PipelineSegmentEnd),
    End,
    Ready,
    Fail(String),
    LimitExceeded(String),
}

impl Ev {
    /// The `e` field of the Node event.
    pub fn name(&self) -> &'static str {
        match self {
            Ev::Init { .. } => "init",
            Ev::SegmentStart(_) => "segmentStart",
            Ev::Part(_) => "part",
            Ev::Hint(_) => "hint",
            Ev::SegmentEnd(_) => "segmentEnd",
            Ev::End => "end",
            Ev::Ready => "ready",
            Ev::Fail(_) => "fail",
            Ev::LimitExceeded(_) => "limitExceeded",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InitEv {
    pub version: u32,
    pub bytes: Bytes,
    pub info: InitInfo,
}

struct RecOutput(Rc<RefCell<Vec<Ev>>>);

impl PipelineOutput for RecOutput {
    fn init(&self, version: u32, bytes: Bytes, info: InitInfo) {
        self.0.borrow_mut().push(Ev::Init {
            version,
            bytes,
            info,
        });
    }
    fn segment_start(&self, s: PipelineSegmentStart) {
        self.0.borrow_mut().push(Ev::SegmentStart(s));
    }
    fn part(&self, p: PipelinePart) {
        self.0.borrow_mut().push(Ev::Part(p));
    }
    fn hint(&self, h: Hint) {
        self.0.borrow_mut().push(Ev::Hint(h));
    }
    fn segment_end(&self, s: PipelineSegmentEnd) {
        self.0.borrow_mut().push(Ev::SegmentEnd(s));
    }
    fn end(&self) {
        self.0.borrow_mut().push(Ev::End);
    }
}

/// `recorder()`: records every PipelineOutput / SinkControl call, in order, and the log lines.
pub struct Recorder {
    events: Rc<RefCell<Vec<Ev>>>,
    pub output: Rc<dyn PipelineOutput>,
    pub ctl: SinkControl,
    pub logger: Logger,
    logs: Rc<RefCell<Vec<(usize, Value)>>>,
}

pub fn recorder() -> Recorder {
    let events: Rc<RefCell<Vec<Ev>>> = Rc::default();
    let logs: Rc<RefCell<Vec<(usize, Value)>>> = Rc::default();
    let ctl = {
        let (a, b, c) = (events.clone(), events.clone(), events.clone());
        SinkControl::new(
            move || a.borrow_mut().push(Ev::Ready),
            move |d| b.borrow_mut().push(Ev::Fail(d.to_string())),
            move |d| c.borrow_mut().push(Ev::LimitExceeded(d.to_string())),
        )
    };
    let logger = {
        let (logs, events) = (logs.clone(), events.clone());
        create_logger(
            Some(Rc::new(move |l: &str| {
                let at = events.borrow().len();
                logs.borrow_mut()
                    .push((at, serde_json::from_str(l).unwrap()));
            })),
            None,
            None,
        )
    };
    Recorder {
        output: Rc::new(RecOutput(events.clone())),
        events,
        ctl,
        logger,
        logs,
    }
}

impl Recorder {
    pub fn events(&self) -> Vec<Ev> {
        self.events.borrow().clone()
    }
    /// `logs` of the Node recorder: the parsed log lines.
    pub fn logs(&self) -> Vec<Value> {
        self.logs.borrow().iter().map(|(_, v)| v.clone()).collect()
    }
    /// The log lines with the number of events recorded before each (their position in the event order).
    pub fn logs_at(&self) -> Vec<(usize, Value)> {
        self.logs.borrow().clone()
    }
    /// The `e` of every event, in order.
    pub fn names(&self) -> Vec<&'static str> {
        self.events.borrow().iter().map(Ev::name).collect()
    }
    pub fn inits(&self) -> Vec<InitEv> {
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Ev::Init {
                    version,
                    bytes,
                    info,
                } => Some(InitEv {
                    version: *version,
                    bytes: bytes.clone(),
                    info: info.clone(),
                }),
                _ => None,
            })
            .collect()
    }
    pub fn segment_starts(&self) -> Vec<PipelineSegmentStart> {
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Ev::SegmentStart(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }
    pub fn parts(&self) -> Vec<PipelinePart> {
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Ev::Part(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }
    pub fn hints(&self) -> Vec<Hint> {
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Ev::Hint(h) => Some(*h),
                _ => None,
            })
            .collect()
    }
    pub fn segment_ends(&self) -> Vec<PipelineSegmentEnd> {
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Ev::SegmentEnd(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }
    /// The details of the `fail` events.
    pub fn fails(&self) -> Vec<String> {
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Ev::Fail(d) => Some(d.clone()),
                _ => None,
            })
            .collect()
    }
    pub fn count(&self, name: &str) -> usize {
        self.events
            .borrow()
            .iter()
            .filter(|e| e.name() == name)
            .count()
    }
}

/// Event list without bulky bytes, for equality comparisons (Node: `digest()` with SHA-1; here SHA-256, one line per event).
pub fn digest(events: &[Ev]) -> Vec<String> {
    let h = |b: &Bytes| -> String {
        Sha256::digest(b)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect()
    };
    events
        .iter()
        .map(|e| match e {
            Ev::Init {
                version,
                bytes,
                info,
            } => format!("init {version} {} {info:?}", h(bytes)),
            Ev::Part(p) => format!(
                "part {:?} {}",
                PipelinePart {
                    bytes: Bytes::new(),
                    ..p.clone()
                },
                h(&p.bytes)
            ),
            other => format!("{other:?}"),
        })
        .collect()
}

/// `feed(sink, tags, tsOffset)`: video tags (type 9) to `on_video`, audio tags (type 8) to `on_audio`.
pub fn feed(sink: &dyn MediaSink, tags: &[FlvTag], ts_offset: u32) {
    for t in tags {
        if t.kind == 9 {
            sink.on_video(t.ts + ts_offset, t.body.clone()).unwrap();
        } else if t.kind == 8 {
            sink.on_audio(t.ts + ts_offset, t.body.clone()).unwrap();
        }
    }
}

pub struct ProbeStream {
    pub codec_name: String,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub sample_rate: Option<String>,
}

/// `ffprobeStreams(path)`.
pub fn ffprobe_streams(path: &Path) -> Vec<ProbeStream> {
    let r = Command::new("ffprobe")
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(path)
        .output()
        .expect("ffprobe");
    assert!(
        r.status.success() && r.stderr.is_empty(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&r.stderr)
    );
    let v: Value = serde_json::from_slice(&r.stdout).unwrap();
    v["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| ProbeStream {
            codec_name: s["codec_name"].as_str().unwrap_or_default().to_string(),
            width: s["width"].as_u64(),
            height: s["height"].as_u64(),
            sample_rate: s["sample_rate"].as_str().map(str::to_string),
        })
        .collect()
}

/// `ffmpegDecode(path)`: decodes the whole file; the exit code (`None` when killed) and everything ffmpeg printed at `-v error`.
pub fn ffmpeg_decode(path: &Path) -> (Option<i32>, String) {
    let r = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg");
    (
        r.status.code(),
        String::from_utf8_lossy(&r.stderr).into_owned(),
    )
}

/// A scratch directory under `CARGO_TARGET_TMPDIR` (inside the repository's `target`, so nothing is left in the system temp
/// directory); `name` is unique per test file.
pub fn scratch_dir(name: &str) -> std::path::PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `{ hls, logger: rec.logger, output: rec.output }` of `createMediaPipeline` (the other deps absent).
pub fn pipeline_deps(rec: &Recorder, hls: HlsConfig) -> PipelineDeps {
    PipelineDeps {
        hls,
        logger: rec.logger.clone(),
        output: rec.output.clone(),
        add_rendition: None,
        transcode: None,
        now: None,
        timestamp_tolerance_ms: None,
        timestamp_jump_ms: None,
    }
}

/// `createMediaPipeline({ hls: HLS, logger, output }, ctl)`.
pub fn bare_pipeline(rec: &Recorder) -> PipelineSink {
    create_media_pipeline(pipeline_deps(rec, hls()), rec.ctl.clone())
}

/// `createMediaPipeline(deps, ctl)`.
pub fn create_media_pipeline_with(deps: PipelineDeps, ctl: SinkControl) -> PipelineSink {
    create_media_pipeline(deps, ctl)
}

/// `createMediaPipeline({ hls: HLS, logger, output, now: () => NOW }, ctl)`.
pub fn pipeline_with_now(rec: &Recorder, now: i64) -> PipelineSink {
    let mut d = pipeline_deps(rec, hls());
    d.now = Some(Rc::new(move || now));
    create_media_pipeline(d, rec.ctl.clone())
}
