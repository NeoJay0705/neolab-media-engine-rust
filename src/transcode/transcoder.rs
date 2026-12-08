//! Port of `node:src/transcode/transcoder.ts` and `createFfmpegTranscoderFactory` (`node:src/transcode/index.ts`): the
//! per-connection transcoder (P9 design D15-D19). A store rendition and a delayed follower per planned video rendition, and one
//! FFmpeg session at a time that encodes all of them. A session starts at a scheduler `start`, ends at a source discontinuity,
//! and a failure puts every follower in outage until a later session (after a doubling delay) recovers at a `start`.
//!
//! Restart policy (M3 addendum PD4): the back-off is **not** a timer. A failure sets `not_before = mono_now() + delay` and doubles
//! the delay up to `transcode.restartMaxDelayMs`; the next scheduler `start` ([`Inner::begin_pending`]) starts a session only
//! when `mono_now() >= not_before` (monotonic clock, R1.7). The delay is back to 1 s once a session completed a segment on every output
//! ([`Inner::maybe_reset_delay`]).
//!
//! Ownership (design P1): Node's object is an `Rc<Inner>` whose callbacks (the scheduler listener, the followers'
//! `onMisaligned`, the session handlers) hold a `Weak<Inner>`. Every mutable field is a `Cell` / `RefCell` and no borrow is held
//! across a call into a follower, the scheduler, the shared audio or the session: Node's code re-enters itself synchronously
//! (a follower's `onMisaligned` fails the session, a session's `end()` reports `done` which starts the next session, ...) and
//! the Rust code must do the same in the same order. A `Result` error of a follower / the shared audio is where Node throws:
//! it ends in an unwind with the same message ([`js_throw`]: no panic hook, so nothing on stderr; the pipeline logs an unwind
//! of `close` as `transcoder close failed`; elsewhere it is an uncaught error as in Node). Frames cross the session boundary as `f64` (the FLV reader's JS numbers); the followers
//! take `i64` ticks, so a frame time is rounded (it is an integer unless the session base is not a whole millisecond).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};

use bytes::Bytes;
use serde_json::{Value, json};

use super::command::{
    CommandAudio, CommandOptions, CommandSource, CommandVideoOutput, FIRST_OUTPUT_FD,
    build_ffmpeg_args,
};
use super::flvreader::{FlvReaderKind, OutputAudioFrame, OutputVideoFrame};
use super::mkv::{MkvAudioCodec, MkvAudioTrack, MkvTrack, MkvVideoTrack};
use super::plan::{
    PlanSource, PlannedRendition, RenditionRole as PlannedRole, TranscodePlan, update_plan,
};
use super::probe::EncoderProbe;
use super::session::{FfmpegSession, SessionHandlers, SessionOptions, SessionOutputSpec};
use super::types::{AudioFrame, CreateFollowerOpts, Transcoder, TranscoderFactory, TranscoderHost};
use super::{TranscodeHooks, js_throw};
use crate::config::TranscodeEncoder;
use crate::log::{MonoClock, mono_clock};
use crate::media::aac::AacConfig;
use crate::media::avc::VideoConfig;
use crate::media::cutter::CutterError;
use crate::media::fmp4::VideoSample;
use crate::media::js_round;
use crate::media::pipeline::announce_with_first_part;
use crate::media::rendition::{
    KEY_TOLERANCE_TICKS, Misalignment, PipelineOutput, PipelinePart, PipelineSegmentEnd,
    PipelineSegmentStart, RenditionPipeline, RenditionRole, RenditionSpec, as_pipeline_output,
};
use crate::media::scheduler::{EndReason, SchedulerCommand};
use crate::media::srcaudio::{SourceAudioCodec, SourceAudioConfig};

/// First restart delay (P9 D16); it doubles up to `transcode.restartMaxDelayMs`.
pub const RESTART_DELAY_MS: i64 = 1000;

/// The part of a session the transcoder drives (tests inject a fake).
pub trait SessionLike {
    fn write_video(&self, f: &VideoSample);
    /// Transcoded audio (D18).
    fn write_audio(&self, f: &AudioFrame);
    fn end(&self);
    fn close(&self);
    fn stderr_tail(&self) -> Vec<String>;
}

/// `TranscoderDeps.probe`: D21, one probe after a failure.
pub trait ProbeRequester {
    fn request_probe(&self) -> Pin<Box<dyn Future<Output = bool>>>;
}

impl ProbeRequester for EncoderProbe {
    fn request_probe(&self) -> Pin<Box<dyn Future<Output = bool>>> {
        EncoderProbe::request_probe(self)
    }
}

/// Starts a session. `Err` is the message of the exception Node's `startSession` throws (a `spawn_error` failure).
pub type StartSession =
    Rc<dyn Fn(SessionOptions, Rc<dyn SessionHandlers>) -> Result<Rc<dyn SessionLike>, String>>;

/// `TranscoderDeps`.
#[derive(Clone)]
pub struct TranscoderDeps {
    /// D21: one probe after a failure.
    pub probe: Rc<dyn ProbeRequester>,
    /// §5 metrics.
    pub hooks: Option<TranscodeHooks>,
    /// Monotonic milliseconds for the restart back-off `not_before` (R1.7); default: [`mono_clock`]. Differences only. Also passed to the sessions it spawns.
    pub mono: Option<MonoClock>,
    /// Starts a session (default: the FFmpeg process).
    pub start_session: Option<StartSession>,
}

/// The default `startSession`: `new FfmpegSession(o, h)`.
struct RealSession(FfmpegSession);

impl SessionLike for RealSession {
    fn write_video(&self, f: &VideoSample) {
        let r = self.0.write_video(OutputVideoFrame {
            dts: f.dts as f64,
            cts: f.cts as f64,
            keyframe: f.keyframe,
            data: f.data.clone(),
        });
        if let Err(e) = r {
            js_throw(e.0);
        }
    }
    fn write_audio(&self, f: &AudioFrame) {
        let r = self.0.write_audio(OutputAudioFrame {
            pts_ms: f.pts_ms,
            data: f.data.clone(),
        });
        if let Err(e) = r {
            js_throw(e.0);
        }
    }
    fn end(&self) {
        self.0.end();
    }
    fn close(&self) {
        self.0.close();
    }
    fn stderr_tail(&self) -> Vec<String> {
        self.0.stderr_tail()
    }
}

fn default_start_session(
    o: SessionOptions,
    h: Rc<dyn SessionHandlers>,
) -> Result<Rc<dyn SessionLike>, String> {
    FfmpegSession::new(o, h).map(|s| Rc::new(RealSession(s)) as Rc<dyn SessionLike>)
}

/// A follower / shared audio call that Node lets throw ([`js_throw`]).
fn ok<T>(r: Result<T, CutterError>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => js_throw(e.message),
    }
}

/// Standard frame rates: a measured rate close to one of them is snapped to it (ms timestamps make the measurement coarse).
const STANDARD_RATES: [f64; 16] = [
    10.0,
    12.0,
    15.0,
    20.0,
    24000.0 / 1001.0,
    24.0,
    25.0,
    30000.0 / 1001.0,
    30.0,
    48.0,
    50.0,
    60000.0 / 1001.0,
    60.0,
    100.0,
    120000.0 / 1001.0,
    120.0,
];

/// Source frame rate from the first frames' DTS (D15: measured at session start). Fewer than two frames or no span: 30.
/// Exported for tests.
pub fn measure_frame_rate(dts: &[f64]) -> f64 {
    if dts.len() < 2 {
        return 30.0;
    }
    let span_sec = (dts[dts.len() - 1] - dts[0]) / 90000.0;
    if span_sec.is_nan() || span_sec <= 0.0 {
        return 30.0;
    }
    let m = (dts.len() - 1) as f64 / span_sec;
    let mut best = m;
    let mut best_err = f64::INFINITY;
    for s in STANDARD_RATES {
        let err = (m - s).abs() / s;
        if err < best_err {
            best_err = err;
            best = s;
        }
    }
    let rate = if best_err <= 0.015 {
        best
    } else {
        js_round(m * 100.0) / 100.0
    };
    rate.clamp(1.0, 1000.0) // `rate` is never NaN here
}

/// `FailureKind`: a session failure kind, or one the transcoder itself raises.
const MISALIGNED: &str = "misaligned";
const END_TIMEOUT: &str = "end_timeout";

/// The fields of the output wrapper that the transcoder also reads.
#[derive(Default)]
struct SlotShared {
    /// The configuration last given to the follower.
    applied: RefCell<Option<VideoConfig>>,
    /// The configuration of the last init the follower emitted (D17).
    last_init: RefCell<Option<Bytes>>,
}

struct Slot {
    planned: RefCell<PlannedRendition>,
    follower: RenditionPipeline,
    unsubscribe: Box<dyn Fn()>,
    removed: Cell<bool>,
    shared: Rc<SlotShared>,
    /// D17: a changed configuration after a restart: the output is discarded until the next `start`.
    held: RefCell<Option<VideoConfig>>,
    /// After a D17 resume: frames before this PTS (the keyframe of the resume `start`) are still discarded.
    resume_key_pts: Cell<Option<i64>>,
}

/// The output the follower writes to: the store output, noting the configuration of every init (D17).
struct SlotOutput {
    raw: Rc<dyn PipelineOutput>,
    shared: Rc<SlotShared>,
}

impl PipelineOutput for SlotOutput {
    fn init(&self, version: u32, bytes: Bytes, info: crate::media::rendition::InitInfo) {
        let raw = self.shared.applied.borrow().as_ref().map(|c| c.raw.clone());
        *self.shared.last_init.borrow_mut() = raw;
        self.raw.init(version, bytes, info);
    }
    fn segment_start(&self, s: PipelineSegmentStart) {
        self.raw.segment_start(s);
    }
    fn part(&self, p: PipelinePart) {
        self.raw.part(p);
    }
    fn hint(&self, h: crate::media::cutter::Hint) {
        self.raw.hint(h);
    }
    fn segment_end(&self, s: PipelineSegmentEnd) {
        self.raw.segment_end(s);
    }
    fn end(&self) {
        self.raw.end();
    }
}

/// The fields of a scheduler `start` command (`msn` -1: the synthetic start of transcoded audio before any segment).
#[derive(Clone, Debug)]
struct StartCmd {
    msn: i64,
    key_pts: i64,
    discontinuity: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RunState {
    Running,
    Ending,
    Dead,
}

struct RunOutput {
    slot: Rc<Slot>,
    keyframes: Cell<u32>,
}

struct Run {
    start: StartCmd,
    /// The session follows a failure (D16 restart, D17).
    restart: bool,
    /// The session started at a keyframe without a scheduler `start` (the AAC configuration did not exist yet): the segment
    /// that follows decides its discontinuity.
    synthetic: bool,
    state: Cell<RunState>,
    session: RefCell<Option<Rc<dyn SessionLike>>>,
    outputs: Vec<RunOutput>,
    /// The session takes the source video (some video rendition is planned).
    video: bool,
    /// Transcoded audio: the output index of the AAC output (-1: none) and whether it passed the end of a first segment (D16
    /// delay reset).
    audio_index: i64,
    audio_done: Cell<bool>,
    /// PTS of the `start` commands since the session began (to recognise completed segments).
    keys: RefCell<Vec<i64>>,
}

impl Run {
    fn session(&self) -> Option<Rc<dyn SessionLike>> {
        self.session.borrow().clone()
    }
}

struct Pending {
    start: StartCmd,
    /// Transcoded audio before the first segment: the session starts at a keyframe without a scheduler `start` (D9, D18).
    synthetic: bool,
    restart: bool,
    frames: RefCell<Vec<VideoSample>>,
    audio: RefCell<Vec<AudioFrame>>,
}

/// Frames collected before FFmpeg starts, to measure the source rate: at least this many and this much media.
const MEASURE_FRAMES: usize = 8;
const MEASURE_MS: f64 = 200.0;
const MEASURE_MAX_MS: f64 = 1000.0;

struct Inner {
    host: TranscoderHost,
    deps: TranscoderDeps,
    weak: Weak<Inner>,
    slots: RefCell<Vec<Rc<Slot>>>,
    plan: RefCell<TranscodePlan>,
    src_video: RefCell<VideoConfig>,
    /// The AAC configuration of the shared audio: the source's, or FFmpeg's AAC output (transcoded audio).
    aac: RefCell<Option<AacConfig>>,
    /// Transcoded audio: the source audio the session's input track describes.
    src_audio: RefCell<Option<SourceAudioConfig>>,
    run: RefCell<Option<Rc<Run>>>,
    pending: RefCell<Option<Rc<Pending>>>,
    /// D17 for the AAC output: a changed configuration after a restart, applied at the next (discontinuity) `start`; its
    /// frames are discarded until then.
    held_aac: RefCell<Option<AacConfig>>,
    closed: Cell<bool>,
    unsubscribe: RefCell<Option<Box<dyn Fn()>>>,
    /// D16: nothing restarts before this time.
    not_before: Cell<i64>,
    delay_ms: Cell<i64>,
    /// A failure happened and no session has started since.
    need_restart: Cell<bool>,
    mono: MonoClock,
}

fn same_run(a: &Option<Rc<Run>>, b: &Option<Rc<Run>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        _ => false,
    }
}

fn end_reason_str(r: EndReason) -> &'static str {
    match r {
        EndReason::Keyframe => "keyframe",
        EndReason::Flush => "flush",
        EndReason::Discard => "discard",
    }
}

fn js_size(c: &Option<VideoConfig>) -> String {
    match c {
        Some(c) => format!("{}x{}", c.width, c.height),
        None => "undefinedxundefined".to_string(),
    }
}

/// The handlers of one run's session. `run` is weak: the run owns its session (`Run.session`) and the session owns these
/// handlers, so a strong reference would be a cycle that keeps both alive after the run ended (R1.2). A call after the run
/// is gone is ignored (the run was no longer current: the transcoder ignores those calls as well).
struct Handlers {
    inner: Weak<Inner>,
    run: Weak<Run>,
}

impl Handlers {
    fn with(&self, f: impl FnOnce(&Rc<Inner>, &Rc<Run>)) {
        if let (Some(t), Some(run)) = (self.inner.upgrade(), self.run.upgrade()) {
            f(&t, &run);
        }
    }
}

impl SessionHandlers for Handlers {
    fn config(&self, i: usize, config: &VideoConfig) {
        self.with(|t, run| t.on_output_config(run, i, config.clone()));
    }
    fn video(&self, i: usize, frame: OutputVideoFrame) {
        self.with(|t, run| t.on_output_frame(run, i, frame));
    }
    fn audio_config(&self, _i: usize, config: &AacConfig) {
        self.with(|t, run| t.on_aac_config(run, config.clone()));
    }
    fn audio(&self, _i: usize, frame: OutputAudioFrame) {
        self.with(|t, run| t.on_aac_frame(run, frame));
    }
    fn eof(&self, i: usize) {
        self.with(|t, run| t.on_eof(run, i));
    }
    fn failed(&self, failure: super::session::SessionFailure, stderr_tail: Vec<String>) {
        self.with(|t, run| {
            t.on_failed(
                Some(Rc::clone(run)),
                failure.kind.as_str(),
                &failure.detail,
                &stderr_tail,
            );
        });
    }
    fn done(&self) {
        self.with(|t, run| t.on_done(run));
    }
}

impl Inner {
    fn new(host: TranscoderHost, deps: TranscoderDeps) -> Rc<Inner> {
        let mono = deps.mono.clone().unwrap_or_else(mono_clock);
        let inner = Rc::new_cyclic(|weak: &Weak<Inner>| Inner {
            plan: RefCell::new(host.plan.clone()),
            src_video: RefCell::new(host.source.video.clone()),
            aac: RefCell::new(host.source.audio.clone()),
            src_audio: RefCell::new(host.source.audio_source.clone()),
            host,
            deps,
            weak: weak.clone(),
            slots: RefCell::new(Vec::new()),
            run: RefCell::new(None),
            pending: RefCell::new(None),
            held_aac: RefCell::new(None),
            closed: Cell::new(false),
            unsubscribe: RefCell::new(None),
            not_before: Cell::new(0),
            delay_ms: Cell::new(RESTART_DELAY_MS),
            need_restart: Cell::new(false),
            mono,
        });
        // Called before every other listener (the primary's too): on every command this transcoder acts first (recovery before
        // anyone sees a `start`).
        let weak = inner.weak.clone();
        let unsubscribe = inner
            .host
            .scheduler
            .subscribe(Rc::new(move |c: &SchedulerCommand| {
                if let Some(t) = weak.upgrade() {
                    t.on_command(c);
                }
            }));
        *inner.unsubscribe.borrow_mut() = Some(unsubscribe);
        let planned: Vec<PlannedRendition> = inner.host.plan.renditions.clone();
        for (idx, p) in planned.into_iter().enumerate() {
            let slot = inner.add_slot(idx, p);
            inner.slots.borrow_mut().push(slot);
        }
        inner
    }

    fn mono_now(&self) -> i64 {
        (self.mono)()
    }

    fn add_slot(&self, idx: usize, planned: PlannedRendition) -> Rc<Slot> {
        let factory = self
            .host
            .add_rendition
            .as_ref()
            .expect("addRendition is checked by the factory");
        let raw = announce_with_first_part(factory(RenditionSpec {
            role: match planned.role {
                PlannedRole::Transcode => RenditionRole::Transcode,
                PlannedRole::Compat => RenditionRole::Compat,
            },
            track: None,
            target_bitrate: Some(planned.bitrate),
        }));
        let shared = Rc::new(SlotShared::default());
        let output: Rc<dyn PipelineOutput> = Rc::new(SlotOutput {
            raw: as_pipeline_output(raw),
            shared: Rc::clone(&shared),
        });
        let weak = self.weak.clone();
        let created = (self.host.create_follower)(CreateFollowerOpts {
            output,
            on_misaligned: Some(Box::new(move |m: &Misalignment| {
                if let Some(t) = weak.upgrade() {
                    t.on_misaligned(idx, m);
                }
            })),
        });
        created
            .follower
            .set_configs(None, self.aac.borrow().clone());
        Rc::new(Slot {
            planned: RefCell::new(planned),
            follower: created.follower,
            unsubscribe: created.unsubscribe,
            removed: Cell::new(false),
            shared,
            held: RefCell::new(None),
            resume_key_pts: Cell::new(None),
        })
    }

    fn live(&self) -> Vec<Rc<Slot>> {
        self.slots
            .borrow()
            .iter()
            .filter(|s| !s.removed.get())
            .cloned()
            .collect()
    }

    fn current_run(&self) -> Option<Rc<Run>> {
        self.run.borrow().clone()
    }

    fn current_aac(&self) -> Option<AacConfig> {
        self.aac.borrow().clone()
    }

    /// The source audio is transcoded to AAC by the session (D18).
    fn audio_on(&self) -> bool {
        self.plan.borrow().audio.transcode && self.src_audio.borrow().is_some()
    }

    /// The session has something to encode.
    fn can_run(&self) -> bool {
        !self.live().is_empty() || self.audio_on()
    }

    fn max_input_buffer_ms(&self) -> f64 {
        self.host.config.max_input_buffer_ms as f64
    }

    // ---- scheduler commands ----

    fn on_command(&self, c: &SchedulerCommand) {
        if self.closed.get() {
            return;
        }
        match c {
            SchedulerCommand::Start {
                msn,
                key_pts,
                discontinuity,
                ..
            } => self.on_start(&StartCmd {
                msn: *msn as i64,
                key_pts: *key_pts,
                discontinuity: *discontinuity,
            }),
            SchedulerCommand::End { reason, .. } if *reason != EndReason::Keyframe => {
                // A source discontinuity (or the end of the connection): this range is over.
                *self.pending.borrow_mut() = None;
                *self.held_aac.borrow_mut() = None; // the next `start` is a discontinuity anyway: the next session's configuration applies at once
                for s in self.slots.borrow().iter() {
                    *s.held.borrow_mut() = None;
                    s.resume_key_pts.set(None);
                }
                let run = self.current_run();
                if let Some(run) = run {
                    if run.state.get() == RunState::Running {
                        run.state.set(RunState::Ending);
                        self.info(
                            "transcoder session ending",
                            vec![("reason", json!(end_reason_str(*reason)))],
                        );
                        if let Some(s) = run.session() {
                            s.end();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn on_start(&self, c: &StartCmd) {
        let run = self.current_run();
        if let Some(r) = &run {
            if r.state.get() == RunState::Running {
                r.keys.borrow_mut().push(c.key_pts);
            }
        }
        // D17: the discontinuity start a changed configuration asked for: the held outputs resume at its keyframe.
        let aac = self.held_aac.borrow_mut().take();
        if let Some(aac) = aac {
            // The AAC output of the restarted session: its configuration applies before any follower (or the primary) sees
            // this `start`.
            *self.aac.borrow_mut() = Some(aac.clone());
            for s in self.live() {
                let applied = s.shared.applied.borrow().clone();
                s.follower.set_configs(applied, Some(aac.clone()));
            }
            if let Some(a) = &self.host.audio {
                (a.config)(aac);
            }
            ok(self.host.shared_audio.set_outage(false));
        }
        for s in self.live() {
            let cfg = s.held.borrow_mut().take();
            let Some(cfg) = cfg else { continue };
            s.resume_key_pts.set(Some(c.key_pts));
            *s.shared.applied.borrow_mut() = Some(cfg.clone());
            s.follower.set_configs(Some(cfg), self.current_aac());
            ok(s.follower.set_outage(false));
        }
        if let Some(r) = &run {
            if r.state.get() == RunState::Running {
                return;
            }
        }
        let stranded = {
            let p = self.pending.borrow();
            match (&run, &*p) {
                (Some(_), Some(p)) if !p.synthetic => {
                    Some((c.key_pts - p.start.key_pts) as f64 / 90.0)
                }
                _ => None,
            }
        };
        if let Some(span_ms) = stranded {
            // The session still has not ended after a whole segment: the earlier pending `start` would be stranded by this one.
            self.stale_pending(span_ms);
            return;
        }
        self.begin_pending(c.clone(), false); // no session: start one here when the restart delay has passed (a session in `ending` is waited for)
    }

    /// A session starts at this keyframe once enough is known: the restart delay has passed and something is to be encoded.
    fn begin_pending(&self, c: StartCmd, synthetic: bool) {
        if self.mono_now() < self.not_before.get() || !self.can_run() {
            return;
        }
        *self.pending.borrow_mut() = Some(Rc::new(Pending {
            start: c,
            synthetic,
            restart: self.need_restart.get(),
            frames: RefCell::new(Vec::new()),
            audio: RefCell::new(Vec::new()),
        }));
        // The followers (and the shared audio) resume at this `start` (they see it right after this call).
        let live = self.live();
        for s in &live {
            ok(s.follower.set_outage(false));
        }
        if self.audio_on() {
            ok(self.host.shared_audio.set_outage(false));
        }
        if self.live().is_empty() {
            self.try_spawn(); // audio only: nothing to measure
        }
    }

    /// Transcoded audio (D18): a keyframe before the AAC configuration exists (no segment can start): the session starts here.
    fn prestart(&self, f: &VideoSample) {
        if self.closed.get() || !self.audio_on() {
            return;
        }
        let idle = match self.current_run() {
            None => true,
            Some(r) => r.state.get() == RunState::Ending,
        };
        if idle && self.pending.borrow().is_none() {
            let key_pts = f.dts + f.cts;
            self.begin_pending(
                StartCmd {
                    msn: -1,
                    key_pts,
                    discontinuity: false,
                },
                true,
            );
        }
        self.push_video(f);
    }

    // ---- source frames ----

    fn push_video(&self, f: &VideoSample) {
        if self.closed.get() {
            return;
        }
        if let Some(run) = self.current_run() {
            if run.state.get() == RunState::Running {
                if run.video {
                    if let Some(s) = run.session() {
                        s.write_video(f);
                    }
                }
                return;
            }
        }
        let p = self.pending.borrow().clone();
        let Some(p) = p else { return };
        if self.live().is_empty() {
            return;
        }
        let span_ms = {
            let mut frames = p.frames.borrow_mut();
            frames.push(f.clone());
            (f.dts - frames[0].dts) as f64 / 90.0
        };
        if span_ms > self.max_input_buffer_ms() {
            self.stale_pending(span_ms);
            return;
        }
        self.try_spawn();
    }

    /// Transcoded audio (D18): one source audio frame, `pts_ms` on the source timeline.
    fn push_audio(&self, f: &AudioFrame) {
        if self.closed.get() || !self.audio_on() {
            return;
        }
        if let Some(run) = self.current_run() {
            if run.state.get() == RunState::Running {
                if let Some(s) = run.session() {
                    s.write_audio(f);
                }
                return;
            }
        }
        let p = self.pending.borrow().clone();
        let Some(p) = p else { return };
        if f.pts_ms < p.start.key_pts as f64 / 90.0 {
            return;
        }
        let span = {
            let mut audio = p.audio.borrow_mut();
            audio.push(f.clone());
            f.pts_ms - audio[0].pts_ms
        };
        if span > self.max_input_buffer_ms() {
            self.stale_pending(span);
        }
    }

    /// The pending session waited longer than `maxInputBufferMs` for the ending one: its `start` would be stranded (the
    /// followers wait for a keyframe no session delivers). The stalled session is terminated and counts as a failure (outage on
    /// every follower and on the shared audio, so the `start` is consumed as a gap; backoff, metrics and a probe as any
    /// failure).
    fn stale_pending(&self, span_ms: f64) {
        self.warn(
            "transcoder waited too long for the previous session to end: terminating it, this range is a gap",
            vec![("spanMs", json!(span_ms))],
        );
        let run = self.current_run();
        let tail = run
            .as_ref()
            .and_then(|r| r.session())
            .map_or_else(Vec::new, |s| s.stderr_tail());
        if let Some(r) = &run {
            if r.state.get() != RunState::Dead {
                if let Some(s) = r.session() {
                    s.close();
                }
            }
        }
        self.on_failed(
            run,
            END_TIMEOUT,
            &format!(
                "the previous session did not end within {} ms of input",
                self.host.config.max_input_buffer_ms
            ),
            &tail,
        );
    }

    fn source_audio(&self, cfg: &SourceAudioConfig) {
        if !self.closed.get() {
            *self.src_audio.borrow_mut() = Some(cfg.clone()); // the session that follows the discontinuity uses it
        }
    }

    /// The source rate is known once enough frames arrived; a session in `ending` is waited for.
    fn try_spawn(&self) {
        let p = self.pending.borrow().clone();
        let Some(p) = p else { return };
        if self.run.borrow().is_some() || self.closed.get() {
            return;
        }
        if !self.live().is_empty() {
            let frames = p.frames.borrow();
            let span_ms = if frames.is_empty() {
                0.0
            } else {
                (frames[frames.len() - 1].dts - frames[0].dts) as f64 / 90.0
            };
            let enough = (frames.len() >= MEASURE_FRAMES && span_ms >= MEASURE_MS)
                || (frames.len() >= 2 && span_ms >= MEASURE_MAX_MS);
            if !enough {
                return;
            }
        }
        *self.pending.borrow_mut() = None;
        self.spawn(&p);
    }

    fn spawn(&self, p: &Pending) {
        let slots = self.live();
        let audio_src = if self.audio_on() {
            self.src_audio.borrow().clone()
        } else {
            None
        };
        if slots.is_empty() && audio_src.is_none() {
            return;
        }
        let frames = std::mem::take(&mut *p.frames.borrow_mut());
        let audio = std::mem::take(&mut *p.audio.borrow_mut());
        let fps = if slots.is_empty() {
            30.0
        } else {
            let dts: Vec<f64> = frames.iter().map(|f| f.dts as f64).collect();
            measure_frame_rate(&dts)
        };
        let src = self.src_video.borrow().clone();
        let plan = self.plan.borrow().clone();
        let built = match build_ffmpeg_args(&CommandOptions {
            encoder: if self.host.config.encoder == TranscodeEncoder::Gpu {
                TranscodeEncoder::Gpu
            } else {
                TranscodeEncoder::Cpu
            },
            source: CommandSource {
                codec: src.codec,
                width: f64::from(src.width),
                height: f64::from(src.height),
                fps,
            },
            outputs: slots
                .iter()
                .map(|s| {
                    let pl = s.planned.borrow();
                    CommandVideoOutput {
                        key: pl.key.clone(),
                        height: f64::from(pl.height),
                        bitrate: pl.bitrate as f64,
                        max_frame_rate: pl.max_frame_rate.map(f64::from),
                    }
                })
                .collect(),
            audio: audio_src.as_ref().map(|_| CommandAudio {
                bitrate: plan.audio.bitrate as f64,
            }),
        }) {
            Ok(b) => b,
            Err(e) => js_throw(e.0),
        };
        let mut tracks: Vec<MkvTrack> = Vec::new();
        if !slots.is_empty() {
            tracks.push(MkvTrack::Video(MkvVideoTrack {
                number: 1,
                codec: src.codec,
                codec_private: src.raw.clone(),
                width: src.width,
                height: src.height,
                default_duration_ns: 1e9 / fps,
            }));
        }
        if let Some(a) = &audio_src {
            tracks.push(MkvTrack::Audio(MkvAudioTrack {
                number: 2,
                codec: match a.codec {
                    SourceAudioCodec::Opus => MkvAudioCodec::Opus,
                    SourceAudioCodec::Flac => MkvAudioCodec::Flac,
                    SourceAudioCodec::Ac3 => MkvAudioCodec::Ac3,
                },
                codec_private: if a.raw.is_empty() {
                    None
                } else {
                    Some(a.raw.clone())
                },
                sample_rate: a.sample_rate,
                channels: a.channels,
                pre_skip: a.pre_skip,
            }));
        }
        let run = Rc::new(Run {
            start: p.start.clone(),
            restart: p.restart,
            state: Cell::new(RunState::Running),
            session: RefCell::new(None),
            synthetic: p.synthetic,
            outputs: slots
                .iter()
                .map(|slot| RunOutput {
                    slot: Rc::clone(slot),
                    keyframes: Cell::new(0),
                })
                .collect(),
            video: !slots.is_empty(),
            audio_index: built
                .audio_fd
                .map_or(-1, |fd| i64::from(fd) - i64::from(FIRST_OUTPUT_FD)),
            audio_done: Cell::new(false),
            // A synthetic start is no segment: the segments are the `start`s that follow.
            keys: RefCell::new(if p.synthetic {
                Vec::new()
            } else {
                vec![p.start.key_pts]
            }),
        });
        let handlers: Rc<dyn SessionHandlers> = Rc::new(Handlers {
            inner: self.weak.clone(),
            run: Rc::downgrade(&run),
        });
        let mut outputs: Vec<SessionOutputSpec> = built
            .video_outputs
            .iter()
            .map(|o| SessionOutputSpec {
                kind: FlvReaderKind::Video,
                fd: o.fd,
            })
            .collect();
        if let Some(fd) = built.audio_fd {
            outputs.push(SessionOutputSpec {
                kind: FlvReaderKind::Audio,
                fd,
            });
        }
        let opts = SessionOptions {
            ffmpeg_path: self.host.config.ffmpeg_path.clone(),
            args: built.args.clone(),
            tracks,
            video_track: if slots.is_empty() { None } else { Some(1) },
            audio_track: if audio_src.is_none() { None } else { Some(2) },
            base_ticks: p.start.key_pts as f64,
            outputs,
            max_input_buffer_ms: self.host.config.max_input_buffer_ms,
            stall_timeout_ms: self.host.config.stall_timeout_ms,
            logger: self.host.logger.clone(),
            end_grace_ms: None,
            kill_grace_ms: None,
            env: None,
            mono: Some(Rc::clone(&self.mono)),
        };
        *self.run.borrow_mut() = Some(Rc::clone(&run));
        if p.restart {
            self.need_restart.set(false);
            if let Some(h) = &self.deps.hooks {
                (h.restart)();
            }
        }
        let mut fields: Vec<(&str, Value)> = vec![
            ("msn", json!(p.start.msn)),
            ("restart", json!(p.restart)),
            ("encoder", json!(self.host.config.encoder.as_str())),
            ("sourceFps", json!(fps)),
            (
                "renditions",
                Value::Array(
                    built
                        .video_outputs
                        .iter()
                        .map(|o| {
                            json!({
                                "key": o.key,
                                "width": o.width,
                                "height": o.height,
                                "fps": o.fps,
                                "bitrate": o.encoder_bitrate,
                            })
                        })
                        .collect(),
                ),
            ),
        ];
        if let Some(a) = &audio_src {
            fields.push((
                "audio",
                json!({
                    "source": a.codec.as_str(),
                    "sampleRate": a.sample_rate,
                    "channels": a.channels,
                    "bitrate": plan.audio.bitrate,
                }),
            ));
        }
        self.info("transcoder session start", fields);
        let start = self
            .deps
            .start_session
            .clone()
            .unwrap_or_else(|| Rc::new(default_start_session));
        match start(opts, handlers) {
            Ok(s) => *run.session.borrow_mut() = Some(s),
            Err(e) => {
                self.on_failed(Some(run), "spawn_error", &e, &[]);
                return;
            }
        }
        // A handler may have ended the run during the call (a synchronous failure).
        let session = run.session().expect("just set");
        if run.state.get() == RunState::Dead {
            session.close();
            return;
        }
        // What was collected while measuring, interleaved by time (the audio of the same range follows its video).
        let mut ai = 0;
        for f in &frames {
            while ai < audio.len() && audio[ai].pts_ms * 90.0 <= f.dts as f64 {
                session.write_audio(&audio[ai]);
                ai += 1;
            }
            if run.video {
                session.write_video(f);
            }
        }
        while ai < audio.len() {
            session.write_audio(&audio[ai]);
            ai += 1;
        }
    }

    // ---- session output ----

    fn is_current(&self, run: &Rc<Run>) -> bool {
        self.run
            .borrow()
            .as_ref()
            .is_some_and(|r| Rc::ptr_eq(r, run))
    }

    fn on_output_config(&self, run: &Rc<Run>, i: usize, cfg: VideoConfig) {
        if run.state.get() == RunState::Dead || !self.is_current(run) {
            return;
        }
        let slot = Rc::clone(&run.outputs[i].slot);
        if slot.removed.get() {
            return;
        }
        if slot.held.borrow().is_some() {
            *slot.held.borrow_mut() = Some(cfg);
            return;
        }
        // Checked before the "already applied" return: a configuration applied at a resume whose init never reached the output
        // (the session failed before its first part) is still not the init the follower emitted.
        let changed = run.restart
            && !run.start.discontinuity
            && slot
                .shared
                .last_init
                .borrow()
                .as_ref()
                .is_some_and(|li| *li != cfg.raw);
        if changed {
            // D17: the restarted encoder produced another configuration than the rendition's last init. The session keeps
            // running; this output waits for the next `start`, which becomes a discontinuity for every rendition.
            let from = js_size(&slot.shared.applied.borrow());
            self.warn(
                "transcoder output configuration changed after a restart: the rendition stays in outage until the next discontinuity",
                vec![
                    ("rendition", json!(slot.planned.borrow().key)),
                    ("from", json!(from)),
                    ("to", json!(format!("{}x{}", cfg.width, cfg.height))),
                ],
            );
            *slot.held.borrow_mut() = Some(cfg);
            ok(slot.follower.set_outage(true));
            self.host.scheduler.request_discontinuity();
            return;
        }
        if slot
            .shared
            .applied
            .borrow()
            .as_ref()
            .is_some_and(|a| a.raw == cfg.raw)
        {
            return;
        }
        *slot.shared.applied.borrow_mut() = Some(cfg.clone());
        slot.follower.set_configs(Some(cfg), self.current_aac());
    }

    fn on_output_frame(&self, run: &Rc<Run>, i: usize, f: OutputVideoFrame) {
        if run.state.get() == RunState::Dead || !self.is_current(run) {
            return;
        }
        let o = &run.outputs[i];
        let slot = &o.slot;
        let pts = f.dts + f.cts;
        let tol = KEY_TOLERANCE_TICKS as f64;
        if f.keyframe
            && run
                .keys
                .borrow()
                .iter()
                .any(|k| (*k as f64 - pts).abs() <= tol)
        {
            o.keyframes.set(o.keyframes.get() + 1);
            self.maybe_reset_delay(run);
        }
        if slot.removed.get() || slot.held.borrow().is_some() {
            return;
        }
        if let Some(rk) = slot.resume_key_pts.get() {
            if pts < rk as f64 - tol {
                return;
            }
            slot.resume_key_pts.set(None);
        }
        ok(slot.follower.push_video(VideoSample {
            dts: js_round(f.dts) as i64,
            cts: js_round(f.cts) as i64,
            duration: 0,
            data: f.data,
            keyframe: f.keyframe,
        }));
    }

    /// D16: the delay resets once the session completed a segment (its second matched key frame) on every output, the AAC
    /// output included.
    fn maybe_reset_delay(&self, run: &Run) {
        if run.outputs.iter().all(|x| x.keyframes.get() >= 2)
            && (run.audio_index < 0 || run.audio_done.get())
        {
            self.delay_ms.set(RESTART_DELAY_MS);
        }
    }

    /// The AAC configuration of the session's audio output (D18): the shared audio's configuration.
    fn on_aac_config(&self, run: &Rc<Run>, cfg: AacConfig) {
        if run.state.get() == RunState::Dead || !self.is_current(run) {
            return;
        }
        if self.held_aac.borrow().is_some() {
            *self.held_aac.borrow_mut() = Some(cfg);
            return;
        }
        let prev = self.current_aac();
        if prev.as_ref().is_some_and(|p| p.raw == cfg.raw) {
            if let Some(a) = &self.host.audio {
                (a.config)(cfg); // unchanged; the pipeline still learns that this session's configuration exists
            }
            return;
        }
        if prev.is_some() && run.restart && !run.start.discontinuity && !run.synthetic {
            // D17 for the AAC output: the restarted encoder produced another configuration than the shared audio's last one.
            // The session keeps running; every rendition (the primary too) is in outage, the session's AAC frames are
            // discarded until the next `start`, which becomes a discontinuity for every rendition and applies the new
            // configuration.
            self.warn(
                "transcoder AAC configuration changed after a restart: audio outage until the next discontinuity",
                vec![("connectionId", json!(self.host.connection_id))],
            );
            *self.held_aac.borrow_mut() = Some(cfg);
            ok(self.host.shared_audio.set_outage(true));
            self.host.scheduler.request_discontinuity();
            return;
        }
        // The first configuration, or the start of this session is a discontinuity already (a source change): no further
        // request.
        *self.aac.borrow_mut() = Some(cfg.clone());
        for s in self.live() {
            let applied = s.shared.applied.borrow().clone();
            s.follower.set_configs(applied, Some(cfg.clone()));
        }
        if let Some(a) = &self.host.audio {
            (a.config)(cfg);
        }
    }

    fn on_aac_frame(&self, run: &Rc<Run>, f: OutputAudioFrame) {
        if run.state.get() == RunState::Dead
            || !self.is_current(run)
            || self.held_aac.borrow().is_some()
        {
            return;
        }
        if !run.audio_done.get() {
            let reached = {
                let keys = run.keys.borrow();
                keys.len() >= 2 && f.pts_ms * 90.0 >= keys[1] as f64
            };
            if reached {
                run.audio_done.set(true);
                self.maybe_reset_delay(run);
            }
        }
        if let Some(a) = &self.host.audio {
            ok((a.frame)(AudioFrame {
                pts_ms: f.pts_ms,
                data: f.data,
            }));
        }
    }

    fn on_eof(&self, run: &Rc<Run>, i: usize) {
        // The EOF of an output after `end()` completes its segment; an EOF that is not asked for is followed by a failure.
        if !self.is_current(run)
            || run.state.get() != RunState::Ending
            || i as i64 == run.audio_index
        {
            return;
        }
        let slot = Rc::clone(&run.outputs[i].slot);
        if !slot.removed.get() {
            ok(slot.follower.end_input());
        }
    }

    fn on_done(&self, run: &Rc<Run>) {
        if !self.is_current(run) {
            return;
        }
        run.state.set(RunState::Dead);
        *self.run.borrow_mut() = None;
        self.info(
            "transcoder session stop",
            vec![("reason", json!("ended")), ("msn", json!(run.start.msn))],
        );
        self.try_spawn();
    }

    // ---- failure (D16) ----

    /// `run` None: no session exists (a pending start gave up).
    fn on_failed(&self, run: Option<Rc<Run>>, kind: &str, detail: &str, stderr: &[String]) {
        if !same_run(&run, &self.current_run()) {
            return;
        }
        if run
            .as_ref()
            .is_some_and(|r| r.state.get() == RunState::Dead)
        {
            return;
        }
        if let Some(r) = &run {
            r.state.set(RunState::Dead);
        }
        *self.run.borrow_mut() = None;
        *self.pending.borrow_mut() = None;
        *self.held_aac.borrow_mut() = None;
        let slots: Vec<Rc<Slot>> = self.slots.borrow().clone();
        for s in &slots {
            *s.held.borrow_mut() = None;
            s.resume_key_pts.set(None);
            if !s.removed.get() {
                ok(s.follower.set_outage(true));
            }
        }
        if self.audio_on() {
            ok(self.host.shared_audio.set_outage(true)); // R5.15: every rendition depends on the AAC output and has the gap (D18)
        }
        let delay = self.delay_ms.get();
        self.not_before.set(self.mono_now() + delay);
        self.delay_ms.set(i64::min(
            delay * 2,
            self.host.config.restart_max_delay_ms as i64,
        ));
        self.need_restart.set(true);
        if let Some(h) = &self.deps.hooks {
            (h.failure)();
        }
        self.warn(
            "transcoder session failed",
            vec![
                ("cause", json!(kind)),
                ("detail", json!(detail)),
                ("restartDelayMs", json!(delay)),
                ("stderr", json!(stderr)),
            ],
        );
        let mut stop: Vec<(&str, Value)> = vec![("reason", json!("failed"))];
        if let Some(r) = &run {
            stop.push(("msn", json!(r.start.msn)));
        }
        self.info("transcoder session stop", stop);
        drop(self.deps.probe.request_probe()); // `void requestProbe().catch(() => undefined)`
    }

    fn on_misaligned(&self, idx: usize, m: &Misalignment) {
        // D16: a misalignment of a transcoded rendition is a session failure, not a removal.
        let Some(run) = self.current_run() else {
            return;
        };
        if run.state.get() == RunState::Dead {
            return;
        }
        let slot = self.slots.borrow().get(idx).cloned();
        let Some(slot) = slot else { return };
        if !run.outputs.iter().any(|o| Rc::ptr_eq(&o.slot, &slot)) {
            return;
        }
        let session = run.session();
        let tail = session.as_ref().map_or_else(Vec::new, |s| s.stderr_tail());
        if let Some(s) = &session {
            s.close();
        }
        let seg = match m.msn {
            None => String::new(),
            Some(msn) => format!(
                " (segment {} starts at {})",
                msn,
                m.key_pts
                    .map_or_else(|| "undefined".to_string(), |k| k.to_string())
            ),
        };
        let key = slot.planned.borrow().key.clone();
        self.on_failed(
            Some(run),
            MISALIGNED,
            &format!(
                "rendition {}: {} at dts {} pts {}{}",
                key,
                m.kind.as_str(),
                m.dts,
                m.pts,
                seg
            ),
            &tail,
        );
    }

    // ---- source changes (D19) ----

    fn source_config(&self, video: &VideoConfig, audio: Option<&AacConfig>) {
        if self.closed.get() {
            return;
        }
        let resized = {
            let cur = self.src_video.borrow();
            video.width != cur.width || video.height != cur.height
        };
        *self.src_video.borrow_mut() = video.clone();
        if let Some(a) = audio {
            let differs = self.aac.borrow().as_ref().is_none_or(|c| c.raw != a.raw);
            if differs {
                *self.aac.borrow_mut() = Some(a.clone());
                for s in self.live() {
                    let applied = s.shared.applied.borrow().clone();
                    s.follower.set_configs(applied, Some(a.clone()));
                }
            }
        }
        if !resized {
            return;
        }
        let update = {
            let plan = self.plan.borrow();
            update_plan(
                &plan,
                &PlanSource {
                    width: video.width,
                    height: video.height,
                    video_codec: video.codec,
                    ..plan.source.clone()
                },
            )
        };
        *self.plan.borrow_mut() = update.plan.clone();
        let by_key: HashMap<&str, &PlannedRendition> = update
            .plan
            .renditions
            .iter()
            .map(|r| (r.key.as_str(), r))
            .collect();
        let slots: Vec<Rc<Slot>> = self.slots.borrow().clone();
        for s in &slots {
            if s.removed.get() {
                continue;
            }
            let key = s.planned.borrow().key.clone();
            if let Some(next) = by_key.get(key.as_str()) {
                *s.planned.borrow_mut() = (*next).clone();
                continue;
            }
            s.removed.set(true);
            *s.held.borrow_mut() = None;
            (s.unsubscribe)();
            ok(s.follower.close()); // the store output ends (D12)
            self.host.lease.release_units(1); // D20
            let height = s.planned.borrow().height;
            self.warn(
                "rendition_removed",
                vec![
                    ("rendition", json!(key)),
                    ("height", json!(height)),
                    ("reason", json!("source resolution")),
                    ("source", json!(format!("{}x{}", video.width, video.height))),
                ],
            );
        }
    }

    // ---- close ----

    fn close(&self) {
        if self.closed.get() {
            return;
        }
        self.closed.set(true);
        if let Some(u) = self.unsubscribe.borrow().as_ref() {
            u();
        }
        *self.pending.borrow_mut() = None;
        let run = self.run.borrow_mut().take();
        if let Some(run) = run {
            if run.state.get() != RunState::Dead {
                run.state.set(RunState::Dead);
                if let Some(s) = run.session() {
                    s.close();
                }
                self.info(
                    "transcoder session stop",
                    vec![("reason", json!("closed")), ("msn", json!(run.start.msn))],
                );
            }
        }
        let slots: Vec<Rc<Slot>> = self.slots.borrow().clone();
        for s in &slots {
            if s.removed.get() {
                continue;
            }
            s.removed.set(true);
            (s.unsubscribe)();
            ok(s.follower.close());
        }
    }

    fn info(&self, msg: &str, f: Vec<(&str, Value)>) {
        let mut fields: Vec<(&str, Value)> = vec![("connectionId", json!(self.host.connection_id))];
        fields.extend(f);
        self.host.logger.info(msg, &fields);
    }

    fn warn(&self, msg: &str, f: Vec<(&str, Value)>) {
        let mut fields: Vec<(&str, Value)> = vec![("connectionId", json!(self.host.connection_id))];
        fields.extend(f);
        self.host.logger.warn(msg, &fields);
    }
}

/// The FFmpeg transcoder of one connection.
struct FfmpegTranscoder(Rc<Inner>);

impl Transcoder for FfmpegTranscoder {
    fn close(&self) {
        self.0.close();
    }
    fn push_video(&self, frame: &VideoSample) {
        self.0.push_video(frame);
    }
    fn source_config(&self, video: &VideoConfig, audio: Option<&AacConfig>) {
        self.0.source_config(video, audio);
    }
    fn prestart(&self, frame: &VideoSample) {
        self.0.prestart(frame);
    }
    fn push_audio(&self, frame: &AudioFrame) {
        self.0.push_audio(frame);
    }
    fn source_audio(&self, config: &SourceAudioConfig) {
        self.0.source_audio(config);
    }
}

/// The production factory (P9 design D15-D19), used when `transcode.encoder` is `cpu` or `gpu`.
pub fn create_ffmpeg_transcoder_factory(deps: TranscoderDeps) -> TranscoderFactory {
    Rc::new(move |host: TranscoderHost| {
        if host.add_rendition.is_none() && !host.plan.renditions.is_empty() {
            host.logger.error(
                "transcoder needs a rendition output (none given): no transcoding",
                &[("connectionId", json!(host.connection_id))],
            );
            struct Closed;
            impl Transcoder for Closed {
                fn close(&self) {}
            }
            return Rc::new(Closed) as Rc<dyn Transcoder>;
        }
        Rc::new(FfmpegTranscoder(Inner::new(host, deps.clone()))) as Rc<dyn Transcoder>
    })
}
