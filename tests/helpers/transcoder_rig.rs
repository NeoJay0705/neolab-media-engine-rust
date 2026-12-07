//! Port of `test/helpers/transcoder-rig.ts`: the deterministic harness for the transcoder (P9c T8a): the P9b `Rig` (scheduler,
//! primary, shared audio) plus the real `FfmpegTranscoder` on a `host` built like the pipeline's, with fake sessions that loop
//! the source frames back as encoder output. Time is the source time of the last fed frame.
//!
//! Differences from the Node helper (ownership only): the fake session and the rig hold their state in `Cell` / `RefCell`; the
//! `Partial<PlanSource>` option is the one field the tests use (`video_codec`); a `fail` kind is the `SessionFailureKind`.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use bytes::Bytes;
use neolab_media_engine::config::{TranscodeConfig, TranscodeEncoder};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::aac::{AacConfig, parse_audio_specific_config};
use neolab_media_engine::media::avc::{VideoCodec, VideoConfig};
use neolab_media_engine::media::fmp4::VideoSample;
use neolab_media_engine::media::rendition::{
    Misalignment, PipelineOutput, RenditionOptions, RenditionOutput, RenditionPipeline,
    RenditionSpec,
};
use neolab_media_engine::media::scheduler::{SchedulerCommand, SchedulerFrame};
use neolab_media_engine::transcode::TranscodeHooks;
use neolab_media_engine::transcode::capacity::{TranscodeCapacity, TranscodeLease};
use neolab_media_engine::transcode::flvreader::{OutputAudioFrame, OutputVideoFrame};
use neolab_media_engine::transcode::plan::{
    AudioCodec, PlanOptions, PlanSource, TranscodePlan, plan_transcode,
};
use neolab_media_engine::transcode::session::{
    SessionFailure, SessionFailureKind, SessionHandlers, SessionOptions,
};
use neolab_media_engine::transcode::transcoder::{
    ProbeRequester, SessionLike, TranscoderDeps, create_ffmpeg_transcoder_factory,
};
use neolab_media_engine::transcode::types::{
    AudioFrame, CreateFollowerOpts, CreatedFollower, LadderEntry, Transcoder, TranscoderHost,
    TranscoderScheduler, TranscoderSource,
};
use serde_json::Value;

use super::renditions::{
    Configs, FRAME_MS, Frame, Rec, Rig, audio_at, cfg, make_frames_every, video,
};
use super::transcode_media::{ClipOptions, encoded_clip};

thread_local! {
    static CLIPS: RefCell<HashMap<&'static str, VideoConfig>> = RefCell::new(HashMap::new());
}

/// `clipConfig(size)`: the video configuration of a one-second H.264 clip (deterministic, cached per size).
pub fn clip_config(size: &'static str) -> VideoConfig {
    if let Some(c) = CLIPS.with(|c| c.borrow().get(size).cloned()) {
        return c;
    }
    let c = encoded_clip(&ClipOptions {
        size: Some(size),
        seconds: Some(1),
        ..ClipOptions::default()
    })
    .config;
    CLIPS.with(|m| m.borrow_mut().insert(size, c.clone()));
    c
}

pub struct FakeSession {
    pub opts: SessionOptions,
    h: Rc<dyn SessionHandlers>,
    cfg_for: Rc<dyn Fn(usize) -> VideoConfig>,
    pub written: RefCell<Vec<VideoSample>>,
    pub written_audio: RefCell<Vec<AudioFrame>>,
    pub ended: Cell<bool>,
    pub closed: Cell<bool>,
    configured: RefCell<HashSet<usize>>,
    /// Loops every written frame back as the output of every output.
    pub auto: Cell<bool>,
    /// The input does not end when `end()` is called: the session never reports `done` (an encoder that hangs at the end of its
    /// input).
    pub hang_on_end: Cell<bool>,
    aac_configured: Cell<bool>,
    /// Transcoded audio: the AAC configuration this session's audio output reports (with the first audio written).
    aac_for: Option<Rc<dyn Fn() -> AacConfig>>,
}

impl FakeSession {
    pub fn new(
        opts: SessionOptions,
        h: Rc<dyn SessionHandlers>,
        cfg_for: Rc<dyn Fn(usize) -> VideoConfig>,
        aac_for: Option<Rc<dyn Fn() -> AacConfig>>,
    ) -> FakeSession {
        FakeSession {
            opts,
            h,
            cfg_for,
            written: RefCell::new(Vec::new()),
            written_audio: RefCell::new(Vec::new()),
            ended: Cell::new(false),
            closed: Cell::new(false),
            configured: RefCell::new(HashSet::new()),
            auto: Cell::new(true),
            hang_on_end: Cell::new(false),
            aac_configured: Cell::new(false),
            aac_for,
        }
    }

    /// One frame on every output (or only `only`).
    pub fn output(&self, f: &OutputVideoFrame, only: Option<usize>) {
        for i in 0..self.opts.outputs.len() {
            if only.is_some_and(|o| o != i)
                || self.opts.outputs[i].kind
                    == neolab_media_engine::transcode::flvreader::FlvReaderKind::Audio
            {
                continue;
            }
            if self.configured.borrow_mut().insert(i) {
                self.h.config(i, &(self.cfg_for)(i));
            }
            self.h.video(i, f.clone());
        }
    }

    /// `output({ dts, cts, keyframe }, only?)` with the default payload.
    pub fn output_at(&self, dts: f64, cts: f64, keyframe: bool, only: Option<usize>) {
        self.output(
            &OutputVideoFrame {
                dts,
                cts,
                keyframe,
                data: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            },
            only,
        );
    }

    /// `fail(kind, detail)`; the detail defaults to `fake <kind>`.
    pub fn fail(&self, kind: SessionFailureKind, detail: Option<&str>) {
        let detail = detail.map_or_else(|| format!("fake {}", kind.as_str()), str::to_string);
        self.h.failed(
            SessionFailure {
                kind,
                detail,
                output: None,
            },
            self.stderr_tail(),
        );
    }

    /// `fail()`: kind `exit`.
    pub fn fail_exit(&self) {
        self.fail(SessionFailureKind::Exit, None);
    }

    pub fn written_dts_ms(&self) -> Vec<i64> {
        self.written.borrow().iter().map(|f| f.dts / 90).collect()
    }
}

impl SessionLike for FakeSession {
    fn write_video(&self, f: &VideoSample) {
        self.written.borrow_mut().push(f.clone());
        if self.auto.get() {
            self.output(
                &OutputVideoFrame {
                    dts: f.dts as f64,
                    cts: f.cts as f64,
                    keyframe: f.keyframe,
                    data: f.data.clone(),
                },
                None,
            );
        }
    }

    fn write_audio(&self, f: &AudioFrame) {
        self.written_audio.borrow_mut().push(f.clone());
        let i = self.opts.outputs.iter().position(|o| {
            o.kind == neolab_media_engine::transcode::flvreader::FlvReaderKind::Audio
        });
        let Some(i) = i else { return };
        if !self.auto.get() {
            return;
        }
        if !self.aac_configured.get() {
            self.aac_configured.set(true);
            let cfg = match &self.aac_for {
                Some(f) => f(),
                None => parse_audio_specific_config(&[0x11, 0x90]).unwrap(),
            };
            self.h.audio_config(i, &cfg);
        }
        self.h.audio(
            i,
            OutputAudioFrame {
                pts_ms: f.pts_ms,
                data: f.data.clone(),
            },
        ); // looped back as the AAC output
    }

    /// The input ended: every output reaches EOF and the process exits 0.
    fn end(&self) {
        self.ended.set(true);
        if self.hang_on_end.get() {
            return;
        }
        for i in 0..self.opts.outputs.len() {
            self.h.eof(i);
        }
        self.h.done();
    }

    fn close(&self) {
        self.closed.set(true);
    }

    fn stderr_tail(&self) -> Vec<String> {
        vec!["fake ffmpeg: last line".to_string()]
    }
}

#[derive(Default)]
pub struct TcRigOptions {
    /// The source codec as the plan sees it (default: H.264; 1280x720, AAC).
    pub video_codec: Option<VideoCodec>,
    pub ladder: Option<Vec<LadderEntry>>,
    pub restart_max_delay_ms: Option<u64>,
    /// Also called on a failure / a restart (e.g. the real engine metrics).
    pub hooks: Option<TranscodeHooks>,
    /// The configuration a session's output `i` reports (default: 640x360). Receives the session's index (0 = first).
    pub output_config: Option<Rc<dyn Fn(usize, usize) -> VideoConfig>>,
    /// Source configurations (default: 1280x720).
    pub video: Option<VideoConfig>,
    /// Source keyframe interval in frames (default 25: every second at 25 fps).
    pub key_every: Option<usize>,
    /// Monotonic clock of the transcoder (default: the frame time of the last fed frame).
    pub mono: Option<neolab_media_engine::log::MonoClock>,
}

pub fn e(height: u32) -> LadderEntry {
    LadderEntry {
        height,
        bitrate: 1_000_000,
        max_frame_rate: 30,
    }
}

/// Counters of the §5 metrics hooks and the probe.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub struct Counters {
    pub failures: u32,
    pub restarts: u32,
    pub probes: u32,
}

pub struct RenditionEntry {
    pub spec: RenditionSpec,
    pub rec: Rc<Rec>,
    pub id: String,
}

struct RecOutput {
    id: String,
    out: Rc<dyn PipelineOutput>,
}

impl PipelineOutput for RecOutput {
    fn init(&self, v: u32, b: Bytes, i: neolab_media_engine::media::rendition::InitInfo) {
        self.out.init(v, b, i);
    }
    fn segment_start(&self, s: neolab_media_engine::media::rendition::PipelineSegmentStart) {
        self.out.segment_start(s);
    }
    fn part(&self, p: neolab_media_engine::media::rendition::PipelinePart) {
        self.out.part(p);
    }
    fn hint(&self, h: neolab_media_engine::media::cutter::Hint) {
        self.out.hint(h);
    }
    fn segment_end(&self, s: neolab_media_engine::media::rendition::PipelineSegmentEnd) {
        self.out.segment_end(s);
    }
    fn end(&self) {
        self.out.end();
    }
}

impl RenditionOutput for RecOutput {
    fn id(&self) -> String {
        self.id.clone()
    }
}

/// `addRendition` of the rigs: a recorder per rendition, kept in `renditions`.
pub fn rec_rendition(
    renditions: &Rc<RefCell<Vec<RenditionEntry>>>,
    spec: RenditionSpec,
) -> Rc<dyn RenditionOutput> {
    let r = Rc::new(Rec::default());
    let id = (renditions.borrow().len() + 1).to_string();
    let out = r.out();
    renditions.borrow_mut().push(RenditionEntry {
        spec,
        rec: r,
        id: id.clone(),
    });
    Rc::new(RecOutput { id, out })
}

struct CountingProbe(Rc<Cell<u32>>);

impl ProbeRequester for CountingProbe {
    fn request_probe(&self) -> Pin<Box<dyn Future<Output = bool>>> {
        self.0.set(self.0.get() + 1);
        Box::pin(std::future::ready(true))
    }
}

pub struct TcRig {
    pub rig: Rig,
    pub sessions: Rc<RefCell<Vec<Rc<FakeSession>>>>,
    pub renditions: Rc<RefCell<Vec<RenditionEntry>>>,
    failures: Rc<Cell<u32>>,
    restarts: Rc<Cell<u32>>,
    probes: Rc<Cell<u32>>,
    pub logs: Rc<RefCell<Vec<Value>>>,
    pub capacity: Rc<TranscodeCapacity>,
    pub lease: Rc<TranscodeLease>,
    pub plan: TranscodePlan,
    pub misaligned: Rc<RefCell<Vec<Misalignment>>>,
    pub followers: Rc<RefCell<Vec<RenditionPipeline>>>,
    pub tc: Rc<dyn Transcoder>,
    pub frames: Vec<Frame>,
    pub configs: Configs,
    pub clock: Rc<Cell<i64>>,
    fed: Cell<usize>,
}

impl TcRig {
    pub fn new(o: TcRigOptions) -> TcRig {
        let video0 = o.video.clone().unwrap_or_else(|| clip_config("1280x720"));
        let aac = parse_audio_specific_config(&[0x11, 0x90]).unwrap(); // AAC-LC 48 kHz stereo
        let configs = Configs {
            video: video0.clone(),
            aac: aac.clone(),
        };
        let base = Rig::new(configs.clone());
        let source = PlanSource {
            width: video0.width,
            height: video0.height,
            video_codec: o.video_codec.unwrap_or(VideoCodec::Avc1),
            audio_codec: AudioCodec::Aac,
            multitrack: false,
            h264_tracks: vec![],
        };
        let plan = plan_transcode(
            &o.ladder.clone().unwrap_or_else(|| vec![e(480), e(360)]),
            &source,
            &PlanOptions {
                compat_bitrate_kbps: 6000,
                audio_bitrate_kbps: 128,
            },
        );
        let capacity = TranscodeCapacity::new(20);
        let lease = Rc::new(capacity.lease(plan.renditions.len()).expect("no lease"));
        let logs: Rc<RefCell<Vec<Value>>> = Rc::default();
        let logger = {
            let l = Rc::clone(&logs);
            create_logger(
                Some(Rc::new(move |line: &str| {
                    l.borrow_mut().push(serde_json::from_str(line).unwrap())
                })),
                None,
                None,
            )
        };
        let out_cfg: Rc<dyn Fn(usize, usize) -> VideoConfig> = o
            .output_config
            .clone()
            .unwrap_or_else(|| Rc::new(|_, _| clip_config("640x360")));
        let cache: Rc<RefCell<HashMap<(usize, usize), VideoConfig>>> = Rc::default();
        let cfg_of: Rc<dyn Fn(usize, usize) -> VideoConfig> = {
            let cache = Rc::clone(&cache);
            Rc::new(move |s, i| {
                if let Some(c) = cache.borrow().get(&(s, i)) {
                    return c.clone();
                }
                let c = out_cfg(s, i);
                cache.borrow_mut().insert((s, i), c.clone());
                c
            })
        };
        let renditions: Rc<RefCell<Vec<RenditionEntry>>> = Rc::default();
        let misaligned: Rc<RefCell<Vec<Misalignment>>> = Rc::default();
        let followers: Rc<RefCell<Vec<RenditionPipeline>>> = Rc::default();
        let host = TranscoderHost {
            connection_id: "conn-tc".to_string(),
            stream_id: "stream-tc".to_string(),
            logger: logger.clone(),
            config: TranscodeConfig {
                encoder: TranscodeEncoder::Cpu,
                ffmpeg_path: "ffmpeg".to_string(),
                max_encoders: 20,
                compat_bitrate_kbps: 6000,
                audio_bitrate_kbps: 128,
                stall_timeout_ms: 3000,
                max_input_buffer_ms: 2000,
                restart_max_delay_ms: o.restart_max_delay_ms.unwrap_or(30000),
                gpu_probe_interval_ms: 30000,
            },
            plan: plan.clone(),
            source: TranscoderSource {
                video: video0.clone(),
                audio: Some(aac.clone()),
                audio_source: None,
            },
            audio: None,
            lease: Rc::clone(&lease),
            add_rendition: Some({
                let r = Rc::clone(&renditions);
                Rc::new(move |spec| rec_rendition(&r, spec))
            }),
            scheduler: TranscoderScheduler::new(Rc::downgrade(&base.scheduler)),
            shared_audio: Rc::clone(&base.audio),
            cutter: cfg(),
            create_follower: {
                let (scheduler, audio, logger, misaligned, followers) = (
                    Rc::clone(&base.scheduler),
                    Rc::clone(&base.audio),
                    logger.clone(),
                    Rc::clone(&misaligned),
                    Rc::clone(&followers),
                );
                Rc::new(move |c: CreateFollowerOpts| {
                    let CreateFollowerOpts {
                        output,
                        on_misaligned,
                    } = c;
                    let m2 = Rc::clone(&misaligned);
                    let follower = RenditionPipeline::new(RenditionOptions {
                        cfg: cfg(),
                        logger: logger.clone(),
                        output,
                        audio: Rc::clone(&audio),
                        delayed: true,
                        report_disc_before: true,
                        on_misaligned: Some(Box::new(move |m: &Misalignment| {
                            m2.borrow_mut().push(*m);
                            if let Some(f) = &on_misaligned {
                                f(m);
                            }
                        })),
                        on_published: None,
                        on_segment_start: None,
                    });
                    followers.borrow_mut().push(follower.clone());
                    let f2 = follower.clone();
                    let unsubscribe = scheduler.subscribe(
                        Rc::new(move |c: &SchedulerCommand| f2.command(c.clone()).unwrap()),
                        false,
                    );
                    CreatedFollower {
                        follower,
                        unsubscribe,
                    }
                })
            },
        };
        let failures: Rc<Cell<u32>> = Rc::default();
        let restarts: Rc<Cell<u32>> = Rc::default();
        let probes: Rc<Cell<u32>> = Rc::default();
        let clock: Rc<Cell<i64>> = Rc::default();
        let sessions: Rc<RefCell<Vec<Rc<FakeSession>>>> = Rc::default();
        let user_hooks = o.hooks.clone();
        let factory = create_ffmpeg_transcoder_factory(TranscoderDeps {
            probe: Rc::new(CountingProbe(Rc::clone(&probes))),
            hooks: Some(TranscodeHooks {
                failure: {
                    let (f, u) = (Rc::clone(&failures), user_hooks.clone());
                    Rc::new(move || {
                        f.set(f.get() + 1);
                        if let Some(h) = &u {
                            (h.failure)();
                        }
                    })
                },
                restart: {
                    let (r, u) = (Rc::clone(&restarts), user_hooks.clone());
                    Rc::new(move || {
                        r.set(r.get() + 1);
                        if let Some(h) = &u {
                            (h.restart)();
                        }
                    })
                },
            }),
            mono: Some(o.mono.clone().unwrap_or_else(|| {
                let c = Rc::clone(&clock);
                Rc::new(move || c.get())
            })),
            start_session: Some({
                let sessions = Rc::clone(&sessions);
                Rc::new(move |opts, h| {
                    let index = sessions.borrow().len();
                    let cfg_of = Rc::clone(&cfg_of);
                    let s = Rc::new(FakeSession::new(
                        opts,
                        h,
                        Rc::new(move |i| cfg_of(index, i)),
                        None,
                    ));
                    sessions.borrow_mut().push(Rc::clone(&s));
                    Ok(s as Rc<dyn SessionLike>)
                })
            }),
        });
        let tc = factory(host);
        TcRig {
            rig: base,
            sessions,
            renditions,
            failures,
            restarts,
            probes,
            logs,
            capacity,
            lease,
            plan,
            misaligned,
            followers,
            tc,
            frames: make_frames_every(2000, o.key_every.unwrap_or(25), &[]),
            configs,
            clock,
            fed: Cell::new(0),
        }
    }

    pub fn counters(&self) -> Counters {
        Counters {
            failures: self.failures.get(),
            restarts: self.restarts.get(),
            probes: self.probes.get(),
        }
    }

    pub fn last(&self) -> Rc<FakeSession> {
        Rc::clone(self.sessions.borrow().last().expect("a session"))
    }

    pub fn session(&self, i: usize) -> Rc<FakeSession> {
        Rc::clone(&self.sessions.borrow()[i])
    }

    pub fn session_count(&self) -> usize {
        self.sessions.borrow().len()
    }

    /// The recorder of rendition `i` (creation order).
    pub fn rendition_rec(&self, i: usize) -> Rc<Rec> {
        Rc::clone(&self.renditions.borrow()[i].rec)
    }

    pub fn rendition_recs(&self) -> Vec<Rc<Rec>> {
        self.renditions
            .borrow()
            .iter()
            .map(|r| Rc::clone(&r.rec))
            .collect()
    }

    /// Feeds the next `n` source frames the way the pipeline does (primary and transcoder see each one).
    pub fn feed(&self, n: usize) {
        for _ in 0..n {
            let f = self.frames[self.fed.get()];
            self.fed.set(self.fed.get() + 1);
            self.clock.set(f.t);
            self.rig.audio.push(audio_at(f.t)).unwrap();
            let v = video(&f);
            if let Some(r) = self.rig.scheduler.frame(SchedulerFrame {
                dts: v.dts,
                pts: v.dts + v.cts,
                keyframe: v.keyframe,
            }) {
                panic!("{r}");
            }
            if self.rig.scheduler.open() {
                self.tc.push_video(&v);
                self.rig.primary.r.push_video(v).unwrap();
            }
        }
    }

    /// Feeds up to (excluding) source time `ms`.
    pub fn feed_to(&self, ms: i64) {
        let n = (ms as f64 / FRAME_MS as f64).round() as i64 - self.fed.get() as i64;
        self.feed(n.max(0) as usize);
    }

    /// The `restartDelayMs` of every "transcoder session failed" warning.
    pub fn failure_delays(&self) -> Vec<i64> {
        self.logs
            .borrow()
            .iter()
            .filter(|l| l["msg"] == "transcoder session failed")
            .map(|l| l["restartDelayMs"].as_i64().unwrap())
            .collect()
    }

    /// `t.logs.find((l) => l.msg === msg)`.
    pub fn find_log(&self, msg: &str) -> Option<Value> {
        self.logs.borrow().iter().find(|l| l["msg"] == msg).cloned()
    }

    /// `t.logs.filter((l) => l.msg === msg)`.
    pub fn logs_of(&self, msg: &str) -> Vec<Value> {
        self.logs
            .borrow()
            .iter()
            .filter(|l| l["msg"] == msg)
            .cloned()
            .collect()
    }
}
