//! Port of `node:src/transcode/index.ts` (design §5: `types`, `capacity`, `plan` in M1; M3-T2: the rest of `types` and the
//! placeholder factory; M3-T3: `probe`, `createTranscodeRuntime` and `pipelineTranscode`; M3-T4a: `mkv`, `flvreader`,
//! `command`; M3-T4b: `session`; M3-T4c: `transcoder` and the FFmpeg transcoder factory of `createTranscodeRuntime`).

pub mod capacity;
pub mod command;
pub mod flvreader;
pub mod mkv;
pub mod plan;
pub mod probe;
pub mod session;
pub mod transcoder;
pub mod types;

use std::rc::Rc;

/// A JS `throw` (a `RangeError` of `build_ffmpeg_args`, a follower's error, ...): unwinds with the message as a `String`
/// payload, to the catch of the caller (`catch_unwind` of the RTMP connection, which logs `internal error`). Unlike `panic!`
/// it does not run the panic hook, so nothing is printed to stderr (Node prints nothing for a caught exception).
pub(crate) fn js_throw(msg: String) -> ! {
    std::panic::resume_unwind(Box::new(msg))
}

use serde_json::json;

use crate::config::{TranscodeConfig, TranscodeEncoder};
use crate::log::Logger;
use crate::media::pipeline::PipelineTranscode;
use crate::rtmp::sink::IngestInfo;
use capacity::TranscodeCapacity;
use plan::RenditionRole;
use probe::{EncoderProbe, ProbeRunner};
pub use transcoder::{
    ProbeRequester, RESTART_DELAY_MS, SessionLike, StartSession, TranscoderDeps,
    create_ffmpeg_transcoder_factory, measure_frame_rate,
};
use types::{Transcoder, TranscoderFactory, TranscoderHost};

/// `placeholderTranscoderFactory` (`node:src/transcode/index.ts:17`): used with `transcode.encoder: none` (capacity 0: the
/// factory is never called) and by tests that need no output.
pub fn placeholder_transcoder_factory() -> TranscoderFactory {
    struct Placeholder;
    impl Transcoder for Placeholder {
        fn close(&self) {}
    }
    Rc::new(|host: TranscoderHost| {
        let renditions: Vec<serde_json::Value> = host
            .plan
            .renditions
            .iter()
            .map(|r| {
                json!({
                    "role": match r.role {
                        RenditionRole::Transcode => "transcode",
                        RenditionRole::Compat => "compat",
                    },
                    "height": r.height,
                    "bitrate": r.bitrate,
                })
            })
            .collect();
        host.logger.info(
            "transcoder placeholder: plan accepted, no output",
            &[
                ("renditions", serde_json::Value::Array(renditions)),
                ("audioTranscode", json!(host.plan.audio.transcode)),
            ],
        );
        Rc::new(Placeholder) as Rc<dyn Transcoder>
    })
}

/// The capacity of `createTranscodeRuntime` (`node:src/transcode/index.ts:42`): `encoder: none` has the limit 0 whatever
/// `maxEncoders` says; otherwise `maxEncoders`.
pub fn create_transcode_capacity(config: &TranscodeConfig) -> Rc<TranscodeCapacity> {
    TranscodeCapacity::new(if config.encoder == TranscodeEncoder::None {
        0
    } else {
        config.max_encoders as usize
    })
}

/// The node's transcoding state: capacity (D20), encoder probe (D21) and the transcoder factory (the FFmpeg transcoder,
/// D15-D19).
pub struct TranscodeRuntime {
    pub config: TranscodeConfig,
    pub capacity: Rc<TranscodeCapacity>,
    pub probe: EncoderProbe,
    pub factory: TranscoderFactory,
}

/// `TranscodeRuntimeOptions`' `hooks`: the §5 metrics (`engine_transcoder_failures_total`, `engine_transcoder_restarts_total`).
#[derive(Clone)]
pub struct TranscodeHooks {
    pub failure: Rc<dyn Fn()>,
    pub restart: Rc<dyn Fn()>,
}

#[derive(Default)]
pub struct TranscodeRuntimeOptions {
    /// Replaces the transcoder factory (tests).
    pub factory: Option<TranscoderFactory>,
    pub runner: Option<ProbeRunner>,
    /// Handed to the FFmpeg transcoder factory; the placeholder factory never fails or restarts.
    pub hooks: Option<TranscodeHooks>,
}

/// `createTranscodeRuntime(config, logger, opts)`.
pub fn create_transcode_runtime(
    config: &TranscodeConfig,
    logger: &Logger,
    opts: TranscodeRuntimeOptions,
) -> TranscodeRuntime {
    let capacity = create_transcode_capacity(config);
    let probe = EncoderProbe::new(
        config.into(),
        Rc::clone(&capacity),
        logger.clone(),
        opts.runner,
    );
    // `opts.factory ?? (encoder === "none" ? placeholder : createFfmpegTranscoderFactory({ probe, hooks }))`
    // (node:src/transcode/index.ts:44).
    let factory = opts.factory.unwrap_or_else(|| {
        if config.encoder == TranscodeEncoder::None {
            placeholder_transcoder_factory()
        } else {
            create_ffmpeg_transcoder_factory(TranscoderDeps {
                probe: Rc::new(probe.clone()),
                hooks: opts.hooks.clone(),
                mono: None,
                start_session: None,
            })
        }
    });
    TranscodeRuntime {
        config: config.clone(),
        capacity,
        probe,
        factory,
    }
}

/// `pipelineTranscode(rt, info)`: the `PipelineDeps.transcode` of a connection (`None` when the connection holds no lease, i.e.
/// no transcoding support is wired).
pub fn pipeline_transcode(rt: &TranscodeRuntime, info: &IngestInfo) -> Option<PipelineTranscode> {
    let t = info.transcode.as_ref()?;
    Some(PipelineTranscode {
        connection_id: info.connection_id.clone(),
        stream_id: info.stream_id.clone(),
        config: rt.config.clone(),
        ladder: t.ladder.clone(),
        lease: Rc::clone(&t.lease),
        factory: Rc::clone(&rt.factory),
    })
}
