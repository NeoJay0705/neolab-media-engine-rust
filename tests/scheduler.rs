//! RT: translation of `test/scheduler.test.ts` of the Node engine (12 `it` cases, no templated loops).
//!
//! P9 D7: the Scheduler's command stream (start / progress / end), discontinuities, the PDT anchor and the closing rules.
//! Each doc comment gives the exact Node title and its line in `test/scheduler.test.ts`; the Node `describe` title is the
//! section comment above the group.
//!
//! Deviation (test/scheduler.test.ts:36): `expect(cmds[i + 1]).toBe(starts[1])` is identity in JS; Rust commands are values, the
//! test compares them for equality.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use neolab_media_engine::media::scheduler::{
    DiscontinuityKind, EndReason, Scheduler, SchedulerCommand, SchedulerConfig, SchedulerFrame,
};

const PART: i64 = 500 * 90;
const SEG: i64 = 2000 * 90;
const MAX: i64 = 12 * 90000;
const NOW: i64 = 1_700_000_000_000;

type Cmds = Rc<RefCell<Vec<SchedulerCommand>>>;

fn scheduler(now: Rc<Cell<i64>>, can_start: Rc<Cell<bool>>) -> Scheduler {
    Scheduler::new(SchedulerConfig {
        part_target_ticks: PART,
        segment_target_ticks: SEG,
        max_segment_ticks: MAX,
        now: Box::new(move || now.get()),
        can_start: Box::new(move || can_start.get()),
    })
}

struct Made {
    s: Scheduler,
    cmds: Cmds,
    wall: Rc<Cell<i64>>,
    ok: Rc<Cell<bool>>,
}

/// `make({ canStart, now })`: `ok` is the value `canStart` returns, `wall` the value `now` returns.
fn make() -> Made {
    let wall = Rc::new(Cell::new(NOW));
    let ok = Rc::new(Cell::new(true));
    let s = scheduler(Rc::clone(&wall), Rc::clone(&ok));
    let cmds: Cmds = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&cmds);
    let _ = s.subscribe(Rc::new(move |c| sink.borrow_mut().push(c.clone())), false);
    Made { s, cmds, wall, ok }
}

fn frame(dts: i64, pts: i64, keyframe: bool) -> SchedulerFrame {
    SchedulerFrame { dts, pts, keyframe }
}

/// 25 fps frames from `from_ms` (exclusive end `to_ms`), a keyframe at every multiple of `key_every` ms (from the first frame).
fn feed(s: &Scheduler, from_ms: i64, to_ms: i64, key_every: i64, pts_offset_ms: i64) {
    let mut t = from_ms;
    while t < to_ms {
        s.frame(frame(
            t * 90,
            (t + pts_offset_ms) * 90,
            (t - from_ms) % key_every == 0,
        ));
        t += 40;
    }
}

type Start = (u64, i64, i64, bool, i64, u64);

fn starts(cmds: &Cmds) -> Vec<SchedulerCommand> {
    cmds.borrow()
        .iter()
        .filter(|c| matches!(c, SchedulerCommand::Start { .. }))
        .cloned()
        .collect()
}

fn start_fields(c: &SchedulerCommand) -> Start {
    match c {
        SchedulerCommand::Start {
            msn,
            key_dts,
            key_pts,
            discontinuity,
            program_date_time,
            disc_before,
        } => (
            *msn,
            *key_dts,
            *key_pts,
            *discontinuity,
            *program_date_time,
            *disc_before,
        ),
        other => panic!("not a start: {other:?}"),
    }
}

fn msn_of(c: &SchedulerCommand) -> u64 {
    match c {
        SchedulerCommand::Start { msn, .. }
        | SchedulerCommand::Progress { msn, .. }
        | SchedulerCommand::End { msn, .. } => *msn,
    }
}

fn type_of(c: &SchedulerCommand) -> &'static str {
    match c {
        SchedulerCommand::Start { .. } => "start",
        SchedulerCommand::Progress { .. } => "progress",
        SchedulerCommand::End { .. } => "end",
    }
}

fn last(cmds: &Cmds) -> SchedulerCommand {
    cmds.borrow().last().cloned().expect("a command")
}

// ---- describe("scheduler: command stream (D7)") ----

/// "start { msn, keyDts, keyPts, discontinuity, programDateTime, discBefore }, progress per frame, end { endPts } before the next start" (test/scheduler.test.ts:25)
#[test]
fn start_msn_key_dts_key_pts_discontinuity_program_date_time_disc_before_progress_per_frame_end_end_pts_before_the_next_start()
 {
    let m = make();
    feed(&m.s, 1000, 5000, 1000, 80); // PTS = DTS + 80 ms (B-frame delay)
    let st = starts(&m.cmds);
    assert_eq!(
        st,
        vec![
            SchedulerCommand::Start {
                msn: 0,
                key_dts: 1000 * 90,
                key_pts: 1080 * 90,
                discontinuity: false,
                program_date_time: NOW,
                disc_before: 0
            },
            SchedulerCommand::Start {
                msn: 1,
                key_dts: 3000 * 90,
                key_pts: 3080 * 90,
                discontinuity: false,
                program_date_time: NOW + 2000,
                disc_before: 0
            },
        ]
    );
    // the keyframe at 2000 ms is 1000 ms after the start: no closing; at 3000 ms the segment reached its 2 s target
    let cmds = m.cmds.borrow();
    let i = cmds
        .iter()
        .position(|c| matches!(c, SchedulerCommand::End { .. }))
        .unwrap();
    assert_eq!(
        cmds[i],
        SchedulerCommand::End {
            msn: 0,
            end_pts: 3080 * 90,
            reason: EndReason::Keyframe,
            hint_next: true
        }
    );
    assert_eq!(cmds[i + 1], st[1]);
    // progress: monotonic running maximum of the PTS accepted into the segment
    let prog: Vec<i64> = cmds
        .iter()
        .filter_map(|c| match c {
            SchedulerCommand::Progress { msn: 0, pts } => Some(*pts),
            _ => None,
        })
        .collect();
    assert_eq!(prog.len(), 49); // frames 1040..2960
    assert_eq!(prog[0], 1120 * 90);
    for k in 1..prog.len() {
        assert!(prog[k] >= prog[k - 1]);
    }
    assert_eq!(*prog.last().unwrap(), 3040 * 90);
}

/// "a keyframe within half a frame below the target closes the segment; further below it does not (ms rounding)" (test/scheduler.test.ts:45)
#[test]
fn a_keyframe_within_half_a_frame_below_the_target_closes_the_segment_further_below_it_does_not_ms_rounding()
 {
    let m = make();
    let mut t = 0;
    while t <= 1940 {
        m.s.frame(frame(t * 90, t * 90, t == 0));
        t += 40;
    }
    m.s.frame(frame(1980 * 90, 1980 * 90, true)); // 20 ms early = half of the 40 ms frame gap: closes
    let msns: Vec<u64> = starts(&m.cmds).iter().map(msn_of).collect();
    assert_eq!(msns, vec![0, 1]);
    let b = make();
    let mut t = 0;
    while t <= 1940 {
        b.s.frame(frame(t * 90, t * 90, t == 0));
        t += 40;
    }
    b.s.frame(frame(1960 * 90, 1960 * 90, true)); // 40 ms early, 20 ms frame gap (threshold 10 ms): does not
    assert_eq!(starts(&b.cmds).len(), 1);
}

/// "no segment starts before a keyframe, nor while canStart is false; the first keyframe after it starts msn 0" (test/scheduler.test.ts:56)
#[test]
fn no_segment_starts_before_a_keyframe_nor_while_can_start_is_false_the_first_keyframe_after_it_starts_msn_0()
 {
    let m = make();
    m.ok.set(false);
    m.s.frame(frame(0, 0, false));
    m.s.frame(frame(3600, 3600, true)); // keyframe, but not startable
    assert_eq!(*m.cmds.borrow(), vec![]);
    assert!(!m.s.open());
    m.ok.set(true);
    m.s.frame(frame(7200, 7200, false));
    assert_eq!(*m.cmds.borrow(), vec![]);
    m.s.frame(frame(10800, 10800, true));
    let got: Vec<(&str, u64)> = m
        .cmds
        .borrow()
        .iter()
        .map(|c| (type_of(c), msn_of(c)))
        .collect();
    assert_eq!(got, vec![("start", 0)]);
}

/// "segment_too_long: an open segment that would pass the maximum, and a wait for a keyframe after a discontinuity" (test/scheduler.test.ts:70)
#[test]
fn segment_too_long_an_open_segment_that_would_pass_the_maximum_and_a_wait_for_a_keyframe_after_a_discontinuity()
 {
    let m = make();
    m.s.mark_published();
    m.s.frame(frame(0, 0, true));
    let mut r: Option<&str> = None;
    let mut t = 0;
    while r.is_none() {
        t += 40 * 90;
        r = m.s.frame(frame(t, t, false));
    }
    assert_eq!(r, Some("segment_too_long"));
    assert!(t > MAX - 3600); // the frame that would end the segment past the maximum
    let p = make();
    p.s.mark_published();
    p.s.frame(frame(0, 0, true));
    p.s.frame(frame(3600, 3600, false));
    p.s.source_discontinuity(DiscontinuityKind::Config); // pending: waits for a keyframe, bounded by the maximum since the last pushed frame
    assert_eq!(p.s.frame(frame(3600 + MAX, 3600 + MAX, false)), None);
    assert_eq!(
        p.s.frame(frame(3600 + MAX + 1, 3600 + MAX + 1, false)),
        Some("segment_too_long")
    );
}

// ---- describe("scheduler: discontinuities (D7, D17)") ----

/// "a published source discontinuity ends the open segment (flush, hint due) and the next keyframe starts a discontinuity segment; discBefore counts it afterwards" (test/scheduler.test.ts:90)
#[test]
fn a_published_source_discontinuity_ends_the_open_segment_flush_hint_due_and_the_next_keyframe_starts_a_discontinuity_segment_disc_before_counts_it_afterwards()
 {
    let m = make();
    feed(&m.s, 0, 2500, 1000, 0);
    m.s.mark_published();
    m.s.source_discontinuity(DiscontinuityKind::Config);
    assert!(!m.s.open());
    match last(&m.cmds) {
        SchedulerCommand::End {
            msn,
            reason,
            hint_next,
            ..
        } => {
            // `endPts: expect.any(Number)`: always a number
            assert_eq!((msn, reason, hint_next), (1, EndReason::Flush, true));
        }
        other => panic!("{other:?}"),
    }
    m.s.source_discontinuity(DiscontinuityKind::Config); // already pending: nothing more
    let flushes = m
        .cmds
        .borrow()
        .iter()
        .filter(|c| {
            matches!(
                c,
                SchedulerCommand::End {
                    reason: EndReason::Flush,
                    ..
                }
            )
        })
        .count();
    assert_eq!(flushes, 1);
    m.s.frame(frame(4000 * 90, 4000 * 90, false)); // dropped until a keyframe
    m.s.frame(frame(4040 * 90, 4040 * 90, true));
    let got: Vec<(u64, bool, u64)> = starts(&m.cmds)
        .iter()
        .map(|c| {
            let f = start_fields(c);
            (f.0, f.3, f.5)
        })
        .collect();
    assert_eq!(got, vec![(0, false, 0), (1, false, 0), (2, true, 0)]);
    feed(&m.s, 4080, 8200, 1000, 0);
    let disc_before: Vec<u64> = starts(&m.cmds).iter().map(|c| start_fields(c).5).collect();
    assert_eq!(disc_before, vec![0, 0, 0, 1, 1]);
}

/// "the end of the flushed segment is the last frame plus its duration" (test/scheduler.test.ts:107)
#[test]
fn the_end_of_the_flushed_segment_is_the_last_frame_plus_its_duration() {
    let m = make();
    feed(&m.s, 0, 1000, 1000, 0);
    m.s.mark_published();
    m.s.source_discontinuity(DiscontinuityKind::Config);
    match last(&m.cmds) {
        SchedulerCommand::End {
            reason, end_pts, ..
        } => {
            assert_eq!(reason, EndReason::Flush);
            assert_eq!(end_pts, 1000 * 90);
        }
        other => panic!("{other:?}"),
    }
}

/// "a jump re-anchors PROGRAM-DATE-TIME at the next start; a config change does not" (test/scheduler.test.ts:115)
#[test]
fn a_jump_re_anchors_program_date_time_at_the_next_start_a_config_change_does_not() {
    let m = make();
    feed(&m.s, 0, 1000, 1000, 0);
    m.s.mark_published();
    m.wall.set(NOW + 777);
    m.s.source_discontinuity(DiscontinuityKind::Config);
    m.s.frame(frame(5000 * 90, 5000 * 90, true)); // same anchor: PDT follows the DTS
    let pdt =
        |m: &Made| -> Vec<i64> { starts(&m.cmds).iter().map(|c| start_fields(c).4).collect() };
    assert_eq!(pdt(&m), vec![NOW, NOW + 5000]);
    m.wall.set(NOW + 9999);
    m.s.source_discontinuity(DiscontinuityKind::Jump);
    m.s.frame(frame(5500 * 90, 5500 * 90, true));
    assert_eq!(pdt(&m), vec![NOW, NOW + 5000, NOW + 9999]);
}

/// "before the first part was published a discontinuity discards the open segment: the next start reuses its msn and re-anchors" (test/scheduler.test.ts:130)
#[test]
fn before_the_first_part_was_published_a_discontinuity_discards_the_open_segment_the_next_start_reuses_its_msn_and_re_anchors()
 {
    let m = make();
    feed(&m.s, 0, 600, 1000, 0);
    match &m.cmds.borrow()[0] {
        SchedulerCommand::Start {
            msn,
            program_date_time,
            ..
        } => assert_eq!((*msn, *program_date_time), (0, NOW)),
        other => panic!("{other:?}"),
    }
    m.wall.set(NOW + 50);
    m.s.source_discontinuity(DiscontinuityKind::Config);
    match last(&m.cmds) {
        SchedulerCommand::End { msn, reason, .. } => {
            assert_eq!((msn, reason), (0, EndReason::Discard))
        }
        other => panic!("{other:?}"),
    }
    assert!(!m.s.open());
    m.s.frame(frame(700 * 90, 700 * 90, true));
    let got: Vec<(u64, bool, u64, i64)> = starts(&m.cmds)
        .iter()
        .map(|c| {
            let f = start_fields(c);
            (f.0, f.3, f.5, f.4)
        })
        .collect();
    assert_eq!(got, vec![(0, false, 0, NOW), (0, false, 0, NOW + 50)]);
    // not open: nothing to discard
    let n = m.cmds.borrow().len();
    m.s.source_discontinuity(DiscontinuityKind::Jump);
    assert!(m.cmds.borrow().len() > n); // the open one (msn 0, again) is discarded
    let k = m.cmds.borrow().len();
    m.s.source_discontinuity(DiscontinuityKind::Jump);
    assert_eq!(m.cmds.borrow().len(), k);
}

/// "close: a published open segment is flushed (no hint), an unpublished one discarded; closed twice emits nothing more" (test/scheduler.test.ts:151)
#[test]
fn close_a_published_open_segment_is_flushed_no_hint_an_unpublished_one_discarded_closed_twice_emits_nothing_more()
 {
    let a = make();
    feed(&a.s, 0, 500, 1000, 0);
    a.s.mark_published();
    a.s.close();
    match last(&a.cmds) {
        SchedulerCommand::End {
            reason, hint_next, ..
        } => assert_eq!((reason, hint_next), (EndReason::Flush, false)),
        other => panic!("{other:?}"),
    }
    let n = a.cmds.borrow().len();
    a.s.close();
    assert_eq!(a.cmds.borrow().len(), n);
    let b = make();
    feed(&b.s, 0, 500, 1000, 0);
    b.s.close();
    match last(&b.cmds) {
        SchedulerCommand::End { reason, .. } => assert_eq!(reason, EndReason::Discard),
        other => panic!("{other:?}"),
    }
}

/// "D17: requestDiscontinuity marks the next start not yet emitted, including a keyframe closing start; once" (test/scheduler.test.ts:166)
#[test]
fn d17_request_discontinuity_marks_the_next_start_not_yet_emitted_including_a_keyframe_closing_start_once()
 {
    let m = make();
    feed(&m.s, 0, 1500, 1000, 0);
    m.s.request_discontinuity();
    feed(&m.s, 1500, 7500, 1000, 0);
    let got: Vec<(u64, bool, u64)> = starts(&m.cmds)
        .iter()
        .map(|c| {
            let f = start_fields(c);
            (f.0, f.3, f.5)
        })
        .collect();
    assert_eq!(
        got,
        vec![(0, false, 0), (1, true, 0), (2, false, 1), (3, false, 1)]
    );
}

/// "D17: a request while pending marks that pending start only once (not twice counted)" (test/scheduler.test.ts:175)
#[test]
fn d17_a_request_while_pending_marks_that_pending_start_only_once_not_twice_counted() {
    let m = make();
    feed(&m.s, 0, 1000, 1000, 0);
    m.s.mark_published();
    m.s.source_discontinuity(DiscontinuityKind::Config);
    m.s.request_discontinuity();
    feed(&m.s, 3000, 6200, 1000, 0);
    let got: Vec<(u64, bool, u64)> = starts(&m.cmds)
        .iter()
        .map(|c| {
            let f = start_fields(c);
            (f.0, f.3, f.5)
        })
        .collect();
    assert_eq!(got, vec![(0, false, 0), (1, true, 0), (2, false, 1)]);
}

/// "subscribe returns an unsubscribe; commands reach every listener in order" (test/scheduler.test.ts:185)
#[test]
fn subscribe_returns_an_unsubscribe_commands_reach_every_listener_in_order() {
    let s = scheduler(Rc::new(Cell::new(NOW)), Rc::new(Cell::new(true)));
    let a: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let b: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let sink_a = Rc::clone(&a);
    let un = s.subscribe(
        Rc::new(move |c| sink_a.borrow_mut().push(type_of(c))),
        false,
    );
    let sink_b = Rc::clone(&b);
    let _ = s.subscribe(
        Rc::new(move |c| sink_b.borrow_mut().push(type_of(c))),
        false,
    );
    s.frame(frame(0, 0, true));
    un();
    s.frame(frame(3600, 3600, false));
    assert_eq!(*a.borrow(), vec!["start"]);
    assert_eq!(*b.borrow(), vec!["start", "progress"]);
}
