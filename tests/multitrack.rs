//! Translation of `test/multitrack.test.ts` (Node engine v0.1.0): V4 (design P9 §6, D11, R3.19): E-RTMP multitrack through a
//! real RTMP connection into an in-process engine (RTMP server, pipeline, store, HTTP). Two H.264 encodes of one synthetic
//! source with the same forced keyframe times: track A 640x360 with B-frames, track B 320x180 without (given A's composition
//! delay so the keyframes have equal PTS), and track C 320x180 with shifted keyframes.
//!
//! The 12 Node cases are 15 functions: the two `for (const kind …)` loops (lines 156, 306) are one function per kind.
//! Case order and names follow the Node file; each function names its Node line.

mod helpers;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;

use bytes::Bytes;
use helpers::codec_vectors::{MtTrack, MultitrackKind, ex_video_multitrack};
use helpers::e2e::{Full, FullOptions, start_full, wait_accepted};
use helpers::harness::{STREAM_KEY, assert_match_object, date_now, run, wait_for};
use helpers::hls::{get, lines};
use helpers::media::hls;
use helpers::moof::parse_moof;
use helpers::multitrack::{
    ALIGNED_KEYS, EncodeOptions, Msg, Source, StreamOptions, VideoTrackOpts, build_stream,
    encode_args, encode_track, key_indexes, load_source,
};
use helpers::rtmp_client::RawRtmpClient;
use neolab_media_engine::hls::store::{StoreChange, StoreObserver};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::pipeline::{PipelineDeps, PipelineSink, create_media_pipeline};
use neolab_media_engine::media::rendition::{
    PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
};
use neolab_media_engine::metadata::messages::change_message;
use neolab_media_engine::rtmp::sink::{CloseReason, MediaSink, SinkControl};
use serde_json::{Value, json};

struct Fixtures {
    a: Source, // 640x360, -bf 2, 440 Hz stereo
    b: Source, // 320x180, -bf 0, 880 Hz mono, same keyframes as A
    c: Source, // 320x180, -bf 0, keyframes at 0, 1.48, 2.48, ...
    /// The composition delay of A (frames) that B gets as a constant composition offset.
    delay: i32,
}

/// `beforeAll`: the three encodes (once per test process).
fn fx() -> &'static Fixtures {
    static FX: OnceLock<Fixtures> = OnceLock::new();
    FX.get_or_init(|| {
        let dir = helpers::media::scratch_dir("mt");
        encode_track(
            &dir.join("A.flv"),
            &EncodeOptions {
                size: "640x360",
                bf: 2,
                keys: None,
                freq: 440,
                channels: 2,
            },
        );
        encode_track(
            &dir.join("B.flv"),
            &EncodeOptions {
                size: "320x180",
                bf: 0,
                keys: None,
                freq: 880,
                channels: 1,
            },
        );
        encode_track(
            &dir.join("C.flv"),
            &EncodeOptions {
                size: "320x180",
                bf: 0,
                keys: Some("0,1.48,2.48,3.48,4.48,5.48"),
                freq: 880,
                channels: 1,
            },
        );
        let a = load_source(&dir.join("A.flv"));
        let b = load_source(&dir.join("B.flv"));
        let c = load_source(&dir.join("C.flv"));
        let delay = a.frames[0].cts;
        Fixtures { a, b, c, delay }
    })
}

type Changes = Rc<RefCell<Vec<(u64, StoreChange)>>>;

struct ChangeRec(Changes);

impl StoreObserver for ChangeRec {
    fn change(&self, _c: &str, _s: &str, ver: u64, change: &StoreChange) -> Result<(), String> {
        self.0.borrow_mut().push((ver, change.clone()));
        Ok(())
    }
    fn removed(&self, _c: &str, _s: &str) -> Result<(), String> {
        Ok(())
    }
}

fn types(changes: &Changes) -> Vec<&'static str> {
    changes
        .borrow()
        .iter()
        .map(|(_, c)| c.type_name())
        .collect()
}

/// An engine whose store reports every change (the metadata stream's source).
async fn start(rtmp: Vec<(&'static str, u64)>) -> (Full, Changes) {
    let f = start_full(FullOptions {
        hls: vec![
            ("partTargetMs", 500),
            ("segmentTargetMs", 1000),
            ("windowSec", 516), // 3 x TD + 40 x TD, TD = 12 (default maxSegmentDurationSec)
        ],
        rtmp,
        ..Default::default()
    })
    .await;
    let changes: Changes = Rc::default();
    f.store
        .set_observer(Rc::new(ChangeRec(Rc::clone(&changes))))
        .unwrap();
    (f, changes)
}

/// Publishes `msgs` as fast as the socket takes them; the connection stays open.
async fn publish(f: &Full, msgs: &[Msg]) -> RawRtmpClient {
    let c = RawRtmpClient::connect(f.rtmp_port).await.unwrap();
    c.handshake().await;
    c.start_publish(STREAM_KEY, "live");
    c.until(|| c.on_status().is_some(), "publish status", 10000)
        .await
        .unwrap();
    assert_eq!(
        c.on_status_code().as_deref(),
        Some("NetStream.Publish.Start")
    );
    for m in msgs {
        c.send_message(
            if m.kind == 9 { 7 } else { 6 },
            m.kind,
            1,
            i64::from(m.ts),
            &m.body,
        );
    }
    c
}

fn path(cid: &str, rid: &str, file: &str) -> String {
    format!(
        "/live/{cid}/{}{file}",
        if rid == "0" {
            String::new()
        } else {
            format!("r{rid}/")
        }
    )
}

async fn playlist(f: &Full, cid: &str, rid: &str) -> String {
    get(&f.base, &path(cid, rid, "llhls.m3u8")).await.text()
}

fn extinfs(t: &str) -> usize {
    lines(t)
        .iter()
        .filter(|l| l.starts_with("#EXTINF:"))
        .count()
}

async fn wait_segments(f: &Full, cid: &str, rid: &str, n: usize) -> String {
    let start = std::time::Instant::now();
    let mut text = String::new();
    while start.elapsed().as_millis() < 20000 {
        let r = get(&f.base, &path(cid, rid, "llhls.m3u8")).await;
        text = r.text();
        if r.status == 200 && extinfs(&text) >= n {
            return text;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    panic!("rendition {rid}: fewer than {n} segments:\n{text}");
}

struct SegInfo {
    start_dts: i64,
    start_pts: i64,
    video: usize,
    audio: Vec<Vec<u8>>,
}

/// The first video sample's DTS / PTS and the audio samples of a segment (moof + mdat pairs).
async fn read_segment(f: &Full, cid: &str, rid: &str, msn: usize) -> SegInfo {
    let r = get(&f.base, &path(cid, rid, &format!("seg-{msn}.m4s"))).await;
    assert_eq!(r.status, 200, "rendition {rid} seg {msn}");
    let buf = r.body;
    let mut info = SegInfo {
        start_dts: -1,
        start_pts: -1,
        video: 0,
        audio: Vec::new(),
    };
    let mut p = 0usize;
    while p + 8 <= buf.len() {
        let size = u32::from_be_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]) as usize;
        if &buf[p + 4..p + 8] == b"moof" {
            let trafs = parse_moof(&buf[p..]);
            let mut off = p + size + 8; // mdat payload
            for t in &trafs {
                for s in &t.samples {
                    if t.track_id == 1 {
                        if info.start_dts < 0 {
                            info.start_dts = t.base_dts;
                            info.start_pts = t.base_dts + i64::from(s.cts.unwrap_or(0));
                        }
                        info.video += 1;
                    } else {
                        info.audio.push(buf[off..off + s.size as usize].to_vec());
                    }
                    off += s.size as usize;
                }
            }
        }
        p += size;
    }
    info
}

fn pdt(t: &str) -> Vec<String> {
    lines(t)
        .into_iter()
        .filter(|l| l.starts_with("#EXT-X-PROGRAM-DATE-TIME:"))
        .collect()
}

fn logs_of(f: &Full, msg: &str) -> Vec<Value> {
    f.logs_of(msg)
}

const SEGMENTS: usize = 5; // 6 s with a keyframe each second: msn 0..4 are complete while the stream is open

/// Asserts renditions "0" and each of `others` carry the same segments: same msn, start PTS and PROGRAM-DATE-TIME.
async fn expect_aligned(f: &Full, cid: &str, others: &[&str], grid: bool) {
    let delay = fx().delay;
    let first = |t: &str| {
        lines(t)
            .into_iter()
            .find(|l| l.starts_with("#EXT-X-MEDIA-SEQUENCE:"))
    };
    let p0 = wait_segments(f, cid, "0", SEGMENTS).await;
    for rid in others {
        let pr = wait_segments(f, cid, rid, SEGMENTS).await;
        assert_eq!(first(&pr), first(&p0), "rendition {rid}");
        assert_eq!(pdt(&pr), pdt(&p0), "rendition {rid} PROGRAM-DATE-TIME");
        for msn in 0..SEGMENTS {
            let s0 = read_segment(f, cid, "0", msn).await;
            let sr = read_segment(f, cid, rid, msn).await;
            assert_eq!(
                sr.start_pts, s0.start_pts,
                "rendition {rid} segment {msn} start PTS"
            );
            assert_eq!(sr.video, s0.video, "rendition {rid} segment {msn} frames");
            if grid {
                assert_eq!(
                    sr.start_pts % 3600,
                    i64::from(delay * 90) % 3600,
                    "start PTS is on the 25 fps grid (40 ms = 3600 ticks) after the composition delay"
                );
            }
        }
    }
}

fn opts<'a>(
    kind: MultitrackKind,
    video: Vec<VideoTrackOpts<'a>>,
    audio: Vec<(u8, &'a Source)>,
) -> StreamOptions<'a> {
    StreamOptions::new(kind, video, audio)
}

async fn finish(f: Full, client: Option<RawRtmpClient>) {
    if let Some(c) = client {
        c.destroy();
    }
    f.stop().await;
}

// ---------------------------------------------------------------- V4: two tracks (A with B-frames, B without)

/// multitrack.test.ts:156-157 (the `for (const kind of kinds)` loop).
async fn two_tracks(kind: MultitrackKind) {
    let fx = fx();
    let (f, changes) = start(vec![]).await;
    let o = opts(
        kind,
        vec![
            VideoTrackOpts::new(0, &fx.a),
            VideoTrackOpts::new(1, &fx.b).cts(fx.delay),
        ],
        vec![(0, &fx.a), (1, &fx.b)],
    );
    let client = publish(&f, &build_stream(&o)).await;
    let cid = wait_accepted(&f, 1).await[0].clone();

    expect_aligned(&f, &cid, &["1"], true).await;
    assert_eq!(f.closed_logs().len(), 0);

    // the renditions
    let snap = f.store.snapshot(&cid).unwrap();
    let got: Vec<(String, &str, Option<u32>)> = snap
        .renditions
        .iter()
        .map(|r| (r.id.clone(), r.role.as_str(), r.track))
        .collect();
    assert_eq!(
        got,
        vec![
            ("0".to_string(), "source", None),
            ("1".to_string(), "track", Some(1))
        ]
    );
    let added: Vec<StoreChange> = changes
        .borrow()
        .iter()
        .map(|(_, c)| c.clone())
        .filter(|c| c.type_name() == "rendition_added")
        .collect();
    assert_eq!(added.len(), 1);
    match &added[0] {
        StoreChange::RenditionAdded {
            rendition,
            role,
            track,
            ..
        } => {
            assert_eq!(
                (rendition.as_str(), role.as_str(), *track),
                ("1", "track", Some(1))
            );
        }
        _ => unreachable!(),
    }

    // both playlists and the master playlist are served; each rendition has its own resolution
    assert_eq!(
        get(&f.base, &path(&cid, "0", "llhls.m3u8")).await.status,
        200
    );
    assert_eq!(
        get(&f.base, &path(&cid, "1", "llhls.m3u8")).await.status,
        200
    );
    let master = get(&f.base, &format!("/live/{cid}/master.m3u8")).await;
    assert_eq!(master.status, 200);
    let variants = lines(&master.text());
    assert_eq!(
        variants
            .iter()
            .filter(|l| l.starts_with("#EXT-X-STREAM-INF:"))
            .count(),
        2
    );
    assert!(master.text().contains("RESOLUTION=640x360"));
    assert!(master.text().contains("RESOLUTION=320x180"));
    assert!(variants.contains(&"llhls.m3u8".to_string()));
    assert!(variants.contains(&"r1/llhls.m3u8".to_string()));

    // audio: the output (both renditions) is track 0's AAC; track 1 (mono, 880 Hz) is ignored and never reconfigures the init
    let a0: std::collections::HashSet<Vec<u8>> = fx.a.aac.iter().map(|x| x.data.to_vec()).collect();
    let a1: std::collections::HashSet<Vec<u8>> = fx.b.aac.iter().map(|x| x.data.to_vec()).collect();
    for rid in ["0", "1"] {
        let mut n = 0;
        for msn in 0..SEGMENTS {
            for s in read_segment(&f, &cid, rid, msn).await.audio {
                assert!(
                    a0.contains(&s),
                    "rendition {rid} segment {msn}: audio sample of track 0"
                );
                assert!(!a1.contains(&s));
                n += 1;
            }
        }
        assert!(n > 100);
    }
    let inits: Vec<StoreChange> = changes
        .borrow()
        .iter()
        .map(|(_, c)| c.clone())
        .filter(|c| c.type_name() == "init")
        .collect();
    assert!(inits.len() >= 2);
    for i in &inits {
        match i {
            StoreChange::Init { info, .. } => {
                assert_eq!((info.channels, info.sample_rate), (2, 48000));
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(logs_of(&f, "track_removed"), Vec::<Value>::new());

    // end of the connection: both renditions complete and end
    client.destroy();
    wait_for(|| f.closed_logs().first().cloned(), 10000, "close").await;
    for rid in ["0", "1"] {
        let t = wait_segments(&f, &cid, rid, SEGMENTS + 1).await;
        assert!(t.contains("#EXT-X-ENDLIST"), "rendition {rid}");
    }
    assert!(!types(&changes).contains(&"rendition_removed")); // the end of the connection is not a removal
    f.stop().await;
}

#[test]
fn v4_two_tracks_one_renditions_0_and_1_role_track_track_1_equal_msn_and_segment_start_pts_both_playlists_and_master_served_audio_only_from_track_0()
 {
    tokio_test(60_000, two_tracks(MultitrackKind::One));
}

#[test]
fn v4_two_tracks_many_renditions_0_and_1_role_track_track_1_equal_msn_and_segment_start_pts_both_playlists_and_master_served_audio_only_from_track_0()
 {
    tokio_test(60_000, two_tracks(MultitrackKind::Many));
}

#[test]
fn v4_two_tracks_manycodecs_renditions_0_and_1_role_track_track_1_equal_msn_and_segment_start_pts_both_playlists_and_master_served_audio_only_from_track_0()
 {
    tokio_test(60_000, two_tracks(MultitrackKind::ManyCodecs));
}

fn tokio_test<F: std::future::Future<Output = ()>>(timeout_ms: u64, f: F) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run(timeout_ms, f));
}

/// multitrack.test.ts:217
#[test]
fn a_secondary_track_sent_before_the_primarys_frame_of_the_same_timestamp_is_held_until_the_primary_reaches_it_aligned_not_removed()
 {
    tokio_test(60_000, async {
        let fx = fx();
        let (f, _changes) = start(vec![]).await;
        let mut o = opts(
            MultitrackKind::One,
            vec![
                VideoTrackOpts::new(0, &fx.a),
                VideoTrackOpts::new(1, &fx.b).cts(fx.delay),
            ],
            vec![(0, &fx.a)],
        );
        o.second_first = true;
        let client = publish(&f, &build_stream(&o)).await;
        let cid = wait_accepted(&f, 1).await[0].clone();
        expect_aligned(&f, &cid, &["1"], true).await;
        assert_eq!(logs_of(&f, "track_removed"), Vec::<Value>::new());
        finish(f, Some(client)).await;
    });
}

/// multitrack.test.ts:225
#[test]
fn the_b_frame_encode_as_a_secondary_track_is_not_removed_the_rule_is_a_decreasing_dts_not_a_decreasing_pts()
 {
    tokio_test(90_000, async {
        let fx = fx();
        for kind in [MultitrackKind::One, MultitrackKind::Many] {
            let (f, changes) = start(vec![]).await;
            // track 0: the encode without B-frames (with A's composition delay), track 1: the encode with B-frames
            let client = publish(
                &f,
                &build_stream(&opts(
                    kind,
                    vec![
                        VideoTrackOpts::new(0, &fx.b).cts(fx.delay),
                        VideoTrackOpts::new(1, &fx.a),
                    ],
                    vec![(0, &fx.b)],
                )),
            )
            .await;
            let cid = wait_accepted(&f, 1).await[0].clone();
            expect_aligned(&f, &cid, &["1"], true).await;
            // the secondary's samples really have a decreasing PTS (B-frames): composition offsets in its parts
            let fr = &fx.a.frames;
            assert!(fr.iter().enumerate().any(|(i, x)| i > 0
                && x.dts + i64::from(x.cts) < fr[i - 1].dts + i64::from(fr[i - 1].cts)));
            assert_eq!(logs_of(&f, "track_removed"), Vec::<Value>::new());
            assert!(!types(&changes).contains(&"rendition_removed"));
            assert_eq!(f.closed_logs().len(), 0);
            finish(f, Some(client)).await;
        }
    });
}

/// multitrack.test.ts:244
#[test]
fn r3_14_timestamps_that_wrap_at_2_32_during_the_stream_the_secondary_unwraps_on_its_own_and_stays_aligned()
 {
    tokio_test(60_000, async {
        let fx = fx();
        let (f, _changes) = start(vec![]).await;
        let mut o = opts(
            MultitrackKind::One,
            vec![
                VideoTrackOpts::new(0, &fx.a),
                VideoTrackOpts::new(1, &fx.b).cts(fx.delay),
            ],
            vec![(0, &fx.a)],
        );
        o.ts_base = (1u64 << 32) - 2000;
        let client = publish(&f, &build_stream(&o)).await;
        let cid = wait_accepted(&f, 1).await[0].clone();
        expect_aligned(&f, &cid, &["1"], false).await;
        assert_eq!(logs_of(&f, "track_removed"), Vec::<Value>::new());
        finish(f, Some(client)).await;
    });
}

/// multitrack.test.ts:252
#[test]
fn a_decreasing_dts_on_the_secondary_track_removes_that_rendition_track_removed_decreasing_dts_the_stream_and_the_primary_continue()
 {
    tokio_test(60_000, async {
        let fx = fx();
        let (f, changes) = start(vec![]).await;
        // frame 60 of track 1 is stamped 100 ms early: its DTS is lower than the previous frame's
        let client = publish(
            &f,
            &build_stream(&opts(
                MultitrackKind::One,
                vec![
                    VideoTrackOpts::new(0, &fx.a),
                    VideoTrackOpts::new(1, &fx.b)
                        .cts(fx.delay)
                        .ts_override(60, 60 * 40 - 100),
                ],
                vec![(0, &fx.a)],
            )),
        )
        .await;
        let cid = wait_accepted(&f, 1).await[0].clone();
        wait_for(
            || logs_of(&f, "track_removed").first().cloned(),
            20000,
            "track_removed",
        )
        .await;
        assert_match_object(
            &logs_of(&f, "track_removed")[0],
            json!({ "level": "warn", "track": 1, "reason": "decreasing_dts" }),
        );
        wait_segments(&f, &cid, "0", SEGMENTS).await;
        assert!(changes.borrow().iter().any(|(_, c)| matches!(
            c,
            StoreChange::RenditionRemoved { rendition } if rendition == "1"
        )));
        assert!(playlist(&f, &cid, "1").await.contains("#EXT-X-ENDLIST"));
        assert!(!playlist(&f, &cid, "0").await.contains("#EXT-X-ENDLIST"));
        assert_eq!(f.closed_logs().len(), 0);
        finish(f, Some(client)).await;
    });
}

// ---------------------------------------------------------------- V4: a third track with shifted keyframes

/// multitrack.test.ts:268
#[test]
fn is_removed_at_its_first_misaligned_segment_rendition_removed_its_playlist_ends_track_removed_warn_track_2_tracks_0_and_1_and_the_stream_continue()
 {
    tokio_test(60_000, async {
        let fx = fx();
        let (f, changes) = start(vec![]).await;
        let client = publish(
            &f,
            &build_stream(&opts(
                MultitrackKind::One,
                vec![
                    VideoTrackOpts::new(0, &fx.a),
                    VideoTrackOpts::new(1, &fx.b).cts(fx.delay),
                    VideoTrackOpts::new(2, &fx.c).cts(fx.delay),
                ],
                vec![(0, &fx.a), (1, &fx.b)],
            )),
        )
        .await;
        let cid = wait_accepted(&f, 1).await[0].clone();

        wait_for(
            || logs_of(&f, "track_removed").first().cloned(),
            20000,
            "track_removed",
        )
        .await;
        let removed = logs_of(&f, "track_removed");
        assert_eq!(removed.len(), 1);
        assert_match_object(
            &removed[0],
            json!({ "level": "warn", "track": 2, "reason": "not_keyframe" }),
        );

        // the metadata stream: rendition 2 was added, then removed; rendition 1 was not
        let msgs: Vec<Value> = changes
            .borrow()
            .iter()
            .map(|(ver, c)| change_message(&cid, *ver, c))
            .collect();
        let removed_msgs: Vec<&Value> = msgs
            .iter()
            .filter(|m| m["type"] == "rendition_removed")
            .collect();
        assert_eq!(removed_msgs.len(), 1);
        let m = removed_msgs[0].as_object().unwrap();
        let mut keys: Vec<&String> = m.keys().collect();
        keys.sort();
        assert_eq!(keys, ["connectionId", "rendition", "type", "ver"]);
        assert!(m["ver"].is_number());
        assert_eq!(
            (
                m["type"].as_str(),
                m["connectionId"].as_str(),
                m["rendition"].as_str()
            ),
            (Some("rendition_removed"), Some(cid.as_str()), Some("2"))
        );
        let added: Vec<(Value, Value, Value)> = msgs
            .iter()
            .filter(|m| m["type"] == "rendition_added")
            .map(|m| {
                (
                    m["rendition"].clone(),
                    m["role"].clone(),
                    m["track"].clone(),
                )
            })
            .collect();
        assert_eq!(
            added,
            vec![
                (json!("1"), json!("track"), json!(1)),
                (json!("2"), json!("track"), json!(2))
            ]
        );
        let pos = |ty: &str, r: &str| -> Option<usize> {
            msgs.iter()
                .position(|m| m["type"] == ty && m["rendition"] == r)
        };
        assert!(pos("rendition_added", "2").unwrap() < pos("rendition_removed", "2").unwrap());

        // its playlist ends (and stays readable); the master playlist lists the others only
        let p2 = get(&f.base, &path(&cid, "2", "llhls.m3u8")).await;
        assert_eq!(p2.status, 200);
        assert!(p2.text().contains("#EXT-X-ENDLIST"));
        let master = get(&f.base, &format!("/live/{cid}/master.m3u8")).await;
        assert!(!master.text().contains("r2/"));
        assert!(master.text().contains("r1/llhls.m3u8"));
        let snap = f.store.snapshot(&cid).unwrap();
        assert_eq!(
            snap.renditions
                .iter()
                .map(|r| (r.id.as_str(), r.removed, r.ended))
                .collect::<Vec<_>>(),
            vec![("0", false, false), ("1", false, false), ("2", true, true)]
        );

        // the stream continues: the primary and the remaining track go on with equal segments, no ENDLIST
        expect_aligned(&f, &cid, &["1"], true).await;
        assert!(!playlist(&f, &cid, "0").await.contains("#EXT-X-ENDLIST"));
        assert!(!playlist(&f, &cid, "1").await.contains("#EXT-X-ENDLIST"));
        assert_eq!(f.closed_logs().len(), 0);
        // C's first segment (its keyframe at 0 did align) completed before the misalignment was seen
        assert_eq!(extinfs(&p2.text()), 1);
        assert!(!p2.text().contains("EXTINF:0.00000")); // no zero-length segment of the outage the removal began in
        finish(f, Some(client)).await;
    });
}

// ---------------------------------------------------------------- V4: no track 0

/// multitrack.test.ts:306-307 (the `for (const kind of ["one", "many"])` loop).
async fn no_track_0(kind: MultitrackKind) {
    let fx = fx();
    let (f, changes) = start(vec![("startupTimeoutMs", 1500)]).await;
    let t0 = date_now();
    let client = publish(
        &f,
        &build_stream(&opts(
            kind,
            vec![VideoTrackOpts::new(1, &fx.b).cts(fx.delay)],
            vec![(0, &fx.a)],
        )),
    )
    .await;
    let closed = wait_for(
        || f.closed_logs().first().cloned(),
        20000,
        "connection closed",
    )
    .await;
    assert_match_object(&closed, json!({ "reason": "timeout", "detail": "startup" }));
    assert!(date_now() - t0 >= 1400);
    assert_eq!(logs_of(&f, "media_pipeline_fail"), Vec::<Value>::new());
    assert!(changes.borrow().is_empty()); // nothing was ever visible
    let cid = wait_accepted(&f, 1).await[0].clone();
    assert_eq!(
        get(&f.base, &format!("/live/{cid}/llhls.m3u8"))
            .await
            .status,
        404
    );
    assert_eq!(
        get(&f.base, &format!("/live/{cid}/r1/llhls.m3u8"))
            .await
            .status,
        404
    );
    finish(f, Some(client)).await;
}

#[test]
fn v4_no_track_0_one_only_track_1_is_sent_the_stream_never_becomes_ready_and_closes_with_reason_timeout_at_the_startup_timeout_not_protocol_error()
 {
    tokio_test(30_000, no_track_0(MultitrackKind::One));
}

#[test]
fn v4_no_track_0_many_only_track_1_is_sent_the_stream_never_becomes_ready_and_closes_with_reason_timeout_at_the_startup_timeout_not_protocol_error()
 {
    tokio_test(30_000, no_track_0(MultitrackKind::Many));
}

// ---------------------------------------------------------------- V4: pipeline

/// Pipeline-level behaviors without a network: the multitrack flag, a bare output, errors inside secondary tracks.
struct PlainOutput {
    parts: std::cell::Cell<usize>,
}

impl PipelineOutput for PlainOutput {
    fn init(&self, _v: u32, _b: Bytes, _i: neolab_media_engine::media::pipeline::InitInfo) {}
    fn segment_start(&self, _s: PipelineSegmentStart) {}
    fn part(&self, _p: PipelinePart) {
        self.parts.set(self.parts.get() + 1);
    }
    fn hint(&self, _h: neolab_media_engine::media::cutter::Hint) {}
    fn segment_end(&self, _e: PipelineSegmentEnd) {}
    fn end(&self) {}
}

struct Made {
    sink: PipelineSink,
    events: Rc<RefCell<Vec<String>>>,
    logs: Rc<RefCell<Vec<Value>>>,
    output: Rc<PlainOutput>,
}

fn make() -> Made {
    let events: Rc<RefCell<Vec<String>>> = Rc::default();
    let logs: Rc<RefCell<Vec<Value>>> = Rc::default();
    let output = Rc::new(PlainOutput {
        parts: Default::default(),
    });
    let ctl = {
        let (a, b, c) = (events.clone(), events.clone(), events.clone());
        SinkControl::new(
            move || a.borrow_mut().push("ready".to_string()),
            move |d| b.borrow_mut().push(format!("fail:{d}")),
            move |d| c.borrow_mut().push(format!("limit:{d}")),
        )
    };
    let logger = {
        let logs = logs.clone();
        create_logger(
            Some(Rc::new(move |l: &str| {
                logs.borrow_mut().push(serde_json::from_str(l).unwrap())
            })),
            None,
            None,
        )
    };
    let sink = create_media_pipeline(
        PipelineDeps {
            hls: hls(),
            logger,
            output: output.clone() as Rc<dyn PipelineOutput>,
            add_rendition: None,
            transcode: None,
            now: None,
            timestamp_tolerance_ms: None,
            timestamp_jump_ms: None,
        },
        ctl,
    );
    Made {
        sink,
        events,
        logs,
        output,
    }
}

fn feed_all(sink: &dyn MediaSink, msgs: &[Msg]) {
    for m in msgs {
        if m.kind == 9 {
            sink.on_video(m.ts, m.body.clone()).unwrap();
        } else {
            sink.on_audio(m.ts, m.body.clone()).unwrap();
        }
    }
}

fn track_removed(m: &Made) -> Vec<Value> {
    m.logs
        .borrow()
        .iter()
        .filter(|l| l["msg"] == "track_removed")
        .cloned()
        .collect()
}

/// multitrack.test.ts:340
#[test]
fn is_multitrack_is_set_by_a_multitrack_video_packet_only_the_hook_ladder_is_not_used_then() {
    let fx = fx();
    let legacy = make();
    assert!(!legacy.sink.is_multitrack());
    let single = make();
    let mut o = opts(
        MultitrackKind::One,
        vec![VideoTrackOpts::new(0, &fx.a)],
        vec![(0, &fx.a)],
    );
    o.frames = Some(30);
    feed_all(&single.sink, &build_stream(&o));
    assert!(single.sink.is_multitrack());
    assert_eq!(*single.events.borrow(), vec!["ready".to_string()]);
}

/// multitrack.test.ts:349
#[test]
fn without_a_rendition_factory_the_secondary_tracks_are_not_output_the_primary_publishes_nothing_fails()
 {
    let fx = fx();
    let m = make();
    feed_all(
        &m.sink,
        &build_stream(&opts(
            MultitrackKind::Many,
            vec![
                VideoTrackOpts::new(0, &fx.a),
                VideoTrackOpts::new(1, &fx.b).cts(fx.delay),
            ],
            vec![(0, &fx.a), (1, &fx.b)],
        )),
    );
    assert_eq!(*m.events.borrow(), vec!["ready".to_string()]);
    assert!(m.output.parts.get() > 0);
    m.sink.close(CloseReason::Unpublished);
    assert_eq!(track_removed(&m), Vec::<Value>::new());
}

/// multitrack.test.ts:358
#[test]
fn an_error_inside_a_secondary_tracks_packet_unsupported_codec_removes_that_track_only_an_error_in_track_0_fails_the_connection()
 {
    let fx = fx();
    let m = make();
    let mut o = opts(
        MultitrackKind::Many,
        vec![VideoTrackOpts::new(0, &fx.a)],
        vec![(0, &fx.a)],
    );
    o.frames = Some(40);
    feed_all(&m.sink, &build_stream(&o));
    let mut d0 = vec![0u8, 0, 0];
    d0.extend_from_slice(&fx.a.frames[0].nals);
    m.sink
        .on_video(
            2000,
            ex_video_multitrack(
                1,
                1,
                MultitrackKind::ManyCodecs,
                &[
                    MtTrack {
                        track_id: 0,
                        cc: "avc1".into(),
                        data: d0,
                    },
                    MtTrack {
                        track_id: 3,
                        cc: "vp09".into(),
                        data: vec![0; 8],
                    },
                ],
                None,
            ),
        )
        .unwrap();
    assert_eq!(*m.events.borrow(), vec!["ready".to_string()]);
    assert_match_object(
        &Value::Array(track_removed(&m)),
        json!([{ "level": "warn", "track": 3, "reason": "unsupported_video_codec" }]),
    );
    m.sink
        .on_video(
            2040,
            ex_video_multitrack(
                1,
                1,
                MultitrackKind::ManyCodecs,
                &[MtTrack {
                    track_id: 0,
                    cc: "vp09".into(),
                    data: vec![0; 8],
                }],
                None,
            ),
        )
        .unwrap();
    assert_eq!(
        *m.events.borrow(),
        vec![
            "ready".to_string(),
            "fail:unsupported_video_codec".to_string()
        ]
    );
}

/// multitrack.test.ts:369
#[test]
fn malformed_multitrack_structure_fails_the_connection_with_malformed_tag() {
    let m = make();
    let mut b = vec![0x80 | (1 << 4) | 6, 0x11];
    b.extend_from_slice(b"avc1");
    b.extend_from_slice(&[0, 0, 0, 9, 1]);
    m.sink.on_video(0, Bytes::from(b)).unwrap();
    assert_eq!(*m.events.borrow(), vec!["fail:malformed_tag".to_string()]);
}

// ---------------------------------------------------------------- V4: FFmpeg commands

/// multitrack.test.ts:377
#[test]
fn v4_ffmpeg_commands_are_the_ones_documented_in_the_test_aligned_keyframes_same_expression_for_a_and_b()
 {
    let fx = fx();
    assert!(
        encode_args(
            "x.flv",
            &EncodeOptions {
                size: "640x360",
                bf: 2,
                keys: None,
                freq: 440,
                channels: 2
            }
        )
        .contains(&ALIGNED_KEYS.to_string())
    );
    assert_eq!(key_indexes(&fx.a), vec![0, 25, 50, 75, 100, 125]);
    assert_eq!(key_indexes(&fx.b), key_indexes(&fx.a));
    assert_eq!(key_indexes(&fx.c), vec![0, 37, 62, 87, 112, 137]);
    assert!(fx.a.frames.iter().any(|f| f.cts > 0)); // B-frames
    assert!(fx.b.frames.iter().all(|f| f.cts == 0));
    assert_eq!(fx.delay, 2 * 40);
}
