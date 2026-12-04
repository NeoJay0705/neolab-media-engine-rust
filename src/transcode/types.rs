//! Port of `node:src/transcode/types.ts` (the part that does not depend on modules that are not ported yet).
//!
//! Not ported here: `TranscoderHost`, `Transcoder` and `TranscoderFactory`. They are the interface between the media
//! pipeline and the FFmpeg session and are made of types of `media` (T5), `hls` (T6), `log` handles of those modules and
//! the M3 transcoder; M1 has no transcoder (`transcode.encoder` other than `none` is rejected at start, design N6).
//! They are added together with the first module that implements them.

use std::rc::Rc;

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
