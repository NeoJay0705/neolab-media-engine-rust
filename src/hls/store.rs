//! Port of `node:src/hls/store.ts`: the HLS state of every connection, fed by the media pipeline (`PipelineOutput`) and
//! read by the HTTP layer, the held-request registry (`waiters`) and the metadata hub (`StoreObserver`).
//!
//! Ownership (design P1): the store is a handle (`HlsStore`, an `Rc`); each connection is an `Rc<ConnectionState>` and each
//! rendition an `Rc<RenditionState>` whose mutable state lives in a `RefCell` that is never borrowed across a call into
//! the observer, a listener or another rendition (they call back into `snapshot` / `get`). Observer and listener calls
//! happen after the state was changed, as in Node.
//!
//! P3: `queueMicrotask` (store.ts:777) is `evloop::queue_microtask`, the retention `setTimeout` is `evloop::set_timeout_oneshot`.
//! `t.unref()` has no counterpart: the Rust process exits when `main` returns, not when no timer is left.
//!
//! Data path (design §4): parts are `Bytes`; `RenditionState::get_segment` returns the list of the part `Bytes` of the
//! segment (valid as one resource because of default-base-is-moof), never a concatenation.
//!
//! Errors thrown by an observer (Node: caught and logged) are `Err(message)` returned by the observer methods; a panic in
//! a listener is caught (`catch_unwind`) and logged as Node logs a thrown error.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use bytes::Bytes;
use serde_json::json;

use super::playlist::segment_duration;
use crate::config::HlsConfig;
use crate::evloop::{self, TimerId};
use crate::log::{Logger, MonoClock, mono_clock};
use crate::media::cutter::Hint;
use crate::media::js_round;
pub use crate::media::rendition::{
    InitInfo, PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
    RenditionFactory, RenditionOutput, RenditionRole, RenditionSpec,
};

#[derive(Clone, Debug, PartialEq)]
pub struct PartRec {
    pub index: u32,
    pub duration_sec: f64,
    pub independent: bool,
    /// Empty for a gap part.
    pub bytes: Bytes,
    /// A gap part (P9 D13): `GAP=YES`, no media; its URI answers 404.
    pub gap: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SegmentRec {
    pub msn: u64,
    pub init_version: u32,
    pub discontinuity: bool,
    /// Epoch ms of the segment's first sample.
    pub program_date_time: i64,
    pub parts: Vec<PartRec>,
    pub complete: bool,
    /// Seconds; final once `complete`.
    pub duration_sec: f64,
    /// Measured frames per second (design P5 D4); 0 = unknown. Set by `segment_end`; stays 0 for a segment completed by `end()`.
    pub frame_rate: f64,
}

/// A segment with any gap part is a gap segment (P9 D13): `#EXT-X-GAP`, its URI answers 404.
pub fn segment_has_gap(s: &SegmentRec) -> bool {
    s.parts.iter().any(|p| p.gap)
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaylistView<'a> {
    /// EXT-X-TARGETDURATION, whole seconds.
    pub target_duration: u64,
    pub part_target_sec: f64,
    pub media_sequence: u64,
    pub discontinuity_sequence: u64,
    pub segments: Cow<'a, [SegmentRec]>,
    pub hint: Option<Hint>,
    pub ended: bool,
}

/// Metadata-stream view of a part: the byte length instead of the bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct PartSnapshot {
    pub index: u32,
    pub duration_sec: f64,
    pub independent: bool,
    pub bytes: usize,
    /// Node: present (true) only on a gap part.
    pub gap: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SegmentSnapshot {
    pub msn: u64,
    pub init_version: u32,
    pub discontinuity: bool,
    pub program_date_time: i64,
    pub complete: bool,
    pub duration_sec: f64,
    /// Complete segments only: round(bytes * 8 / durationSec), 0 when the duration is 0.
    pub bitrate: Option<f64>,
    /// Complete segments only: `SegmentRec.frame_rate`.
    pub frame_rate: Option<f64>,
    pub parts: Vec<PartSnapshot>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InitSnapshot {
    pub version: u32,
    pub info: InitInfo,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenditionViewSnapshot {
    pub target_duration: u64,
    pub part_target_sec: f64,
    pub media_sequence: u64,
    pub discontinuity_sequence: u64,
    pub segments: Vec<SegmentSnapshot>,
    pub hint: Option<Hint>,
}

/// The state of one visible rendition, for the `stream` message.
#[derive(Clone, Debug, PartialEq)]
pub struct RenditionSnapshot {
    pub id: String,
    pub role: RenditionRole,
    pub track: Option<u32>,
    pub target_bitrate: Option<u64>,
    pub ended: bool,
    /// Removed from the connection (not listed in `master.m3u8`); `ended` is true too.
    pub removed: bool,
    pub view: RenditionViewSnapshot,
    /// All retained init versions, ascending.
    pub inits: Vec<InitSnapshot>,
}

/// The state of one visible connection, for the `stream` message (design P3 §3.2, §4.3; P9 D14).
#[derive(Clone, Debug, PartialEq)]
pub struct StoreSnapshot {
    pub stream_id: String,
    pub ver: u64,
    pub ended: bool,
    /// The renditions that have output, in id order (`"0"` first).
    pub renditions: Vec<RenditionSnapshot>,
}

/// One state change of a connection (design P3 §3.2; P9 D14). `gap` is Node's optional `gap?: true`.
#[derive(Clone, Debug, PartialEq)]
pub enum StoreChange {
    /// `discontinuity_sequence`: the rendition's EXT-X-DISCONTINUITY-SEQUENCE at its first segment (`discBefore`, D12).
    RenditionAdded {
        rendition: String,
        role: RenditionRole,
        track: Option<u32>,
        target_bitrate: Option<u64>,
        discontinuity_sequence: u64,
    },
    RenditionRemoved {
        rendition: String,
    },
    Init {
        rendition: String,
        version: u32,
        info: InitInfo,
    },
    SegmentStart {
        rendition: String,
        msn: u64,
        init_version: u32,
        discontinuity: bool,
        program_date_time: i64,
    },
    Part {
        rendition: String,
        msn: u64,
        index: u32,
        duration_sec: f64,
        independent: bool,
        bytes: usize,
        gap: bool,
    },
    Hint {
        rendition: String,
        msn: u64,
        index: u32,
    },
    /// `media_sequence` / `discontinuity_sequence`: the window after any eviction this segment end caused.
    SegmentEnd {
        rendition: String,
        msn: u64,
        duration_sec: f64,
        bitrate: f64,
        frame_rate: f64,
        media_sequence: u64,
        discontinuity_sequence: u64,
        gap: bool,
    },
    Ended,
}

impl StoreChange {
    /// The `type` of the Node change object.
    pub fn type_name(&self) -> &'static str {
        match self {
            StoreChange::RenditionAdded { .. } => "rendition_added",
            StoreChange::RenditionRemoved { .. } => "rendition_removed",
            StoreChange::Init { .. } => "init",
            StoreChange::SegmentStart { .. } => "segmentStart",
            StoreChange::Part { .. } => "part",
            StoreChange::Hint { .. } => "hint",
            StoreChange::SegmentEnd { .. } => "segmentEnd",
            StoreChange::Ended => "ended",
        }
    }
}

/// Receives every state change synchronously, after it was applied and `ver` was incremented. A connection that was
/// never visible (closed before its first segment) produces no call at all; changes that precede the first segmentStart
/// of the primary are reported just after it. `removed` does not change `ver`; `HlsStore::close()` calls nothing.
///
/// Several changes of one store operation (a rendition's first segmentStart reports `rendition_added`, its inits and the
/// segment start) are applied first and then reported in `ver` order, so while they are reported `snapshot(connection_id)`
/// already contains all of them.
///
/// An `Err` is Node's thrown error: the store logs `store observer failed` with the message and goes on.
pub trait StoreObserver {
    fn change(
        &self,
        connection_id: &str,
        stream_id: &str,
        ver: u64,
        change: &StoreChange,
    ) -> Result<(), String>;
    fn removed(&self, connection_id: &str, stream_id: &str) -> Result<(), String>;
}

/// round(bytes * 8 / durationSec) bit/s; 0 when the duration is 0.
fn segment_bitrate(seg: &SegmentRec) -> f64 {
    if seg.duration_sec.is_nan() || seg.duration_sec <= 0.0 {
        return 0.0;
    }
    let bytes: usize = seg.parts.iter().map(|p| p.bytes.len()).sum();
    js_round((bytes as f64 * 8.0) / seg.duration_sec)
}

/// Margin M (ms) added to every availability deadline of a removed segment.
const RETIRE_MARGIN_MS: f64 = 5000.0;

/// A segment removed from the playlist, readable (parts and whole segment) while the monotonic clock is at most
/// `deadline_ms`.
struct Retired {
    seg: SegmentRec,
    deadline_ms: i64,
}

/// Availability bookkeeping of one window segment, kept next to `RendInner::window` (same index, same length) and never
/// part of the playlist, a snapshot, a master entry or a store change.
#[derive(Clone, Debug, Default)]
struct SegAvail {
    /// Clock (ms) at its segment end; `None` until then (and for a segment completed by `end()`).
    listed_at: Option<i64>,
    /// The largest sum (s) of the complete segments of the window seen after an eviction while it is listed.
    longest: f64,
    /// Clock (ms) of the first event after which the playlist after it exceeds 3 x TARGETDURATION (its parts are no
    /// longer listed); cleared when a later event finds it within 3 x TARGETDURATION again.
    parts_unlisted_at: Option<i64>,
}

/// One line of `master.m3u8` (P9 D12).
#[derive(Clone, Debug, PartialEq)]
pub struct MasterEntry {
    /// Rendition directory relative to the connection directory: "" for the primary, "r<id>/" otherwise.
    pub dir: String,
    pub bandwidth: f64,
    pub codecs: String,
    pub width: u32,
    pub height: u32,
    /// 0 = unknown (no FRAME-RATE attribute).
    pub frame_rate: f64,
}

struct RendInner {
    window: Vec<SegmentRec>,
    /// `avail[k]` belongs to `window[k]`.
    avail: Vec<SegAvail>,
    retired: Vec<Retired>,
    inits: BTreeMap<u32, (Bytes, InitInfo)>,
    /// Inits that arrived before the first segmentStart: reported with it (design P3 §3.2).
    held_inits: Vec<(u32, InitInfo)>,
    hint: Option<Hint>,
    disc_seq: u64,
    ended: bool,
    last_part: Option<(u64, u32)>,
    last_complete_msn: i64,
}

/// Per-connection output state of ONE rendition, fed by one pipeline (design §6.2, §6.4, §6.6; P9 D12).
///
/// Window (HLS spec §6.2.2, draft-pantos-hls-rfc8216bis-22): a segment is removed from the playlist only if the
/// remaining complete segments still total at least W seconds (`hls.windowSec`, at least 3 x TARGETDURATION, default
/// 3 x TARGETDURATION): the newest complete segments whose sum reaches W are kept, every older one is removed.
///
/// Availability of a removed segment (its parts and the whole segment; HLS spec §6.2.2: clients MUST be able to download
/// a Partial Segment for at least three Target Durations after its EXT-X-PART tag is removed), all on the monotonic
/// clock, derived and never set as a timer. While a segment is in the window the store records `listed_at` (clock at
/// its segment end), `longest` (the largest sum of the complete segments of the window while it is listed) and
/// `parts_unlisted_at` (the first part or segment-end event after which the playlist after it, by the playlist's own
/// `segment_duration`, exceeds 3 x TARGETDURATION; cleared when a later event lists its parts again; set at removal if
/// still empty). At removal (`evicted_at` = clock):
/// `deadline = ceil(max(listed_at + (duration + longest) * 1000, parts_unlisted_at + 3 * TARGETDURATION * 1000,
/// evicted_at)) + 5000` ms; the segment is readable while clock <= deadline. Expired segments are purged at every part
/// event, every segment end and every lookup that misses the window; a purge is never timer driven.
pub struct RenditionState {
    hls: HlsConfig,
    /// Monotonic clock for the availability of retired segments (never a wall-clock value).
    mono: MonoClock,
    pub id: String,
    pub role: RenditionRole,
    pub track: Option<u32>,
    pub target_bitrate: Option<u64>,
    /// Removed from the connection (P9 D12): ended, and not listed in `master.m3u8`.
    removed: Cell<bool>,
    inner: RefCell<RendInner>,
}

impl RenditionState {
    fn new(
        hls: HlsConfig,
        mono: MonoClock,
        id: String,
        role: RenditionRole,
        track: Option<u32>,
        target_bitrate: Option<u64>,
    ) -> RenditionState {
        RenditionState {
            hls,
            mono,
            id,
            role,
            track,
            target_bitrate,
            removed: Cell::new(false),
            inner: RefCell::new(RendInner {
                window: Vec::new(),
                avail: Vec::new(),
                retired: Vec::new(),
                inits: BTreeMap::new(),
                held_inits: Vec::new(),
                hint: None,
                disc_seq: 0,
                ended: false,
                last_part: None,
                last_complete_msn: -1,
            }),
        }
    }

    pub fn target_duration(&self) -> u64 {
        self.hls.max_segment_duration_sec
    }
    pub fn ended(&self) -> bool {
        self.inner.borrow().ended
    }
    pub fn hint(&self) -> Option<Hint> {
        self.inner.borrow().hint
    }
    pub fn removed(&self) -> bool {
        self.removed.get()
    }
    /// Highest (msn, index) produced so far; monotonic across eviction.
    pub fn last_part(&self) -> Option<(u64, u32)> {
        self.inner.borrow().last_part
    }
    /// Highest complete msn; -1 when none.
    pub fn last_complete_msn(&self) -> i64 {
        self.inner.borrow().last_complete_msn
    }
    /// Visible to HTTP only once the first segment was announced (the pipeline announces it with its first part).
    pub fn visible(&self) -> bool {
        !self.inner.borrow().window.is_empty()
    }
    /// Msn of the last listed segment (open or complete); -1 when none.
    pub fn last_msn(&self) -> i64 {
        self.inner
            .borrow()
            .window
            .last()
            .map_or(-1, |s| s.msn as i64)
    }
    /// The rendition directory relative to the connection directory.
    pub fn dir(&self) -> String {
        if self.id == "0" {
            String::new()
        } else {
            format!("r{}/", self.id)
        }
    }

    fn view_of<'a>(&self, i: &'a RendInner) -> PlaylistView<'a> {
        PlaylistView {
            target_duration: self.target_duration(),
            part_target_sec: self.hls.part_target_ms as f64 / 1000.0,
            media_sequence: i.window.first().map_or(0, |s| s.msn),
            discontinuity_sequence: i.disc_seq,
            segments: Cow::Borrowed(&i.window),
            hint: i.hint,
            ended: i.ended,
        }
    }

    /// Calls `f` with the playlist view (no copy of the window). `f` must not call back into the store.
    pub fn with_view<R>(&self, f: impl FnOnce(&PlaylistView) -> R) -> R {
        let i = self.inner.borrow();
        f(&self.view_of(&i))
    }

    /// The playlist view as an owned copy.
    pub fn view(&self) -> PlaylistView<'static> {
        self.with_view(|v| PlaylistView {
            target_duration: v.target_duration,
            part_target_sec: v.part_target_sec,
            media_sequence: v.media_sequence,
            discontinuity_sequence: v.discontinuity_sequence,
            segments: Cow::Owned(v.segments.to_vec()),
            hint: v.hint,
            ended: v.ended,
        })
    }

    /// The segment `msn` from the window, else from the retired ones whose deadline has not passed.
    fn find<R>(&self, msn: u64, f: impl FnOnce(&SegmentRec) -> R) -> Option<R> {
        let mut i = self.inner.borrow_mut();
        if let Some(w) = i.window.iter().find(|s| s.msn == msn) {
            return Some(f(w));
        }
        self.purge_retired(&mut i);
        i.retired
            .iter()
            .find(|r| r.seg.msn == msn)
            .map(|r| f(&r.seg))
    }

    pub fn get_init(&self, version: u32) -> Option<Bytes> {
        self.inner.borrow().inits.get(&version).map(|x| x.0.clone())
    }

    /// Copy of the state for the metadata stream; see `RenditionSnapshot`.
    pub fn snapshot(&self) -> RenditionSnapshot {
        let i = self.inner.borrow();
        let v = self.view_of(&i);
        RenditionSnapshot {
            id: self.id.clone(),
            role: self.role,
            track: self.track,
            target_bitrate: self.target_bitrate,
            ended: i.ended,
            removed: self.removed.get(),
            view: RenditionViewSnapshot {
                target_duration: v.target_duration,
                part_target_sec: v.part_target_sec,
                media_sequence: v.media_sequence,
                discontinuity_sequence: v.discontinuity_sequence,
                segments: i
                    .window
                    .iter()
                    .map(|s| SegmentSnapshot {
                        msn: s.msn,
                        init_version: s.init_version,
                        discontinuity: s.discontinuity,
                        program_date_time: s.program_date_time,
                        complete: s.complete,
                        duration_sec: s.duration_sec,
                        bitrate: s.complete.then(|| segment_bitrate(s)),
                        frame_rate: s.complete.then_some(s.frame_rate),
                        parts: s
                            .parts
                            .iter()
                            .map(|p| PartSnapshot {
                                index: p.index,
                                duration_sec: p.duration_sec,
                                independent: p.independent,
                                bytes: p.bytes.len(),
                                gap: p.gap,
                            })
                            .collect(),
                    })
                    .collect(),
                hint: v.hint,
            },
            inits: i
                .inits
                .iter()
                .map(|(version, (_, info))| InitSnapshot {
                    version: *version,
                    info: info.clone(),
                })
                .collect(),
        }
    }

    /// A gap part has no media: `None` (404), as for a part that never existed.
    pub fn get_part(&self, msn: u64, index: u32) -> Option<Bytes> {
        self.find(msn, |s| {
            s.parts
                .iter()
                .find(|x| x.index == index)
                .filter(|p| !p.gap)
                .map(|p| p.bytes.clone())
        })
        .flatten()
    }

    /// A segment is served once complete: its parts in order (their concatenation is the resource, valid because of
    /// default-base-is-moof; the parts are not copied). A gap segment is not served.
    pub fn get_segment(&self, msn: u64) -> Option<Vec<Bytes>> {
        self.find(msn, |s| {
            (s.complete && !segment_has_gap(s))
                .then(|| s.parts.iter().map(|p| p.bytes.clone()).collect())
        })
        .flatten()
    }

    /// The `master.m3u8` line of this rendition (P9 D12); `None` when it has no output, is removed, or no bandwidth can
    /// be determined. BANDWIDTH = the highest complete-segment bitrate, else the target bitrate, else the bitrate of the
    /// emitted (non-gap) parts. CODECS / RESOLUTION from the init of the last segment, FRAME-RATE = the highest non-zero
    /// measured frame rate of the complete segments.
    pub fn master_entry(&self) -> Option<MasterEntry> {
        let i = self.inner.borrow();
        if self.removed.get() || i.window.is_empty() {
            return None;
        }
        let mut bandwidth = 0.0_f64;
        let mut frame_rate = 0.0_f64;
        for s in &i.window {
            if !s.complete {
                continue;
            }
            bandwidth = bandwidth.max(segment_bitrate(s));
            frame_rate = frame_rate.max(s.frame_rate);
        }
        if bandwidth == 0.0 {
            if let Some(t) = self.target_bitrate {
                bandwidth = t as f64;
            }
        }
        if bandwidth == 0.0 {
            let mut bytes = 0usize;
            let mut sec = 0.0_f64;
            for s in &i.window {
                for p in &s.parts {
                    if p.gap {
                        continue;
                    }
                    bytes += p.bytes.len();
                    sec += p.duration_sec;
                }
            }
            if sec > 0.0 {
                bandwidth = js_round((bytes as f64 * 8.0) / sec);
            }
        }
        let last = i.window.last().expect("window is not empty");
        let init = i.inits.get(&last.init_version).map(|x| &x.1);
        let init = init?;
        if bandwidth <= 0.0 {
            return None;
        }
        Some(MasterEntry {
            dir: self.dir(),
            bandwidth,
            codecs: init.codecs.clone(),
            width: init.width,
            height: init.height,
            frame_rate,
        })
    }

    // ------------------------------------------------------------ pipeline events

    fn add_init(&self, version: u32, bytes: Bytes, info: InitInfo) {
        self.inner.borrow_mut().inits.insert(version, (bytes, info));
    }

    fn push_held_init(&self, version: u32, info: InitInfo) {
        self.inner.borrow_mut().held_inits.push((version, info));
    }

    fn take_held_inits(&self) -> Vec<(u32, InitInfo)> {
        std::mem::take(&mut self.inner.borrow_mut().held_inits)
    }

    /// `discBefore` (followers, D12): the discontinuity sequence of a rendition's first segment.
    fn segment_start(&self, s: &PipelineSegmentStart) {
        let mut i = self.inner.borrow_mut();
        if i.window.is_empty() && i.last_part.is_none() {
            if let Some(d) = s.disc_before {
                i.disc_seq = d;
            }
        }
        i.avail.push(SegAvail::default());
        i.window.push(SegmentRec {
            msn: s.msn,
            init_version: s.init_version,
            discontinuity: s.discontinuity,
            program_date_time: s.program_date_time,
            parts: Vec::new(),
            complete: false,
            duration_sec: 0.0,
            frame_rate: 0.0,
        });
    }

    /// Returns false when the segment is not in the window (nothing changed).
    fn part(&self, p: &PipelinePart) -> bool {
        let mut i = self.inner.borrow_mut();
        let Some(seg) = i.window.iter_mut().find(|s| s.msn == p.msn) else {
            return false;
        };
        seg.parts.push(PartRec {
            index: p.index,
            duration_sec: p.duration_sec,
            independent: p.independent,
            bytes: p.bytes.clone(),
            gap: p.gap,
        });
        i.last_part = Some((p.msn, p.index));
        if i.hint.is_some_and(|h| h.msn == p.msn && h.index == p.index) {
            i.hint = None;
        }
        self.update_parts_unlisted(&mut i);
        self.purge_retired(&mut i);
        true
    }

    fn set_hint(&self, h: Hint) {
        self.inner.borrow_mut().hint = Some(h);
    }

    /// Returns the completed segment (still valid after an eviction), `None` when it is not in the window.
    fn segment_end(&self, e: &PipelineSegmentEnd) -> Option<SegmentRec> {
        let mut i = self.inner.borrow_mut();
        let k = i.window.iter().position(|s| s.msn == e.msn)?;
        let seg = &mut i.window[k];
        seg.complete = true;
        seg.duration_sec = e.duration_sec;
        seg.frame_rate = e.frame_rate;
        let done = seg.clone();
        i.last_complete_msn = i.last_complete_msn.max(e.msn as i64);
        i.avail[k].listed_at = Some((self.mono)());
        self.update_parts_unlisted(&mut i);
        self.evict(&mut i);
        Some(done)
    }

    /// Ends the rendition: ENDLIST, no hint, the open segments are completed. Returns the segments completed by it, or
    /// `None` when nothing was ever announced.
    fn end(&self) -> Option<Vec<SegmentRec>> {
        let mut i = self.inner.borrow_mut();
        i.ended = true;
        i.hint = None;
        let mut completed = Vec::new();
        let mut last_complete = i.last_complete_msn;
        for s in i.window.iter_mut() {
            if !s.complete {
                s.complete = true;
                s.duration_sec = s.parts.iter().fold(0.0, |n, p| n + p.duration_sec);
                last_complete = last_complete.max(s.msn as i64);
                completed.push(s.clone());
            }
        }
        i.last_complete_msn = last_complete;
        (!i.window.is_empty()).then_some(completed)
    }

    // ------------------------------------------------------------ window

    fn evict(&self, i: &mut RendInner) {
        let complete: Vec<f64> = i
            .window
            .iter()
            .filter(|s| s.complete)
            .map(|s| s.duration_sec)
            .collect();
        let need = self.hls.window_sec as f64;
        let mut sum = 0.0_f64;
        let mut keep_min = 0usize;
        let mut k = complete.len();
        while k > 0 && sum < need {
            k -= 1;
            sum += complete[k];
            keep_min += 1;
        }
        if sum >= need {
            let evict_count = complete.len() - keep_min;
            for _ in 0..evict_count {
                let seg = i.window.remove(0);
                let mut a = i.avail.remove(0);
                // An evicted EXT-X-DISCONTINUITY is accounted for in EXT-X-DISCONTINUITY-SEQUENCE (HLS spec §6.2.2).
                if seg.discontinuity {
                    i.disc_seq += 1;
                }
                let evicted_at = (self.mono)();
                a.parts_unlisted_at.get_or_insert(evicted_at);
                let deadline_ms = self.deadline_ms(&seg, &a, evicted_at);
                i.retired.push(Retired { seg, deadline_ms });
            }
        }
        // The window's complete set only changes here: every listed segment saw this playlist.
        let longest: f64 = i
            .window
            .iter()
            .filter(|s| s.complete)
            .fold(0.0, |n, s| n + s.duration_sec);
        // Only segments listed as complete get it: `longest` is the longest playlist that contained the segment.
        for (s, a) in i.window.iter().zip(i.avail.iter_mut()) {
            if s.complete {
                a.longest = a.longest.max(longest);
            }
        }
        self.purge_retired(i);
        Self::collect_inits(i);
    }

    /// Last clock value (ms) at which a segment removed at `evicted_at` is still readable (see `RenditionState`).
    fn deadline_ms(&self, seg: &SegmentRec, a: &SegAvail, evicted_at: i64) -> i64 {
        let evicted = evicted_at as f64;
        let media = a.listed_at.map_or(evicted, |l| {
            l as f64 + (seg.duration_sec + a.longest) * 1000.0
        });
        let parts = a.parts_unlisted_at.map_or(evicted, |u| {
            u as f64 + 3.0 * self.target_duration() as f64 * 1000.0
        });
        media.max(parts).max(evicted).ceil() as i64 + RETIRE_MARGIN_MS as i64
    }

    /// Recomputes `parts_unlisted_at` of every window segment as the playlist renders it: the parts of a segment are
    /// listed while the sum of `segment_duration` of the later segments is at most 3 x TARGETDURATION.
    fn update_parts_unlisted(&self, i: &mut RendInner) {
        let now = (self.mono)();
        let limit = 3.0 * self.target_duration() as f64;
        let mut following = 0.0_f64;
        for k in (0..i.window.len()).rev() {
            if following <= limit {
                i.avail[k].parts_unlisted_at = None;
            } else if i.avail[k].parts_unlisted_at.is_none() {
                i.avail[k].parts_unlisted_at = Some(now);
            }
            let s = &i.window[k];
            following += segment_duration(s);
        }
    }

    /// Drops the retired segments whose deadline has passed, and the inits nothing refers to any more.
    fn purge_retired(&self, i: &mut RendInner) {
        let t = (self.mono)();
        let before = i.retired.len();
        i.retired.retain(|r| t <= r.deadline_ms);
        if i.retired.len() != before {
            Self::collect_inits(i);
        }
    }

    fn collect_inits(i: &mut RendInner) {
        let min = i
            .window
            .iter()
            .map(|s| s.init_version)
            .chain(i.retired.iter().map(|r| r.seg.init_version))
            .min();
        let Some(latest) = i.inits.keys().next_back().copied() else {
            return;
        };
        let min = min.map_or(u64::MAX, u64::from);
        let drop: Vec<u32> = i
            .inits
            .keys()
            .copied()
            .filter(|v| u64::from(*v) < min && *v != latest)
            .collect();
        for v in drop {
            i.inits.remove(&v);
        }
    }

    /// Seconds of media held: the complete window segments, the parts of the open segment and the retired segments.
    /// No lookup (a lookup purges). Test accessor for the H3 peak.
    #[cfg(test)]
    fn held_media_sec(&self) -> f64 {
        let i = self.inner.borrow();
        let window: f64 = i.window.iter().map(segment_duration).sum();
        let retired: f64 = i.retired.iter().map(|r| r.seg.duration_sec).sum();
        window + retired
    }

    /// Media sequence and discontinuity sequence of the window (what `view()` says), for `segmentEnd` changes.
    fn sequences(&self) -> (u64, u64) {
        let i = self.inner.borrow();
        (i.window.first().map_or(0, |s| s.msn), i.disc_seq)
    }
}

struct ConnInner {
    /// Changes made while the connection was not visible yet; reported with the primary's first segmentStart.
    deferred: Vec<(u64, StoreChange)>,
    /// All renditions in creation order (`"0"` first).
    rends: Vec<Rc<RenditionState>>,
    next_id: u32,
}

/// The state of one connection: one `ver` and the set of renditions (P9 D12). `"0"` is the primary.
pub struct ConnectionState {
    hls: HlsConfig,
    mono: MonoClock,
    pub stream_id: String,
    /// Incremented by the store with every state change (design P3 §3.2).
    ver: Cell<u64>,
    /// The connection ended (the primary's `end()`).
    ended: Cell<bool>,
    inner: RefCell<ConnInner>,
}

impl ConnectionState {
    fn new(hls: HlsConfig, mono: MonoClock, stream_id: String) -> ConnectionState {
        let primary = Rc::new(RenditionState::new(
            hls.clone(),
            Rc::clone(&mono),
            "0".to_string(),
            RenditionRole::Source,
            None,
            None,
        ));
        ConnectionState {
            hls,
            mono,
            stream_id,
            ver: Cell::new(0),
            ended: Cell::new(false),
            inner: RefCell::new(ConnInner {
                deferred: Vec::new(),
                rends: vec![primary],
                next_id: 1,
            }),
        }
    }

    pub fn ver(&self) -> u64 {
        self.ver.get()
    }
    pub fn ended(&self) -> bool {
        self.ended.get()
    }

    pub fn primary(&self) -> Rc<RenditionState> {
        Rc::clone(&self.inner.borrow().rends[0])
    }

    /// Visible once the primary announced its first segment.
    pub fn visible(&self) -> bool {
        self.primary().visible()
    }

    /// All renditions (also not yet visible and removed ones), in creation order.
    pub fn renditions(&self) -> Vec<Rc<RenditionState>> {
        self.inner.borrow().rends.clone()
    }

    /// A rendition by id, visible or not.
    pub fn by_id(&self, id: &str) -> Option<Rc<RenditionState>> {
        self.inner
            .borrow()
            .rends
            .iter()
            .find(|r| r.id == id)
            .cloned()
    }

    /// A rendition with output, by id; `None` for an unknown id and for one without a segment yet.
    pub fn rendition(&self, id: &str) -> Option<Rc<RenditionState>> {
        self.by_id(id).filter(|r| r.visible())
    }

    fn add_rendition(&self, spec: &RenditionSpec) -> Rc<RenditionState> {
        let mut i = self.inner.borrow_mut();
        let id = i.next_id.to_string();
        i.next_id += 1;
        let r = Rc::new(RenditionState::new(
            self.hls.clone(),
            Rc::clone(&self.mono),
            id,
            spec.role,
            spec.track,
            spec.target_bitrate,
        ));
        i.rends.push(Rc::clone(&r));
        r
    }

    /// The non-removed renditions with output, in id order (the content of `master.m3u8`).
    pub fn master_entries(&self) -> Vec<MasterEntry> {
        self.renditions()
            .iter()
            .filter_map(|r| r.master_entry())
            .collect()
    }

    pub fn snapshot(&self) -> StoreSnapshot {
        StoreSnapshot {
            stream_id: self.stream_id.clone(),
            ver: self.ver.get(),
            ended: self.ended.get(),
            renditions: self
                .renditions()
                .iter()
                .filter(|r| r.visible())
                .map(|r| r.snapshot())
                .collect(),
        }
    }
}

pub struct StoreOptions {
    pub hls: HlsConfig,
    pub logger: Option<Logger>,
    /// Monotonic milliseconds for the availability of retired segments (R1.7); default: [`mono_clock`]. Differences only.
    pub mono: Option<MonoClock>,
}

/// Called after the events of one pipeline operation were applied; the argument is the connection id.
pub type StoreListener = Rc<dyn Fn(&str)>;

struct StoreInner {
    hls: HlsConfig,
    logger: Option<Logger>,
    mono: MonoClock,
    /// connectionId -> (creation sequence, state); the sequence keeps the insertion order of a JS `Map`.
    states: RefCell<HashMap<String, (u64, Rc<ConnectionState>)>>,
    next_seq: Cell<u64>,
    timers: RefCell<HashMap<String, TimerId>>,
    listeners: RefCell<Vec<(u64, StoreListener)>>,
    next_listener: Cell<u64>,
    dirty: RefCell<Vec<String>>,
    observer: RefCell<Option<Rc<dyn StoreObserver>>>,
}

/// All connections' output. Nothing is shared between connections (R10.3).
#[derive(Clone)]
pub struct HlsStore {
    inner: Rc<StoreInner>,
}

/// Per `output()` call: the connection id, whether this output ended, whether it ever saw its connection state.
struct OutShared {
    connection_id: String,
    stream_id: String,
    ended: Cell<bool>,
    /// Set once this output saw its connection state: a state that is gone afterwards (retention, closed before ready) is not recreated.
    seen: Cell<bool>,
}

/// The output of one rendition of a connection (the primary or an extra rendition).
struct RenditionOut {
    store: Rc<StoreInner>,
    shared: Rc<OutShared>,
    rid: String,
    /// The dead output of a connection that ended: ignores everything, id "".
    dead: bool,
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

impl StoreInner {
    fn log_error(&self, msg: &str, error: &str) {
        if let Some(l) = &self.logger {
            l.error(msg, &[("error", json!(error))]);
        }
    }

    fn notify(&self, connection_id: &str, stream_id: &str, ver: u64, change: &StoreChange) {
        let Some(obs) = self.observer.borrow().clone() else {
            return;
        };
        if let Err(e) = obs.change(connection_id, stream_id, ver, change) {
            self.log_error("store observer failed", &e);
        }
    }

    /// Gives the changes consecutive `ver`s and reports them (held back while the connection is not visible). The state
    /// already contains all of them (see `StoreObserver`).
    fn emit(&self, cs: &ConnectionState, connection_id: &str, changes: Vec<StoreChange>) {
        let entries: Vec<(u64, StoreChange)> = changes
            .into_iter()
            .map(|c| {
                cs.ver.set(cs.ver.get() + 1);
                (cs.ver.get(), c)
            })
            .collect();
        if !cs.visible() {
            cs.inner.borrow_mut().deferred.extend(entries);
            return;
        }
        let mut all = std::mem::take(&mut cs.inner.borrow_mut().deferred);
        all.extend(entries);
        for (ver, change) in &all {
            self.notify(connection_id, &cs.stream_id, *ver, change);
        }
    }

    fn segment_end_change(&self, rs: &RenditionState, seg: &SegmentRec, gap: bool) -> StoreChange {
        let (media_sequence, discontinuity_sequence) = rs.sequences();
        StoreChange::SegmentEnd {
            rendition: rs.id.clone(),
            msn: seg.msn,
            duration_sec: seg.duration_sec,
            bitrate: segment_bitrate(seg),
            frame_rate: seg.frame_rate,
            media_sequence,
            discontinuity_sequence,
            gap: gap || segment_has_gap(seg),
        }
    }

    /// Ends one extra rendition (P9 D12): the rendition's own `end()`, or `remove_rendition`.
    fn end_rendition(
        self: &Rc<Self>,
        cs: &ConnectionState,
        connection_id: &str,
        rs: &RenditionState,
    ) {
        let completed = rs.end();
        rs.removed.set(true);
        rs.take_held_inits();
        if let Some(completed) = completed {
            let mut changes: Vec<StoreChange> = completed
                .iter()
                .map(|seg| self.segment_end_change(rs, seg, false))
                .collect();
            changes.push(StoreChange::RenditionRemoved {
                rendition: rs.id.clone(),
            });
            self.emit(cs, connection_id, changes);
        }
        self.mark_dirty(connection_id);
    }

    fn removed_observed(&self, connection_id: &str, stream_id: &str) {
        let Some(obs) = self.observer.borrow().clone() else {
            return;
        };
        if let Err(e) = obs.removed(connection_id, stream_id) {
            self.log_error("store observer failed", &e);
        }
    }

    fn mark_dirty(self: &Rc<Self>, id: &str) {
        let first = self.dirty.borrow().is_empty();
        if first {
            let w = Rc::downgrade(self);
            evloop::queue_microtask(move || {
                if let Some(s) = w.upgrade() {
                    s.flush_dirty();
                }
            });
        }
        let mut d = self.dirty.borrow_mut();
        if !d.iter().any(|x| x == id) {
            d.push(id.to_string());
        }
    }

    fn flush_dirty(&self) {
        let ids = std::mem::take(&mut *self.dirty.borrow_mut());
        for id in ids {
            let ls: Vec<StoreListener> = self
                .listeners
                .borrow()
                .iter()
                .map(|(_, l)| Rc::clone(l))
                .collect();
            for l in ls {
                if let Err(p) = catch_unwind(AssertUnwindSafe(|| l(&id))) {
                    self.log_error("store listener failed", &panic_message(&*p));
                }
            }
        }
    }

    fn connection(&self, id: &str) -> Option<Rc<ConnectionState>> {
        self.states.borrow().get(id).map(|(_, s)| Rc::clone(s))
    }
}

impl RenditionOut {
    /// `cs()` of Node's `output()`: the connection state, created by the first event; `None` once this output ended or
    /// when the state is gone after it was seen.
    fn cs(&self) -> Option<Rc<ConnectionState>> {
        if self.shared.ended.get() {
            return None;
        }
        let existing = self.store.connection(&self.shared.connection_id);
        let s = match existing {
            Some(s) => s,
            None => {
                if self.shared.seen.get() {
                    return None;
                }
                let s = Rc::new(ConnectionState::new(
                    self.store.hls.clone(),
                    Rc::clone(&self.store.mono),
                    self.shared.stream_id.clone(),
                ));
                let seq = self.store.next_seq.get();
                self.store.next_seq.set(seq + 1);
                self.store
                    .states
                    .borrow_mut()
                    .insert(self.shared.connection_id.clone(), (seq, Rc::clone(&s)));
                s
            }
        };
        self.shared.seen.set(true);
        Some(s)
    }

    fn rend(&self) -> Option<(Rc<ConnectionState>, Rc<RenditionState>)> {
        if self.dead {
            return None;
        }
        let s = self.cs()?;
        let r = s.by_id(&self.rid)?;
        (!s.ended() && !r.ended()).then_some((s, r))
    }

    fn live(&self, f: impl FnOnce(&Rc<ConnectionState>, &Rc<RenditionState>)) {
        let Some((s, r)) = self.rend() else {
            return;
        };
        f(&s, &r);
        self.store.mark_dirty(&self.shared.connection_id);
    }
}

impl PipelineOutput for RenditionOut {
    fn init(&self, version: u32, bytes: Bytes, info: InitInfo) {
        let cid = &self.shared.connection_id;
        self.live(|s, r| {
            r.add_init(version, bytes, info.clone());
            if r.visible() {
                self.store.emit(
                    s,
                    cid,
                    vec![StoreChange::Init {
                        rendition: self.rid.clone(),
                        version,
                        info,
                    }],
                );
            } else {
                r.push_held_init(version, info);
            }
        });
    }

    fn segment_start(&self, e: PipelineSegmentStart) {
        let cid = &self.shared.connection_id;
        let primary = self.rid == "0";
        self.live(|s, r| {
            let first = !r.visible();
            r.segment_start(&e);
            let mut changes: Vec<StoreChange> = Vec::new();
            if first {
                // P9 D14: `rendition_added`, its inits and the segment start, consecutive. The primary has no
                // `rendition_added`: it is implied by `stream`, which is how a subscriber learns of the connection (the
                // connection is visible exactly when the primary is, so no incremental message can precede its `stream`).
                if !primary {
                    changes.push(StoreChange::RenditionAdded {
                        rendition: self.rid.clone(),
                        role: r.role,
                        track: r.track,
                        target_bitrate: r.target_bitrate,
                        discontinuity_sequence: r.sequences().1,
                    });
                }
                for (version, info) in r.take_held_inits() {
                    changes.push(StoreChange::Init {
                        rendition: self.rid.clone(),
                        version,
                        info,
                    });
                }
            }
            changes.push(StoreChange::SegmentStart {
                rendition: self.rid.clone(),
                msn: e.msn,
                init_version: e.init_version,
                discontinuity: e.discontinuity,
                program_date_time: e.program_date_time,
            });
            self.store.emit(s, cid, changes);
        });
    }

    fn part(&self, e: PipelinePart) {
        let cid = &self.shared.connection_id;
        self.live(|s, r| {
            if r.part(&e) {
                self.store.emit(
                    s,
                    cid,
                    vec![StoreChange::Part {
                        rendition: self.rid.clone(),
                        msn: e.msn,
                        index: e.index,
                        duration_sec: e.duration_sec,
                        independent: e.independent,
                        bytes: e.bytes.len(),
                        gap: e.gap,
                    }],
                );
            }
        });
    }

    fn hint(&self, e: Hint) {
        let cid = &self.shared.connection_id;
        self.live(|s, r| {
            r.set_hint(e);
            self.store.emit(
                s,
                cid,
                vec![StoreChange::Hint {
                    rendition: self.rid.clone(),
                    msn: e.msn,
                    index: e.index,
                }],
            );
        });
    }

    fn segment_end(&self, e: PipelineSegmentEnd) {
        let cid = &self.shared.connection_id;
        self.live(|s, r| {
            if let Some(seg) = r.segment_end(&e) {
                let change = self.store.segment_end_change(r, &seg, e.gap);
                self.store.emit(s, cid, vec![change]);
            }
        });
    }

    fn end(&self) {
        let Some((s, r)) = self.rend() else {
            return;
        };
        if self.rid == "0" {
            return; // the primary's end is the connection's (ConnectionOutput)
        }
        self.store.end_rendition(&s, &self.shared.connection_id, &r);
    }
}

impl RenditionOutput for RenditionOut {
    fn id(&self) -> String {
        if self.dead {
            String::new()
        } else {
            self.rid.clone()
        }
    }
}

/// The connection's output: the primary's `PipelineOutput` plus the means to add renditions. `end()` ends the connection
/// and every rendition; an extra rendition's `end()` removes it.
pub struct ConnectionOutput {
    store: Rc<StoreInner>,
    shared: Rc<OutShared>,
    primary: RenditionOut,
}

impl ConnectionOutput {
    /// Adds a rendition (id by creation order). It becomes visible with its first `segment_start`. After the connection
    /// ended the output is dead (ignores everything, id "").
    pub fn add_rendition(&self, spec: RenditionSpec) -> Rc<dyn RenditionOutput> {
        let dead = || {
            Rc::new(RenditionOut {
                store: Rc::clone(&self.store),
                shared: Rc::clone(&self.shared),
                rid: String::new(),
                dead: true,
            }) as Rc<dyn RenditionOutput>
        };
        let Some(s) = self.primary.cs() else {
            return dead();
        };
        if s.ended() {
            return dead();
        }
        let r = s.add_rendition(&spec);
        Rc::new(RenditionOut {
            store: Rc::clone(&self.store),
            shared: Rc::clone(&self.shared),
            rid: r.id.clone(),
            dead: false,
        })
    }

    /// `addRendition` as a `RenditionFactory` (the pipeline's `PipelineDeps.add_rendition`).
    pub fn factory(self: &Rc<Self>) -> RenditionFactory {
        let me = Rc::clone(self);
        Rc::new(move |spec| me.add_rendition(spec))
    }
}

impl PipelineOutput for ConnectionOutput {
    fn init(&self, version: u32, bytes: Bytes, info: InitInfo) {
        self.primary.init(version, bytes, info);
    }
    fn segment_start(&self, s: PipelineSegmentStart) {
        self.primary.segment_start(s);
    }
    fn part(&self, p: PipelinePart) {
        self.primary.part(p);
    }
    fn hint(&self, h: Hint) {
        self.primary.hint(h);
    }
    fn segment_end(&self, e: PipelineSegmentEnd) {
        self.primary.segment_end(e);
    }

    fn end(&self) {
        if self.shared.ended.get() {
            return;
        }
        let connection_id = self.shared.connection_id.clone();
        let stream_id = self.shared.stream_id.clone();
        let st = &self.store;
        let s = st.connection(&connection_id);
        self.shared.ended.set(true);
        let mut completed: Vec<(Rc<RenditionState>, Vec<SegmentRec>)> = Vec::new();
        if let Some(s) = &s {
            s.ended.set(true);
            for r in s.renditions() {
                if r.ended() {
                    continue; // a removed rendition completed its segments when it was removed
                }
                let segs = r.end().unwrap_or_default();
                completed.push((r, segs));
            }
        }
        match s {
            Some(s) if s.visible() => {
                let mut changes: Vec<StoreChange> = Vec::new();
                for (r, segs) in &completed {
                    for seg in segs {
                        changes.push(st.segment_end_change(r, seg, false));
                    }
                }
                changes.push(StoreChange::Ended);
                st.emit(&s, &connection_id, changes);
                // R5.8: readable for the retention time, then removed.
                let w = Rc::downgrade(st);
                let (cid, sid) = (connection_id.clone(), stream_id);
                let t = evloop::set_timeout_oneshot(st.hls.retention_ms as f64, move || {
                    let Some(st) = w.upgrade() else {
                        return;
                    };
                    st.timers.borrow_mut().remove(&cid);
                    st.states.borrow_mut().remove(&cid);
                    st.removed_observed(&cid, &sid);
                    st.mark_dirty(&cid);
                });
                st.timers.borrow_mut().insert(connection_id.clone(), t);
            }
            Some(s) => {
                // Closed before ready: no output ever existed, nothing is reported.
                s.inner.borrow_mut().deferred.clear();
                st.states.borrow_mut().remove(&connection_id);
            }
            None => {}
        }
        st.mark_dirty(&connection_id);
    }
}

impl HlsStore {
    pub fn new(opts: StoreOptions) -> HlsStore {
        HlsStore {
            inner: Rc::new(StoreInner {
                hls: opts.hls,
                logger: opts.logger,
                mono: opts.mono.unwrap_or_else(mono_clock),
                states: RefCell::new(HashMap::new()),
                next_seq: Cell::new(0),
                timers: RefCell::new(HashMap::new()),
                listeners: RefCell::new(Vec::new()),
                next_listener: Cell::new(0),
                dirty: RefCell::new(Vec::new()),
                observer: RefCell::new(None),
            }),
        }
    }

    /// The state of a connection with at least one announced segment of the primary; `None` otherwise (404).
    pub fn get(&self, connection_id: &str) -> Option<Rc<ConnectionState>> {
        self.inner.connection(connection_id).filter(|s| s.visible())
    }

    /// A rendition with output of a visible connection; `None` otherwise (404).
    pub fn get_rendition(
        &self,
        connection_id: &str,
        rendition: &str,
    ) -> Option<Rc<RenditionState>> {
        self.get(connection_id)?.rendition(rendition)
    }

    pub fn size(&self) -> usize {
        self.inner.states.borrow().len()
    }

    /// Ids of the connections with at least one announced segment (the ones `snapshot` returns a state for), in creation order.
    pub fn visible_connection_ids(&self) -> Vec<String> {
        let mut v: Vec<(u64, String)> = self
            .inner
            .states
            .borrow()
            .iter()
            .filter(|(_, (_, s))| s.visible())
            .map(|(id, (seq, _))| (*seq, id.clone()))
            .collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
    }

    /// The state of a visible connection as a copy, for the metadata stream; `None` when not visible.
    pub fn snapshot(&self, connection_id: &str) -> Option<StoreSnapshot> {
        self.get(connection_id).map(|s| s.snapshot())
    }

    /// Sets the observer; allowed once (Node throws `store observer already set`).
    pub fn set_observer(&self, observer: Rc<dyn StoreObserver>) -> Result<(), String> {
        let mut o = self.inner.observer.borrow_mut();
        if o.is_some() {
            return Err("store observer already set".to_string());
        }
        *o = Some(observer);
        Ok(())
    }

    /// Called after the events of one pipeline operation were applied (coalesced in a microtask, so a listener never sees
    /// a part without the hint that follows it). Returns the unsubscribe function.
    pub fn subscribe(&self, f: impl Fn(&str) + 'static) -> Box<dyn Fn()> {
        let id = self.inner.next_listener.get();
        self.inner.next_listener.set(id + 1);
        self.inner.listeners.borrow_mut().push((id, Rc::new(f)));
        let w = Rc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(s) = w.upgrade() {
                s.listeners.borrow_mut().retain(|(i, _)| *i != id);
            }
        })
    }

    /// Removes an extra rendition (P9 D12): it ends (ENDLIST, no hint, open segments completed), held requests are
    /// released, it leaves `master.m3u8`; its media stays readable until the connection's retention ends. Returns false
    /// for the primary, an unknown or an already ended rendition.
    pub fn remove_rendition(&self, connection_id: &str, rendition: &str) -> bool {
        let cs = self.inner.connection(connection_id);
        let rs = cs.as_ref().and_then(|c| c.by_id(rendition));
        let (Some(cs), Some(rs)) = (cs, rs) else {
            return false;
        };
        if rs.id == "0" || cs.ended() || rs.ended() {
            return false;
        }
        self.inner.end_rendition(&cs, connection_id, &rs);
        true
    }

    /// The output of one connection: a `PipelineOutput` for the primary rendition `"0"` plus `add_rendition` for the
    /// others (P9 D12).
    pub fn output(&self, connection_id: &str, stream_id: &str) -> Rc<ConnectionOutput> {
        let shared = Rc::new(OutShared {
            connection_id: connection_id.to_string(),
            stream_id: stream_id.to_string(),
            ended: Cell::new(false),
            seen: Cell::new(false),
        });
        Rc::new(ConnectionOutput {
            store: Rc::clone(&self.inner),
            shared: Rc::clone(&shared),
            primary: RenditionOut {
                store: Rc::clone(&self.inner),
                shared,
                rid: "0".to_string(),
                dead: false,
            },
        })
    }

    /// Drops everything (shutdown). Calls no observer.
    pub fn close(&self) {
        let timers: Vec<TimerId> = self
            .inner
            .timers
            .borrow_mut()
            .drain()
            .map(|(_, t)| t)
            .collect();
        for t in timers {
            evloop::clear_timeout(t);
        }
        let ids: Vec<String> = {
            let mut s = self.inner.states.borrow_mut();
            let mut v: Vec<(u64, String)> =
                s.iter().map(|(id, (seq, _))| (*seq, id.clone())).collect();
            v.sort();
            s.clear();
            v.into_iter().map(|(_, id)| id).collect()
        };
        for id in ids {
            self.inner.mark_dirty(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// H3 peak (design §3, V3): real-time feed, constant 2 s segments of four 500 ms parts, the clock advances 500 ms per
    /// part and the segment end is at the clock of its last part. Held media is measured after every event.
    fn peak(td: u64, window_sec: u64) -> f64 {
        let clock = Rc::new(Cell::new(1_000_000i64));
        let mono: MonoClock = {
            let c = Rc::clone(&clock);
            Rc::new(move || c.get())
        };
        let hls = HlsConfig {
            part_target_ms: 500,
            segment_target_ms: 2000,
            max_segment_duration_sec: td,
            window_sec,
            hold_timeout_ms: None,
            retention_ms: 60000,
        };
        let r = RenditionState::new(hls, mono, "0".into(), RenditionRole::Source, None, None);
        let segments = 10 * window_sec / 2 + 10; // at least 10 x W seconds of media
        let mut peak = 0.0_f64;
        for msn in 0..segments {
            r.segment_start(&PipelineSegmentStart {
                msn,
                init_version: 0,
                discontinuity: false,
                program_date_time: 0,
                disc_before: None,
            });
            peak = peak.max(r.held_media_sec());
            for index in 0..4u32 {
                clock.set(clock.get() + 500);
                assert!(r.part(&PipelinePart {
                    msn,
                    index,
                    duration_sec: 0.5,
                    independent: index == 0,
                    bytes: Bytes::from_static(b"x"),
                    gap: false,
                }));
                peak = peak.max(r.held_media_sec());
            }
            r.segment_end(&PipelineSegmentEnd {
                msn,
                duration_sec: 2.0,
                frame_rate: 0.0,
                gap: false,
            })
            .expect("in the window");
            peak = peak.max(r.held_media_sec());
        }
        peak
    }

    /// TD 4, W 30: media deadline a + (2 + longest 30) + 5 = a + 37 dominates (a = the segment end that lists it); it is
    /// kept at t = a + 37 and the segment started at a - 2: 39 s.
    #[test]
    fn peak_td4_w30_is_39_s() {
        let p = peak(4, 30);
        assert!((p - 39.0).abs() < 1e-6, "{p}");
    }

    /// TD 12, W 60: the playlist after it exceeds 36 s at the part event a + 36.5 (parts unlisted there), part deadline
    /// a + 36.5 + 36 + 5 = a + 77.5, started at a - 2: 79.5 s.
    #[test]
    fn peak_td12_w60_is_79_5_s() {
        let p = peak(12, 60);
        assert!((p - 79.5).abs() < 1e-6, "{p}");
    }
}
