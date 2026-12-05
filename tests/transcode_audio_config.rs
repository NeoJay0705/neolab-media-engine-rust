//! RT: `node:test/transcode-audio-config.test.ts` (P9c review fix 1: D9, D17, D18, R5.15): the AAC configuration of transcoded
//! audio, with the real pipeline and the real transcoder on fake sessions (an Opus source, 25 fps, a keyframe every second,
//! segments of 2 s). Session 0 reports 48 kHz AAC; `aac` decides the later sessions. 5 cases, same names and expected values;
//! each function names its Node line. The rig is `helpers::transcoded_audio_rig`
//! (`node:test/helpers/transcoded-audio-rig.ts`).

mod helpers;

use std::collections::HashSet;
use std::rc::Rc;

use helpers::renditions::{Rec, segments};
use helpers::transcoded_audio_rig::{ASC_44K, ASC_48K, PipeRig, PipeRigOptions, esds};
use neolab_media_engine::media::aac::{AacConfig, parse_audio_specific_config};
use neolab_media_engine::transcode::mkv::MkvTrack;

/// The init versions whose bytes carry `asc` (the esds DecoderSpecificInfo).
fn inits_with(r: &Rec, asc: &[u8]) -> Vec<u32> {
    let needle = esds(asc);
    r.inits()
        .into_iter()
        .filter(|(_, bytes)| bytes.windows(needle.len()).any(|w| w == &needle[..]))
        .map(|(v, _)| v)
        .collect()
}

fn disc(r: &Rec) -> Vec<u64> {
    segments(r)
        .iter()
        .filter(|s| s.discontinuity)
        .map(|s| s.msn)
        .collect()
}

fn gaps(r: &Rec) -> Vec<u64> {
    segments(r)
        .iter()
        .filter(|s| s.gap)
        .map(|s| s.msn)
        .collect()
}

fn names(r: &Rec) -> Vec<u64> {
    segments(r).iter().map(|s| s.msn).collect()
}

fn new_asc() -> Option<Rc<dyn Fn(usize) -> AacConfig>> {
    Some(Rc::new(|session| {
        parse_audio_specific_config(if session == 0 { &ASC_48K } else { &ASC_44K }).unwrap()
    }))
}

fn version_list(r: &Rec) -> Vec<u32> {
    r.inits().iter().map(|i| i.0).collect()
}

// ---------------------------------------------------------------- 1a

/// transcode-audio-config.test.ts:22
#[test]
fn audio_outage_on_every_rendition_the_primary_included_until_the_requested_discontinuity_there_every_rendition_has_a_discontinuity_and_the_primary_a_new_init_version_with_the_new_asc()
 {
    let t = PipeRig::new(PipeRigOptions {
        aac: new_asc(),
        ..Default::default()
    });
    t.feed_to(2500);
    assert_eq!(t.session_count(), 1);
    t.last().fail_exit();
    t.feed_to(10500);
    assert_eq!(t.session_count(), 2);
    assert!(!t.last().closed.get()); // the session kept running: no restart loop
    assert_eq!(t.counters(), (1, 1));
    assert!(t.logs.borrow().iter().any(|l| {
        l["level"] == "warn"
            && l["msg"]
                .as_str()
                .unwrap()
                .starts_with("transcoder AAC configuration changed after a restart")
    }));
    assert!(t.fails.borrow().is_empty());
    assert_eq!(t.renditions.borrow().len(), 2);
    for r in t.outputs() {
        let segs = segments(&r);
        // msn 0 (1000..3000, the failure at 2500), 1 (outage), 2 (the restart at 5000: its AAC configuration differs): gaps; 3 (7000): the requested discontinuity
        assert_eq!(names(&r)[..5], [0, 1, 2, 3, 4]);
        assert_eq!(gaps(&r), [0, 1, 2]);
        assert_eq!(disc(&r), [3]);
        assert!(!segs.iter().find(|s| s.msn == 3).unwrap().gap);
        assert!(segs.iter().find(|s| s.msn == 3).unwrap().parts[0].independent);
        assert_eq!(version_list(&r), [0, 1]);
        assert_eq!(inits_with(&r, &ASC_48K), [0]);
        assert_eq!(inits_with(&r, &ASC_44K), [1]);
        assert_eq!(
            segs.iter().find(|s| s.msn == 4).unwrap().disc_before,
            if Rc::ptr_eq(&r, &t.primary) {
                None
            } else {
                Some(1)
            }
        );
    }
    // the same segment timing everywhere
    let prim = segments(&t.primary);
    for r in t.renditions.borrow().iter() {
        assert_eq!(
            segments(&r.rec)
                .iter()
                .find(|s| s.msn == 3)
                .unwrap()
                .start_pts,
            prim.iter().find(|s| s.msn == 3).unwrap().start_pts
        );
    }
    // the discontinuity segment starts with the new configuration, and no frame of the new AAC under the old init: every part after it is media
    assert!(
        segments(&t.primary)
            .iter()
            .filter(|s| s.msn >= 3)
            .all(|s| !s.gap)
    );
}

/// transcode-audio-config.test.ts:54
#[test]
fn the_same_aac_configuration_after_the_restart_no_discontinuity_no_new_init_version_recovery_at_the_first_start()
 {
    let t = PipeRig::new(PipeRigOptions::default());
    t.feed_to(2500);
    t.last().fail_exit();
    t.feed_to(10500);
    assert_eq!(t.session_count(), 2);
    for r in t.outputs() {
        assert_eq!(disc(&r), Vec::<u64>::new());
        assert_eq!(version_list(&r), [0]);
        assert_eq!(gaps(&r), [0, 1]); // 0: the failure, 1: the delay; recovery at msn 2 (5000)
        assert!(!segments(&r).iter().find(|s| s.msn == 2).unwrap().gap);
    }
}

// ---------------------------------------------------------------- 1b / 1c

/// Opus stereo -> mono at the keyframe at 5000: the new session reports 44.1 kHz AAC.
fn change() -> PipeRig {
    let t = PipeRig::new(PipeRigOptions {
        aac: new_asc(),
        ..Default::default()
    });
    t.feed_to(5000);
    t.change_audio(1);
    t.feed_to(9500);
    t
}

fn no_aac_change_log(t: &PipeRig) -> bool {
    !t.logs.borrow().iter().any(|l| {
        l["msg"]
            .as_str()
            .unwrap()
            .starts_with("transcoder AAC configuration changed")
    })
}

/// transcode-audio-config.test.ts:79
#[test]
fn _1b_exactly_one_discontinuity_on_every_rendition_the_session_of_the_discontinuity_start_does_not_ask_for_another_at_the_next_msn_no_gaps()
 {
    let t = change();
    assert_eq!(t.session_count(), 2);
    assert!(t.session(0).ended.get());
    assert_eq!(t.counters(), (0, 0));
    for r in t.outputs() {
        assert_eq!(disc(&r).len(), 1);
        assert_eq!(gaps(&r), Vec::<u64>::new());
        assert!(segments(&r).len() >= 4);
    }
    // the same msn everywhere
    let firsts: HashSet<Option<u64>> = t
        .outputs()
        .iter()
        .map(|r| disc(r).first().copied())
        .collect();
    assert_eq!(firsts.len(), 1);
    assert!(no_aac_change_log(&t));
}

/// transcode-audio-config.test.ts:94
#[test]
fn _1b_a_session_that_starts_at_a_scheduler_start_which_is_a_discontinuity_already_a_source_video_change_asks_for_no_further_one_even_when_its_aac_configuration_differs()
 {
    let t = PipeRig::new(PipeRigOptions {
        aac: new_asc(),
        ..Default::default()
    });
    t.feed_to(5000);
    t.change_video("960x540");
    t.feed_to(10500);
    assert_eq!(t.session_count(), 2);
    match &t.session(1).opts.tracks[0] {
        MkvTrack::Video(v) => assert_eq!((v.width, v.height), (960, 540)),
        other => panic!("not a video track: {other:?}"),
    }
    for r in t.outputs() {
        assert_eq!(disc(&r).len(), 1, "one discontinuity");
    }
    assert!(no_aac_change_log(&t));
}

/// transcode-audio-config.test.ts:105
#[test]
fn _1c_the_segment_that_starts_at_the_discontinuity_has_an_init_with_the_new_asc_on_the_primary_and_on_every_follower_the_primary_releases_no_keyframe_before_the_new_sessions_configuration()
 {
    let t = change();
    for r in t.outputs() {
        let d = segments(&r).into_iter().find(|s| s.discontinuity).unwrap();
        assert!(r.segment_starts().iter().any(|e| e.msn == d.msn));
        assert_eq!(version_list(&r), [0, 1]);
        assert_eq!(inits_with(&r, &ASC_48K), [0]);
        assert_eq!(inits_with(&r, &ASC_44K), [1]);
        let starts = r.segment_starts();
        assert_eq!(
            starts.iter().find(|e| e.msn == d.msn).unwrap().init_version,
            1
        );
        assert!(
            starts
                .iter()
                .filter(|e| e.msn < d.msn)
                .all(|e| e.init_version == 0)
        );
    }
}
