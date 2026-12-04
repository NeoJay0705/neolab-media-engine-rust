//! Transcoding plan and capacity (design §5: `types`, `capacity`, `plan` in M1; the rest is M3).

pub mod capacity;
pub mod plan;
pub mod types;

use std::rc::Rc;

use crate::config::{TranscodeConfig, TranscodeEncoder};
use capacity::TranscodeCapacity;

/// The capacity of `createTranscodeRuntime` (`node:src/transcode/index.ts:42`): `encoder: none` has the limit 0 whatever
/// `maxEncoders` says; otherwise `maxEncoders`. (The probe and the transcoder factory of that function are M3.)
pub fn create_transcode_capacity(config: &TranscodeConfig) -> Rc<TranscodeCapacity> {
    TranscodeCapacity::new(if config.encoder == TranscodeEncoder::None {
        0
    } else {
        config.max_encoders as usize
    })
}
