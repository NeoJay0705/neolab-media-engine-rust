//! Port of `test/rendition.test.ts` (P9 V6, follower part): delayed followers follow the scheduler's commands (D8), audio
//! (D9), gaps (D13) and the scheduler side of D17. Everything runs on recording fake outputs; the store is not involved.
//! 16 cases, same names and expected values. The Node test has no golden-hash check.

mod helpers;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::OnceLock;

use helpers::moof::parse_moof;
use helpers::renditions::*;
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::fmp4::VideoSample;
use neolab_media_engine::media::rendition::{AudioMode, Misalignment, MisalignmentKind};
use neolab_media_engine::media::scheduler::SchedulerCommand;

/// `beforeAll(() => { configs = makeConfigs(); })`
fn configs() -> Configs {
    static C: OnceLock<Configs> = OnceLock::new();
    C.get_or_init(make_configs).clone()
}

const TICKS_PER_MS: i64 = 90;

fn no_disc_before(e: &Ev) -> Ev {
    match e {
        Ev::SegmentStart(s) => {
            let mut s = s.clone();
            s.disc_before = None;
            Ev::SegmentStart(s)
        }
        e => e.clone(),
    }
}

fn sum(xs: impl Iterator<Item = f64>) -> f64 {
    xs.sum()
}

/// `toBeCloseTo(b, digits)`
fn close(a: f64, b: f64, digits: i32) {
    assert!(
        (a - b).abs() < 10f64.powi(-digits) / 2.0,
        "{a} not close to {b} ({digits})"
    );
}

fn hints_after(r: &Rec, mark: usize) -> Vec<Ev> {
    let ev = r.events();
    ev[mark.min(ev.len())..]
        .iter()
        .filter(|e| e.is_hint())
        .cloned()
        .collect()
}

/// `hintsAfter({ ...r, events: r.events.slice(0, upto) }, mark)`
fn hints_between(r: &Rec, mark: usize, upto: usize) -> Vec<Ev> {
    let ev = r.events();
    let cut = &ev[..upto];
    cut[mark.min(cut.len())..]
        .iter()
        .filter(|e| e.is_hint())
        .cloned()
        .collect()
}

type Facts = (u64, Option<i64>, bool, i64);

fn facts(s: &SegInfo) -> Facts {
    (s.msn, s.start_pts, s.discontinuity, s.program_date_time)
}

/// Facts that must match between the primary and a follower for the segments both produced (msn, start PTS, discontinuity, PDT).
fn expect_aligned(primary: &Rec, follower: &Rec, from_msn: u64) {
    let p = segments(primary);
    let f: Vec<SegInfo> = segments(follower)
        .into_iter()
        .filter(|s| s.msn >= from_msn && s.start_pts.is_some())
        .collect();
    assert!(!f.is_empty());
    for s in &f {
        let q = p
            .iter()
            .find(|x| x.msn == s.msn)
            .unwrap_or_else(|| panic!("primary has segment {}", s.msn));
        assert_eq!(facts(s), facts(q));
    }
}

fn part_triples(r: &Rec) -> Vec<(u64, u32, f64)> {
    r.parts()
        .iter()
        .map(|x| (x.msn, x.index, x.duration_sec))
        .collect()
}

// ---- V6 follower: alignment of a delayed follower (D8) ----

/// `rendition.test.ts:43` "a follower fed 300 ms later yields the primary's msn, segment start PTS and discontinuity count, with byte-identical parts"
#[test]
fn a_follower_fed_300_ms_later_yields_the_primary_s_msn_segment_start_pts_and_discontinuity_count_with_byte_identical_parts()
 {
    let rig = Rig::new(configs());
    let fol = rig.add_follower(300);
    let frames = make_frames(200, &[]);
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    let p = segments(&rig.primary.rec);
    let f = segments(&fol.rec);
    assert_eq!(p.iter().map(|s| s.msn).collect::<Vec<_>>(), [0, 1, 2, 3]);
    assert_eq!(
        f.iter().map(facts).collect::<Vec<_>>(),
        p.iter().map(facts).collect::<Vec<_>>()
    );
    assert_eq!(
        p.iter().map(|s| s.start_pts).collect::<Vec<_>>(),
        [Some(0), Some(2000 * 90), Some(4000 * 90), Some(6000 * 90)]
    );
    assert_eq!(
        f.iter().map(|s| s.disc_before).collect::<Vec<_>>(),
        [Some(0); 4]
    );
    assert_eq!(
        p.iter().map(|s| s.disc_before).collect::<Vec<_>>(),
        [None; 4]
    ); // the primary's events are as P8
    // the follower copies audio and releases it up to its frame DTS: its output equals the primary's byte for byte
    let fe: Vec<Ev> = fol.rec.events().iter().map(no_disc_before).collect();
    assert_eq!(fe, rig.primary.rec.events());
    assert!(fol.rec.parts().iter().any(|x| !x.independent));
    for x in fol.rec.parts() {
        assert!(x.duration_sec <= 0.5);
    }
    assert_eq!(fol.rec.end_count(), 1);
    assert!(fol.misaligned.borrow().is_empty());
}

/// `rendition.test.ts:68` "across a source discontinuity: same msn, start PTS, discontinuity flags and discBefore as the primary's count"
#[test]
fn across_a_source_discontinuity_same_msn_start_pts_discontinuity_flags_and_discbefore_as_the_primary_s_count()
 {
    let rig = Rig::new(configs());
    let fol = rig.add_follower(300);
    let frames = make_frames(200, &[(100, 500)]);
    rig.at_jump(frames[100].wall);
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    let p = segments(&rig.primary.rec);
    let f = segments(&fol.rec);
    assert_eq!(
        p.iter()
            .map(|s| (s.msn, s.discontinuity))
            .collect::<Vec<_>>(),
        [(0, false), (1, false), (2, true), (3, false)]
    );
    assert_eq!(
        f.iter()
            .map(|s| (s.msn, s.discontinuity, s.disc_before))
            .collect::<Vec<_>>(),
        [
            (0, false, Some(0)),
            (1, false, Some(0)),
            (2, true, Some(0)),
            (3, false, Some(1))
        ]
    );
    expect_aligned(&rig.primary.rec, &fol.rec, 0);
    let fe: Vec<Ev> = fol.rec.events().iter().map(no_disc_before).collect();
    assert_eq!(fe, rig.primary.rec.events());
    assert!(fol.misaligned.borrow().is_empty());
}

/// `rendition.test.ts:86` "a follower that starts after a discontinuity gets discBefore = the discontinuities before its first segment, then follows later ones"
#[test]
fn a_follower_that_starts_after_a_discontinuity_gets_discbefore_the_discontinuities_before_its_first_segment_then_follows_later_ones()
 {
    let rig = Rig::new(configs());
    let frames = make_frames(240, &[(100, 500), (175, 500)]);
    rig.at_jump(frames[100].wall);
    // phase 1: up to (excluding) index 125; the follower joins in the middle of segment 2, after the first discontinuity
    rig.feed_primary(&frames[..125]);
    rig.run();
    let fol = rig.add_follower(300);
    rig.at_jump(frames[175].wall);
    rig.feed_primary(&frames[125..]);
    rig.feed(&fol, &frames); // frames before its first start are dropped
    rig.run();
    rig.close();
    let p = segments(&rig.primary.rec);
    let f = segments(&fol.rec);
    assert_eq!(
        p.iter()
            .map(|s| (s.msn, s.discontinuity))
            .collect::<Vec<_>>(),
        [
            (0, false),
            (1, false),
            (2, true),
            (3, false),
            (4, true),
            (5, false)
        ]
    );
    // the follower's first segment is the first start after it joined (msn 3): one discontinuity (msn 2) lies before it
    assert_eq!(
        f.iter()
            .map(|s| (s.msn, s.discontinuity, s.disc_before))
            .collect::<Vec<_>>(),
        [(3, false, Some(1)), (4, true, Some(1)), (5, false, Some(2))]
    );
    for s in &f {
        assert_eq!(
            s.disc_before,
            Some(
                p.iter()
                    .filter(|x| x.msn < s.msn && x.discontinuity)
                    .count() as u64
            )
        );
    }
    expect_aligned(&rig.primary.rec, &fol.rec, 0);
    assert!(fol.misaligned.borrow().is_empty());
    assert_eq!(fol.rec.inits().len(), 1);
}

/// `rendition.test.ts:110` "a session end (endInput) completes the open segment; the follower then follows the next start"
#[test]
fn a_session_end_endinput_completes_the_open_segment_the_follower_then_follows_the_next_start() {
    let rig = Rig::new(configs());
    let fol = rig.add_follower(300);
    let frames = make_frames(200, &[(100, 500)]);
    rig.at_jump(frames[100].wall);
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames[..100]); // the old range's session ends at the discontinuity
    let r = fol.r.clone();
    rig.at(frames[99].wall + 300 + FRAME_MS, move || {
        r.end_input().unwrap()
    });
    rig.feed(&fol, &frames[100..]); // a new session starts at the new range's first keyframe
    rig.run();
    rig.close();
    let f = segments(&fol.rec);
    assert_eq!(
        f.iter()
            .map(|s| (s.msn, s.discontinuity, s.disc_before))
            .collect::<Vec<_>>(),
        [
            (0, false, Some(0)),
            (1, false, Some(0)),
            (2, true, Some(0)),
            (3, false, Some(1))
        ]
    );
    close(
        f[1].duration_sec.unwrap(),
        segments(&rig.primary.rec)[1].duration_sec.unwrap(),
        9,
    );
    assert!(fol.misaligned.borrow().is_empty());
}

// ---- V6 follower: outage and gap parts (D13 follower side) ----

/// `rendition.test.ts:129` "outage mid-segment: gap parts <= PART-TARGET from the last emitted PTS to endPts, gap segments after it, no hint in outage"
#[test]
fn outage_mid_segment_gap_parts_part_target_from_the_last_emitted_pts_to_endpts_gap_segments_after_it_no_hint_in_outage()
 {
    let rig = Rig::new(configs());
    let fol = rig.add_follower(300);
    let frames = make_frames(200, &[]);
    let mark = Rc::new(Cell::new(usize::MAX));
    let (m2, f2) = (Rc::clone(&mark), fol.clone());
    rig.at(2700, move || {
        m2.set(f2.rec.events().len());
        f2.r.set_outage(true).unwrap();
    });
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    let p = segments(&rig.primary.rec);
    let f = segments(&fol.rec);
    assert_eq!(f.iter().map(|s| s.msn).collect::<Vec<_>>(), [0, 1, 2, 3]);
    assert_eq!(
        f.iter().map(|s| s.program_date_time).collect::<Vec<_>>(),
        p.iter().map(|s| s.program_date_time).collect::<Vec<_>>()
    );
    assert!(!f[0].gap);
    // segment 1: media parts, then gap parts up to the primary's segment end (2.0 s)
    let s1 = &f[1];
    let media: Vec<_> = s1.parts.iter().filter(|x| !x.gap).collect();
    let gaps: Vec<_> = s1.parts.iter().filter(|x| x.gap).collect();
    assert!(!media.is_empty());
    assert!(!gaps.is_empty());
    assert_eq!(s1.parts.iter().position(|x| x.gap), Some(media.len())); // gap parts follow the media parts
    assert_eq!(
        s1.parts.iter().map(|x| x.index).collect::<Vec<_>>(),
        (0..s1.parts.len() as u32).collect::<Vec<_>>()
    );
    assert!(s1.gap);
    close(
        sum(s1.parts.iter().map(|x| x.duration_sec)),
        p[1].duration_sec.unwrap(),
        9,
    );
    // the gap starts where the last media part ended (the last emitted PTS) and the segment is contiguous
    let last_media = media[media.len() - 1];
    let dts = part_video_dts(last_media);
    close(
        s1.start_pts.unwrap() as f64 / TICKS_PER_MS as f64
            + sum(media.iter().map(|x| x.duration_sec * 1000.0)),
        dts[dts.len() - 1] as f64 / TICKS_PER_MS as f64 + FRAME_MS as f64,
        3,
    );
    // later segments are all gaps, with the primary's boundaries and PDT
    for s in &f[2..] {
        assert_eq!(s.start_pts, None);
        assert!(s.parts.iter().all(|x| x.gap));
        assert!(s.gap);
        close(
            s.duration_sec.unwrap(),
            p[s.msn as usize].duration_sec.unwrap(),
            9,
        );
    }
    for g in fol.rec.parts().iter().filter(|x| x.gap) {
        assert_eq!(g.bytes.len(), 0);
        assert!(!g.independent);
        assert!(g.duration_sec * 90000.0 <= PART as f64);
        assert!(g.duration_sec > 0.0);
    }
    assert!(hints_after(&fol.rec, mark.get()).is_empty());
    assert_eq!(fol.rec.end_count(), 1);
    // the primary is unaffected
    assert!(!rig.primary.rec.parts().iter().any(|x| x.gap));
}

/// `rendition.test.ts:180` "recovery happens at a later segment start: gap segments until then, then media from the keyframe of that start"
#[test]
fn recovery_happens_at_a_later_segment_start_gap_segments_until_then_then_media_from_the_keyframe_of_that_start()
 {
    let rig = Rig::new(configs());
    let fol = rig.add_follower(300);
    let frames = make_frames(300, &[]); // starts at 0, 2000, ... 10000 (msn 0..5)
    let mark = Rc::new(Cell::new(usize::MAX));
    let (m2, f2) = (Rc::clone(&mark), fol.clone());
    rig.at(2700, move || {
        m2.set(f2.rec.events().len());
        f2.r.set_outage(true).unwrap();
    });
    let f3 = fol.clone();
    rig.at(4600, move || f3.r.set_outage(false).unwrap()); // inside segment 2
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames); // dropped in outage; the keyframe at 5000 is no scheduler start and must be ignored
    rig.run();
    rig.close();
    let p = segments(&rig.primary.rec);
    let f = segments(&fol.rec);
    assert_eq!(
        f.iter().map(|s| s.msn).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5]
    );
    assert_eq!(
        f.iter().map(|s| s.gap).collect::<Vec<_>>(),
        [false, true, true, false, false, false]
    );
    assert!(f[2].parts.iter().all(|x| x.gap)); // segment 2 began in outage: gap parts only, closed at its end
    close(f[2].duration_sec.unwrap(), p[2].duration_sec.unwrap(), 9);
    assert!(!f[3].parts[0].gap);
    assert!(f[3].parts[0].independent);
    assert_eq!(f[3].start_pts, Some(6000 * 90));
    assert!(!f[3].discontinuity);
    assert!(fol.misaligned.borrow().is_empty());
    assert_eq!(fol.rec.inits().len(), 1);
    expect_aligned(&rig.primary.rec, &fol.rec, 3);
    for x in fol.rec.parts() {
        assert!(x.duration_sec * 90000.0 <= PART as f64);
    }
    // no hint while in outage (gap parts and the recovering wait); the segment resumed with media announces its part 0
    let events = fol.rec.events();
    let resume_at = events
        .iter()
        .position(|e| matches!(e, Ev::SegmentStart(s) if s.msn == 3))
        .unwrap();
    assert!(hints_between(&fol.rec, mark.get(), resume_at).is_empty());
    assert_eq!(events[resume_at + 1], Ev::Hint(Hint { msn: 3, index: 0 }));
    // after recovery the cut rules are the primary's: same part layout from segment 3 on
    let layout = |r: &Rec| -> Vec<(u64, u32, f64, bool)> {
        r.parts()
            .iter()
            .filter(|x| x.msn >= 3)
            .map(|x| (x.msn, x.index, x.duration_sec, x.independent))
            .collect()
    };
    assert_eq!(layout(&fol.rec), layout(&rig.primary.rec));
}

// ---- V6 follower: misalignment detection (D8) ----

struct Run {
    rig: Rig,
    fol: Node,
    mark: usize,
}

/// `runWith(mutate)` of the describe at line 232 (`frames = makeFrames({ count: 200 })`).
fn run_with(mutate: impl Fn(VideoSample, &Frame) -> Option<VideoSample> + Clone + 'static) -> Run {
    let frames = make_frames(200, &[]);
    let rig = Rig::new(configs());
    let mark = Rc::new(Cell::new(usize::MAX));
    let holder: Rc<RefCell<Option<Node>>> = Rc::default();
    let (m2, h2) = (Rc::clone(&mark), Rc::clone(&holder));
    let fol = rig.add_follower_with(
        300,
        Some(Box::new(move |_m: &Misalignment| {
            m2.set(h2.borrow().as_ref().unwrap().rec.events().len());
        })),
    );
    *holder.borrow_mut() = Some(fol.clone());
    rig.feed_primary(&frames);
    rig.feed_with(&fol, &frames, |_| true, mutate);
    rig.run();
    rig.close();
    let mark = mark.get();
    Run { rig, fol, mark }
}

fn expect_outage_after(r: &Run) {
    let gaps: Vec<_> = r.fol.rec.parts().into_iter().filter(|x| x.gap).collect();
    assert!(!gaps.is_empty());
    for g in &gaps {
        assert!(g.duration_sec * 90000.0 <= PART as f64);
    }
    assert!(hints_after(&r.fol.rec, r.mark).is_empty());
    // the follower keeps the primary's segment boundaries while in outage
    assert_eq!(
        segments(&r.fol.rec)
            .iter()
            .map(|s| s.msn)
            .collect::<Vec<_>>(),
        segments(&r.rig.primary.rec)
            .iter()
            .map(|s| s.msn)
            .collect::<Vec<_>>()
    );
    assert!(!r.rig.primary.rec.parts().iter().any(|x| x.gap));
}

/// `rendition.test.ts:245` "a non-keyframe at the next start's keyPts is reported once (not_keyframe), then the follower is in outage"
#[test]
fn a_non_keyframe_at_the_next_start_s_keypts_is_reported_once_not_keyframe_then_the_follower_is_in_outage()
 {
    let r = run_with(|v, f| {
        Some(if f.index == 50 {
            VideoSample {
                keyframe: false,
                ..v
            }
        } else {
            v
        })
    });
    assert_eq!(
        *r.fol.misaligned.borrow(),
        [Misalignment {
            kind: MisalignmentKind::NotKeyframe,
            dts: 2000 * 90,
            pts: 2000 * 90,
            msn: Some(1),
            key_pts: Some(2000 * 90)
        }]
    );
    expect_outage_after(&r);
}

/// `rendition.test.ts:251` "a missing keyframe (no frame within 1 ms of the next keyPts) is reported when the input passes it (missing_keyframe)"
#[test]
fn a_missing_keyframe_no_frame_within_1_ms_of_the_next_keypts_is_reported_when_the_input_passes_it_missing_keyframe()
 {
    // from frame 30 on the follower's timestamps are 13 ms late: its frames are at 1973 and 2013 around keyPts 2000
    let r = run_with(|v, f| {
        Some(if f.index >= 30 {
            VideoSample {
                dts: v.dts + 13 * TICKS_PER_MS,
                ..v
            }
        } else {
            v
        })
    });
    assert_eq!(
        *r.fol.misaligned.borrow(),
        [Misalignment {
            kind: MisalignmentKind::MissingKeyframe,
            dts: 2013 * 90,
            pts: 2013 * 90,
            msn: Some(1),
            key_pts: Some(2000 * 90)
        }]
    );
    expect_outage_after(&r);
}

/// `rendition.test.ts:258` "a keyframe within 1 ms of keyPts matches (tolerance)"
#[test]
fn a_keyframe_within_1_ms_of_keypts_matches_tolerance() {
    let r = run_with(|v, f| {
        Some(if f.index >= 50 {
            VideoSample {
                dts: v.dts + 90,
                ..v
            }
        } else {
            v
        })
    }); // exactly +1 ms
    assert!(r.fol.misaligned.borrow().is_empty());
    assert_eq!(
        segments(&r.fol.rec)
            .iter()
            .map(|s| s.msn)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
}

/// `rendition.test.ts:264` "a decreasing DTS is reported (decreasing_dts)"
#[test]
fn a_decreasing_dts_is_reported_decreasing_dts() {
    let r = run_with(|v, f| {
        Some(if f.index == 20 {
            VideoSample { dts: 720 * 90, ..v }
        } else {
            v
        })
    });
    assert_eq!(
        *r.fol.misaligned.borrow(),
        [Misalignment {
            kind: MisalignmentKind::DecreasingDts,
            dts: 720 * 90,
            pts: 720 * 90,
            msn: None,
            key_pts: None
        }]
    );
    expect_outage_after(&r);
}

// ---- V6 follower: transcoded audio (D9) and audio outage (D13) ----

/// `transcodedRig(count, o)`: the AAC output trails the video by 120 ms (a transcoder): sample for frame time t arrives at wall t + 120.
fn transcoded_rig(count: usize, audio_down: Option<(i64, i64)>) -> (Rig, Node) {
    let rig = Rig::new_with(configs(), AudioMode::Transcoded, true);
    let fol = rig.add_follower(300);
    let frames = make_frames(count, &[]);
    let a = Rc::clone(&rig.audio);
    rig.at(400, move || a.configured.set(true));
    for f in &frames {
        let wall = f.wall + 120;
        if let Some((from, up)) = audio_down {
            if wall >= from && wall < up {
                continue;
            }
        }
        let (a, t) = (Rc::clone(&rig.audio), f.t);
        rig.at(wall, move || a.push(audio_at(t)).unwrap());
    }
    rig.feed_primary_audio(&frames, Some(false));
    rig.feed(&fol, &frames);
    (rig, fol)
}

/// `rendition.test.ts:290` "no segment starts before the AAC configuration exists"
#[test]
fn no_segment_starts_before_the_aac_configuration_exists() {
    let (rig, fol) = transcoded_rig(200, None);
    rig.run();
    rig.close();
    let cmds = rig.commands.borrow();
    let starts: Vec<_> = cmds
        .iter()
        .filter(|c| matches!(c, SchedulerCommand::Start { .. }))
        .collect();
    // the keyframe at 0 came before the configuration (wall 400): the first segment starts at the keyframe at 1000
    assert!(matches!(
        starts[0],
        SchedulerCommand::Start { msn: 0, key_pts, .. } if *key_pts == 1000 * 90
    ));
    assert!(matches!(cmds[0], SchedulerCommand::Start { .. }));
    assert_eq!(segments(&rig.primary.rec)[0].start_pts, Some(1000 * 90));
    expect_aligned(&rig.primary.rec, &fol.rec, 0);
}

/// `rendition.test.ts:302` "every follower, the primary included, releases a video frame only when the AAC output covers its PTS"
#[test]
fn every_follower_the_primary_included_releases_a_video_frame_only_when_the_aac_output_covers_its_pts()
 {
    let (rig, fol) = transcoded_rig(200, None);
    rig.run();
    rig.close();
    for n in [&rig.primary, &fol] {
        let ps = n.rec.parts();
        assert!(ps.len() > 8);
        let snaps = n.rec.part_snaps.borrow();
        for (i, x) in ps.iter().enumerate() {
            let dts = part_video_dts(x);
            let end = (dts[dts.len() - 1] + FRAME_MS * TICKS_PER_MS) as f64;
            // a part is closed when the frame after it is released: the audio covered that frame, hence also the part
            assert!(snaps[i] >= end, "part {}.{}", x.msn, x.index);
        }
    }
    // the follower, whose input is later than the audio, produces the primary's parts
    assert_eq!(part_triples(&fol.rec), part_triples(&rig.primary.rec));
}

/// `rendition.test.ts:320` "an audio outage puts every rendition, the primary included, into outage: gap parts <= PART-TARGET, no hint; recovery at a later start"
#[test]
fn an_audio_outage_puts_every_rendition_the_primary_included_into_outage_gap_parts_part_target_no_hint_recovery_at_a_later_start()
 {
    // audio down from wall 3300 (segment 1 [3000,5000)), back at wall 5400; the next start is 7000
    let (rig, fol) = transcoded_rig(300, Some((3300, 5400)));
    let nodes = [rig.primary.clone(), fol.clone()];
    let marks: Rc<RefCell<Vec<usize>>> = Rc::default();
    let (m2, n2, a2) = (Rc::clone(&marks), nodes.clone(), Rc::clone(&rig.audio));
    rig.at(3300, move || {
        for n in &n2 {
            m2.borrow_mut().push(n.rec.events().len());
        }
        a2.set_outage(true).unwrap();
    });
    let a3 = Rc::clone(&rig.audio);
    rig.at(5400, move || a3.set_outage(false).unwrap());
    rig.run();
    rig.close();
    let p = segments(&rig.primary.rec);
    assert_eq!(
        p.iter().map(|s| s.msn).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5]
    );
    for (k, n) in nodes.iter().enumerate() {
        let s = segments(&n.rec);
        assert_eq!(
            s.iter().map(|x| x.msn).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4, 5],
            "same segments as the scheduler's"
        );
        assert_eq!(
            s.iter().map(|x| x.gap).collect::<Vec<_>>(),
            [false, true, true, false, false, false]
        );
        // segment 1: the primary had released its start (media, then gaps); the follower, 300 ms behind, had not (gaps only); segment 2: gaps only
        assert_eq!(s[1].parts.iter().any(|x| !x.gap), k == 0);
        assert!(s[2].parts.iter().all(|x| x.gap));
        for g in n.rec.parts().iter().filter(|x| x.gap) {
            assert_eq!(g.bytes.len(), 0);
            assert!(g.duration_sec * 90000.0 <= PART as f64);
        }
        let resume = n
            .rec
            .events()
            .iter()
            .position(|e| matches!(e, Ev::SegmentStart(s) if s.msn == 3))
            .unwrap();
        assert!(hints_between(&n.rec, marks.borrow()[k], resume).is_empty());
        assert_eq!(s[3].start_pts, Some(7000 * 90));
        assert!(s[3].parts[0].independent);
        close(s[1].duration_sec.unwrap(), p[1].duration_sec.unwrap(), 9);
        close(s[2].duration_sec.unwrap(), p[2].duration_sec.unwrap(), 9);
        assert!(n.misaligned.borrow().is_empty());
    }
    close(
        sum(segments(&rig.primary.rec)[1]
            .parts
            .iter()
            .map(|x| x.duration_sec)),
        2.0,
        9,
    );
}

// ---- V6 follower: follower-requested discontinuity (D17, scheduler side) ----

/// `rendition.test.ts:357` "marks the next not-yet-emitted start for every follower and counts it in discBefore"
#[test]
fn marks_the_next_not_yet_emitted_start_for_every_follower_and_counts_it_in_discbefore() {
    let rig = Rig::new(configs());
    let fol = rig.add_follower(300);
    let frames = make_frames(240, &[]); // starts at 0, 2000, 4000, 6000, 8000
    let s1 = Rc::clone(&rig.scheduler);
    rig.at(2700, move || s1.request_discontinuity()); // start 2 (4000) not yet emitted
    // wall 4100: start 2 is emitted but the follower (300 ms behind) has not reached its keyframe yet: the request is for start 3
    let s2 = Rc::clone(&rig.scheduler);
    rig.at(4100, move || s2.request_discontinuity());
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    let starts: Vec<(u64, bool, u64)> = rig
        .commands
        .borrow()
        .iter()
        .filter_map(|c| match c {
            SchedulerCommand::Start {
                msn,
                discontinuity,
                disc_before,
                ..
            } => Some((*msn, *discontinuity, *disc_before)),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        [
            (0, false, 0),
            (1, false, 0),
            (2, true, 0),
            (3, true, 1),
            (4, false, 2)
        ]
    );
    let p = segments(&rig.primary.rec);
    let f = segments(&fol.rec);
    assert_eq!(
        p.iter()
            .map(|s| (s.msn, s.discontinuity))
            .collect::<Vec<_>>(),
        [(0, false), (1, false), (2, true), (3, true), (4, false)]
    );
    assert_eq!(
        f.iter()
            .map(|s| (s.msn, s.discontinuity, s.disc_before))
            .collect::<Vec<_>>(),
        [
            (0, false, Some(0)),
            (1, false, Some(0)),
            (2, true, Some(0)),
            (3, true, Some(1)),
            (4, false, Some(2))
        ]
    );
    expect_aligned(&rig.primary.rec, &fol.rec, 0);
    assert_eq!(rig.primary.rec.inits().len(), 1); // no config change: same init, no restart
    assert!(fol.misaligned.borrow().is_empty());
}

/// `rendition.test.ts:379` "a rendition whose configuration changed gets a new init version at the discontinuity start only"
#[test]
fn a_rendition_whose_configuration_changed_gets_a_new_init_version_at_the_discontinuity_start_only()
{
    let cfgs = configs();
    let rig = Rig::new(cfgs.clone());
    let fol = rig.add_follower(300);
    let frames = make_frames(240, &[]);
    // the follower's configuration changed (a restarted session): it is marked, the scheduler's next start becomes a discontinuity
    let (f2, s2) = (fol.clone(), Rc::clone(&rig.scheduler));
    rig.at(2700, move || {
        let mut v = cfgs.video.clone();
        v.raw = bytes::Bytes::copy_from_slice(&cfgs.video.raw); // published: marks the change
        f2.r.set_configs(Some(v), Some(cfgs.aac.clone()));
        s2.request_discontinuity();
    });
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    let ss = segments(&fol.rec);
    assert_eq!(
        ss.iter()
            .map(|s| (s.msn, s.discontinuity))
            .collect::<Vec<_>>(),
        [(0, false), (1, false), (2, true), (3, false), (4, false)]
    );
    assert_eq!(
        fol.rec
            .segment_starts()
            .iter()
            .map(|s| s.init_version)
            .collect::<Vec<_>>(),
        [0, 0, 1, 1, 1]
    );
    assert_eq!(
        fol.rec.inits().iter().map(|i| i.0).collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(rig.primary.rec.inits().len(), 1);
}

// ---- V6 follower: audio queue (D9) ----

/// `countAudio(bytes)`
fn count_audio(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        0
    } else {
        parse_moof(bytes)
            .iter()
            .filter(|t| t.track_id == 2)
            .map(|t| t.samples.len())
            .sum()
    }
}

/// `rendition.test.ts:401` "source audio: a delayed follower releases audio copies only up to its released video DTS, all of it at the end of its input"
#[test]
fn source_audio_a_delayed_follower_releases_audio_copies_only_up_to_its_released_video_dts_all_of_it_at_the_end_of_its_input()
 {
    let rig = Rig::new(configs());
    let fol = rig.add_follower(300);
    let frames = make_frames(60, &[]);
    rig.feed_primary(&frames);
    rig.feed(&fol, &frames[..30]); // the follower's input ends at 1160 ms; audio (one sample per 40 ms) reached 2360 ms
    rig.run();
    let audio_count = |r: &Rec| -> usize { r.parts().iter().map(|p| count_audio(&p.bytes)).sum() };
    // the sample at 0 ms precedes the segment start (as for the primary); frames 0..28 released audio up to 1120 ms
    assert!(audio_count(&fol.rec) <= 28);
    fol.r.end_input().unwrap();
    assert_eq!(audio_count(&fol.rec), 29); // audio at 40..1160 ms; the later samples were not released
    assert_eq!(segments(&fol.rec).len(), 1);
    // the primary received every sample directly
    rig.close();
    assert_eq!(audio_count(&rig.primary.rec), 59);
}
