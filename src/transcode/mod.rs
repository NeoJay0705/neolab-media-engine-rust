//! Transcoding plan and capacity (design §5: `types`, `capacity`, `plan` in M1; M3-T2: the rest of `types` and the placeholder
//! factory of `index`; the rest of `index` and the other files are later M3 tasks).

pub mod capacity;
pub mod plan;
pub mod types;

use std::rc::Rc;

use serde_json::json;

use crate::config::{TranscodeConfig, TranscodeEncoder};
use capacity::TranscodeCapacity;
use plan::RenditionRole;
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
/// `maxEncoders` says; otherwise `maxEncoders`. (The probe and the transcoder factory of that function are M3.)
pub fn create_transcode_capacity(config: &TranscodeConfig) -> Rc<TranscodeCapacity> {
    TranscodeCapacity::new(if config.encoder == TranscodeEncoder::None {
        0
    } else {
        config.max_encoders as usize
    })
}
