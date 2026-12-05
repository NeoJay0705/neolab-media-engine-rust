//! Port of `node:src/transcode/types.ts`: the ladder entry, what the connection hands the media sink after T1, and the
//! interface between the media pipeline and the transcoder (`TranscoderHost`, `Transcoder`, `TranscoderFactory`).
//!
//! Ownership (design P1): Node's object-literal callbacks are `Rc<dyn Fn>`; the optional methods of `Transcoder`
//! (`pushVideo?`, `sourceConfig?`, `prestart?`, `pushAudio?`, `sourceAudio?`) are trait methods with an empty default, which
//! is what an absent method does in Node (`transcoder.pushVideo?.(…)`). A frame is passed by reference; an implementation
//! that keeps it clones it (`Bytes` clones share the data).

use std::rc::{Rc, Weak};

use bytes::Bytes;

use crate::config::TranscodeConfig;
use crate::log::Logger;
use crate::media::aac::AacConfig;
use crate::media::avc::VideoConfig;
use crate::media::cutter::{CutterConfig, CutterError};
use crate::media::fmp4::VideoSample;
use crate::media::rendition::{
    MisalignedCallback, PipelineOutput, RenditionFactory, RenditionPipeline, SharedAudio,
};
use crate::media::scheduler::{Scheduler, SchedulerListener};
use crate::media::srcaudio::SourceAudioConfig;

pub use super::capacity::TranscodeLease;
pub use super::plan::{AudioCodec, PlanSource, PlannedRendition, TranscodePlan};

/// One validated hook ladder entry (P9 design D19): height in pixels (even), bitrate in bit/s, maximum frame rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LadderEntry {
    pub height: u32,
    pub bitrate: u32,
    pub max_frame_rate: u32,
}

/// What the connection hands the media sink after T1 (the hook ladder and the unit reservation).
pub struct IngestTranscode {
    pub ladder: Vec<LadderEntry>,
    /// Holds the units of this connection (D20); the connection releases it on close.
    pub lease: Rc<TranscodeLease>,
}

/// The source configurations at T2: the primary video track and the AAC track. With transcoded audio
/// (`plan.audio.transcode`) there is no source AAC (`audio` is `None`: the configuration comes from FFmpeg's output) and
/// `audio_source` is the source audio.
pub struct TranscoderSource {
    pub video: VideoConfig,
    pub audio: Option<AacConfig>,
    pub audio_source: Option<SourceAudioConfig>,
}

/// One AAC access unit (`{ ptsMs, data }`): of the transcoder's output (`ptsMs` on the source timeline, the session base added
/// back) or one source audio frame handed to the transcoder (`ptsMs` on the output timeline of the pipeline).
#[derive(Clone, Debug, PartialEq)]
pub struct AudioFrame {
    /// A JS number: the session base (`baseTicks / 90`) added back to an integer FLV timestamp is not always an integer.
    pub pts_ms: f64,
    pub data: Bytes,
}

/// Transcoded audio (D18, `plan.audio.transcode`): where the session's AAC output goes. `config` makes the AAC configuration
/// exist (segments may start from then on); `frame` is one access unit. `frame` fails like the shared audio's `push`.
pub struct TranscoderAudioSink {
    pub config: Rc<dyn Fn(AacConfig)>,
    pub frame: Rc<dyn Fn(AudioFrame) -> Result<(), CutterError>>,
}

/// `host.scheduler`: the ordered segment commands (D7) of the connection's scheduler. Holds the scheduler weakly (the
/// scheduler's listeners hold the transcoder).
#[derive(Clone)]
pub struct TranscoderScheduler {
    scheduler: Weak<Scheduler>,
}

impl TranscoderScheduler {
    pub fn new(scheduler: Weak<Scheduler>) -> TranscoderScheduler {
        TranscoderScheduler { scheduler }
    }

    /// T8 feeds delayed followers from it; the listener is registered before the first `start` and is called before every
    /// other listener, the primary's included. Returns the unsubscribe function.
    pub fn subscribe(&self, l: SchedulerListener) -> Box<dyn Fn()> {
        match self.scheduler.upgrade() {
            Some(s) => s.subscribe(l, true),
            None => Box::new(|| {}),
        }
    }

    /// D17: the next not-yet-emitted `start` is a discontinuity for every rendition.
    pub fn request_discontinuity(&self) {
        if let Some(s) = self.scheduler.upgrade() {
            s.request_discontinuity();
        }
    }
}

/// The argument of `host.createFollower`.
pub struct CreateFollowerOpts {
    pub output: Rc<dyn PipelineOutput>,
    pub on_misaligned: Option<MisalignedCallback>,
}

/// The result of `host.createFollower`.
pub struct CreatedFollower {
    pub follower: RenditionPipeline,
    pub unsubscribe: Box<dyn Fn()>,
}

/// What the pipeline hands the transcoder at T2 (first primary keyframe, all initial configurations seen). Everything T8
/// needs to run the session and drive the output lives here, so T8 does not need the pipeline's internals.
pub struct TranscoderHost {
    pub connection_id: String,
    pub stream_id: String,
    pub logger: Logger,
    pub config: TranscodeConfig,
    /// The T2 plan: the renditions to encode and whether the audio is transcoded. Never empty of work (the factory is not
    /// called otherwise).
    pub plan: TranscodePlan,
    pub source: TranscoderSource,
    /// Transcoded audio (D18): see [`TranscoderAudioSink`].
    pub audio: Option<TranscoderAudioSink>,
    /// This connection's units. T8 calls `lease.release_units(1)` when a planned rendition is removed (D20) and `updatePlan`
    /// (plan.ts) on a source resolution change.
    pub lease: Rc<TranscodeLease>,
    /// The store's per-connection rendition factory (`role: "transcode" | "compat"`, `targetBitrate`). Not called by T7: T8
    /// calls it once a rendition's output exists, wrapping the result as the pipeline does for tracks. `None` when the
    /// pipeline has no store.
    pub add_rendition: Option<RenditionFactory>,
    pub scheduler: TranscoderScheduler,
    /// The connection's shared audio (D9); its `mode` is `Transcoded` when `plan.audio.transcode`.
    pub shared_audio: Rc<SharedAudio>,
    /// Builds a delayed follower (D8) with the connection's cutter configuration and shared audio, subscribed to `scheduler`.
    /// The caller sets its configurations (`set_configs`), feeds frames, and calls `unsubscribe` when it is done.
    pub create_follower: Rc<dyn Fn(CreateFollowerOpts) -> CreatedFollower>,
    pub cutter: CutterConfig,
}

/// A running transcoder of one connection.
pub trait Transcoder {
    /// The connection closed: stop every process and output. Idempotent; never throws (a panic is caught by the pipeline and
    /// logged as `transcoder close failed`, as Node does with a thrown error).
    fn close(&self);
    /// A source video frame the primary rendition also gets (after the timeline, while a segment is open): `dts` / `cts` in
    /// 90 kHz ticks. The scheduler's `start` of a segment is delivered (through `host.scheduler`) before its keyframe.
    fn push_video(&self, _frame: &VideoSample) {}
    /// The primary video or AAC configuration changed (a source discontinuity follows through the scheduler). `audio` is
    /// `None` with transcoded audio.
    fn source_config(&self, _video: &VideoConfig, _audio: Option<&AacConfig>) {}
    /// Transcoded audio (D18): a primary keyframe while no segment can start because the AAC configuration does not exist yet.
    /// The session starts here (when none runs and the restart delay has passed); the frame is also fed to it. Later frames
    /// until the first segment arrive through `push_video`.
    fn prestart(&self, _frame: &VideoSample) {}
    /// Transcoded audio: one source audio frame (`pts_ms` on the source timeline). Dropped while no session can take it.
    fn push_audio(&self, _frame: &AudioFrame) {}
    /// Transcoded audio: the source audio configuration changed (a source discontinuity follows through the scheduler).
    fn source_audio(&self, _config: &SourceAudioConfig) {}
}

/// Called once per connection at T2, after the capacity was settled. The units of `host.lease` already cover `host.plan`.
pub type TranscoderFactory = Rc<dyn Fn(TranscoderHost) -> Rc<dyn Transcoder>>;
