//! Port of `node:src/media/pipeline.ts`: FLV tags -> fMP4 init / parts / segments (design §5, §6.1, §6.4). P9 D7/D8: the
//! segment decisions are the connection's `Scheduler`'s; the primary output is a synchronous `RenditionPipeline` following
//! its commands.
//!
//! M1 scope (design §5): H.264 + AAC (M3-T1: `flv` parses E-RTMP; single-track enhanced video and enhanced `mp4a` flow through
//! here because the pipeline is codec-agnostic). Every path that exists only for multitrack video, non-AAC source audio
//! (`srcaudio`) or a running transcoder is cut and marked `// M3:` (M3-T2 for the tag variants `flv` now produces) with the Node
//! lines it replaces. The T2 plan call is ported in full;
//! where a plan has work, M1 behaves as Node does with `transcode.encoder: none` (the placeholder transcoder factory of
//! `node:src/transcode/index.ts:19-26`: it logs and produces nothing).
//!
//! Ownership (design P1): the sink takes `&self` and keeps its state in `Cell` / `RefCell` fields; nothing is borrowed
//! across a call into the scheduler, a rendition or the control, because those call back into the sink's shared state
//! (`can_start`, `on_published`, `on_segment_start`). A thrown non-`MediaError` (Node: a plain `Error`) is a
//! `SinkError::Internal`.
//!
//! Data path (design §4): NAL units and AAC frames are `Bytes` slices of the received message from `parse_*_message` up to
//! the cutter; the part is assembled once in `rendition::RenditionInner::on_part` (`build_part`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use bytes::Bytes;
use serde_json::json;

use super::aac::AacConfig;
use super::avc::VideoConfig;
use super::cutter::{CutterConfig, CutterError};
use super::errors::MediaError;
use super::flv::{
    AudioParseContext, AudioTag, VideoContext, VideoTag, parse_audio_message, parse_video_message,
};
use super::fmp4::{AudioSample, VIDEO_TIMESCALE, VideoSample};
use super::js_round;
use super::rendition::{
    AudioFormat, AudioMode, PipelineOutput, PipelineSegmentStart, RenditionFactory,
    RenditionOptions, RenditionOutput, RenditionPipeline, RenditionSpec, SharedAudio,
};
use super::scheduler::{
    DiscontinuityKind, SEGMENT_TOO_LONG, Scheduler, SchedulerConfig, SchedulerFrame,
};
use super::timeline::{Timeline, TimelineConfig, TimelineKind, TimelineResult, Track};
use crate::config::{HlsConfig, TranscodeConfig};
use crate::log::{Clock, Logger, system_clock};
use crate::rtmp::sink::{CloseReason, MediaSink, SinkControl, SinkError};
use crate::transcode::plan::{
    AudioCodec, PlanOptions, PlanSource, RenditionRole as PlannedRole, plan_has_work,
    plan_transcode, plan_units,
};
use crate::transcode::types::{LadderEntry, TranscodeLease};

pub use super::rendition::{InitInfo, codec_string, measured_frame_rate};

// M3: pipeline.ts:10,15 import `srcaudio` (`sameSourceAudio`, `synthesizeOpusHead`, `SourceAudioConfig`), `Transcoder` and
// `TranscoderFactory`; `RenditionFactory` / `RenditionOutput` (pipeline.ts:2) come from `rendition`.

/// P9 D19/D20 T2 (`PipelineDeps.transcode`): at the first primary keyframe with both configurations the plan is made, the
/// lease is resized to its units (an increase that does not fit closes the connection with `limit_exceeded` /
/// `transcode_capacity`) and, when the plan has work, the transcoder is created.
pub struct PipelineTranscode {
    pub connection_id: String,
    pub stream_id: String,
    pub config: TranscodeConfig,
    pub ladder: Vec<LadderEntry>,
    pub lease: Rc<TranscodeLease>,
    // M3: pipeline.ts:41 `factory: TranscoderFactory`.
}

pub struct PipelineDeps {
    pub hls: HlsConfig,
    pub logger: Logger,
    pub output: Rc<dyn PipelineOutput>,
    /// P9 D12: creates the output of an extra rendition of this connection (the store's `ConnectionOutput.addRendition`).
    /// `None` (tests with a bare output): `PipelineSink::add_rendition` fails.
    pub add_rendition: Option<RenditionFactory>,
    /// `None` (bare pipelines in unit tests): no plan, no capacity check, no transcoder.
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

// M3: pipeline.ts:101-117 `TrackState` and `MAX_HELD_FRAMES` (extra video tracks, P9 D11: multitrack only).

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
    logger: Logger,
    ctl: SinkControl,
    add_rendition: Option<RenditionFactory>,
    transcode: Option<PipelineTranscode>,
    scheduler: Rc<Scheduler>,
    shared_audio: Rc<SharedAudio>,
    primary: RenditionPipeline,
    timeline: RefCell<Timeline>,
    video: Rc<RefCell<Option<VideoConfig>>>,
    /// The AAC configuration of the shared audio: the source's.
    /// M3: pipeline.ts:132 also the one FFmpeg's AAC output reported (transcoded audio, D18).
    audio: Rc<RefCell<Option<AacConfig>>>,
    /// First segment after a jump: drop stale audio (design §3.2).
    drop_stale: Rc<Cell<bool>>,
    /// An error of the primary rendition's scheduler listener (it has no way to return one).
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
    /// pipeline.ts:134 `mcChannels`: the channel count of the last MultichannelConfig packet (context of the audio parser).
    mc_channels: Cell<Option<u32>>,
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
    // M3: pipeline.ts:134-145 `srcAudio`, `mcChannels`, `audioTranscodeEnabled`, `transcodeAudio`, `aacAwait`: source audio
    // other than AAC (Opus, FLAC, AC-3) and transcoded audio. `canStart` therefore reads the two configurations only.
    let scheduler = Rc::new(Scheduler::new(SchedulerConfig {
        part_target_ticks,
        segment_target_ticks,
        max_segment_ticks,
        now: {
            let now = Rc::clone(&now);
            Box::new(move || now())
        },
        can_start: {
            let (video, audio) = (Rc::clone(&video), Rc::clone(&audio));
            Box::new(move || video.borrow().is_some() && audio.borrow().is_some())
        },
    }));
    let shared_audio = Rc::new(SharedAudio::new(AudioMode::Source));
    let drop_stale = Rc::new(Cell::new(false));
    let primary = RenditionPipeline::new(RenditionOptions {
        cfg: CutterConfig {
            part_target_ticks,
            segment_target_ticks,
            max_segment_ticks,
        },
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
            Rc::new(move |c| {
                if let Err(e) = primary.command(c.clone()) {
                    let mut slot = listener_error.borrow_mut();
                    if slot.is_none() {
                        *slot = Some(e);
                    }
                }
            }),
            false,
        );
    }

    let timeline = Timeline::new(TimelineConfig {
        tolerance_ms: timestamp_tolerance_ms.unwrap_or(100),
        jump_ms: timestamp_jump_ms
            .unwrap_or_else(|| 5000.min(hls.max_segment_duration_sec as i64 * 500)),
        range_gap_ms: hls.part_target_ms as i64,
    });

    // M3: pipeline.ts:261-330 `multitrack`, `tracks`, `prim`, `maxHeldMs`, `removeTrack`, `createFollower`, the track `start`
    // subscriber, `drainTrack`, `onSecondaryTag` (multitrack video tracks) live here in Node; pipeline.ts:215-216 `planned`
    // is `planned` below, `transcoder` is M3.

    PipelineSink {
        logger,
        ctl,
        add_rendition,
        transcode,
        scheduler,
        shared_audio,
        primary,
        timeline: RefCell::new(timeline),
        video,
        audio,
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
        mc_channels: Cell::new(None),
    }
}

impl PipelineSink {
    /// True once the input sent a Multitrack video packet (E-RTMP, P9 D11, R3.19).
    /// M3-T2: pipeline.ts:262,334 `multitrack` is set from `parseVideoMessage`; not set yet (see `on_video_tag`).
    pub fn is_multitrack(&self) -> bool {
        false
    }

    /// Adds a rendition to the connection's output (`PipelineSink.addRendition`); fails without a factory.
    pub fn add_rendition(&self, spec: RenditionSpec) -> Result<Rc<dyn RenditionOutput>, SinkError> {
        match &self.add_rendition {
            Some(f) => Ok(f(spec)),
            None => Err(SinkError::Internal(
                "this pipeline has no rendition factory".to_string(),
            )),
        }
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
        self.primary.set_configs(video, audio);
        // M3: pipeline.ts:192-193 the tracks' followers `setConfigs`, and `transcoder.sourceConfig` before the
        // discontinuity's `end`.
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
    fn run_t2(&self, t: &PipelineTranscode, v: &VideoConfig) -> bool {
        self.planned.set(true);
        let source = PlanSource {
            width: v.width,
            height: v.height,
            video_codec: v.codec,
            // M3: pipeline.ts:224 `srcAudio?.codec ?? "aac"`: the source audio is always AAC in M1.
            audio_codec: AudioCodec::Aac,
            // M3: pipeline.ts:225-226 `multitrack` and the H.264 sizes of the extra tracks.
            multitrack: false,
            h264_tracks: Vec::new(),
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
        // M3: pipeline.ts:236-237 `transcodeAudio = plan.audio.transcode; if (transcodeAudio) sharedAudio.mode =
        // "transcoded"`: with an AAC source the plan never transcodes the audio.
        if !plan_has_work(&plan) {
            return true;
        }
        // M3: pipeline.ts:239-259 `transcoder = t.factory({...})`. M1 has the behaviour of `transcode.encoder: none`, whose
        // factory is the placeholder of `node:src/transcode/index.ts:19-26` (capacity 0 never lets a plan with work get here).
        let renditions: Vec<serde_json::Value> = plan
            .renditions
            .iter()
            .map(|r| {
                json!({
                    "role": match r.role {
                        PlannedRole::Transcode => "transcode",
                        PlannedRole::Compat => "compat",
                    },
                    "height": r.height,
                    "bitrate": r.bitrate,
                })
            })
            .collect();
        self.logger.info(
            "transcoder placeholder: plan accepted, no output",
            &[
                ("renditions", serde_json::Value::Array(renditions)),
                ("audioTranscode", json!(plan.audio.transcode)),
            ],
        );
        true
    }

    // ---- video ----

    fn on_video_tag(&self, ts: u32, payload: &Bytes) -> Result<(), PipelineError> {
        let ctx = self.video.borrow().as_ref().map(VideoContext::from);
        let msg = parse_video_message(payload, Some(&|id| if id == 0 { ctx } else { None }))?;
        // M3-T2: pipeline.ts:334-345 `if (msg.multitrack) multitrack = true` and, for every track other than 0, its
        // `TrackState`, `removeTrack(st, r.error.detail)` on a track error and `onSecondaryTag(st, ts, r.tag)` (follower,
        // held frames, backlog removal). Until then the tracks other than 0 of a Multitrack packet are skipped, errors in
        // their packets included, and `multitrack` stays false (the plan sees a single-track stream).
        for r in msg.tracks {
            if r.track_id != 0 {
                continue;
            }
            self.on_primary_tag(ts, r.result?)?;
        }
        Ok(())
    }

    // M3-T2: pipeline.ts:311-330 `onSecondaryTag` (track frames and configurations).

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
                // M3: pipeline.ts:359-361 `prim` (the primary's position, for the extra tracks) and the final `drainTrack`
                // loop over the tracks (pipeline.ts:362).
                self.on_primary_frame(t, keyframe, i64::from(cts), data)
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
                let has_audio = self.audio.borrow().is_some();
                if let Some(v) = video {
                    // M3: pipeline.ts:367 `(audio !== null || srcAudio !== null)`
                    if has_audio && !self.run_t2(tr, &v) {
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
            // No segment: before the first keyframe with both configs, or pending a discontinuity.
            // M3: pipeline.ts:376-381 transcoded audio: `prestart` / `pushVideo` of the session without a `start`.
            return Ok(());
        }
        // M3: pipeline.ts:383 `transcoder?.pushVideo?.(sample)`.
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

    // M3-T2: pipeline.ts:411-426 `onSourceAudio` (a source audio configuration: Opus / FLAC SequenceStart, AC-3 first frame):
    // `sameSourceAudio`, `srcAudio`, `audio = null` / `primary.setConfigs(video, null)` when AAC was seen before,
    // `transcoder.sourceAudio`, `aacAwait`, `scheduler.sourceDiscontinuity("config")`. Until then every source audio
    // configuration and frame is `unsupported_audio_codec`, as Node gives with `audioTranscodeEnabled === false`
    // (pipeline.ts:412, `transcode.encoder: none`).
    fn unsupported_source_audio() -> PipelineError {
        PipelineError::Media(MediaError::new("unsupported_audio_codec"))
    }

    fn on_primary_audio(&self, ts: u32, tag: AudioTag) -> Result<(), PipelineError> {
        match tag {
            AudioTag::Config { config } => {
                // M3-T2: pipeline.ts:429-430 `if (transcodeAudio === true) throw audio_codec_change`; `srcAudio = null`.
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
            // M3-T2: pipeline.ts:436-439 `source_config` -> `onSourceAudio(tag.config)`.
            AudioTag::SourceConfig { .. } => Err(Self::unsupported_source_audio()),
            AudioTag::Ignore {
                channel_count,
                source,
            } => {
                // enhanced SequenceEnd / MultichannelConfig: never reaches the timeline
                if source.is_some() {
                    return Err(Self::unsupported_source_audio()); // transcode.encoder none
                }
                if let Some(n) = channel_count {
                    self.mc_channels.set(Some(n)); // pipeline.ts:446 `mcChannels = n`
                }
                // M3-T2: pipeline.ts:447 `if (srcAudio?.synthesized === true && srcAudio.channels !== n)
                // onSourceAudio(synthesizeOpusHead(n))`. `srcAudio` is never set before M3-T2 (source audio is rejected).
                Ok(())
            }
            AudioTag::Frame { data, source } => {
                // M3-T2: pipeline.ts:451-460 a frame of source audio: `onSourceAudio(config)` / codec switch check /
                // `timeline.map("audio")` / `transcoder.pushAudio`; and :461 `transcodeAudio === true` ->
                // `audio_codec_change`.
                if source.is_some() {
                    return Err(Self::unsupported_source_audio()); // transcode.encoder none (R3.18)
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

    // M3: pipeline.ts:485-504 `onAacOutputConfig` / `onAacOutputFrame` (what the transcoder's AAC output delivers).
}

impl MediaSink for PipelineSink {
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

    fn close(&self, _reason: CloseReason) {
        if self.ended.get() {
            return;
        }
        self.ended.set(true);
        self.scheduler.close(); // the primary completes (ready) or discards (not ready) the open segment
        // M3: pipeline.ts:527-531 the tracks complete their segments while the connection's output is live (`endInput`).
        if let Err(e) = self.primary.close() {
            self.logger.error(
                "media pipeline close failed",
                &[("error", json!(e.message))],
            );
        }
        // M3: pipeline.ts:532-538 `follower.close()` of the tracks and `transcoder?.close()` (with its catch).
        let pending = self.listener_error.borrow_mut().take();
        if let Some(e) = pending {
            self.logger.error(
                "media pipeline close failed",
                &[("error", json!(e.message))],
            );
        }
    }
}
