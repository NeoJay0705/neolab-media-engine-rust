//! Recording (Node `src/recording/`): the object stores (`storage`, M4-T1) and the recorder (`recorder`, M4-T2).
//! Port of `src/recording/index.ts`: the re-exports.

pub mod recorder;
pub mod storage;

pub use crate::metadata::messages::RecordingMessage;
pub use recorder::{CloseWait, Notify, Recorder, RecorderOptions, RecorderStore};
pub use storage::*;
