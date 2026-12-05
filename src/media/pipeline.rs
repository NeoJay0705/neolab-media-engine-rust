//! Port of `node:src/media/pipeline.ts`: FLV tags -> fMP4 init / parts / segments (design §5, §6.1, §6.4). P9 D7/D8: the
//! segment decisions are the connection's `Scheduler`'s; the primary output is a synchronous `RenditionPipeline` following
//! its commands. Ported in full (M3-T2): multitrack video tracks (P9 D11), source audio other than AAC and transcoded audio
//! (D18), the T2 plan call with the transcoder factory call (D19, D20) and the close order.
//!
//! Ownership (design P1): the state of Node's closure lives in `Inner`, shared as `Rc<Inner>`; every callback that Node hands
//! out (scheduler listeners, the transcoder host's functions, the followers' `onMisaligned`) holds a `Weak<Inner>`. The sink
//! keeps its state in `Cell` / `RefCell` fields; nothing is borrowed across a call into the scheduler, a rendition, the
//! transcoder or the control, because those call back into the sink's shared state (`can_start`, `on_published`,
//! `on_segment_start`, `on_aac_output_*`). A thrown non-`MediaError` (Node: a plain `Error`) is a `SinkError::Internal`; an
//! error that a callback cannot return (a scheduler listener, `onMisaligned`) is kept and returned by the `handle` of the call
//! that was running.
//!
//! Data path (design §4): NAL units and AAC frames are `Bytes` slices of the received message from `parse_*_message` up to
//! the cutter; the part is assembled once in `rendition::RenditionInner::on_part` (`build_part`).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::{Rc, Weak};

use bytes::Bytes;
use serde_json::{Value, json};

use super::aac::AacConfig;
use super::avc::{VideoCodec, VideoConfig};
use super::cutter::{CutterConfig, CutterError};
use super::errors::MediaError;
use super::flv::{
    AudioParseContext, AudioTag, VideoContext, VideoTag, parse_audio_message, parse_video_message,
};
use super::fmp4::{AudioSample, VIDEO_TIMESCALE, VideoSample};
use super::js_round;
use super::rendition::{
    AudioFormat, AudioMode, PipelineOutput, PipelineSegmentStart, RenditionFactory,
    RenditionOptions, RenditionOutput, RenditionPipeline, RenditionRole, RenditionSpec,
    SharedAudio, as_pipeline_output,
};
use super::scheduler::{
    DiscontinuityKind, SEGMENT_TOO_LONG, Scheduler, SchedulerCommand, SchedulerConfig,
    SchedulerFrame,
};
use super::srcaudio::{
    SourceAudioCodec, SourceAudioConfig, same_source_audio, synthesize_opus_head,
};
use super::timeline::{Timeline, TimelineConfig, TimelineKind, TimelineResult, Track};
use crate::config::{HlsConfig, TranscodeConfig, TranscodeEncoder};
use crate::log::{Clock, Logger, system_clock};
use crate::rtmp::sink::{CloseReason, MediaSink, SinkControl, SinkError};
use crate::transcode::plan::{
    AudioCodec, PlanOptions, PlanSource, Size, plan_has_work, plan_transcode, plan_units,
};
use crate::transcode::types::{
    AudioFrame, CreateFollowerOpts, CreatedFollower, LadderEntry, TranscodeLease, Transcoder,
    TranscoderAudioSink, TranscoderFactory, TranscoderHost, TranscoderScheduler, TranscoderSource,
};

pub use super::rendition::{InitInfo, codec_string, measured_frame_rate};

/// P9 D19/D20 T2 (`PipelineDeps.transcode`): absent (bare pipelines in unit tests): no plan, no capacity check, no
/// transcoder. Present: at the first primary keyframe with both configurations the plan is made, the lease is resized to its
/// units (an increase that does not fit closes the connection with `limit_exceeded` / `transcode_capacity`) and, when the
/// plan has work, `factory` is called. With `config.encoder` `none`, non-AAC source audio (Opus, FLAC, AC-3) is a
/// `protocol_error` (R3.18, D18).
pub struct PipelineTranscode {
    pub connection_id: String,
    pub stream_id: String,
    pub config: TranscodeConfig,
    pub ladder: Vec<LadderEntry>,
    pub lease: Rc<TranscodeLease>,
    pub factory: TranscoderFactory,
}

pub struct PipelineDeps {
    pub hls: HlsConfig,
    pub logger: Logger,
    pub output: Rc<dyn PipelineOutput>,
    /// P9 D12: creates the output of an extra rendition of this connection (the store's `ConnectionOutput.addRendition`).
    /// `None` (tests with a bare output): `PipelineSink::add_rendition` fails and multitrack video tracks other than track 0
    /// are not output.
    pub add_rendition: Option<RenditionFactory>,
    /// See [`PipelineTranscode`].
    pub transcode: Option<PipelineTranscode>,
    /// Wall clock in epoch ms (for EXT-X-PROGRAM-DATE-TIME). Default: the system clock.
    pub now: Option<Clock>,
    /// R3.12: a backward step up to this is corrected. Default 100 (config `rtmp.timestampToleranceMs`).
    pub timestamp_tolerance_ms: Option<i64>,
    /// R3.13: a larger step starts a new discontinuity range. Default min(5000, maxSegmentDurationSec * 500).
    pub timestamp_jump_ms: Option<i64>,
}

/// A track removed at a misalignment is already in outage when it is closed, and the `start` it was waiting for has begun a
/// gap segment of no length. A segment is passed on with its first part only, so such a segment never reaches the output
/// (the playlist of the removed rendition would end with a zero-length segment).
pub fn announce_with_first_part(out: Rc<dyn RenditionOutput>) -> Rc<dyn RenditionOutput> {
    Rc::new(AnnounceWithFirstPart {
        out,
        held: RefCell::new(None),
    })
}

struct AnnounceWithFirstPart {
    out: Rc<dyn RenditionOutput>,
    held: RefCell<Option<PipelineSegmentStart>>,
}

impl AnnounceWithFirstPart {
    fn release(&self) {
        let held = self.held.borrow_mut().take();
        if let Some(s) = held {
            self.out.segment_start(s);
        }
    }
}

impl PipelineOutput for AnnounceWithFirstPart {
    fn init(&self, version: u32, bytes: Bytes, info: InitInfo) {
        self.out.init(version, bytes, info);
    }
    fn segment_start(&self, s: PipelineSegmentStart) {
        self.release();
        *self.held.borrow_mut() = Some(s);
    }
    fn part(&self, p: super::rendition::PipelinePart) {
        self.release();
        self.out.part(p);
    }
    fn hint(&self, h: super::cutter::Hint) {
        self.release();
        self.out.hint(h);
    }
    fn segment_end(&self, e: super::rendition::PipelineSegmentEnd) {
        if self.held.borrow_mut().take().is_some() {
            // no part: nothing to end
        } else {
            self.out.segment_end(e);
        }
    }
    fn end(&self) {
        *self.held.borrow_mut() = None;
        self.out.end();
    }
}

impl RenditionOutput for AnnounceWithFirstPart {
    fn id(&self) -> String {
        self.out.id()
    }
}

/// Largest number of frames a track may hold waiting for the primary track.
const MAX_HELD_FRAMES: usize = 1000;

/// A frame of an extra track not yet released to its follower (the primary has not reached its DTS yet). `ext` in ms
/// (unwrapped, without the timeline offset).
struct HeldFrame {
    ext: i64,
    cts: i64,
    keyframe: bool,
    data: Bytes,
}

/// An extra video track (P9 D11): a delayed follower fed from the track's own timeline.
struct TrackState {
    id: u8,
    video: RefCell<Option<VideoConfig>>,
    /// Created at the first scheduler `start` after the configuration.
    follower: RefCell<Option<RenditionPipeline>>,
    unsubscribe: RefCell<Option<Box<dyn Fn()>>>,
    removed: Cell<bool>,
    /// R3.14: the track's own 32-bit timestamp unwrapping.
    last_raw: Cell<Option<u32>>,
    last_ext: Cell<i64>,
    held: RefCell<VecDeque<HeldFrame>>,
}

/// The primary video track's position: its unwrapped timestamp, the timeline offset (out = ext + offset, without the D5
/// shift) and its output DTS. Secondary tracks use the same clock: same 32-bit timeline, the primary's offset.
#[derive(Clone, Copy)]
struct Prim {
    raw: u32,
    ext: i64,
    offset_ms: i64,
    dts_ms: i64,
}

/// What `parse_video_message` / the cutter / the scheduler listener can fail with.
enum PipelineError {
    Media(MediaError),
    Cutter(CutterError),
}

impl From<MediaError> for PipelineError {
    fn from(e: MediaError) -> PipelineError {
        PipelineError::Media(e)
    }
}

impl From<CutterError> for PipelineError {
    fn from(e: CutterError) -> PipelineError {
        PipelineError::Cutter(e)
    }
}

/// The pipeline's sink (`PipelineSink`): the `MediaSink` plus the hook to add renditions.
pub struct PipelineSink {
    inner: Rc<Inner>,
}

/// The state of `createMediaPipeline`'s closure.
struct Inner {
    weak: Weak<Inner>,
    logger: Logger,
    ctl: SinkControl,
    add_rendition: Option<RenditionFactory>,
    transcode: Option<PipelineTranscode>,
    scheduler: Rc<Scheduler>,
    shared_audio: Rc<SharedAudio>,
    primary: RenditionPipeline,
    cutter: CutterConfig,
    timeline: RefCell<Timeline>,
    video: Rc<RefCell<Option<VideoConfig>>>,
    /// The AAC configuration of the shared audio: the source's, or (transcoded audio, D18) the one FFmpeg's AAC output
    /// reported.
    audio: Rc<RefCell<Option<AacConfig>>>,
    /// Non-AAC source audio (D18): the configuration the transcoder's input track needs.
    src_audio: RefCell<Option<SourceAudioConfig>>,
    /// The channel count of the last MultichannelConfig packet (an empty Opus SequenceStart uses it).
    mc_channels: Cell<Option<u32>>,
    /// R3.18: Opus, FLAC and AC-3 are accepted only when they can be transcoded.
    audio_transcode_enabled: bool,
    /// The T2 decision: the source audio is transcoded to AAC (`None` before T2).
    transcode_audio: Cell<Option<bool>>,
    /// Transcoded audio: the source audio configuration changed and the new session's AAC configuration has not arrived yet.
    /// No segment starts meanwhile, so the segment that follows the discontinuity builds its init with the new
    /// configuration (D9).
    aac_await: Rc<Cell<bool>>,
    /// First segment after a jump: drop stale audio (design §3.2).
    drop_stale: Rc<Cell<bool>>,
    /// An error of a scheduler listener or a callback (they have no way to return one).
    listener_error: Rc<RefCell<Option<CutterError>>>,
    /// fail() was called: ignore further input.
    dead: Cell<bool>,
    ended: Cell<bool>,
    /// A timestamp jump happened since the last segment start (post-publish): the next segment drops stale audio.
    after_jump: Cell<bool>,
    segment_start_ms: Cell<i64>,
    active_rate: Cell<u32>,
    active_frame_samples: Cell<u32>,
    audio_next_dts: Cell<Option<i64>>,
    /// T2 ran.
    planned: Cell<bool>,
    transcoder: RefCell<Option<Rc<dyn Transcoder>>>,
    multitrack: Cell<bool>,
    tracks: RefCell<Vec<Rc<TrackState>>>,
    prim: Cell<Option<Prim>>,
    max_held_ms: i64,
}

/// Creates the pipeline of one connection (`createMediaPipeline`).
pub fn create_media_pipeline(deps: PipelineDeps, ctl: SinkControl) -> PipelineSink {
    let PipelineDeps {
        hls,
        logger,
        output,
        add_rendition,
        transcode,
        now,
        timestamp_tolerance_ms,
        timestamp_jump_ms,
    } = deps;
    let now = now.unwrap_or_else(system_clock);
    let part_target_ticks = hls.part_target_ms as i64 * 90;
    let segment_target_ticks = hls.segment_target_ms as i64 * 90;
    let max_segment_ticks = hls.max_segment_duration_sec as i64 * i64::from(VIDEO_TIMESCALE);

    let video: Rc<RefCell<Option<VideoConfig>>> = Rc::new(RefCell::new(None));
    let audio: Rc<RefCell<Option<AacConfig>>> = Rc::new(RefCell::new(None));
    let audio_transcode_enabled = transcode
        .as_ref()
        .is_some_and(|t| t.config.encoder != TranscodeEncoder::None);
    let aac_await = Rc::new(Cell::new(false));
    let scheduler = Rc::new(Scheduler::new(SchedulerConfig {
        part_target_ticks,
        segment_target_ticks,
        max_segment_ticks,
        now: {
            let now = Rc::clone(&now);
            Box::new(move || now())
        },
        can_start: {
            let (video, audio, aac_await) =
                (Rc::clone(&video), Rc::clone(&audio), Rc::clone(&aac_await));
            Box::new(move || {
                video.borrow().is_some() && audio.borrow().is_some() && !aac_await.get()
            })
        },
    }));
    let shared_audio = Rc::new(SharedAudio::new(AudioMode::Source));
    let drop_stale = Rc::new(Cell::new(false));
    let cutter = CutterConfig {
        part_target_ticks,
        segment_target_ticks,
        max_segment_ticks,
    };
    let primary = RenditionPipeline::new(RenditionOptions {
        cfg: cutter,
        logger: logger.clone(),
        output,
        audio: Rc::clone(&shared_audio),
        delayed: false,
        report_disc_before: false,
        on_misaligned: None,
        on_published: {
            let scheduler = Rc::downgrade(&scheduler);
            let ctl = ctl.clone();
            Some(Box::new(move || {
                if let Some(s) = scheduler.upgrade() {
                    s.mark_published();
                }
                ctl.ready();
            }))
        },
        // every segment start clears it; the first one after a jump sets it again after the frame was given to the rendition
        on_segment_start: {
            let drop_stale = Rc::clone(&drop_stale);
            Some(Box::new(move |_msn| drop_stale.set(false)))
        },
    });
    let listener_error: Rc<RefCell<Option<CutterError>>> = Rc::new(RefCell::new(None));
    {
        let primary = primary.clone();
        let listener_error = Rc::clone(&listener_error);
        let _ = scheduler.subscribe(
            Rc::new(move |c| keep_error(&listener_error, primary.command(c.clone()))),
            false,
        );
    }

    let timeline = Timeline::new(TimelineConfig {
        tolerance_ms: timestamp_tolerance_ms.unwrap_or(100),
        jump_ms: timestamp_jump_ms
            .unwrap_or_else(|| 5000.min(hls.max_segment_duration_sec as i64 * 500)),
        range_gap_ms: hls.part_target_ms as i64,
    });

    let inner = Rc::new_cyclic(|weak| Inner {
        weak: weak.clone(),
        logger,
        ctl,
        add_rendition,
        transcode,
        scheduler,
        shared_audio,
        primary,
        cutter,
        timeline: RefCell::new(timeline),
        video,
        audio,
        src_audio: RefCell::new(None),
        mc_channels: Cell::new(None),
        audio_transcode_enabled,
        transcode_audio: Cell::new(None),
        aac_await,
        drop_stale,
        listener_error,
        dead: Cell::new(false),
        ended: Cell::new(false),
        after_jump: Cell::new(false),
        segment_start_ms: Cell::new(0),
        active_rate: Cell::new(0),
        active_frame_samples: Cell::new(1024),
        audio_next_dts: Cell::new(None),
        planned: Cell::new(false),
        transcoder: RefCell::new(None),
        multitrack: Cell::new(false),
        tracks: RefCell::new(Vec::new()),
        prim: Cell::new(None),
        max_held_ms: hls.max_segment_duration_sec as i64 * 1000,
    });

    // A track starts at the first `start` after its configuration (the primary's listener is registered first).
    {
        let weak = inner.weak.clone();
        let _ = inner.scheduler.subscribe(
            Rc::new(move |c| {
                let SchedulerCommand::Start { .. } = c else {
                    return;
                };
                let Some(this) = weak.upgrade() else { return };
                if this.add_rendition.is_none() {
                    return;
                }
                for st in this.tracks_snapshot() {
                    if !st.removed.get()
                        && st.follower.borrow().is_none()
                        && st.video.borrow().is_some()
                    {
                        let r = this.create_follower(&st, c);
                        keep_error(&this.listener_error, r);
                    }
                }
            }),
            false,
        );
    }

    PipelineSink { inner }
}

/// Keeps the first error of a callback that cannot return one.
fn keep_error(slot: &RefCell<Option<CutterError>>, r: Result<(), CutterError>) {
    if let Err(e) = r {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(e);
        }
    }
}

/// `e instanceof Error ? e.message : String(e)` for a caught panic payload.
fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

impl PipelineSink {
    /// True once the input sent a Multitrack video packet (E-RTMP, P9 D11, R3.19): the encoder sends its own ABR ladder, so
    /// the hook transcode ladder is not used (R5.9). For the transcoding task to read.
    pub fn is_multitrack(&self) -> bool {
        self.inner.multitrack.get()
    }

    /// Adds a rendition to the connection's output (`PipelineSink.addRendition`); fails without a factory.
    pub fn add_rendition(&self, spec: RenditionSpec) -> Result<Rc<dyn RenditionOutput>, SinkError> {
        match &self.inner.add_rendition {
            Some(f) => Ok(f(spec)),
            None => Err(SinkError::Internal(
                "this pipeline has no rendition factory".to_string(),
            )),
        }
    }
}

impl Inner {
    fn tracks_snapshot(&self) -> Vec<Rc<TrackState>> {
        self.tracks.borrow().clone()
    }

    fn transcoder(&self) -> Option<Rc<dyn Transcoder>> {
        self.transcoder.borrow().clone()
    }

    fn fail(&self, detail: &str) {
        if self.dead.get() {
            return;
        }
        self.dead.set(true);
        self.logger
            .warn("media_pipeline_fail", &[("detail", json!(detail))]);
        self.ctl.fail(detail);
    }

    /// A differing config arrived (design §5.4): before the first part the open segment is discarded, after it closed and the
    /// next keyframe starts a new one.
    fn on_config_changed(&self) {
        let (video, audio) = (self.video.borrow().clone(), self.audio.borrow().clone());
        self.primary.set_configs(video.clone(), audio.clone());
        for st in self.tracks_snapshot() {
            let follower = st.follower.borrow().clone();
            if let Some(f) = follower {
                f.set_configs(st.video.borrow().clone(), audio.clone());
            }
        }
        let transcode_audio = self.transcode_audio.get() == Some(true);
        if let (Some(tr), Some(v)) = (self.transcoder(), &video) {
            if audio.is_some() || transcode_audio {
                // before the discontinuity's `end`
                tr.source_config(
                    v,
                    if transcode_audio {
                        None
                    } else {
                        audio.as_ref()
                    },
                );
            }
        }
        self.scheduler
            .source_discontinuity(DiscontinuityKind::Config);
    }

    /// The timeline reported a jump (R3.13, D8).
    fn on_jump(&self) {
        if self.scheduler.published() {
            self.after_jump.set(true);
        }
        self.scheduler.source_discontinuity(DiscontinuityKind::Jump);
    }

    fn handle(&self, f: impl FnOnce() -> Result<(), PipelineError>) -> Result<(), SinkError> {
        let r = f();
        let pending = self.listener_error.borrow_mut().take();
        match r {
            Ok(()) => {}
            Err(PipelineError::Media(e)) => self.fail(&e.detail),
            Err(PipelineError::Cutter(e)) => return Err(SinkError::Internal(e.message)),
        }
        match pending {
            Some(e) => Err(SinkError::Internal(e.message)),
            None => Ok(()),
        }
    }

    // ---- T2: plan, capacity, transcoder (P9 D19, D20) ----

    /// Runs once at the first primary keyframe (the point where the first segment would start). False: the connection is being
    /// closed.
    fn run_t2(&self, t: &PipelineTranscode, v: &VideoConfig, a: Option<&AacConfig>) -> bool {
        self.planned.set(true);
        let src_audio = self.src_audio.borrow().clone();
        let source = PlanSource {
            width: v.width,
            height: v.height,
            video_codec: v.codec,
            audio_codec: match src_audio.as_ref().map(|s| s.codec) {
                None => AudioCodec::Aac,
                Some(SourceAudioCodec::Opus) => AudioCodec::Opus,
                Some(SourceAudioCodec::Flac) => AudioCodec::Flac,
                Some(SourceAudioCodec::Ac3) => AudioCodec::Ac3,
            },
            multitrack: self.multitrack.get(),
            h264_tracks: self
                .tracks_snapshot()
                .iter()
                .filter_map(|st| {
                    let video = st.video.borrow();
                    match &*video {
                        Some(sv) if !st.removed.get() && sv.codec == VideoCodec::Avc1 => {
                            Some(Size {
                                width: sv.width,
                                height: sv.height,
                            })
                        }
                        _ => None,
                    }
                })
                .collect(),
        };
        let plan = plan_transcode(
            &t.ladder,
            &source,
            &PlanOptions {
                compat_bitrate_kbps: t.config.compat_bitrate_kbps,
                audio_bitrate_kbps: t.config.audio_bitrate_kbps,
            },
        );
        let units = plan_units(&plan);
        if !t.lease.resize(units) {
            self.dead.set(true); // no more input is processed; the close below ends the pipeline
            self.logger.warn(
                "transcode capacity exceeded at T2",
                &[("need", json!(units)), ("held", json!(t.lease.units()))],
            );
            self.ctl.limit_exceeded("transcode_capacity");
            return false;
        }
        let transcode_audio = plan.audio.transcode;
        self.transcode_audio.set(Some(transcode_audio));
        if transcode_audio {
            self.shared_audio.mode.set(AudioMode::Transcoded); // before the first segment: the AAC configuration comes from FFmpeg
        }
        if !plan_has_work(&plan) {
            return true;
        }
        let audio_source = if src_audio.is_none() || !transcode_audio {
            None
        } else {
            src_audio
        };
        let host = TranscoderHost {
            connection_id: t.connection_id.clone(),
            stream_id: t.stream_id.clone(),
            logger: self.logger.clone(),
            config: t.config.clone(),
            plan,
            source: TranscoderSource {
                video: v.clone(),
                audio: a.cloned(),
                audio_source,
            },
            audio: Some(TranscoderAudioSink {
                config: {
                    let weak = self.weak.clone();
                    Rc::new(move |cfg| {
                        if let Some(this) = weak.upgrade() {
                            this.on_aac_output_config(cfg);
                        }
                    })
                },
                frame: {
                    let weak = self.weak.clone();
                    Rc::new(move |f| match weak.upgrade() {
                        Some(this) => this.on_aac_output_frame(f),
                        None => Ok(()),
                    })
                },
            }),
            lease: Rc::clone(&t.lease),
            add_rendition: self.add_rendition.clone(),
            scheduler: TranscoderScheduler::new(Rc::downgrade(&self.scheduler)),
            shared_audio: Rc::clone(&self.shared_audio),
            create_follower: {
                let weak = self.weak.clone();
                Rc::new(move |o: CreateFollowerOpts| {
                    let this = weak
                        .upgrade()
                        .expect("createFollower is called while the pipeline lives");
                    this.create_host_follower(o)
                })
            },
            cutter: self.cutter,
        };
        let tr = (t.factory)(host);
        *self.transcoder.borrow_mut() = Some(tr);
        true
    }

    /// `host.createFollower`: a delayed follower with the connection's cutter configuration and shared audio, subscribed to
    /// the scheduler.
    fn create_host_follower(&self, o: CreateFollowerOpts) -> CreatedFollower {
        let follower = RenditionPipeline::new(RenditionOptions {
            cfg: self.cutter,
            logger: self.logger.clone(),
            output: o.output,
            audio: Rc::clone(&self.shared_audio),
            delayed: true,
            report_disc_before: true,
            on_misaligned: o.on_misaligned,
            on_published: None,
            on_segment_start: None,
        });
        let listener_error = Rc::clone(&self.listener_error);
        let f = follower.clone();
        let unsubscribe = self.scheduler.subscribe(
            Rc::new(move |c| keep_error(&listener_error, f.command(c.clone()))),
            false,
        );
        CreatedFollower {
            follower,
            unsubscribe,
        }
    }

    // ---- extra video tracks (P9 D11) ----

    fn remove_track(
        &self,
        st: &TrackState,
        reason: &str,
        extra: Vec<(&str, Value)>,
    ) -> Result<(), CutterError> {
        if st.removed.get() {
            return Ok(());
        }
        st.removed.set(true);
        st.held.borrow_mut().clear();
        let unsubscribe = st.unsubscribe.borrow_mut().take();
        if let Some(u) = unsubscribe {
            u();
        }
        let mut fields: Vec<(&str, Value)> =
            vec![("track", json!(st.id)), ("reason", json!(reason))];
        fields.extend(extra);
        self.logger.warn("track_removed", &fields);
        let follower = st.follower.borrow().clone();
        match follower {
            Some(f) => f.close(), // the rendition ends: the store removes it
            None => Ok(()),
        }
    }

    fn create_follower(
        &self,
        st: &Rc<TrackState>,
        start: &SchedulerCommand,
    ) -> Result<(), CutterError> {
        let factory = self
            .add_rendition
            .as_ref()
            .expect("tracks start only with a rendition factory");
        let output = announce_with_first_part(factory(RenditionSpec {
            role: RenditionRole::Track,
            track: Some(u32::from(st.id)),
            target_bitrate: None,
        }));
        let follower = RenditionPipeline::new(RenditionOptions {
            cfg: self.cutter,
            logger: self.logger.clone(),
            output: as_pipeline_output(output),
            audio: Rc::clone(&self.shared_audio),
            delayed: true,
            report_disc_before: true,
            on_misaligned: {
                let weak = self.weak.clone();
                let st = Rc::downgrade(st);
                Some(Box::new(move |m| {
                    let (Some(this), Some(st)) = (weak.upgrade(), st.upgrade()) else {
                        return;
                    };
                    let mut extra: Vec<(&str, Value)> = Vec::new();
                    if let Some(msn) = m.msn {
                        extra.push(("msn", json!(msn)));
                    }
                    extra.push(("dts", json!(m.dts)));
                    extra.push(("pts", json!(m.pts)));
                    let r = this.remove_track(&st, m.kind.as_str(), extra);
                    keep_error(&this.listener_error, r);
                }))
            },
            on_published: None,
            on_segment_start: None,
        });
        follower.set_configs(st.video.borrow().clone(), self.audio.borrow().clone());
        *st.follower.borrow_mut() = Some(follower.clone());
        let listener_error = Rc::clone(&self.listener_error);
        let f = follower.clone();
        *st.unsubscribe.borrow_mut() = Some(self.scheduler.subscribe(
            Rc::new(move |c| keep_error(&listener_error, f.command(c.clone()))),
            false,
        ));
        follower.command(start.clone()) // the listener list was copied before this command went out
    }

    /// Releases the track's frames the primary has reached (DTS <= the primary's); without a follower they are dropped (the
    /// next `start` is awaited).
    fn drain_track(&self, st: &TrackState) -> Result<(), CutterError> {
        let Some(prim) = self.prim.get() else {
            return Ok(());
        };
        while !st.removed.get() {
            let f = {
                let mut held = st.held.borrow_mut();
                match held.front() {
                    Some(f) if f.ext + prim.offset_ms <= prim.dts_ms => held.pop_front(),
                    _ => None,
                }
            };
            let Some(f) = f else { break };
            let follower = st.follower.borrow().clone();
            if let Some(follower) = follower {
                follower.push_video(VideoSample {
                    dts: (f.ext + prim.offset_ms) * 90,
                    cts: f.cts * 90,
                    duration: 0,
                    data: f.data,
                    keyframe: f.keyframe,
                })?;
            }
        }
        Ok(())
    }

    fn on_secondary_tag(&self, st: &TrackState, ts: u32, tag: VideoTag) -> Result<(), CutterError> {
        if st.removed.get() {
            return Ok(());
        }
        match tag {
            VideoTag::Ignore => Ok(()),
            VideoTag::Config { config } => {
                {
                    let video = st.video.borrow();
                    if let Some(v) = &*video {
                        if v.codec == config.codec && v.raw == config.raw {
                            return Ok(());
                        }
                    }
                }
                *st.video.borrow_mut() = Some(config);
                let follower = st.follower.borrow().clone();
                if let Some(f) = follower {
                    f.set_configs(st.video.borrow().clone(), self.audio.borrow().clone());
                }
                Ok(())
            }
            VideoTag::Frame {
                keyframe,
                cts,
                data,
            } => {
                if st.video.borrow().is_none() {
                    return Ok(()); // before the first configuration
                }
                // R3.14: own unwrapping; a track's first timestamp is placed next to the primary's
                let step = |from: u32| i64::from(ts.wrapping_sub(from) as i32);
                let ext = match st.last_raw.get() {
                    None => match self.prim.get() {
                        None => i64::from(ts),
                        Some(p) => p.ext + step(p.raw),
                    },
                    Some(last) => st.last_ext.get() + step(last),
                };
                st.last_raw.set(Some(ts));
                st.last_ext.set(ext);
                let backlog = {
                    let mut held = st.held.borrow_mut();
                    held.push_back(HeldFrame {
                        ext,
                        cts: i64::from(cts),
                        keyframe,
                        data,
                    });
                    held.len() > MAX_HELD_FRAMES
                        || ext - held.front().expect("just pushed").ext > self.max_held_ms
                };
                if backlog {
                    return self.remove_track(st, "backlog", Vec::new());
                }
                self.drain_track(st)
            }
        }
    }

    // ---- video ----

    fn on_video_tag(&self, ts: u32, payload: &Bytes) -> Result<(), PipelineError> {
        let ctx = self.video.borrow().as_ref().map(VideoContext::from);
        let msg = parse_video_message(
            payload,
            Some(&|id| {
                if id == 0 {
                    ctx
                } else {
                    self.tracks
                        .borrow()
                        .iter()
                        .find(|t| t.id == id)
                        .and_then(|t| t.video.borrow().as_ref().map(VideoContext::from))
                }
            }),
        )?;
        if msg.multitrack {
            self.multitrack.set(true);
        }
        for r in msg.tracks {
            if r.track_id == 0 {
                self.on_primary_tag(ts, r.result?)?;
                continue;
            }
            let existing = self
                .tracks
                .borrow()
                .iter()
                .find(|t| t.id == r.track_id)
                .cloned();
            let st = match existing {
                Some(st) => st,
                None => {
                    let st = Rc::new(TrackState {
                        id: r.track_id,
                        video: RefCell::new(None),
                        follower: RefCell::new(None),
                        unsubscribe: RefCell::new(None),
                        removed: Cell::new(false),
                        last_raw: Cell::new(None),
                        last_ext: Cell::new(0),
                        held: RefCell::new(VecDeque::new()),
                    });
                    self.tracks.borrow_mut().push(Rc::clone(&st));
                    st
                }
            };
            match r.result {
                // one bad track must not end the stream (D11)
                Err(e) => self.remove_track(&st, &e.detail, Vec::new())?,
                Ok(tag) => self.on_secondary_tag(&st, ts, tag)?,
            }
        }
        Ok(())
    }

    fn on_primary_tag(&self, ts: u32, tag: VideoTag) -> Result<(), PipelineError> {
        match tag {
            VideoTag::Ignore => Ok(()), // config and ignored tags never reach the timeline (R3.11)
            VideoTag::Config { config } => {
                let changed = {
                    let video = self.video.borrow();
                    match &*video {
                        Some(v) => v.codec != config.codec || v.raw != config.raw,
                        None => true,
                    }
                };
                if !changed {
                    return Ok(());
                }
                *self.video.borrow_mut() = Some(config);
                self.on_config_changed();
                Ok(())
            }
            VideoTag::Frame {
                keyframe,
                cts,
                data,
            } => {
                let t = self.timeline.borrow_mut().map(Track::Video, ts);
                let ext = match self.prim.get() {
                    None => i64::from(ts),
                    Some(p) => p.ext + i64::from(ts.wrapping_sub(p.raw) as i32), // the timeline's own unwrapping, repeated
                };
                self.prim.set(Some(Prim {
                    raw: ts,
                    ext,
                    offset_ms: t.out_ms - t.shift_ms - ext,
                    dts_ms: t.out_ms,
                }));
                self.on_primary_frame(t, keyframe, i64::from(cts), data)?;
                for st in self.tracks_snapshot() {
                    self.drain_track(&st)?;
                }
                Ok(())
            }
        }
    }

    fn on_primary_frame(
        &self,
        t: TimelineResult,
        keyframe: bool,
        cts: i64,
        data: Bytes,
    ) -> Result<(), PipelineError> {
        if t.kind == TimelineKind::Jump {
            self.on_jump();
        }
        if let Some(tr) = &self.transcode {
            if !self.planned.get() && keyframe && !self.scheduler.open() {
                let video = self.video.borrow().clone();
                let audio = self.audio.borrow().clone();
                let has_src_audio = self.src_audio.borrow().is_some();
                if let Some(v) = video {
                    if (audio.is_some() || has_src_audio) && !self.run_t2(tr, &v, audio.as_ref()) {
                        return Ok(());
                    }
                }
            }
        }
        let sample = VideoSample {
            dts: t.out_ms * 90,
            cts: (cts - t.shift_ms) * 90,
            duration: 0,
            data,
            keyframe,
        };
        let was_open = self.scheduler.open();
        if self.scheduler.frame(SchedulerFrame {
            dts: sample.dts,
            pts: sample.dts + sample.cts,
            keyframe: sample.keyframe,
        }) == Some(SEGMENT_TOO_LONG)
        {
            self.fail("segment_too_long");
            return Ok(());
        }
        if !self.scheduler.open() {
            // No segment: before the first keyframe with both configs, or pending a discontinuity. Transcoded audio: the AAC
            // configuration does not exist yet and no segment can start (D9), so the session starts at a keyframe without a
            // `start`.
            if self.transcode_audio.get() == Some(true)
                && (self.audio.borrow().is_none() || self.aac_await.get())
                && self.video.borrow().is_some()
                && self.src_audio.borrow().is_some()
            {
                if let Some(tr) = self.transcoder() {
                    if keyframe {
                        tr.prestart(&sample);
                    } else {
                        tr.push_video(&sample);
                    }
                }
            }
            return Ok(());
        }
        if let Some(tr) = self.transcoder() {
            tr.push_video(&sample); // after the segment's `start` command, which the scheduler emitted above
        }
        if !was_open {
            // The scheduler started a segment (stream start §5.5, or after a discontinuity §5.4, R3.13).
            // The audio clock only restarts when its tick unit changed; otherwise it continues from the last flushed frame.
            let (rate, frame_samples) = {
                let a = self.audio.borrow();
                let a = a
                    .as_ref()
                    .expect("a segment starts only with both configurations");
                (a.sample_rate, a.samples_per_frame)
            };
            if rate != self.active_rate.get() {
                self.audio_next_dts.set(None);
            }
            self.active_rate.set(rate);
            self.active_frame_samples.set(frame_samples);
            self.shared_audio.format.set(AudioFormat {
                rate,
                frame_samples,
            });
            self.segment_start_ms.set(t.out_ms);
            let jumped = self.after_jump.replace(false);
            self.primary.push_video(sample)?;
            self.drop_stale.set(jumped); // after the segment start cleared it
            return Ok(());
        }
        self.primary.push_video(sample)?;
        Ok(())
    }

    // ---- audio ----

    fn on_audio_tag(&self, ts: u32, payload: &Bytes) -> Result<(), PipelineError> {
        // Only audio track 0 is used; other tracks are ignored, errors in their packets included (R3.19).
        let msg = parse_audio_message(
            payload,
            Some(&AudioParseContext {
                channel_count: self.mc_channels.get(),
            }),
        )?;
        for r in msg.tracks {
            if r.track_id != 0 {
                continue;
            }
            self.on_primary_audio(ts, r.result?)?;
        }
        Ok(())
    }

    /// A source audio configuration (Opus / FLAC SequenceStart, AC-3 first frame): transcoded to AAC (D18).
    fn on_source_audio(&self, cfg: SourceAudioConfig) -> Result<(), PipelineError> {
        if !self.audio_transcode_enabled {
            return Err(MediaError::new("unsupported_audio_codec").into()); // transcode.encoder none (R3.18)
        }
        if self.transcode_audio.get() == Some(false) {
            return Err(MediaError::new("audio_codec_change").into()); // the plan (T2) kept the AAC source audio
        }
        if same_source_audio(self.src_audio.borrow().as_ref(), &cfg) {
            return Ok(());
        }
        *self.src_audio.borrow_mut() = Some(cfg.clone());
        if self.transcode_audio.get().is_none() {
            *self.audio.borrow_mut() = None; // an AAC configuration seen before: the source audio is not AAC after all
            self.primary.set_configs(self.video.borrow().clone(), None);
            return Ok(());
        }
        let transcoder = self.transcoder();
        if let Some(tr) = &transcoder {
            tr.source_audio(&cfg);
            self.aac_await.set(true); // the session that follows starts at the next keyframe (prestart) and reports its AAC configuration
        }
        self.scheduler
            .source_discontinuity(DiscontinuityKind::Config);
        Ok(())
    }

    fn on_primary_audio(&self, ts: u32, tag: AudioTag) -> Result<(), PipelineError> {
        match tag {
            AudioTag::Config { config } => {
                if self.transcode_audio.get() == Some(true) {
                    return Err(MediaError::new("audio_codec_change").into()); // AAC after the plan transcodes the audio
                }
                *self.src_audio.borrow_mut() = None;
                let same = self
                    .audio
                    .borrow()
                    .as_ref()
                    .is_some_and(|a| a.raw == config.raw);
                if !same {
                    *self.audio.borrow_mut() = Some(config);
                    self.on_config_changed();
                }
                Ok(())
            }
            AudioTag::SourceConfig { config } => self.on_source_audio(config),
            AudioTag::Ignore {
                channel_count,
                source,
            } => {
                // enhanced SequenceEnd / MultichannelConfig: never reaches the timeline
                if source.is_some() && !self.audio_transcode_enabled {
                    return Err(MediaError::new("unsupported_audio_codec").into()); // transcode.encoder none
                }
                if let Some(n) = channel_count {
                    self.mc_channels.set(Some(n));
                    let resynthesize = self
                        .src_audio
                        .borrow()
                        .as_ref()
                        .is_some_and(|s| s.synthesized && s.channels != n);
                    if resynthesize {
                        self.on_source_audio(synthesize_opus_head(n)?)?; // n > 2: protocol_error
                    }
                }
                Ok(())
            }
            AudioTag::Frame { data, source } => {
                if let Some(source) = source {
                    if !self.audio_transcode_enabled {
                        return Err(MediaError::new("unsupported_audio_codec").into()); // transcode.encoder none (R3.18)
                    }
                    if let Some(cfg) = source.config {
                        self.on_source_audio(cfg)?;
                    } else {
                        match self.src_audio.borrow().as_ref() {
                            None => return Ok(()), // before the SequenceStart
                            Some(s) if s.codec != source.codec => {
                                return Err(MediaError::new("malformed_tag").into()); // codec switch without a SequenceStart
                            }
                            Some(_) => {}
                        }
                    }
                    let t = self.timeline.borrow_mut().map(Track::Audio, ts);
                    if t.kind == TimelineKind::Jump {
                        self.on_jump();
                    }
                    if let Some(tr) = self.transcoder() {
                        tr.push_audio(&AudioFrame {
                            pts_ms: t.out_ms,
                            data,
                        }); // the transcoder drops it while no session can take it
                    }
                    return Ok(());
                }
                if self.transcode_audio.get() == Some(true) {
                    return Err(MediaError::new("audio_codec_change").into());
                }
                let t = self.timeline.borrow_mut().map(Track::Audio, ts);
                if t.kind == TimelineKind::Jump {
                    self.on_jump();
                }
                if !self.scheduler.open() {
                    return Ok(()); // before the first segment, or pending
                }
                if self.drop_stale.get() {
                    // Frames of the old clock (and new-clock frames they would push late) in the first segment after a jump.
                    let rate = f64::from(self.active_rate.get());
                    let frame_samples = f64::from(self.active_frame_samples.get());
                    let frame_ms = (frame_samples * 1000.0) / rate;
                    let unclamped_ms = (t.out_ms - t.shift_ms) as f64;
                    if unclamped_ms < self.segment_start_ms.get() as f64 - frame_ms {
                        return Ok(());
                    }
                    if let Some(next) = self.audio_next_dts.get() {
                        if (unclamped_ms * rate) / 1000.0 + frame_samples < next as f64 {
                            return Ok(());
                        }
                    }
                }
                self.push_audio_frame(t.out_ms, data)?;
                Ok(())
            }
        }
    }

    /// One AAC access unit at `out_ms` of the output timeline into the shared audio, keeping the audio clock continuous.
    fn push_audio_frame(&self, out_ms: i64, data: Bytes) -> Result<(), CutterError> {
        let frame_samples = i64::from(self.active_frame_samples.get());
        let ts_ticks =
            js_round((out_ms as f64 * f64::from(self.active_rate.get())) / 1000.0) as i64;
        let mut dts = self.audio_next_dts.get().unwrap_or(ts_ticks);
        // RTMP clock ran ahead by more than one frame: move forward, never backward.
        if let Some(next) = self.audio_next_dts.get() {
            if ts_ticks - next > frame_samples {
                dts = ts_ticks;
            }
        }
        self.audio_next_dts.set(Some(dts + frame_samples));
        self.shared_audio.push(AudioSample {
            dts,
            duration: frame_samples,
            data,
        })
    }

    // ---- transcoded audio (D18): what the transcoder's AAC output delivers ----

    /// FFmpeg's AAC configuration: segments may start from now on (the scheduler's `canStart`).
    fn on_aac_output_config(&self, cfg: AacConfig) {
        self.aac_await.set(false);
        if self.dead.get()
            || self.ended.get()
            || self
                .audio
                .borrow()
                .as_ref()
                .is_some_and(|a| a.raw == cfg.raw)
        {
            return;
        }
        self.active_rate.set(cfg.sample_rate);
        self.active_frame_samples.set(cfg.samples_per_frame);
        self.audio_next_dts.set(None);
        self.shared_audio.format.set(AudioFormat {
            rate: cfg.sample_rate,
            frame_samples: cfg.samples_per_frame,
        });
        self.shared_audio.configured.set(true);
        *self.audio.borrow_mut() = Some(cfg);
        let (video, audio) = (self.video.borrow().clone(), self.audio.borrow().clone());
        self.primary.set_configs(video, audio.clone());
        for st in self.tracks_snapshot() {
            let follower = st.follower.borrow().clone();
            if let Some(f) = follower {
                f.set_configs(st.video.borrow().clone(), audio.clone());
            }
        }
    }

    /// An AAC access unit of the transcoder's output; `pts_ms` is on the output timeline (the session base added back).
    fn on_aac_output_frame(&self, f: AudioFrame) -> Result<(), CutterError> {
        if self.dead.get() || self.ended.get() || self.audio.borrow().is_none() {
            return Ok(());
        }
        self.push_audio_frame(f.pts_ms, f.data)
    }

    fn on_video(&self, ts: u32, payload: Bytes) -> Result<(), SinkError> {
        if self.dead.get() || self.ended.get() {
            return Ok(());
        }
        self.handle(|| self.on_video_tag(ts, &payload))
    }

    fn on_audio(&self, ts: u32, payload: Bytes) -> Result<(), SinkError> {
        if self.dead.get() || self.ended.get() {
            return Ok(());
        }
        self.handle(|| self.on_audio_tag(ts, &payload))
    }

    fn close(&self) {
        if self.ended.get() {
            return;
        }
        self.ended.set(true);
        let log_close_error = |e: CutterError| {
            self.logger.error(
                "media pipeline close failed",
                &[("error", json!(e.message))],
            );
        };
        self.scheduler.close(); // the primary completes (ready) or discards (not ready) the open segment
        // The tracks complete their segments while the connection's output is live, then the primary's end() ends it all.
        let tracks = self.tracks_snapshot();
        for st in &tracks {
            st.held.borrow_mut().clear();
            let follower = st.follower.borrow().clone();
            if let Some(f) = follower {
                if let Err(e) = f.end_input() {
                    log_close_error(e);
                }
            }
        }
        if let Err(e) = self.primary.close() {
            log_close_error(e);
        }
        for st in &tracks {
            let follower = st.follower.borrow().clone();
            if let Some(f) = follower {
                if let Err(e) = f.close() {
                    log_close_error(e);
                }
            }
        }
        if let Some(tr) = self.transcoder() {
            if let Err(p) = catch_unwind(AssertUnwindSafe(|| tr.close())) {
                self.logger.error(
                    "transcoder close failed",
                    &[("error", json!(panic_message(&*p)))],
                );
            }
        }
        let pending = self.listener_error.borrow_mut().take();
        if let Some(e) = pending {
            log_close_error(e);
        }
    }
}

impl MediaSink for PipelineSink {
    fn on_video(&self, ts: u32, payload: Bytes) -> Result<(), SinkError> {
        self.inner.on_video(ts, payload)
    }

    fn on_audio(&self, ts: u32, payload: Bytes) -> Result<(), SinkError> {
        self.inner.on_audio(ts, payload)
    }

    fn close(&self, _reason: CloseReason) {
        self.inner.close();
    }
}
