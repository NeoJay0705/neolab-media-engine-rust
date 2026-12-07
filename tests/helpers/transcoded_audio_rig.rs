//! Port of `test/helpers/transcoded-audio-rig.ts`: the real pipeline (scheduler, primary, shared audio, T2 plan) with the real
//! `FfmpegTranscoder` on fake sessions, for a source with Opus audio (transcoded to AAC, D18). The fake session loops each
//! source audio frame back as its AAC output and reports `aac(sessionIndex)` as the AAC configuration with the first one.
//! 25 fps, a keyframe every second, an Opus frame every 20 ms; audio is sent before the video of the same timestamp.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use bytes::Bytes;
use neolab_media_engine::config::{HlsConfig, TranscodeConfig, TranscodeEncoder};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::aac::{AacConfig, parse_audio_specific_config};
use neolab_media_engine::media::avc::VideoConfig;
use neolab_media_engine::media::pipeline::{
    PipelineDeps, PipelineSink, PipelineTranscode, create_media_pipeline,
};
use neolab_media_engine::media::rendition::{PipelineOutput, RenditionSpec};
use neolab_media_engine::rtmp::sink::{MediaSink, SinkControl};
use neolab_media_engine::transcode::TranscodeHooks;
use neolab_media_engine::transcode::capacity::TranscodeCapacity;
use neolab_media_engine::transcode::transcoder::{
    ProbeRequester, SessionLike, TranscoderDeps, create_ffmpeg_transcoder_factory,
};
use neolab_media_engine::transcode::types::LadderEntry;
use serde_json::Value;

use super::audio_source::opus_head;
use super::codec_vectors::{cat, ex_audio};
use super::renditions::Rec;
use super::transcoder_rig::{FakeSession, RenditionEntry, clip_config, e, rec_rendition};

/// AAC-LC 48 kHz stereo.
pub const ASC_48K: [u8; 2] = [0x11, 0x90];
/// AAC-LC 44.1 kHz stereo.
pub const ASC_44K: [u8; 2] = [0x12, 0x10];

fn hls() -> HlsConfig {
    HlsConfig {
        part_target_ms: 500,
        segment_target_ms: 2000,
        max_segment_duration_sec: 12,
        extra_window_segments: 0,
        hold_timeout_ms: None,
        retention_ms: 60000,
    }
}

#[derive(Default)]
pub struct PipeRigOptions {
    /// The AAC configuration of session `i` (default: 48 kHz).
    pub aac: Option<Rc<dyn Fn(usize) -> AacConfig>>,
    pub ladder: Option<Vec<LadderEntry>>,
    /// The video configuration a session's outputs report (default 640x360).
    pub output_config: Option<VideoConfig>,
}

struct Probe;

impl ProbeRequester for Probe {
    fn request_probe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool>>> {
        Box::pin(std::future::ready(true))
    }
}

pub struct PipeRig {
    pub primary: Rc<Rec>,
    pub renditions: Rc<RefCell<Vec<RenditionEntry>>>,
    pub sessions: Rc<RefCell<Vec<Rc<FakeSession>>>>,
    pub logs: Rc<RefCell<Vec<Value>>>,
    pub fails: Rc<RefCell<Vec<String>>>,
    failures: Rc<Cell<u32>>,
    restarts: Rc<Cell<u32>>,
    pub sink: PipelineSink,
    /// The timestamp (ms) of the next 20 ms step.
    pub t: Rc<Cell<i64>>,
}

impl PipeRig {
    pub fn new(o: PipeRigOptions) -> PipeRig {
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
        let config = TranscodeConfig {
            encoder: TranscodeEncoder::Cpu,
            ffmpeg_path: "ffmpeg".to_string(),
            max_encoders: 20,
            compat_bitrate_kbps: 6000,
            audio_bitrate_kbps: 128,
            stall_timeout_ms: 3000,
            max_input_buffer_ms: 2000,
            restart_max_delay_ms: 30000,
            gpu_probe_interval_ms: 30000,
        };
        let lease = Rc::new(TranscodeCapacity::new(20).lease(0).unwrap());
        let out = o.output_config.unwrap_or_else(|| clip_config("640x360"));
        let aac_of: Rc<dyn Fn(usize) -> AacConfig> = o
            .aac
            .unwrap_or_else(|| Rc::new(|_| parse_audio_specific_config(&ASC_48K).unwrap()));
        let primary = Rc::new(Rec::default());
        let renditions: Rc<RefCell<Vec<RenditionEntry>>> = Rc::default();
        let sessions: Rc<RefCell<Vec<Rc<FakeSession>>>> = Rc::default();
        let failures: Rc<Cell<u32>> = Rc::default();
        let restarts: Rc<Cell<u32>> = Rc::default();
        let t: Rc<Cell<i64>> = Rc::default();
        let factory = create_ffmpeg_transcoder_factory(TranscoderDeps {
            probe: Rc::new(Probe),
            hooks: Some(TranscodeHooks {
                failure: {
                    let f = Rc::clone(&failures);
                    Rc::new(move || f.set(f.get() + 1))
                },
                restart: {
                    let r = Rc::clone(&restarts);
                    Rc::new(move || r.set(r.get() + 1))
                },
            }),
            mono: Some({
                let t = Rc::clone(&t);
                Rc::new(move || t.get())
            }),
            start_session: Some({
                let sessions = Rc::clone(&sessions);
                Rc::new(move |opts, h| {
                    let index = sessions.borrow().len();
                    let out = out.clone();
                    let aac_of = Rc::clone(&aac_of);
                    let s = Rc::new(FakeSession::new(
                        opts,
                        h,
                        Rc::new(move |_| out.clone()),
                        Some(Rc::new(move || aac_of(index))),
                    ));
                    sessions.borrow_mut().push(Rc::clone(&s));
                    Ok(s as Rc<dyn SessionLike>)
                })
            }),
        });
        let fails: Rc<RefCell<Vec<String>>> = Rc::default();
        let (f1, f2) = (Rc::clone(&fails), Rc::clone(&fails));
        let renditions2 = Rc::clone(&renditions);
        let sink = create_media_pipeline(
            PipelineDeps {
                hls: hls(),
                logger,
                output: primary.out() as Rc<dyn PipelineOutput>,
                add_rendition: Some(Rc::new(move |spec: RenditionSpec| {
                    rec_rendition(&renditions2, spec)
                })),
                transcode: Some(PipelineTranscode {
                    connection_id: "conn-pipe".to_string(),
                    stream_id: "stream-pipe".to_string(),
                    config,
                    ladder: o.ladder.unwrap_or_else(|| vec![e(480), e(360)]),
                    lease,
                    factory,
                }),
                now: None,
                timestamp_tolerance_ms: None,
                timestamp_jump_ms: None,
            },
            SinkControl::new(
                || {},
                move |d| f1.borrow_mut().push(d.to_string()),
                move |d| f2.borrow_mut().push(format!("limit:{d}")),
            ),
        );
        let rig = PipeRig {
            primary,
            renditions,
            sessions,
            logs,
            fails,
            failures,
            restarts,
            sink,
            t,
        };
        rig.sink
            .on_video(0, cat(&[&[0x17, 0, 0, 0, 0], &clip_config("1280x720").raw]))
            .unwrap();
        rig.sink
            .on_audio(0, ex_audio(0, "Opus", &opus_head(2, 312)))
            .unwrap();
        rig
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

    /// `{ failures, restarts }`.
    pub fn counters(&self) -> (u32, u32) {
        (self.failures.get(), self.restarts.get())
    }

    /// The recorders of the outputs: the primary, then the renditions in creation order.
    pub fn outputs(&self) -> Vec<Rc<Rec>> {
        let mut v = vec![Rc::clone(&self.primary)];
        v.extend(self.renditions.borrow().iter().map(|r| Rc::clone(&r.rec)));
        v
    }

    /// Feeds the 20 ms steps up to (excluding) source time `ms`.
    pub fn feed_to(&self, ms: i64) {
        while self.t.get() < ms {
            let t = self.t.get();
            self.sink
                .on_audio(t as u32, ex_audio(1, "Opus", &[0xfc, 1, 2]))
                .unwrap();
            if t % 40 == 0 {
                let key = t % 1000 == 0;
                self.sink
                    .on_video(
                        t as u32,
                        cat(&[
                            &[if key { 0x17 } else { 0x27 }, 1, 0, 0, 0],
                            &[0, 0, 0, 2, if key { 0x65 } else { 0x41 }, 0x88],
                        ]),
                    )
                    .unwrap();
            }
            self.t.set(t + 20);
        }
    }

    /// A new video configuration (the source resolution changes) at the current timestamp.
    pub fn change_video(&self, size: &'static str) {
        self.sink
            .on_video(
                self.t.get() as u32,
                cat(&[&[0x17, 0, 0, 0, 0], &clip_config(size).raw]),
            )
            .unwrap();
    }

    /// A new Opus SequenceStart (source audio configuration change) at the current timestamp.
    pub fn change_audio(&self, channels: u8) {
        self.sink
            .on_audio(
                self.t.get() as u32,
                ex_audio(0, "Opus", &opus_head(channels, 312)),
            )
            .unwrap();
    }
}

/// `Bytes` of the `esds` DecoderSpecificInfo of `asc`.
pub fn esds(asc: &[u8]) -> Bytes {
    cat(&[&[0x05, asc.len() as u8], asc])
}
