//! Port of `node:src/media/scheduler.ts`.
//!
//! Per-connection segment scheduler (P9 design D7). Fed by the primary video frames (after the P6 timeline), it takes every
//! segment decision of the connection: stream start, the closing rule, the maximum segment check, discontinuities (config
//! change, timestamp jump, the pending state, a follower-requested one: D17), the PROGRAM-DATE-TIME anchor, the msn and the
//! cumulative discontinuity count. The decisions leave as an ordered command stream that every rendition (the primary
//! synchronously, delayed followers later) follows. All times are 90 kHz ticks.
//!
//! Ownership (design P1): the methods take `&self` and the state lives in a `RefCell`, released before every listener call,
//! because Node listeners call back into the scheduler while it emits (the primary's first part calls `markPublished`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::cutter::DEFAULT_VIDEO_DURATION;
use super::js_round;

/// `frame` result when R5.1 is violated (the caller fails the connection with this detail).
pub const SEGMENT_TOO_LONG: &str = "segment_too_long";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// The next `start` closes it (its keyPts == endPts).
    Keyframe,
    /// A discontinuity or the end of the stream closes it.
    Flush,
    /// Nothing of the segment was published (pre-ready config change / jump / close): drop it; the next `start` reuses `msn`.
    /// (An addition to D7's `keyframe | flush`.)
    Discard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchedulerCommand {
    Start {
        msn: u64,
        /// DTS / PTS of the segment's first (key) frame.
        key_dts: i64,
        key_pts: i64,
        /// The segment follows a discontinuity (config change, timestamp jump, or a follower-requested one).
        discontinuity: bool,
        /// Epoch ms of the segment's first frame.
        program_date_time: i64,
        /// Discontinuities in the segments before `msn` (the first discontinuity-sequence of a rendition starting here).
        disc_before: u64,
    },
    /// Monotonic: the highest PTS accepted into segment `msn` so far.
    Progress { msn: u64, pts: i64 },
    End {
        msn: u64,
        /// Where the segment ends on the PTS axis.
        end_pts: i64,
        reason: EndReason,
        /// `Flush` only: the stream continues with a new segment (a hint for it is due).
        hint_next: bool,
    },
}

pub struct SchedulerConfig {
    pub part_target_ticks: i64,
    pub segment_target_ticks: i64,
    pub max_segment_ticks: i64,
    /// Wall clock in epoch ms (for the PROGRAM-DATE-TIME anchor).
    pub now: Box<dyn Fn() -> i64>,
    /// A segment may start only while this is true (the codec configurations exist; transcoded audio: the AAC configuration).
    pub can_start: Box<dyn Fn() -> bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerFrame {
    pub dts: i64,
    pub pts: i64,
    pub keyframe: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscontinuityKind {
    Config,
    Jump,
}

pub type SchedulerListener = Rc<dyn Fn(&SchedulerCommand)>;

#[derive(Clone, Copy)]
struct Seg {
    msn: u64,
    start_dts: i64,
}

#[derive(Clone, Copy)]
struct Anchor {
    wall: i64,
    dts: i64,
}

struct State {
    seg: Option<Seg>,
    next_msn: u64,
    disc_count: u64,
    /// A source discontinuity closed the segment: the next keyframe starts a new one (P1 §5.4, P6 D8).
    pending: bool,
    /// A timestamp jump happened: re-anchor PROGRAM-DATE-TIME at the next start.
    rebase: bool,
    /// D17: the next not-yet-emitted start is a discontinuity.
    forced: bool,
    anchor: Option<Anchor>,
    is_published: bool,
    last_pushed_dts: i64,
    last_flushed_dts: i64,
    prev_dts: i64,
    max_pts: i64,
    last_video_duration: i64,
}

pub struct Scheduler {
    cfg: SchedulerConfig,
    listeners: Rc<RefCell<Vec<(u64, SchedulerListener)>>>,
    next_listener_id: Cell<u64>,
    st: RefCell<State>,
}

impl Scheduler {
    pub fn new(cfg: SchedulerConfig) -> Scheduler {
        Scheduler {
            cfg,
            listeners: Rc::new(RefCell::new(Vec::new())),
            next_listener_id: Cell::new(0),
            st: RefCell::new(State {
                seg: None,
                next_msn: 0,
                disc_count: 0,
                pending: false,
                rebase: false,
                forced: false,
                anchor: None,
                is_published: false,
                last_pushed_dts: 0,
                last_flushed_dts: 0,
                prev_dts: 0,
                max_pts: 0,
                last_video_duration: DEFAULT_VIDEO_DURATION,
            }),
        }
    }

    /// Receives every command emitted from now on, in order. Returns the unsubscribe function (it may be called more than
    /// once). `first`: the listener is called before every listener subscribed so far (the transcoder acts on a `start`
    /// before the primary sees it, D17).
    pub fn subscribe(&self, l: SchedulerListener, first: bool) -> Box<dyn Fn()> {
        let id = self.next_listener_id.get();
        self.next_listener_id.set(id + 1);
        if first {
            self.listeners.borrow_mut().insert(0, (id, l));
        } else {
            self.listeners.borrow_mut().push((id, l));
        }
        let listeners = Rc::clone(&self.listeners);
        Box::new(move || {
            let mut v = listeners.borrow_mut();
            if let Some(i) = v.iter().position(|(lid, _)| *lid == id) {
                v.remove(i);
            }
        })
    }

    /// True while a segment is open (a `start` was emitted and no `end` since).
    pub fn open(&self) -> bool {
        self.st.borrow().seg.is_some()
    }

    /// True once the primary published its first part.
    pub fn published(&self) -> bool {
        self.st.borrow().is_published
    }

    /// The primary published something (its first part): later config changes / jumps flush instead of discarding.
    pub fn mark_published(&self) {
        self.st.borrow_mut().is_published = true;
    }

    /// D17: the next `start` not yet emitted becomes a discontinuity for every rendition.
    pub fn request_discontinuity(&self) {
        self.st.borrow_mut().forced = true;
    }

    /// A source discontinuity: `Config` (a differing codec configuration) or `Jump` (R3.13 timestamp jump). Before the first
    /// part was published the open segment is discarded; later it is closed and the next keyframe starts a new segment with
    /// `discontinuity`.
    pub fn source_discontinuity(&self, kind: DiscontinuityKind) {
        let (published, seg, end_pts) = {
            let st = self.st.borrow();
            (st.is_published, st.seg, st.max_pts + st.last_video_duration)
        };
        if !published {
            if let Some(seg) = seg {
                self.emit(SchedulerCommand::End {
                    msn: seg.msn,
                    end_pts,
                    reason: EndReason::Discard,
                    hint_next: false,
                });
                let mut st = self.st.borrow_mut();
                st.next_msn = seg.msn;
                st.seg = None;
                st.anchor = None;
            }
            return;
        }
        if kind == DiscontinuityKind::Jump {
            self.st.borrow_mut().rebase = true;
        }
        let Some(seg) = seg else {
            return; // already pending: lastFlushedDts is kept
        };
        self.emit(SchedulerCommand::End {
            msn: seg.msn,
            end_pts,
            reason: EndReason::Flush,
            hint_next: true,
        });
        let mut st = self.st.borrow_mut();
        st.seg = None;
        st.last_flushed_dts = st.last_pushed_dts;
        st.pending = true;
    }

    /// End of the connection: the open segment is closed (published) or discarded (nothing published).
    pub fn close(&self) {
        let (seg, published, end_pts) = {
            let st = self.st.borrow();
            (st.seg, st.is_published, st.max_pts + st.last_video_duration)
        };
        let Some(seg) = seg else {
            return;
        };
        self.emit(SchedulerCommand::End {
            msn: seg.msn,
            end_pts,
            reason: if published {
                EndReason::Flush
            } else {
                EndReason::Discard
            },
            hint_next: false,
        });
        let mut st = self.st.borrow_mut();
        if !st.is_published {
            st.next_msn = seg.msn;
        }
        st.seg = None;
    }

    /// Feeds the next primary video frame (DTS order). Returns `Some(SEGMENT_TOO_LONG)` when R5.1 is violated (the caller
    /// fails the connection).
    pub fn frame(&self, f: SchedulerFrame) -> Option<&'static str> {
        let seg = self.st.borrow().seg;
        if let Some(seg) = seg {
            let (closing, max_pts) = {
                let mut st = self.st.borrow_mut();
                let since_segment = f.dts - seg.start_dts;
                // Only a normal inter-frame gap is a frame duration; a congestion gap (> PART-TARGET) or a zero gap must neither
                // widen the keyframe tolerance below nor the flush duration of the last frame.
                let gap = f.dts - st.prev_dts;
                let frame_duration = if gap > 0 && gap <= self.cfg.part_target_ticks {
                    gap
                } else {
                    st.last_video_duration
                };
                // RTMP timestamps are integer ms: a keyframe at 1999 ms must still close a 2000 ms segment, so the target is
                // relaxed by half of the last video frame duration.
                let closing = f.keyframe
                    && (since_segment as f64)
                        >= self.cfg.segment_target_ticks as f64 - frame_duration as f64 / 2.0;
                // A closing frame ends the segment at f.dts. Any other frame may be the last one (flush on close / config change),
                // which would end the segment at f.dts + its duration: that must not exceed the maximum either (EXTINF, rounded,
                // must be <= TARGETDURATION).
                if since_segment > self.cfg.max_segment_ticks
                    || (!closing && since_segment + frame_duration > self.cfg.max_segment_ticks)
                {
                    return Some(SEGMENT_TOO_LONG);
                }
                st.last_video_duration = frame_duration;
                st.last_pushed_dts = f.dts;
                st.prev_dts = f.dts;
                st.max_pts = st.max_pts.max(f.pts);
                (closing, st.max_pts)
            };
            if closing {
                self.emit(SchedulerCommand::End {
                    msn: seg.msn,
                    end_pts: f.pts,
                    reason: EndReason::Keyframe,
                    hint_next: true,
                });
                let forced = self.st.borrow().forced;
                self.start(f, forced);
            } else {
                self.emit(SchedulerCommand::Progress {
                    msn: seg.msn,
                    pts: max_pts,
                });
            }
            return None;
        }
        // D9 of P6: R5.1 also bounds the wait for the first keyframe after a discontinuity.
        {
            let st = self.st.borrow();
            if st.pending && f.dts - st.last_flushed_dts > self.cfg.max_segment_ticks {
                return Some(SEGMENT_TOO_LONG);
            }
        }
        // No open segment: stream start (P1 §5.5) or pending discontinuity (§5.4, R3.13). Wait for a keyframe with the configurations.
        if !f.keyframe || !(self.cfg.can_start)() {
            return None;
        }
        let need_anchor = {
            let st = self.st.borrow();
            st.rebase || st.anchor.is_none()
        };
        let wall = if need_anchor {
            Some((self.cfg.now)())
        } else {
            None
        };
        let discontinuity = {
            let mut st = self.st.borrow_mut();
            let discontinuity = st.pending || st.forced;
            st.pending = false;
            if let Some(wall) = wall {
                st.anchor = Some(Anchor { wall, dts: f.dts });
                st.rebase = false;
            }
            st.last_video_duration = DEFAULT_VIDEO_DURATION;
            st.last_pushed_dts = f.dts;
            st.prev_dts = f.dts;
            discontinuity
        };
        self.start(f, discontinuity);
        None
    }

    fn start(&self, f: SchedulerFrame, discontinuity: bool) {
        let (msn, anchor, disc_before) = {
            let mut st = self.st.borrow_mut();
            st.forced = false;
            let msn = st.next_msn;
            st.next_msn += 1;
            st.seg = Some(Seg {
                msn,
                start_dts: f.dts,
            });
            st.max_pts = f.pts;
            (
                msn,
                st.anchor.expect("anchor is set before a start"),
                st.disc_count,
            )
        };
        self.emit(SchedulerCommand::Start {
            msn,
            key_dts: f.dts,
            key_pts: f.pts,
            discontinuity,
            program_date_time: js_round(anchor.wall as f64 + (f.dts - anchor.dts) as f64 / 90.0)
                as i64,
            disc_before,
        });
        if discontinuity {
            self.st.borrow_mut().disc_count += 1;
        }
    }

    fn emit(&self, c: SchedulerCommand) {
        let snapshot: Vec<SchedulerListener> = self
            .listeners
            .borrow()
            .iter()
            .map(|(_, l)| Rc::clone(l))
            .collect();
        for l in snapshot {
            l(&c);
        }
    }
}
