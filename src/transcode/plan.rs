//! Port of `node:src/transcode/plan.ts`.

use super::types::LadderEntry;

/// Video codecs of the source: `node:src/media/avc.ts:4` (`VideoCodec`). Moves to `media::avc` with T5, which re-exports it here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    Avc1,
    Hvc1,
    Av01,
}

/// Source audio codecs (P9 D18). Only `aac` parses until T8 adds the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    Opus,
    Flac,
    Ac3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// What the plan needs to know about the source at T2 (and again at a source resolution change).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanSource {
    /// Primary video track size (cropping applied) and codec.
    pub width: u32,
    pub height: u32,
    pub video_codec: VideoCodec,
    pub audio_codec: AudioCodec,
    /// Multitrack video input (R5.9): the hook ladder is ignored.
    pub multitrack: bool,
    /// Sizes of the extra multitrack video tracks that are H.264 (R5.10).
    pub h264_tracks: Vec<Size>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenditionRole {
    Transcode,
    Compat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedRendition {
    /// Stable id inside the plan: `compat`, or `t<ladder index>`.
    pub key: String,
    pub role: RenditionRole,
    pub width: u32,
    pub height: u32,
    /// bit/s
    pub bitrate: u64,
    /// Frame rate cap; `None` = the source frame rate (compat; the rate is measured by the session, D15).
    pub max_frame_rate: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlannedAudio {
    pub transcode: bool,
    pub bitrate: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscodePlan {
    pub source: PlanSource,
    /// Compat first (top resolution), then the ladder entries in hook order.
    pub renditions: Vec<PlannedRendition>,
    pub audio: PlannedAudio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanOptions {
    pub compat_bitrate_kbps: u64,
    pub audio_bitrate_kbps: u64,
}

/// Encoders the plan needs (D20): one per video rendition plus one for the AAC encoder.
pub fn plan_units(plan: &TranscodePlan) -> usize {
    plan.renditions.len() + usize::from(plan.audio.transcode)
}

/// True when the plan has anything to run.
pub fn plan_has_work(plan: &TranscodePlan) -> bool {
    plan_units(plan) > 0
}

/// `Math.round`: halves round toward +Infinity.
fn js_round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// `height × source aspect`, rounded to an even number (D15).
pub fn scaled_width(height: u32, source_width: u32, source_height: u32) -> u32 {
    let w = js_round(f64::from(height) * f64::from(source_width) / f64::from(source_height) / 2.0)
        * 2.0;
    w.max(2.0) as u32
}

/// R5.10: an H.264 rendition at the top resolution exists when the primary is H.264 or an H.264 track has its size.
fn has_h264_top(s: &PlanSource) -> bool {
    s.video_codec == VideoCodec::Avc1
        || s.h264_tracks
            .iter()
            .any(|t| t.width == s.width && t.height == s.height)
}

fn compat_of(s: &PlanSource, o: &PlanOptions) -> PlannedRendition {
    PlannedRendition {
        key: "compat".to_string(),
        role: RenditionRole::Compat,
        width: s.width,
        height: s.height,
        bitrate: o.compat_bitrate_kbps * 1000,
        max_frame_rate: None,
    }
}

/// D19 at T2: filters the ladder by the source height, adds the compatibility rendition, decides the audio.
pub fn plan_transcode(
    ladder: &[LadderEntry],
    source: &PlanSource,
    opts: &PlanOptions,
) -> TranscodePlan {
    let mut renditions: Vec<PlannedRendition> = Vec::new();
    if !has_h264_top(source) {
        renditions.push(compat_of(source, opts));
    }
    if !source.multitrack {
        for (i, e) in ladder.iter().enumerate() {
            if e.height >= source.height {
                continue; // R5.9: never at or above the source
            }
            renditions.push(PlannedRendition {
                key: format!("t{i}"),
                role: RenditionRole::Transcode,
                width: scaled_width(e.height, source.width, source.height),
                height: e.height,
                bitrate: u64::from(e.bitrate),
                max_frame_rate: Some(e.max_frame_rate),
            });
        }
    }
    TranscodePlan {
        source: source.clone(),
        renditions,
        audio: PlannedAudio {
            transcode: source.audio_codec != AudioCodec::Aac,
            bitrate: opts.audio_bitrate_kbps * 1000,
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanUpdate {
    pub plan: TranscodePlan,
    /// Renditions of the old plan that are gone (each releases one unit).
    pub removed: Vec<PlannedRendition>,
    /// The compat rendition with its new size, when it exists.
    pub retargeted: Option<PlannedRendition>,
}

/// D19 on a source resolution change: the compat rendition follows the new resolution, transcode renditions whose height is
/// no longer below the source are removed, none are added. The audio decision is kept.
pub fn update_plan(plan: &TranscodePlan, source: &PlanSource) -> PlanUpdate {
    let mut removed = Vec::new();
    let mut kept: Vec<PlannedRendition> = Vec::new();
    let mut retargeted = None;
    for r in &plan.renditions {
        if r.role == RenditionRole::Compat {
            let t = PlannedRendition {
                width: source.width,
                height: source.height,
                ..r.clone()
            };
            retargeted = Some(t.clone());
            kept.push(t);
        } else if r.height < source.height {
            kept.push(PlannedRendition {
                width: scaled_width(r.height, source.width, source.height),
                ..r.clone()
            });
        } else {
            removed.push(r.clone());
        }
    }
    PlanUpdate {
        plan: TranscodePlan {
            source: source.clone(),
            renditions: kept,
            audio: plan.audio,
        },
        removed,
        retargeted,
    }
}
