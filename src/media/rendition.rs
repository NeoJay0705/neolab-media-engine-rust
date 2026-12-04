//! Port of `node:src/media/rendition.ts`, and of the output types of `node:src/hls/store.ts:73-82,496-508`
//! (`RenditionRole`, `RenditionSpec`, `RenditionOutput`, `RenditionFactory`), which the hls store (T6) implements and
//! re-exports from here.
//!
//! One rendition (D8): a follow-mode `Cutter`, init versions, the fMP4 sequence and the output. It follows the scheduler's
//! commands (`command`) and takes its own video frames (`push_video`, DTS order) and the shared audio.
//!
//! Ownership (design P1): a rendition is a handle (`Rc`) to its state. The methods take `&self` and the state lives in a
//! `RefCell` that is released before every call into the cutter, the output or a callback, because the cutter calls back
//! into the rendition (`segment_start`, `part`) while a rendition method runs (as in Node, where it is plain re-entrance).
//! The shared audio keeps weak references to its renditions (Node relies on the garbage collector for the cycle). A
//! `CutterError` (Node: a plain `Error` thrown by the cutter, a caller bug) is returned by the public methods; where the
//! cutter calls back, the error is kept and returned by the method that was running.
//!
//! Data path (design §4): the video / audio samples are `Bytes` slices of the received messages; `build_part` assembles a
//! part once into one contiguous `Bytes`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

use bytes::Bytes;

use super::aac::AacConfig;
use super::avc::VideoConfig;
use super::cutter::{
    BeginOptions, Boundary, Cutter, CutterConfig, CutterError, CutterOutput, CutterPart, Hint,
    SegmentEnd, SegmentStart,
};
use super::fmp4::{AudioSample, VIDEO_TIMESCALE, VideoInit, VideoSample, build_init, build_part};
use super::js_round;
use super::scheduler::{EndReason, SchedulerCommand};
use crate::log::Logger;

/// Init segment description for the metadata stream (design P3 §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitInfo {
    /// RFC 6381 codecs string, "<avc>,<aac>", e.g. "avc1.64001f,mp4a.40.2".
    pub codecs: String,
    pub width: u32,
    pub height: u32,
    /// AAC channel count (from the AudioSpecificConfig).
    pub channels: u32,
    /// AAC sample rate in Hz.
    pub sample_rate: u32,
}

/// "<video codec string>,mp4a.40.<objectType>". The video part is the configuration's `codecString`; without one (an
/// avcC only: `video_codec_string` is `None`) it is "avc1.PPCCLL" (profile, compatibility, level from the avcC, two
/// lowercase hex digits each).
pub fn codec_string(video_codec_string: Option<&str>, video_raw: &[u8], aac: &AacConfig) -> String {
    let audio_type = if aac.ps {
        29
    } else if aac.sbr {
        5
    } else {
        aac.object_type
    };
    let video = match video_codec_string {
        Some(s) => s.to_string(),
        None => format!(
            "avc1.{}",
            video_raw[1..4]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ),
    };
    format!("{video},mp4a.40.{audio_type}")
}

/// `segmentStart` of `PipelineOutput`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineSegmentStart {
    pub msn: u64,
    pub init_version: u32,
    pub discontinuity: bool,
    pub program_date_time: i64,
    /// D12: followers only (`None` for the primary).
    pub disc_before: Option<u64>,
}

/// `part` of `PipelineOutput`. `gap` (D13): a gap part, `bytes` empty.
#[derive(Clone, Debug, PartialEq)]
pub struct PipelinePart {
    pub msn: u64,
    pub index: u32,
    pub duration_sec: f64,
    pub independent: bool,
    pub bytes: Bytes,
    pub gap: bool,
}

/// `segmentEnd` of `PipelineOutput`. `frame_rate`: measured frames per second of the segment's video (design P5 D4); 0 =
/// unknown. `gap`: a gap segment (D13).
#[derive(Clone, Debug, PartialEq)]
pub struct PipelineSegmentEnd {
    pub msn: u64,
    pub duration_sec: f64,
    pub frame_rate: f64,
    pub gap: bool,
}

/// What a rendition writes (the store's `output()` interface).
pub trait PipelineOutput {
    /// Before any segment_start that uses it.
    fn init(&self, version: u32, bytes: Bytes, info: InitInfo);
    fn segment_start(&self, s: PipelineSegmentStart);
    fn part(&self, p: PipelinePart);
    /// After each part except the final one; never while the rendition is in outage.
    fn hint(&self, next: Hint);
    fn segment_end(&self, s: PipelineSegmentEnd);
    /// Exactly once, after close().
    fn end(&self);
}

/// P9 D14 roles (`node:src/hls/store.ts:73`). The primary is `Source`; the others are created through `add_rendition`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenditionRole {
    Source,
    Track,
    Transcode,
    Compat,
}

impl RenditionRole {
    pub fn as_str(self) -> &'static str {
        match self {
            RenditionRole::Source => "source",
            RenditionRole::Track => "track",
            RenditionRole::Transcode => "transcode",
            RenditionRole::Compat => "compat",
        }
    }
}

/// What a caller says about a rendition it adds (the id is assigned by the store). `node:src/hls/store.ts:76`.
/// `role` is never `Source`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenditionSpec {
    pub role: RenditionRole,
    /// Source track number (role `Track`).
    pub track: Option<u32>,
    /// Configured bit rate in bit/s (roles `Transcode`, `Compat`): the BANDWIDTH fallback before a segment completes.
    pub target_bitrate: Option<u64>,
}

/// The output of an extra rendition (P9 D12): feed it like a pipeline output; `end()` removes the rendition.
/// `node:src/hls/store.ts:496`.
pub trait RenditionOutput: PipelineOutput {
    /// The rendition id ("1", "2", … in creation order; "" for an output that is dead because the connection ended).
    fn id(&self) -> String;
}

/// Creates the output of an extra rendition of a connection. `node:src/hls/store.ts:502`.
pub type RenditionFactory = Rc<dyn Fn(RenditionSpec) -> Rc<dyn RenditionOutput>>;

/// A `RenditionOutput` seen as the `PipelineOutput` a `RenditionPipeline` writes to (Rust has no implicit upcast on the
/// supported compiler versions).
pub fn as_pipeline_output(out: Rc<dyn RenditionOutput>) -> Rc<dyn PipelineOutput> {
    struct Up(Rc<dyn RenditionOutput>);
    impl PipelineOutput for Up {
        fn init(&self, version: u32, bytes: Bytes, info: InitInfo) {
            self.0.init(version, bytes, info);
        }
        fn segment_start(&self, s: PipelineSegmentStart) {
            self.0.segment_start(s);
        }
        fn part(&self, p: PipelinePart) {
            self.0.part(p);
        }
        fn hint(&self, next: Hint) {
            self.0.hint(next);
        }
        fn segment_end(&self, s: PipelineSegmentEnd) {
            self.0.segment_end(s);
        }
        fn end(&self) {
            self.0.end();
        }
    }
    Rc::new(Up(out))
}

/// Design P5 D4: (n - 1) / (lastDts - firstDts) in frames per second, rounded to 3 decimals; 0 (unknown) when n < 2 or
/// the span is below 1 s (ms-resolution timestamps make shorter spans too coarse).
pub fn measured_frame_rate(s: &SegmentEnd) -> f64 {
    if s.video_frames < 2 {
        return 0.0;
    }
    let span_sec = (s.last_video_dts - s.first_video_dts) as f64 / f64::from(VIDEO_TIMESCALE);
    if span_sec.is_nan() || span_sec < 1.0 {
        return 0.0;
    }
    js_round(((s.video_frames - 1) as f64 / span_sec) * 1000.0) / 1000.0
}

/// D8: keyframe PTS match tolerance, 1 ms in ticks.
pub const KEY_TOLERANCE_TICKS: i64 = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MisalignmentKind {
    /// A frame at the next `start`'s keyPts (±1 ms) is not a keyframe.
    NotKeyframe,
    /// The next `start` arrived and the input passed its keyPts (+1 ms) without a keyframe there.
    MissingKeyframe,
    /// A frame's DTS is lower than the previous one's.
    DecreasingDts,
}

impl MisalignmentKind {
    /// The Node string.
    pub fn as_str(self) -> &'static str {
        match self {
            MisalignmentKind::NotKeyframe => "not_keyframe",
            MisalignmentKind::MissingKeyframe => "missing_keyframe",
            MisalignmentKind::DecreasingDts => "decreasing_dts",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Misalignment {
    pub kind: MisalignmentKind,
    /// The offending frame.
    pub dts: i64,
    pub pts: i64,
    /// The `start` it was matched against (not for `DecreasingDts`).
    pub msn: Option<u64>,
    pub key_pts: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioMode {
    Source,
    Transcoded,
}

/// Sample rate and samples per frame of the audio timescale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub rate: u32,
    pub frame_samples: u32,
}

/// The audio track shared by the renditions of a connection (D9). `Source`: the primary takes each AAC sample as it
/// arrives, delayed followers queue copies and release them up to the DTS of each video frame they release.
/// `Transcoded`: every rendition, the primary included, queues audio and video and releases a video frame only when the
/// AAC output covers its PTS (or the audio is in outage, which puts every rendition in outage).
pub struct SharedAudio {
    /// Sample rate and samples per frame of the audio timescale (given to the cutters at each segment start).
    pub format: Cell<AudioFormat>,
    /// Transcoded audio: the AAC configuration exists (segments start only then: the scheduler's `canStart`).
    pub configured: Cell<bool>,
    /// Set once, before the first segment: the pipeline knows the source audio codec only at T2 (design P9 D19), after
    /// the primary exists.
    pub mode: Cell<AudioMode>,
    members: RefCell<Vec<Weak<RenditionInner>>>,
    down: Cell<bool>,
    covered: Cell<f64>,
}

impl SharedAudio {
    pub fn new(mode: AudioMode) -> SharedAudio {
        SharedAudio {
            format: Cell::new(AudioFormat {
                rate: 48000,
                frame_samples: 1024,
            }),
            configured: Cell::new(false),
            mode: Cell::new(mode),
            members: RefCell::new(Vec::new()),
            down: Cell::new(false),
            covered: Cell::new(0.0),
        }
    }

    /// 90 kHz ticks up to which the AAC samples pushed so far reach.
    pub fn covered_ticks(&self) -> f64 {
        self.covered.get()
    }

    pub fn outage(&self) -> bool {
        self.down.get()
    }

    fn attach(&self, r: &Rc<RenditionInner>) {
        self.members.borrow_mut().push(Rc::downgrade(r));
    }

    fn members(&self) -> Vec<Rc<RenditionInner>> {
        self.members
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    /// A new AAC sample (`dts` in audio ticks).
    pub fn push(&self, a: AudioSample) -> Result<(), CutterError> {
        let dur = if a.duration > 0 {
            a.duration
        } else {
            i64::from(self.format.get().frame_samples)
        };
        let reach =
            ((a.dts + dur) as f64 * f64::from(VIDEO_TIMESCALE)) / f64::from(self.format.get().rate);
        self.covered.set(self.covered.get().max(reach));
        for r in self.members() {
            r.push_audio(&a)?;
        }
        Ok(())
    }

    /// Audio outage (transcoded audio): every rendition, including the primary, goes into / leaves outage (D18).
    pub fn set_outage(&self, on: bool) -> Result<(), CutterError> {
        if on == self.down.get() {
            return Ok(());
        }
        self.down.set(on);
        for r in self.members() {
            r.outage_changed()?;
        }
        Ok(())
    }
}

pub type MisalignedCallback = Box<dyn Fn(&Misalignment)>;

pub struct RenditionOptions {
    pub cfg: CutterConfig,
    pub logger: Logger,
    pub output: Rc<dyn PipelineOutput>,
    pub audio: Rc<SharedAudio>,
    /// `false` (the primary): input and commands are in step: a `flush` end is processed at once. `true`: the input
    /// trails the commands: a `flush` end completes the segment at the first frame at or after `endPts`, or at the end of
    /// the input.
    pub delayed: bool,
    /// Report `discBefore` in `segment_start` (followers; the primary's events stay as P8).
    pub report_disc_before: bool,
    /// A misalignment (D8): reported once, then the rendition is in outage (gap parts, recovery at a later `start`).
    pub on_misaligned: Option<MisalignedCallback>,
    /// The rendition emitted its first part (the primary: ready).
    pub on_published: Option<Box<dyn Fn()>>,
    /// A segment started (any rendition kind; called from the cutter's `segmentStart`).
    pub on_segment_start: Option<Box<dyn Fn(u64)>>,
}

struct PendingSegment {
    msn: u64,
    init_version: u32,
    discontinuity: bool,
    program_date_time: i64,
    disc_before: u64,
    init_bytes: Bytes,
    init_info: InitInfo,
}

struct BuiltInit {
    version: u32,
    bytes: Bytes,
    info: InitInfo,
}

/// What the rendition keeps of the `start` command it follows.
#[derive(Clone, Copy)]
struct StartInfo {
    program_date_time: i64,
    disc_before: u64,
}

struct State {
    cmds: Vec<SchedulerCommand>,
    /// Video frames waiting for audio coverage (transcoded audio).
    vq: VecDeque<VideoSample>,
    /// Copies of the shared audio samples not yet released to the cutter.
    aq: VecDeque<AudioSample>,
    video: Option<VideoConfig>,
    aac: Option<AacConfig>,
    joined: bool,
    ever_started: bool,
    /// Gap mode: the rendition is in outage or recovering from it (no media segment is being produced).
    gap: bool,
    outage: bool,
    was_outage: bool,
    last_start_msn: i64,
    resume_after: i64,
    cur_msn: i64,
    cur_start: Option<StartInfo>,
    /// PTS - DTS of the current segment's first frame: converts command PTS to this rendition's DTS axis.
    seg_offset: i64,
    last_dts: Option<i64>,
    closed: bool,
    published: bool,
    config_changed: bool,
    init_version: u32,
    moof_sequence: u32,
    emitted_init: i64,
    built_init: Option<BuiltInit>,
    /// The first segment is announced together with its first part, so a pre-publish discard is silent.
    unannounced: Option<PendingSegment>,
    /// An error raised inside a cutter callback, returned by the public method that was running.
    cb_error: Option<CutterError>,
}

struct RenditionInner {
    opts: RenditionOptions,
    cutter: Cutter,
    st: RefCell<State>,
}

/// Passes the cutter's events to the rendition without an `Rc` cycle (the rendition owns the cutter).
struct CutterBridge(Weak<RenditionInner>);

impl CutterOutput for CutterBridge {
    fn segment_start(&self, s: SegmentStart) {
        if let Some(r) = self.0.upgrade() {
            r.on_segment_start(s);
        }
    }
    fn part(&self, p: CutterPart) {
        if let Some(r) = self.0.upgrade() {
            r.on_part(p);
        }
    }
    fn hint(&self, h: Hint) {
        if let Some(r) = self.0.upgrade() {
            r.opts.output.hint(h);
        }
    }
    fn segment_end(&self, s: SegmentEnd) {
        if let Some(r) = self.0.upgrade() {
            r.opts.output.segment_end(PipelineSegmentEnd {
                msn: s.msn,
                duration_sec: s.duration_ticks as f64 / f64::from(VIDEO_TIMESCALE),
                frame_rate: measured_frame_rate(&s),
                gap: s.gap,
            });
        }
    }
}

/// One rendition (D8). `delayed: false` (the primary) is fed synchronously; a delayed follower queues the commands.
///
/// Outage (D13): `set_outage(true)` (and the shared audio's outage) closes the open part and then emits gap parts (at most
/// PART-TARGET) from the end of what was emitted up to each `progress`, closing the segment at `endPts`; no hint. After
/// `set_outage(false)` the rendition resumes with the first `start` that arrives after the call, at its keyframe.
#[derive(Clone)]
pub struct RenditionPipeline {
    inner: Rc<RenditionInner>,
}

impl RenditionPipeline {
    pub fn new(opts: RenditionOptions) -> RenditionPipeline {
        let inner = Rc::new_cyclic(|weak: &Weak<RenditionInner>| {
            let cutter = Cutter::new(
                opts.cfg,
                Rc::new(CutterBridge(weak.clone())),
                opts.logger.clone(),
            );
            RenditionInner {
                opts,
                cutter,
                st: RefCell::new(State {
                    cmds: Vec::new(),
                    vq: VecDeque::new(),
                    aq: VecDeque::new(),
                    video: None,
                    aac: None,
                    joined: false,
                    ever_started: false,
                    gap: false,
                    outage: false,
                    was_outage: false,
                    last_start_msn: -1,
                    resume_after: -1,
                    cur_msn: -1,
                    cur_start: None,
                    seg_offset: 0,
                    last_dts: None,
                    closed: false,
                    published: false,
                    config_changed: false,
                    init_version: 0,
                    moof_sequence: 0,
                    emitted_init: -1,
                    built_init: None,
                    unannounced: None,
                    cb_error: None,
                }),
            }
        });
        inner.opts.audio.attach(&inner);
        RenditionPipeline { inner }
    }

    /// True while a segment (media or gap) is open.
    pub fn open(&self) -> bool {
        self.inner.cutter.open()
    }

    /// The rendition is in outage (its own, or the shared audio's).
    pub fn in_outage(&self) -> bool {
        self.inner.in_outage()
    }

    /// The current codec configurations (call when either changed). A change after the first part gives the next
    /// discontinuity start a new init version.
    pub fn set_configs(&self, video: Option<VideoConfig>, aac: Option<AacConfig>) {
        let mut st = self.inner.st.borrow_mut();
        st.video = video;
        st.aac = aac;
        if !st.published {
            st.built_init = None; // built for configs that may since have changed (R3.4)
        } else {
            st.config_changed = true;
        }
    }

    /// Scheduler commands, in order. A follower ignores everything before its first `start`.
    pub fn command(&self, c: SchedulerCommand) -> Result<(), CutterError> {
        {
            let mut st = self.inner.st.borrow_mut();
            if st.closed {
                return Ok(());
            }
            if let SchedulerCommand::Start { msn, .. } = &c {
                st.joined = true;
                st.last_start_msn = *msn as i64;
            } else if !st.joined {
                return Ok(());
            }
            st.cmds.push(c);
        }
        self.inner.run(|r| r.pump())
    }

    /// The rendition's own input is down (`true`) or back (`false`).
    pub fn set_outage(&self, on: bool) -> Result<(), CutterError> {
        {
            let mut st = self.inner.st.borrow_mut();
            if on == st.outage {
                return Ok(());
            }
            st.outage = on;
        }
        self.inner.outage_changed()
    }

    /// Called by `SharedAudio::set_outage` and `set_outage`.
    pub fn outage_changed(&self) -> Result<(), CutterError> {
        self.inner.outage_changed()
    }

    /// A video frame of this rendition (DTS order).
    pub fn push_video(&self, f: VideoSample) -> Result<(), CutterError> {
        self.inner.push_video(f)
    }

    /// An AAC sample of the shared audio.
    pub fn push_audio(&self, a: &AudioSample) -> Result<(), CutterError> {
        self.inner.push_audio(a)
    }

    /// The end of this rendition's input (a session ended): releases what is queued and completes the open segment (a gap
    /// segment: up to its `end` command's `endPts`). The rendition then waits for a later `start`.
    pub fn end_input(&self) -> Result<(), CutterError> {
        self.inner.run(|r| r.finish(false))
    }

    /// The connection closed: completes the open segment and ends the output (exactly once).
    pub fn close(&self) -> Result<(), CutterError> {
        let r = &self.inner;
        if r.st.borrow().closed {
            return Ok(());
        }
        let res = r.run(|r| r.finish(true));
        r.st.borrow_mut().closed = true;
        r.opts.output.end();
        res
    }
}

impl RenditionInner {
    /// Runs `f` and returns its error, or the error a cutter callback kept meanwhile.
    fn run(&self, f: impl FnOnce(&Self) -> Result<(), CutterError>) -> Result<(), CutterError> {
        let r = f(self);
        let cb = self.st.borrow_mut().cb_error.take();
        r?;
        match cb {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn in_outage(&self) -> bool {
        self.st.borrow().outage || self.opts.audio.outage()
    }

    fn outage_changed(&self) -> Result<(), CutterError> {
        let now = self.in_outage();
        {
            let mut st = self.st.borrow_mut();
            if now == st.was_outage || st.closed {
                return Ok(());
            }
            st.was_outage = now;
            if now {
                st.vq.clear();
                st.aq.clear();
                st.gap = true;
            } else {
                st.resume_after = st.last_start_msn;
                st.last_dts = None;
            }
        }
        if now && self.cutter.open() && self.st.borrow().cur_msn >= 0 {
            self.cutter.suspend();
        }
        self.run(|r| r.pump())
    }

    fn push_video(&self, f: VideoSample) -> Result<(), CutterError> {
        if self.st.borrow().closed || self.in_outage() {
            return Ok(());
        }
        if self.opts.audio.mode.get() == AudioMode::Transcoded {
            self.st.borrow_mut().vq.push_back(f);
            self.run(|r| r.pump_video())
        } else {
            self.run(|r| r.release(f))
        }
    }

    fn push_audio(&self, a: &AudioSample) -> Result<(), CutterError> {
        if self.st.borrow().closed || self.in_outage() {
            return Ok(());
        }
        let transcoded = self.opts.audio.mode.get() == AudioMode::Transcoded;
        if self.opts.delayed || transcoded {
            // the cutter sets `duration` of the samples it holds: every cutter needs its own
            self.st.borrow_mut().aq.push_back(a.clone());
            if transcoded {
                return self.run(|r| r.pump_video());
            }
        } else {
            self.cutter.push_audio(a.clone());
        }
        Ok(())
    }

    /// `all`: the connection ended, every queued audio sample is released; otherwise only audio up to the released video.
    fn finish(&self, all: bool) -> Result<(), CutterError> {
        if self.st.borrow().closed {
            return Ok(());
        }
        loop {
            let f = self.st.borrow_mut().vq.pop_front();
            let Some(f) = f else { break };
            self.release(f)?;
        }
        self.pump()?;
        let (i, end) = {
            let st = self.st.borrow();
            let i = if self.cutter.open() {
                st.cmds.iter().position(
                    |c| matches!(c, SchedulerCommand::End { msn, .. } if *msn as i64 == st.cur_msn),
                )
            } else {
                None
            };
            (i, i.map(|i| st.cmds[i].clone()))
        };
        // audio from the end of a flushed segment on belongs to the next range
        match &end {
            Some(SchedulerCommand::End {
                reason: EndReason::Flush,
                end_pts,
                ..
            }) => self.release_audio((*end_pts - 1) as f64),
            _ if all => self.release_audio(f64::INFINITY),
            _ => {}
        }
        if self.cutter.open() {
            if self.st.borrow().gap {
                if let Some(SchedulerCommand::End { end_pts, .. }) = &end {
                    self.emit_gap(*end_pts, true)?;
                }
            }
            self.cutter.flush(false);
            let mut st = self.st.borrow_mut();
            st.cur_msn = -1;
            if let Some(i) = i {
                st.cmds.drain(..=i);
            }
        }
        self.st.borrow_mut().last_dts = None;
        Ok(())
    }

    // ---- commands ----

    fn pump(&self) -> Result<(), CutterError> {
        loop {
            let (c, gap) = {
                let st = self.st.borrow();
                match st.cmds.first() {
                    Some(c) => (c.clone(), st.gap),
                    None => return Ok(()),
                }
            };
            let progressed = if gap {
                self.step_gap(&c)?
            } else {
                self.step_media(&c)?
            };
            if !progressed {
                return Ok(());
            }
        }
    }

    fn shift(&self) {
        self.st.borrow_mut().cmds.remove(0);
    }

    /// Consumes the front command if it can be acted on now; false when it waits for input.
    fn step_media(&self, c: &SchedulerCommand) -> Result<bool, CutterError> {
        match c {
            SchedulerCommand::Progress { .. } => {
                self.shift();
                Ok(true)
            }
            SchedulerCommand::Start { .. } => Ok(false), // waits for its keyframe
            SchedulerCommand::End {
                msn,
                end_pts,
                reason,
                hint_next,
            } => {
                if !self.cutter.open() || self.st.borrow().cur_msn != *msn as i64 {
                    self.shift(); // the end of a segment this rendition never started
                    return Ok(true);
                }
                if *reason == EndReason::Discard {
                    self.shift();
                    self.cutter.reset();
                    let mut st = self.st.borrow_mut();
                    st.unannounced = None;
                    st.built_init = None;
                    st.cur_msn = -1;
                    return Ok(true);
                }
                if *reason == EndReason::Flush
                    && !self.opts.delayed
                    && self.st.borrow().vq.is_empty()
                {
                    self.shift();
                    self.release_audio((*end_pts - 1) as f64);
                    self.cutter.flush(*hint_next);
                    self.st.borrow_mut().cur_msn = -1;
                    return Ok(true);
                }
                Ok(false) // keyframe: at the boundary frame; flush of a delayed follower: at endPts or the end of the input
            }
        }
    }

    fn step_gap(&self, c: &SchedulerCommand) -> Result<bool, CutterError> {
        if let SchedulerCommand::Start {
            msn,
            key_pts,
            discontinuity,
            program_date_time,
            disc_before,
            ..
        } = c
        {
            let ever_started = self.st.borrow().ever_started;
            if !ever_started {
                // Nothing to build an init from yet. Recovered before its first segment (an outage, e.g. of transcoded
                // audio, ended): the rendition leaves gap mode and starts media at this `start`'s keyframe.
                if self.in_outage() {
                    self.shift();
                } else {
                    self.st.borrow_mut().gap = false;
                }
                return Ok(true);
            }
            if !self.in_outage() && *msn as i64 > self.st.borrow().resume_after {
                return Ok(false); // recovering: its keyframe resumes media
            }
            self.shift();
            if self.cutter.open() {
                self.cutter.flush(false);
            }
            let seg_offset = {
                let mut st = self.st.borrow_mut();
                st.cur_start = Some(StartInfo {
                    program_date_time: *program_date_time,
                    disc_before: *disc_before,
                });
                st.seg_offset
            };
            self.cutter
                .begin_gap(*msn, *key_pts - seg_offset, *discontinuity)?;
            self.st.borrow_mut().cur_msn = *msn as i64;
            return Ok(true);
        }
        self.shift();
        let cmd_msn = match c {
            SchedulerCommand::Progress { msn, .. } | SchedulerCommand::End { msn, .. } => *msn,
            SchedulerCommand::Start { .. } => unreachable!(),
        };
        if !self.cutter.open() || self.st.borrow().cur_msn != cmd_msn as i64 {
            return Ok(true);
        }
        match c {
            SchedulerCommand::Progress { pts, .. } => self.emit_gap(*pts, false)?,
            SchedulerCommand::End {
                reason: EndReason::Discard,
                ..
            } => {
                self.cutter.reset();
                let mut st = self.st.borrow_mut();
                st.unannounced = None;
                st.built_init = None;
                st.cur_msn = -1;
            }
            SchedulerCommand::End { end_pts, .. } => {
                self.emit_gap(*end_pts, true)?;
                self.cutter.flush(false);
                self.st.borrow_mut().cur_msn = -1;
            }
            SchedulerCommand::Start { .. } => unreachable!(),
        }
        Ok(true)
    }

    /// Gap parts from the end of what was emitted up to `pts`: whole PART-TARGETs, and with `final_` the remainder too.
    fn emit_gap(&self, pts: i64, final_: bool) -> Result<(), CutterError> {
        let target = pts - self.st.borrow().seg_offset;
        let part = self.opts.cfg.part_target_ticks;
        loop {
            let rest = target - self.cutter.segment_end_dts();
            if rest < (if final_ { 1 } else { part }) {
                return Ok(());
            }
            self.cutter.gap_part(part.min(rest))?;
        }
    }

    // ---- video ----

    fn pump_video(&self) -> Result<(), CutterError> {
        loop {
            let f = {
                let mut st = self.st.borrow_mut();
                let ok = match st.vq.front() {
                    Some(f) => {
                        !(st.outage || self.opts.audio.outage())
                            && self.opts.audio.covered_ticks() >= (f.dts + f.cts) as f64
                    }
                    None => false,
                };
                if ok { st.vq.pop_front() } else { None }
            };
            let Some(f) = f else { break };
            self.release(f)?;
        }
        self.pump()
    }

    fn release_audio(&self, up_to_dts: f64) {
        let rate = f64::from(self.opts.audio.format.get().rate);
        loop {
            let a = {
                let mut st = self.st.borrow_mut();
                let ok = match st.aq.front() {
                    Some(a) => {
                        up_to_dts == f64::INFINITY
                            || (a.dts as f64) * f64::from(VIDEO_TIMESCALE) <= up_to_dts * rate
                    }
                    None => false,
                };
                if ok { st.aq.pop_front() } else { None }
            };
            let Some(a) = a else { break };
            self.cutter.push_audio(a);
        }
    }

    /// Processes one frame: audio up to its DTS first, then the segment decisions (D8).
    fn release(&self, f: VideoSample) -> Result<(), CutterError> {
        let pts = f.dts + f.cts;
        let last = self.st.borrow().last_dts;
        if let Some(l) = last {
            if f.dts < l {
                self.release_audio(f.dts as f64);
                self.misaligned(Misalignment {
                    kind: MisalignmentKind::DecreasingDts,
                    dts: f.dts,
                    pts,
                    msn: None,
                    key_pts: None,
                });
                return Ok(());
            }
        }
        self.st.borrow_mut().last_dts = Some(f.dts);
        self.pump()?;
        // A delayed follower completes a `flush`ed segment at its first frame at or after endPts; audio from endPts on is the
        // next range's.
        let front = self.st.borrow().cmds.first().cloned();
        if let Some(SchedulerCommand::End {
            msn,
            end_pts,
            reason: EndReason::Flush,
            hint_next,
        }) = front
        {
            if self.cutter.open()
                && self.st.borrow().cur_msn == msn as i64
                && pts >= end_pts - KEY_TOLERANCE_TICKS
            {
                self.shift();
                self.release_audio(f.dts.min(end_pts - 1) as f64);
                self.cutter.flush(hint_next);
                self.st.borrow_mut().cur_msn = -1;
                self.pump()?;
            }
        }
        self.release_audio(f.dts as f64);
        let (idx, start) = {
            let st = self.st.borrow();
            let idx = st
                .cmds
                .iter()
                .position(|c| matches!(c, SchedulerCommand::Start { .. }));
            (idx, idx.map(|i| st.cmds[i].clone()))
        };
        let media = self.cutter.open() && !self.st.borrow().gap;
        let Some(SchedulerCommand::Start {
            msn,
            key_pts,
            discontinuity,
            program_date_time,
            disc_before,
            ..
        }) = start
        else {
            if media {
                self.cutter.push_video(f, None);
            }
            return Ok(());
        };
        let d = pts - key_pts;
        if d < -KEY_TOLERANCE_TICKS {
            if media {
                self.cutter.push_video(f, None);
            }
            return Ok(());
        }
        if d > KEY_TOLERANCE_TICKS || !f.keyframe {
            self.misaligned(Misalignment {
                kind: if d > KEY_TOLERANCE_TICKS {
                    MisalignmentKind::MissingKeyframe
                } else {
                    MisalignmentKind::NotKeyframe
                },
                dts: f.dts,
                pts,
                msn: Some(msn),
                key_pts: Some(key_pts),
            });
            return Ok(());
        }
        // f is the keyframe of `start`: the open segment ends here and segment `start.msn` begins.
        let after_gap = {
            let mut st = self.st.borrow_mut();
            st.cmds.drain(..=idx.expect("a start command was found"));
            st.cur_start = Some(StartInfo {
                program_date_time,
                disc_before,
            });
            st.seg_offset = pts - f.dts;
            st.cur_msn = msn as i64;
            st.gap
        };
        if media {
            self.cutter
                .push_video(f, Some(Boundary { msn, discontinuity }));
        } else {
            let ever_started = {
                let mut st = self.st.borrow_mut();
                st.gap = false;
                st.ever_started
            };
            if self.cutter.open() {
                self.cutter.flush(false); // an unclosed gap segment
            }
            let fmt = self.opts.audio.format.get();
            self.cutter.begin(
                f,
                BeginOptions {
                    msn,
                    discontinuity,
                    audio_rate: fmt.rate,
                    audio_frame_samples: fmt.frame_samples,
                    hint: after_gap && ever_started,
                },
            )?;
        }
        Ok(())
    }

    fn misaligned(&self, m: Misalignment) {
        self.st.borrow_mut().outage = true;
        if let Err(e) = self.outage_changed() {
            self.keep_error(e);
        }
        if let Some(cb) = &self.opts.on_misaligned {
            cb(&m);
        }
    }

    fn keep_error(&self, e: CutterError) {
        let mut st = self.st.borrow_mut();
        if st.cb_error.is_none() {
            st.cb_error = Some(e);
        }
    }

    // ---- output ----

    fn on_segment_start(&self, s: SegmentStart) {
        let announce = {
            let mut guard = self.st.borrow_mut();
            let st: &mut State = &mut guard;
            let Some(cmd) = st.cur_start else {
                drop(guard);
                self.keep_error(CutterError {
                    message: "Cannot read properties of null (reading 'programDateTime')"
                        .to_string(),
                });
                return;
            };
            if s.discontinuity && st.config_changed {
                st.init_version += 1;
                st.config_changed = false;
            }
            if st.built_init.as_ref().map(|b| b.version) != Some(st.init_version) {
                let built = match (&st.video, &st.aac) {
                    (Some(video), Some(aac)) => BuiltInit {
                        version: st.init_version,
                        bytes: build_init(&VideoInit::from(video), aac),
                        info: InitInfo {
                            codecs: codec_string(Some(&video.codec_string), &video.raw, aac),
                            width: video.width,
                            height: video.height,
                            channels: aac.channels,
                            sample_rate: aac.output_sample_rate,
                        },
                    },
                    _ => {
                        drop(guard);
                        self.keep_error(CutterError {
                            message: "Cannot read properties of null".to_string(),
                        });
                        return;
                    }
                };
                st.built_init = Some(built);
            }
            st.ever_started = true;
            let built = st.built_init.as_ref().expect("init was built");
            let seg = PendingSegment {
                msn: s.msn,
                init_version: st.init_version,
                discontinuity: s.discontinuity,
                program_date_time: cmd.program_date_time,
                disc_before: cmd.disc_before,
                init_bytes: built.bytes.clone(),
                init_info: built.info.clone(),
            };
            if st.published {
                Some(seg)
            } else {
                st.unannounced = Some(seg);
                None
            }
        };
        if let Some(seg) = announce {
            self.announce(seg);
        }
        if let Some(cb) = &self.opts.on_segment_start {
            cb(s.msn);
        }
    }

    fn announce(&self, s: PendingSegment) {
        let out = &self.opts.output;
        // A new init version is only ever created by a segment start, so init is emitted exactly when it first appears.
        let emit_init = {
            let mut st = self.st.borrow_mut();
            if i64::from(s.init_version) != st.emitted_init {
                st.emitted_init = i64::from(s.init_version);
                true
            } else {
                false
            }
        };
        if emit_init {
            out.init(s.init_version, s.init_bytes, s.init_info);
        }
        out.segment_start(PipelineSegmentStart {
            msn: s.msn,
            init_version: s.init_version,
            discontinuity: s.discontinuity,
            program_date_time: s.program_date_time,
            disc_before: if self.opts.report_disc_before {
                Some(s.disc_before)
            } else {
                None
            },
        });
    }

    fn on_part(&self, p: CutterPart) {
        let unannounced = self.st.borrow_mut().unannounced.take();
        if let Some(u) = unannounced {
            self.announce(u);
        }
        let bytes = if p.gap {
            Bytes::new()
        } else {
            let seq = {
                let mut st = self.st.borrow_mut();
                st.moof_sequence += 1;
                st.moof_sequence
            };
            // the one copy of the data path: moof + mdat assembled into one contiguous buffer (design §4)
            build_part(seq, &p.video, &p.audio)
        };
        self.opts.output.part(PipelinePart {
            msn: p.msn,
            index: p.index,
            duration_sec: p.duration_ticks as f64 / f64::from(VIDEO_TIMESCALE),
            independent: p.independent,
            bytes,
            gap: p.gap,
        });
        let first = {
            let mut st = self.st.borrow_mut();
            let first = !st.published;
            st.published = true;
            first
        };
        if first {
            if let Some(cb) = &self.opts.on_published {
                cb();
            }
        }
    }
}
