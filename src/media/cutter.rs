//! Port of `node:src/media/cutter.ts`.
//!
//! Part cutter (P1 design §6.1, P8 part rules) in follow mode (P9 D8): segment starts and ends come from the scheduler's
//! commands (via the rendition); the cutter cuts parts, carries audio, and emits parts, hints and segment events. A part
//! is cut when a video frame arrives; the previous frame is held until the next one gives its duration.
//!
//! Ownership (design P1): the methods take `&self` and the state lives in a `RefCell`, released before every call into the
//! output, because the output (the rendition) may call back into the cutter's owner while a method runs.

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

use serde_json::json;

use super::fmp4::{AudioSample, VideoSample};
use super::js_round;
use crate::log::Logger;

/// Duration of a flushed video frame when no previous duration is known (1/30 s at 90 kHz).
pub const DEFAULT_VIDEO_DURATION: i64 = 3000;
/// RTMP timestamps are integer ms, so frame gaps jitter by up to 1 ms (e.g. 16/17 ms at 60 fps). The part-length
/// prediction adds 1 ms (90 ticks) so that jitter can never push a part past PART-TARGET.
const JITTER_MARGIN_TICKS: i64 = 90;
const VIDEO_TICKS_PER_SEC: f64 = 90000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CutterConfig {
    pub part_target_ticks: i64,
    pub segment_target_ticks: i64,
    pub max_segment_ticks: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutterPart {
    pub msn: u64,
    pub index: u32,
    pub duration_ticks: i64,
    pub independent: bool,
    pub video: Vec<VideoSample>,
    pub audio: Vec<AudioSample>,
    /// `true` only on a gap part (P9 D13): no samples. (Node: `gap?: true`.)
    pub gap: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentStart {
    pub msn: u64,
    pub start_dts: i64,
    pub discontinuity: bool,
}

/// The (msn, index) of the part that will follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hint {
    pub msn: u64,
    pub index: u32,
}

/// `video_frames` video samples were emitted in the segment; `first_video_dts` / `last_video_dts` are the real DTS (ticks)
/// of the first and last of them (both 0 when there were none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentEnd {
    pub msn: u64,
    pub duration_ticks: i64,
    pub video_frames: u64,
    pub first_video_dts: i64,
    pub last_video_dts: i64,
    /// A gap segment (Node: `gap?: true`).
    pub gap: bool,
}

pub trait CutterOutput {
    fn segment_start(&self, s: SegmentStart);
    fn part(&self, p: CutterPart);
    /// Emitted after a non-final part: the (msn, index) of the part that will follow.
    fn hint(&self, next: Hint);
    fn segment_end(&self, s: SegmentEnd);
}

/// A segment boundary decided by the scheduler: the keyframe passed to `push_video` starts segment `msn`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boundary {
    pub msn: u64,
    pub discontinuity: bool,
}

/// Options of `begin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeginOptions {
    pub msn: u64,
    pub discontinuity: bool,
    pub audio_rate: u32,
    pub audio_frame_samples: u32,
    /// Also announce part 0 of the segment (a follower resuming after gap parts).
    pub hint: bool,
}

/// What Node throws as a plain `Error` (a caller bug: the connection closes as an internal error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutterError {
    pub message: String,
}

impl fmt::Display for CutterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CutterError {}

fn err(message: &str) -> CutterError {
    CutterError {
        message: message.to_string(),
    }
}

struct OpenPart {
    index: u32,
    start_dts: i64,
    independent: bool,
    video: Vec<VideoSample>,
    audio: Vec<AudioSample>,
}

struct OpenSegment {
    msn: u64,
    /// Node assigns it (cutter.ts:280) and never reads it.
    #[allow(dead_code)]
    start_dts: i64,
    duration_ticks: i64,
    video_frames: u64,
    first_video_dts: i64,
    last_video_dts: i64,
    /// DTS (ticks) where everything emitted so far in the segment ends (video samples and gap parts).
    end_dts: i64,
    /// Index of the next part.
    next_index: u32,
    /// A gap part was emitted: a gap segment (P9 D13).
    gap: bool,
}

impl OpenSegment {
    fn new(msn: u64, start_dts: i64) -> OpenSegment {
        OpenSegment {
            msn,
            start_dts,
            duration_ticks: 0,
            video_frames: 0,
            first_video_dts: 0,
            last_video_dts: 0,
            end_dts: start_dts,
            next_index: 0,
            gap: false,
        }
    }
}

struct State {
    seg: Option<OpenSegment>,
    part: Option<OpenPart>,
    held_v: Option<VideoSample>,
    held_a: Option<AudioSample>,
    last_video_duration: i64,
    audio_rate: f64,
    audio_frame_samples: i64,
}

pub struct Cutter {
    cfg: CutterConfig,
    out: Rc<dyn CutterOutput>,
    logger: Logger,
    st: RefCell<State>,
}

impl Cutter {
    pub fn new(cfg: CutterConfig, out: Rc<dyn CutterOutput>, logger: Logger) -> Cutter {
        Cutter {
            cfg,
            out,
            logger,
            st: RefCell::new(State {
                seg: None,
                part: None,
                held_v: None,
                held_a: None,
                last_video_duration: DEFAULT_VIDEO_DURATION,
                audio_rate: 48000.0,
                audio_frame_samples: 1024,
            }),
        }
    }

    /// True while a segment is open.
    pub fn open(&self) -> bool {
        self.st.borrow().seg.is_some()
    }

    /// The DTS (ticks) where the open segment's emitted content ends; 0 when no segment is open.
    pub fn segment_end_dts(&self) -> i64 {
        self.st.borrow().seg.as_ref().map_or(0, |s| s.end_dts)
    }

    /// Starts segment `opts.msn` with a keyframe while none is open (stream start, after a discontinuity, or recovery).
    pub fn begin(&self, first: VideoSample, opts: BeginOptions) -> Result<(), CutterError> {
        {
            let mut st = self.st.borrow_mut();
            if st.seg.is_some() {
                return Err(err("segment already open"));
            }
            st.audio_rate = f64::from(opts.audio_rate);
            st.audio_frame_samples = i64::from(opts.audio_frame_samples);
            st.last_video_duration = DEFAULT_VIDEO_DURATION;
            st.held_a = None;
        }
        self.start_segment(first, opts.msn, opts.discontinuity, Vec::new());
        if opts.hint {
            self.out.hint(Hint {
                msn: opts.msn,
                index: 0,
            });
        }
        Ok(())
    }

    /// Starts a gap segment (no media): its parts are added with `gap_part`.
    pub fn begin_gap(
        &self,
        msn: u64,
        start_dts: i64,
        discontinuity: bool,
    ) -> Result<(), CutterError> {
        {
            let mut st = self.st.borrow_mut();
            if st.seg.is_some() {
                return Err(err("segment already open"));
            }
            st.held_v = None;
            st.held_a = None;
            st.part = None;
            st.seg = Some(OpenSegment::new(msn, start_dts));
        }
        self.out.segment_start(SegmentStart {
            msn,
            start_dts,
            discontinuity,
        });
        Ok(())
    }

    /// Emits a gap part of `duration_ticks` into the open segment (no part may be open: see `suspend`). No hint.
    pub fn gap_part(&self, duration_ticks: i64) -> Result<(), CutterError> {
        let (msn, index) = {
            let mut st = self.st.borrow_mut();
            if st.part.is_some() {
                return Err(err("no gap segment open"));
            }
            let Some(seg) = st.seg.as_mut() else {
                return Err(err("no gap segment open"));
            };
            seg.duration_ticks += duration_ticks;
            seg.end_dts += duration_ticks;
            seg.gap = true;
            let index = seg.next_index;
            seg.next_index += 1;
            (seg.msn, index)
        };
        self.out.part(CutterPart {
            msn,
            index,
            duration_ticks,
            independent: false,
            video: Vec::new(),
            audio: Vec::new(),
            gap: true,
        });
        Ok(())
    }

    /// Closes the open part (flushing buffered samples) but keeps the segment open for gap parts. No hint.
    pub fn suspend(&self) {
        {
            let st = self.st.borrow();
            if st.seg.is_none() || st.part.is_none() {
                return;
            }
        }
        self.close_part(0, true);
        self.st.borrow_mut().part = None;
    }

    /// Adds the next video frame. With `boundary`, `f` is a keyframe that ends the open segment and starts segment
    /// `boundary.msn` (the scheduler decided it).
    pub fn push_video(&self, f: VideoSample, boundary: Option<Boundary>) {
        let (seg_msn, gap, frame_duration, split) = {
            let st = self.st.borrow();
            let (Some(seg), Some(part), Some(p)) = (&st.seg, &st.part, &st.held_v) else {
                return;
            };
            // Only a normal inter-frame gap is a frame duration; a congestion gap (> PART-TARGET) or a zero gap must neither
            // widen the flush duration of the held frame nor the part-length prediction.
            let gap = f.dts - p.dts;
            let frame_duration = if gap > 0 && gap <= self.cfg.part_target_ticks {
                gap
            } else {
                st.last_video_duration
            };
            // Variable frame gaps: the prediction made when p arrived assumed a smaller p -> f gap. If adding p would end the
            // part past PART-TARGET, close the part before p instead (when it then still lasts 85 % of PART-TARGET, or is
            // INDEPENDENT), so that the part never exceeds PART-TARGET.
            let split = !part.video.is_empty()
                && gap <= self.cfg.part_target_ticks
                && f.dts - part.start_dts > self.cfg.part_target_ticks
                && ((p.dts - part.start_dts) as f64 >= 0.85 * self.cfg.part_target_ticks as f64
                    || part.independent);
            (seg.msn, gap, frame_duration, split)
        };

        if split {
            let (p_dts, p_keyframe, index) = {
                let st = self.st.borrow();
                let p = st.held_v.as_ref().expect("held frame");
                (p.dts, p.keyframe, st.part.as_ref().expect("part").index)
            };
            let carry = self.close_part(p_dts, false);
            let index = index + 1;
            self.st.borrow_mut().part = Some(OpenPart {
                index,
                start_dts: p_dts,
                independent: p_keyframe,
                video: Vec::new(),
                audio: carry,
            });
            self.out.hint(Hint {
                msn: seg_msn,
                index,
            });
        }

        let (part_start_dts, part_index, last_video_duration) = {
            let mut st = self.st.borrow_mut();
            let mut p = st.held_v.take().expect("held frame");
            p.duration = gap;
            st.last_video_duration = frame_duration;
            let part = st.part.as_mut().expect("part");
            part.video.push(p);
            (part.start_dts, part.index, st.last_video_duration)
        };

        if let Some(boundary) = boundary {
            let carry = self.close_part(f.dts, false);
            self.end_segment();
            self.start_segment(f, boundary.msn, boundary.discontinuity, carry);
            self.out.hint(Hint {
                msn: boundary.msn,
                index: 0,
            });
        } else if f.dts + last_video_duration + JITTER_MARGIN_TICKS - part_start_dts
            > self.cfg.part_target_ticks
        {
            let carry = self.close_part(f.dts, false);
            let index = part_index + 1;
            {
                let mut st = self.st.borrow_mut();
                st.part = Some(OpenPart {
                    index,
                    start_dts: f.dts,
                    independent: f.keyframe,
                    video: Vec::new(),
                    audio: carry,
                });
                st.held_v = Some(f);
            }
            self.out.hint(Hint {
                msn: seg_msn,
                index,
            });
        } else {
            self.st.borrow_mut().held_v = Some(f);
        }
    }

    pub fn push_audio(&self, a: AudioSample) {
        let mut st = self.st.borrow_mut();
        if st.seg.is_none() || st.part.is_none() {
            return;
        }
        if let Some(mut held) = st.held_a.take() {
            held.duration = a.dts - held.dts;
            st.part.as_mut().expect("part").audio.push(held);
        }
        st.held_a = Some(a);
    }

    /// Closes the open part and segment, flushing buffered samples. No hint is emitted, unless `hint_next` (the stream
    /// continues with a new segment): then the hint announces part 0 of the next segment.
    pub fn flush(&self, hint_next: bool) {
        let (msn, has_part) = {
            let st = self.st.borrow();
            let Some(seg) = &st.seg else {
                return;
            };
            (seg.msn, st.part.is_some())
        };
        if has_part {
            self.close_part(0, true);
        }
        self.end_segment();
        if hint_next {
            self.out.hint(Hint {
                msn: msn + 1,
                index: 0,
            });
        }
    }

    /// Discards the open segment without emitting anything (nothing of it was published).
    pub fn reset(&self) {
        let mut st = self.st.borrow_mut();
        st.seg = None;
        st.part = None;
        st.held_v = None;
        st.held_a = None;
    }

    fn start_segment(
        &self,
        f: VideoSample,
        msn: u64,
        discontinuity: bool,
        carry_audio: Vec<AudioSample>,
    ) {
        let start_dts = f.dts;
        self.st.borrow_mut().seg = Some(OpenSegment::new(msn, start_dts));
        self.out.segment_start(SegmentStart {
            msn,
            start_dts,
            discontinuity,
        });
        let mut st = self.st.borrow_mut();
        st.part = Some(OpenPart {
            index: 0,
            start_dts,
            independent: f.keyframe,
            video: Vec::new(),
            audio: carry_audio,
        });
        st.held_v = Some(f);
    }

    fn end_segment(&self) {
        let seg = {
            let mut st = self.st.borrow_mut();
            let seg = st.seg.take().expect("open segment");
            st.part = None;
            seg
        };
        self.out.segment_end(SegmentEnd {
            msn: seg.msn,
            duration_ticks: seg.duration_ticks,
            video_frames: seg.video_frames,
            first_video_dts: seg.first_video_dts,
            last_video_dts: seg.last_video_dts,
            gap: seg.gap,
        });
    }

    /// Emits the open part. For a cut at `cut_dts` (video ticks) the part gets the audio samples with DTS before the
    /// cut; the rest is returned to be carried into the next part. A final flush takes everything.
    fn close_part(&self, cut_dts: i64, final_: bool) -> Vec<AudioSample> {
        let (part, msn, duration_ticks, carry) = {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let seg = st.seg.as_mut().expect("open segment");
            let part = st.part.as_mut().expect("open part");
            let mut audio = std::mem::take(&mut part.audio);
            let mut video = std::mem::take(&mut part.video);
            let mut carry: Vec<AudioSample> = Vec::new();
            if final_ {
                if let Some(mut held) = st.held_v.take() {
                    held.duration = st.last_video_duration;
                    video.push(held);
                }
                if let Some(mut held) = st.held_a.take() {
                    held.duration = st.audio_frame_samples;
                    audio.push(held);
                }
            } else {
                let cut = cut_dts as f64 * st.audio_rate;
                let before = |a: &AudioSample| a.dts as f64 * VIDEO_TICKS_PER_SEC < cut;
                match audio.iter().position(|a| !before(a)) {
                    Some(idx) => carry = audio.split_off(idx),
                    None => {
                        if st.held_a.as_ref().is_some_and(before) {
                            let mut held = st.held_a.take().expect("held audio");
                            held.duration = st.audio_frame_samples;
                            audio.push(held);
                        }
                    }
                }
            }
            let duration_ticks: i64 = video.iter().map(|s| s.duration).sum();
            seg.duration_ticks += duration_ticks;
            if let (Some(first), Some(last)) = (video.first(), video.last()) {
                if seg.video_frames == 0 {
                    seg.first_video_dts = first.dts;
                }
                seg.video_frames += video.len() as u64;
                seg.last_video_dts = last.dts;
                seg.end_dts = last.dts + last.duration;
            }
            seg.next_index = part.index + 1;
            let out = CutterPart {
                msn: seg.msn,
                index: part.index,
                duration_ticks,
                independent: part.independent,
                video,
                audio,
                gap: false,
            };
            (out, seg.msn, duration_ticks, carry)
        };
        if duration_ticks > self.cfg.part_target_ticks {
            self.logger.warn(
                "part_exceeds_target",
                &[
                    ("msn", json!(msn)),
                    ("index", json!(part.index)),
                    (
                        "durationMs",
                        json!(js_round(duration_ticks as f64 / 90.0) as i64),
                    ),
                    (
                        "targetMs",
                        json!(js_round(self.cfg.part_target_ticks as f64 / 90.0) as i64),
                    ),
                ],
            );
        }
        self.out.part(part);
        carry
    }
}
