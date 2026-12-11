//! Translation of `test/store-observer.test.ts` (Node engine v0.1.0): the store observer (V8) and `store.snapshot`: 14 `it`
//! cases, 14 Rust tests, no templated title. The Node cases that call `vi.useFakeTimers()` (retention timer) run on a paused
//! tokio clock (`start_paused`), and `vi.advanceTimersByTime(n)` is `advance(n)` here. The observer throwing (Node: `throw new
//! Error("boom")`) is the observer returning `Err("boom")`.

mod helpers;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use helpers::hls::*;
use helpers::in_local;
use helpers::media::hls;
use neolab_media_engine::config::HlsConfig;
use neolab_media_engine::hls::store::{HlsStore, StoreChange, StoreObserver, StoreOptions};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::pipeline::InitInfo;
use neolab_media_engine::media::rendition::{PipelineOutput, RenditionRole};

/// `CFG = { ...HLS, maxSegmentDurationSec: 1, retentionMs: 50 }`: 1 s target duration: the window keeps >= 3 s, so a 4th
/// complete 1 s segment evicts the first.
fn cfg() -> HlsConfig {
    HlsConfig {
        max_segment_duration_sec: 1,
        window_sec: 3,
        retention_ms: 50,
        ..hls()
    }
}

#[derive(Clone, Debug)]
struct Call {
    cid: String,
    sid: String,
    ver: u64,
    change: StoreChange,
}

#[derive(Default)]
struct Obs {
    calls: RefCell<Vec<Call>>,
    removed: RefCell<Vec<(String, String)>>,
    /// "change" / "removed" interleaving
    order: RefCell<Vec<String>>,
}

impl StoreObserver for Obs {
    fn change(&self, cid: &str, sid: &str, ver: u64, change: &StoreChange) -> Result<(), String> {
        self.calls.borrow_mut().push(Call {
            cid: cid.into(),
            sid: sid.into(),
            ver,
            change: change.clone(),
        });
        self.order.borrow_mut().push(change.type_name().to_string());
        Ok(())
    }
    fn removed(&self, cid: &str, sid: &str) -> Result<(), String> {
        self.removed.borrow_mut().push((cid.into(), sid.into()));
        self.order.borrow_mut().push("removed".into());
        Ok(())
    }
}

struct Setup {
    store: HlsStore,
    obs: Rc<Obs>,
    p: Producer,
}

impl Setup {
    fn calls(&self) -> Vec<Call> {
        self.obs.calls.borrow().clone()
    }
}

fn setup() -> Setup {
    let store = HlsStore::new(StoreOptions {
        hls: cfg(),
        logger: Some(create_logger(Some(Rc::new(|_: &str| {})), None, None)),
        mono: None,
    });
    let obs = Rc::new(Obs::default());
    store.set_observer(obs.clone()).unwrap();
    let p = Producer::new(store.output(CID, SID));
    Setup { store, obs, p }
}

fn types(calls: &[Call]) -> Vec<&'static str> {
    calls.iter().map(|c| c.change.type_name()).collect()
}

fn contiguous(calls: &[Call]) -> bool {
    calls.iter().enumerate().all(|(i, c)| c.ver == i as u64 + 1)
}

/// init 0, segments 0 and 1 (2 parts each, 1 s), segment 1 complete, segment 2 not started.
fn two_segments(p: &Producer) {
    p.init(0);
    p.segment_start(0, SegOpts::default());
    p.complete_with(
        0,
        2,
        CompleteOpts {
            last: true,
            ..Default::default()
        },
    );
    p.segment_start(1, SegOpts::default());
    p.hint(1, 0);
    p.complete_with(
        1,
        2,
        CompleteOpts {
            last: true,
            ..Default::default()
        },
    );
}

/// `vi.advanceTimersByTime(ms)` on the paused tokio clock.
async fn advance(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms)).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

fn info(version: u32) -> InitInfo {
    InitInfo {
        codecs: "avc1.64001f,mp4a.40.2".into(),
        width: 640 + version,
        height: 360,
        channels: 2,
        sample_rate: 48000,
    }
}

fn end(p: &Producer) {
    p.out.end();
}

// ---------------------------------------------------------------- V8: store observer

/// `setObserver is allowed once` (store-observer.test.ts:51)
#[tokio::test]
async fn set_observer_is_allowed_once() {
    in_local(async {
        let s = setup();
        let e = s.store.set_observer(Rc::new(Obs::default())).unwrap_err();
        assert!(e.contains("already set"));
    })
    .await;
}

/// `call sequence and ver (+1 per change, contiguous) for a basic stream` (store-observer.test.ts:56)
#[tokio::test]
async fn call_sequence_and_ver_1_per_change_contiguous_for_a_basic_stream() {
    in_local(async {
        let s = setup();
        let p = &s.p;
        p.init(0);
        assert!(s.calls().is_empty()); // held back until the connection is visible
        p.segment_start(
            0,
            SegOpts {
                pdt: Some(5000),
                ..Default::default()
            },
        );
        p.part(0, 0);
        p.hint(0, 1);
        p.part(0, 1);
        p.segment_end_fr(0, 1.0, 29.97);
        let calls = s.calls();
        assert_eq!(
            types(&calls),
            ["init", "segmentStart", "part", "hint", "part", "segmentEnd"]
        );
        assert!(contiguous(&calls));
        assert!(calls.iter().all(|c| c.cid == CID && c.sid == SID));
        assert_eq!(
            calls[0].change,
            StoreChange::Init {
                rendition: "0".into(),
                version: 0,
                info: info(0)
            }
        );
        assert_eq!(
            calls[1].change,
            StoreChange::SegmentStart {
                rendition: "0".into(),
                msn: 0,
                init_version: 0,
                discontinuity: false,
                program_date_time: 5000
            }
        );
        assert_eq!(
            calls[2].change,
            StoreChange::Part {
                rendition: "0".into(),
                msn: 0,
                index: 0,
                duration_sec: 0.5,
                independent: true,
                bytes: 8,
                gap: false
            }
        );
        assert_eq!(
            calls[3].change,
            StoreChange::Hint {
                rendition: "0".into(),
                msn: 0,
                index: 1
            }
        );
        match &calls[4].change {
            StoreChange::Part {
                index: 1,
                independent: false,
                ..
            } => {}
            c => panic!("{c:?}"),
        }
        // 2 parts x 8 bytes in 1 s
        assert_eq!(
            calls[5].change,
            StoreChange::SegmentEnd {
                rendition: "0".into(),
                msn: 0,
                duration_sec: 1.0,
                bitrate: 128.0,
                frame_rate: 29.97,
                media_sequence: 0,
                discontinuity_sequence: 0,
                gap: false
            }
        );
    })
    .await;
}

/// `bitrate is 0 for a zero-duration segment; a part for an unknown segment is not a change` (store-observer.test.ts:77)
#[tokio::test]
async fn bitrate_is_0_for_a_zero_duration_segment_a_part_for_an_unknown_segment_is_not_a_change() {
    in_local(async {
        let s = setup();
        let p = &s.p;
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part_with(
            0,
            0,
            PartOpts {
                duration_sec: Some(0.0),
                ..Default::default()
            },
        );
        p.part(9, 0); // not in the window
        p.segment_end(0, 0.0);
        p.segment_end(9, 1.0); // not in the window
        let calls = s.calls();
        assert_eq!(
            types(&calls),
            ["init", "segmentStart", "part", "segmentEnd"]
        );
        assert!(contiguous(&calls));
        match &calls[3].change {
            StoreChange::SegmentEnd {
                duration_sec,
                bitrate,
                ..
            } => {
                assert_eq!((*duration_sec, *bitrate), (0.0, 0.0));
            }
            c => panic!("{c:?}"),
        }
    })
    .await;
}

/// `eviction: segmentEnd carries the window after the eviction; a codec change gives init + discontinuity segmentStart` (store-observer.test.ts:90)
#[tokio::test]
async fn eviction_segment_end_carries_the_window_after_the_eviction_a_codec_change_gives_init_discontinuity_segment_start()
 {
    in_local(async {
        let s = setup();
        let p = &s.p;
        two_segments(p);
        // codec change before segment 2: new init, discontinuity segment on the new init version
        p.init(1);
        p.segment_start(
            2,
            SegOpts {
                init_version: Some(1),
                discontinuity: Some(true),
                pdt: None,
            },
        );
        p.hint(2, 0);
        let next = SegOpts {
            init_version: Some(1),
            ..Default::default()
        };
        p.complete_with(
            2,
            2,
            CompleteOpts {
                next,
                ..Default::default()
            },
        );
        p.complete_with(
            3,
            2,
            CompleteOpts {
                next,
                ..Default::default()
            },
        );
        p.complete_with(
            4,
            2,
            CompleteOpts {
                next,
                ..Default::default()
            },
        );
        p.complete_with(
            5,
            2,
            CompleteOpts {
                last: true,
                next,
                ..Default::default()
            },
        );
        let calls = s.calls();
        assert!(contiguous(&calls));

        let ends: Vec<&StoreChange> = calls
            .iter()
            .map(|c| &c.change)
            .filter(|c| matches!(c, StoreChange::SegmentEnd { .. }))
            .collect();
        let field = |f: fn(&StoreChange) -> u64| ends.iter().map(|e| f(e)).collect::<Vec<_>>();
        assert_eq!(
            field(|e| if let StoreChange::SegmentEnd { msn, .. } = e {
                *msn
            } else {
                0
            }),
            [0, 1, 2, 3, 4, 5]
        );
        // 3 complete 1 s segments are kept: nothing evicted at msn 0..2, msn 0 at 3, msn 1 at 4, msn 2 (discontinuity) at 5
        assert_eq!(
            field(
                |e| if let StoreChange::SegmentEnd { media_sequence, .. } = e {
                    *media_sequence
                } else {
                    0
                }
            ),
            [0, 0, 0, 1, 2, 3]
        );
        assert_eq!(
            field(|e| {
                if let StoreChange::SegmentEnd {
                    discontinuity_sequence,
                    ..
                } = e
                {
                    *discontinuity_sequence
                } else {
                    0
                }
            }),
            [0, 0, 0, 0, 0, 1]
        );

        let i1 = calls
            .iter()
            .position(|c| matches!(&c.change, StoreChange::Init { version: 1, .. }))
            .unwrap();
        match &calls[i1].change {
            StoreChange::Init { info, .. } => {
                assert_eq!(
                    (info.codecs.as_str(), info.width, info.height),
                    ("avc1.64001f,mp4a.40.2", 641, 360)
                );
            }
            c => panic!("{c:?}"),
        }
        assert_eq!(
            calls[i1 + 1].change,
            StoreChange::SegmentStart {
                rendition: "0".into(),
                msn: 2,
                init_version: 1,
                discontinuity: true,
                program_date_time: utc_2026_01_01(4)
            }
        );

        // the final state agrees with the last reported window
        let v = s.store.get(CID).unwrap().primary().view();
        assert_eq!((v.media_sequence, v.discontinuity_sequence), (3, 1));
    })
    .await;
}

/// `end() reports segmentEnd for the open segment, then ended; hint is cleared` (store-observer.test.ts:117)
#[tokio::test]
async fn end_reports_segment_end_for_the_open_segment_then_ended_hint_is_cleared() {
    in_local(async {
        let s = setup();
        let p = &s.p;
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        p.hint(0, 1);
        p.part(0, 1);
        p.hint(0, 2);
        p.part_with(
            0,
            2,
            PartOpts {
                duration_sec: Some(0.25),
                ..Default::default()
            },
        );
        let before = s.calls().len();
        end(p);
        end(p); // idempotent
        let calls = s.calls();
        let tail: Vec<StoreChange> = calls[before..].iter().map(|c| c.change.clone()).collect();
        assert_eq!(
            tail,
            vec![
                StoreChange::SegmentEnd {
                    rendition: "0".into(),
                    msn: 0,
                    duration_sec: 1.25,
                    bitrate: ((24.0f64 * 8.0) / 1.25).round(),
                    frame_rate: 0.0,
                    media_sequence: 0,
                    discontinuity_sequence: 0,
                    gap: false
                },
                StoreChange::Ended
            ]
        );
        assert!(contiguous(&calls));
        let snap = s.store.snapshot(CID).unwrap();
        assert!(snap.ended);
        assert_eq!(snap.ver, calls.len() as u64);
        assert_eq!(snap.renditions.len(), 1);
        assert!(snap.renditions[0].ended);
        assert_eq!(snap.renditions[0].view.hint, None);
    })
    .await;
}

/// `end() with an already complete last segment reports only ended` (store-observer.test.ts:138)
#[tokio::test]
async fn end_with_an_already_complete_last_segment_reports_only_ended() {
    in_local(async {
        let s = setup();
        two_segments(&s.p);
        let before = s.calls().len();
        end(&s.p);
        assert_eq!(types(&s.calls()[before..]), ["ended"]);
    })
    .await;
}

/// `removed(cid, streamId) after the retention time, without a ver change` (store-observer.test.ts:146)
#[tokio::test(start_paused = true)]
async fn removed_cid_stream_id_after_the_retention_time_without_a_ver_change() {
    in_local(async {
        let s = setup();
        two_segments(&s.p);
        end(&s.p);
        assert!(s.obs.removed.borrow().is_empty());
        let last = s.calls().last().unwrap().clone();
        advance(cfg().retention_ms - 1).await;
        assert!(s.obs.removed.borrow().is_empty());
        advance(1).await;
        assert_eq!(
            *s.obs.removed.borrow(),
            vec![(CID.to_string(), SID.to_string())]
        );
        assert_eq!(s.obs.order.borrow().last().unwrap(), "removed");
        let calls = s.calls();
        assert_eq!(calls.last().unwrap().ver, last.ver); // `calls.at(-1)` is still the same call
        assert_eq!(calls.last().unwrap().change, last.change);
        assert!(s.store.snapshot(CID).is_none());
        assert_eq!(s.store.size(), 0);
    })
    .await;
}

/// `a connection closed before its first segment produces no observer call at all` (store-observer.test.ts:163)
#[tokio::test(start_paused = true)]
async fn a_connection_closed_before_its_first_segment_produces_no_observer_call_at_all() {
    in_local(async {
        let s = setup();
        s.p.init(0); // init without a segment (held back)
        end(&s.p);
        s.store.output("never-started", "s2").end(); // nothing at all
        let q = Producer::new(s.store.output("c3", "s3"));
        q.init(0);
        end(&q);
        advance(10 * cfg().retention_ms).await;
        assert!(s.calls().is_empty());
        assert!(s.obs.removed.borrow().is_empty());
        assert_eq!(s.store.size(), 0);
    })
    .await;
}

/// `an init held back before the first segmentStart is reported before it, with its own ver` (store-observer.test.ts:178)
#[tokio::test]
async fn an_init_held_back_before_the_first_segment_start_is_reported_before_it_with_its_own_ver() {
    in_local(async {
        let s = setup();
        s.p.init(0);
        s.p.segment_start(0, SegOpts::default());
        let got: Vec<(u64, &str)> = s
            .calls()
            .iter()
            .map(|c| (c.ver, c.change.type_name()))
            .collect();
        assert_eq!(got, [(1, "init"), (2, "segmentStart")]);
    })
    .await;
}

/// `store.close() calls no observer (live and ended connections)` (store-observer.test.ts:185)
#[tokio::test(start_paused = true)]
async fn store_close_calls_no_observer_live_and_ended_connections() {
    in_local(async {
        let s = setup();
        two_segments(&s.p);
        let ended = Producer::new(s.store.output("c2", "s2"));
        two_segments(&ended);
        end(&ended);
        let n = s.calls().len();
        s.store.close();
        advance(10 * cfg().retention_ms).await;
        assert_eq!(s.calls().len(), n);
        assert!(s.obs.removed.borrow().is_empty());
    })
    .await;
}

/// `observer exceptions are caught and logged; the store keeps working` (store-observer.test.ts:199)
#[tokio::test]
async fn observer_exceptions_are_caught_and_logged_the_store_keeps_working() {
    in_local(async {
        struct Boom;
        impl StoreObserver for Boom {
            fn change(&self, _: &str, _: &str, _: u64, _: &StoreChange) -> Result<(), String> {
                Err("boom".into())
            }
            fn removed(&self, _: &str, _: &str) -> Result<(), String> {
                Err("boom-removed".into())
            }
        }
        let lines: Rc<RefCell<Vec<String>>> = Rc::default();
        let l2 = lines.clone();
        let s2 = HlsStore::new(StoreOptions {
            hls: cfg(),
            logger: Some(create_logger(
                Some(Rc::new(move |l: &str| l2.borrow_mut().push(l.to_string()))),
                None,
                None,
            )),
            mono: None,
        });
        s2.set_observer(Rc::new(Boom)).unwrap();
        let q = Producer::new(s2.output(CID, SID));
        two_segments(&q);
        end(&q);
        assert_eq!(s2.get(CID).unwrap().primary().view().segments.len(), 2);
        assert!(
            lines
                .borrow()
                .iter()
                .any(|l| l.contains("store observer failed") && l.contains("boom"))
        );
    })
    .await;
}

// ---------------------------------------------------------------- V8: store.snapshot

/// `is undefined for an unknown or not yet visible connection` (store-observer.test.ts:219)
#[tokio::test]
async fn is_undefined_for_an_unknown_or_not_yet_visible_connection() {
    in_local(async {
        let s = setup();
        assert!(s.store.snapshot(CID).is_none());
        s.p.init(0);
        assert!(s.store.snapshot(CID).is_none());
        s.p.segment_start(0, SegOpts::default());
        assert!(s.store.snapshot(CID).is_some());
    })
    .await;
}

/// `matches the view and the last reported ver (parts, bitrate, hint, inits)` (store-observer.test.ts:228)
#[tokio::test]
async fn matches_the_view_and_the_last_reported_ver_parts_bitrate_hint_inits() {
    use neolab_media_engine::hls::store::{PartSnapshot, SegmentSnapshot};
    in_local(async {
        let s = setup();
        let p = &s.p;
        two_segments(p);
        p.init(1);
        p.segment_start(
            2,
            SegOpts {
                init_version: Some(1),
                discontinuity: Some(true),
                pdt: None,
            },
        );
        p.part(2, 0);
        p.hint(2, 1);
        let snap = s.store.snapshot(CID).unwrap();
        assert_eq!(snap.ver, s.calls().last().unwrap().ver);
        assert_eq!(snap.stream_id, SID);
        assert!(!snap.ended);
        let r0 = &snap.renditions[0];
        assert_eq!(r0.id, "0");
        assert_eq!(r0.role, RenditionRole::Source);
        let inits: Vec<(u32, InitInfo)> = r0
            .inits
            .iter()
            .map(|i| (i.version, i.info.clone()))
            .collect();
        assert_eq!(inits, vec![(0, info(0)), (1, info(1))]);
        let view = s.store.get(CID).unwrap().primary().view();
        assert_eq!(r0.view.target_duration, view.target_duration);
        assert_eq!(r0.view.part_target_sec, view.part_target_sec);
        assert_eq!(r0.view.media_sequence, view.media_sequence);
        assert_eq!(r0.view.discontinuity_sequence, view.discontinuity_sequence);
        assert_eq!(r0.view.hint, Some(Hint { msn: 2, index: 1 }));
        assert_eq!(
            r0.view.segments.iter().map(|s| s.msn).collect::<Vec<_>>(),
            view.segments.iter().map(|s| s.msn).collect::<Vec<_>>()
        );
        let part = |index: u32, independent: bool| PartSnapshot {
            index,
            duration_sec: 0.5,
            independent,
            bytes: 8,
            gap: false,
        };
        assert_eq!(
            r0.view.segments,
            vec![
                SegmentSnapshot {
                    msn: 0,
                    init_version: 0,
                    discontinuity: false,
                    program_date_time: utc_2026_01_01(0),
                    complete: true,
                    duration_sec: 1.0,
                    bitrate: Some(128.0),
                    frame_rate: Some(0.0),
                    parts: vec![part(0, true), part(1, false)],
                },
                SegmentSnapshot {
                    msn: 1,
                    init_version: 0,
                    discontinuity: false,
                    program_date_time: utc_2026_01_01(2),
                    complete: true,
                    duration_sec: 1.0,
                    bitrate: Some(128.0),
                    frame_rate: Some(0.0),
                    parts: vec![part(0, true), part(1, false)],
                },
                SegmentSnapshot {
                    msn: 2,
                    init_version: 1,
                    discontinuity: true,
                    program_date_time: utc_2026_01_01(4),
                    complete: false,
                    duration_sec: 0.0,
                    bitrate: None, // `"bitrate" in segment` is false
                    frame_rate: None,
                    parts: vec![part(0, true)],
                },
            ]
        );
    })
    .await;
}

/// `reflects the end: ended, no hint, all segments complete; a copy, not live state` (store-observer.test.ts:269)
#[tokio::test]
async fn reflects_the_end_ended_no_hint_all_segments_complete_a_copy_not_live_state() {
    in_local(async {
        let s = setup();
        let p = &s.p;
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        p.hint(0, 1);
        let early = s.store.snapshot(CID).unwrap();
        end(p);
        assert!(!early.ended);
        assert!(!early.renditions[0].view.segments[0].complete);
        let snap = s.store.snapshot(CID).unwrap();
        assert!(snap.ended);
        assert_eq!(snap.ver, s.calls().last().unwrap().ver);
        assert_eq!(snap.renditions.len(), 1);
        assert!(snap.renditions[0].ended);
        assert_eq!(snap.renditions[0].view.hint, None);
        let seg = &snap.renditions[0].view.segments[0];
        assert!(seg.complete);
        assert_eq!(seg.duration_sec, 0.5);
        assert_eq!(seg.bitrate, Some(128.0));
    })
    .await;
}
