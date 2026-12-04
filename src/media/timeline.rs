//! Port of `node:src/media/timeline.ts`.
//!
//! Timestamp timeline (P6 design §3.1, D1-D7): maps the raw 32-bit RTMP timestamp of each frame tag to an output time
//! in ms. Handles the 32-bit wrap (R3.14), small backward steps (R3.12) and large jumps (R3.13). Pure and
//! deterministic; the pipeline calls it for frame tags only (R3.11).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Track {
    Video,
    Audio,
}

impl Track {
    fn index(self) -> usize {
        match self {
            Track::Video => 0,
            Track::Audio => 1,
        }
    }
}

fn other(t: Track) -> Track {
    match t {
        Track::Video => Track::Audio,
        Track::Audio => Track::Video,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineKind {
    Ok,
    Jump,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimelineResult {
    pub kind: TimelineKind,
    /// Output time in ms; never negative, never decreasing per track.
    pub out_ms: i64,
    /// Video: ms the output time was moved forward (D5), to be subtracted from the composition offset. Audio: ms clamped (reported only).
    pub shift_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimelineConfig {
    pub tolerance_ms: i64,
    pub jump_ms: i64,
    /// Gap inserted between the old and the new range at a jump (hls.partTargetMs, D6).
    pub range_gap_ms: i64,
}

#[derive(Clone, Copy)]
struct TrackState {
    last_raw: u32,
    last_ext: i64,
    /// `None` until the first frame of the track.
    last_out: Option<i64>,
    offset: i64,
    range: i64,
    pending_shift: i64,
    /// Last forward step in ms (D6); 0 until the track has one. Kept across a jump: the frame interval does not change.
    step: i64,
}

const INITIAL: TrackState = TrackState {
    last_raw: 0,
    last_ext: 0,
    last_out: None,
    offset: 0,
    range: 0,
    pending_shift: 0,
    step: 0,
};

pub struct Timeline {
    st: [TrackState; 2],
    range_counter: i64,
    cfg: TimelineConfig,
}

impl Timeline {
    pub fn new(cfg: TimelineConfig) -> Timeline {
        Timeline {
            st: [INITIAL, INITIAL],
            range_counter: 0,
            cfg,
        }
    }

    /// `raw`: the 32-bit RTMP timestamp of the frame tag.
    pub fn map(&mut self, track: Track, raw: u32) -> TimelineResult {
        let mut s = self.st[track.index()];
        let o = self.st[other(track).index()];
        let jump = self.cfg.jump_ms;

        // D2: serial-number arithmetic on the 32-bit timestamp.
        let ext = if s.last_out.is_none() {
            i64::from(raw)
        } else {
            s.last_ext + i64::from(raw.wrapping_sub(s.last_raw) as i32)
        };
        s.last_raw = raw;
        s.last_ext = ext;

        // D7: track start.
        let Some(last_out) = s.last_out else {
            if o.last_out.is_none() {
                s.offset = 0;
                s.range = self.range_counter;
                self.range_counter += 1;
            } else {
                let out = ext + o.offset;
                if out >= 0 && (out - o.last_out.unwrap_or(0)).abs() <= jump {
                    s.offset = o.offset;
                } else {
                    s.offset = o.last_out.unwrap_or(0) - ext;
                }
                s.range = o.range;
            }
            s.pending_shift = 0;
            s.step = 0;
            let out = ext + s.offset;
            s.last_out = Some(out);
            self.st[track.index()] = s;
            return TimelineResult {
                kind: TimelineKind::Ok,
                out_ms: out,
                shift_ms: 0,
            };
        };

        let mut out = ext + s.offset;
        let d = out - s.pending_shift - last_out; // D4: the step check excludes the pending shift
        s.pending_shift = 0;

        let mut forward = d; // forward step for D6 (before D5)
        if !(d >= -self.cfg.tolerance_ms && d <= jump) {
            let mut adopted = false;
            if let Some(o_last_out) = o.last_out {
                if o.range != s.range {
                    let retry = ext + o.offset;
                    if retry >= 0 && retry >= last_out - jump && (retry - o_last_out).abs() <= jump
                    {
                        s.offset = o.offset;
                        s.range = o.range;
                        out = retry;
                        forward = retry - last_out;
                        adopted = true;
                    }
                }
            }
            if !adopted {
                self.st[track.index()] = s;
                return self.jump(track, ext);
            }
        }

        // D5: small backward step (or equal video DTS).
        let mut shift_ms = 0;
        if track == Track::Video {
            if out <= last_out {
                shift_ms = last_out + 1 - out;
                out = last_out + 1;
            }
        } else if out < last_out {
            shift_ms = last_out - out;
            out = last_out;
        }
        if forward > 0 {
            s.step = forward;
        }
        s.last_out = Some(out);
        self.st[track.index()] = s;
        TimelineResult {
            kind: TimelineKind::Ok,
            out_ms: out,
            shift_ms,
        }
    }

    /// D6: starts a new range for `track`; the other track (if it has a position) is advanced by the distance from where the frame would have been on the old clock (lastOut + step).
    fn jump(&mut self, track: Track, ext: i64) -> TimelineResult {
        let si = track.index();
        let oi = other(track).index();
        let prev = self.st[si].last_out.unwrap_or(0);
        let start = prev.max(self.st[oi].last_out.unwrap_or(0)) + self.cfg.range_gap_ms;
        self.st[si].offset = start - ext;
        self.range_counter += 1;
        self.st[si].range = self.range_counter;
        self.st[si].last_out = Some(start);
        if self.st[oi].last_out.is_some() {
            // The jumping frame would have been one frame interval after `prev` on the old clock.
            let delta = start - (prev + self.st[si].step.min(self.cfg.range_gap_ms));
            self.st[oi].offset += delta;
            self.st[oi].pending_shift += delta;
        }
        TimelineResult {
            kind: TimelineKind::Jump,
            out_ms: start,
            shift_ms: 0,
        }
    }
}
