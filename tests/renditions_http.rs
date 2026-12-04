//! Translation of `test/renditions-http.test.ts` (Node engine v0.1.0): renditions in the store and the engine's HTTP output
//! (P9 V6, D12, D13). 12 `it` cases, 12 Rust tests, no templated title. The real scheduler and a real delayed follower
//! (`helpers/renditions.rs`) produce the events, which are replayed into the store. Real time, as in Node.

mod helpers;

use std::fmt::Display;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::harness::{run, wait_until};
use helpers::hls::*;
use helpers::renditions::*;
use neolab_media_engine::hls::playlist::render_master;
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::rendition::{
    InitInfo, PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
    RenditionOutput, RenditionRole, RenditionSpec, as_pipeline_output,
};
use tokio::task::JoinHandle;

fn configs() -> &'static Configs {
    static C: OnceLock<Configs> = OnceLock::new();
    C.get_or_init(make_configs)
}

const PL: &str = "llhls.m3u8";

fn live(file: &str) -> String {
    format!("/live/{CID}/{file}")
}

fn r(id: impl Display, file: &str) -> String {
    format!("/live/{CID}/r{id}/{file}")
}

fn po(ro: &Rc<dyn RenditionOutput>) -> Rc<dyn PipelineOutput> {
    as_pipeline_output(Rc::clone(ro))
}

fn spec(role: RenditionRole, target: Option<u64>) -> RenditionSpec {
    RenditionSpec {
        role,
        track: None,
        target_bitrate: target,
    }
}

async fn held(f: &HlsFixture, path: &str) -> JoinHandle<Res> {
    let before = f.http.held_requests();
    let p = get_task(&f.base(), path, ReqInit::default());
    wait_until(
        || f.http.held_requests() == before + 1,
        2000,
        "request held",
    )
    .await;
    p
}

/// Per EXTINF: [msn, effective discontinuity number = EXT-X-DISCONTINUITY-SEQUENCE + discontinuity tags up to and including the segment's].
fn effective_discontinuities(text: &str) -> Vec<(u64, u64)> {
    let l = lines(text);
    let ms: u64 = l
        .iter()
        .find(|x| x.starts_with("#EXT-X-MEDIA-SEQUENCE:"))
        .unwrap()
        .split(':')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut disc: u64 = l
        .iter()
        .find(|x| x.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:"))
        .unwrap()
        .split(':')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut out = Vec::new();
    let mut msn = ms;
    for x in &l {
        if x == "#EXT-X-DISCONTINUITY" {
            disc += 1;
        }
        if x.starts_with("#EXTINF:") {
            out.push((msn, disc));
            msn += 1;
        }
    }
    out
}

fn tag_value(text: &str, tag: &str) -> String {
    lines(text)
        .into_iter()
        .find(|x| x.starts_with(&format!("{tag}:")))
        .unwrap()[tag.len() + 1..]
        .to_string()
}

fn no_end(n: &Node) -> Vec<Ev> {
    n.rec.events().into_iter().filter(|e| !e.is_end()).collect()
}

fn replay_all(out: &dyn PipelineOutput, events: &[Ev], info: &InitInfo) {
    replay(out, events, info, 0, events.len());
}

/// The primary's and a delayed follower's recorded events (the follower joins after frame index `join_index`).
fn two_rendition_run(
    count: usize,
    jumps: &[(usize, i64)],
    join_index: usize,
    outage: Option<(i64, Option<i64>)>,
) -> (Rig, Node) {
    let rig = Rig::new(configs().clone());
    let frames = make_frames(count, jumps);
    for j in jumps {
        if j.0 < join_index {
            rig.at_jump(frames[j.0].wall);
        }
    }
    rig.feed_primary(&frames[..join_index]);
    rig.run();
    for j in jumps {
        if j.0 >= join_index {
            rig.at_jump(frames[j.0].wall);
        }
    }
    let fol = rig.add_follower(300);
    if let Some((start, end)) = outage {
        let f1 = fol.r.clone();
        rig.at(start, move || f1.set_outage(true).unwrap());
        if let Some(end) = end {
            let f2 = fol.r.clone();
            rig.at(end, move || f2.set_outage(false).unwrap());
        }
    }
    rig.feed_primary(&frames[join_index..]);
    rig.feed(&fol, &frames);
    rig.run();
    rig.close();
    (rig, fol)
}

// ---------------------------------------------------------------- V6 HTTP: a second rendition created after a discontinuity

/// `has the primary's msn and a matching EXT-X-DISCONTINUITY-SEQUENCE (also after the window evicted the discontinuity)` (renditions-http.test.ts:68)
#[tokio::test]
async fn has_the_primary_s_msn_and_a_matching_ext_x_discontinuity_sequence_also_after_the_window_evicted_the_discontinuity()
 {
    run(60000, async {
        let fx = start_hls(&[]).await;
        let info = info_of(configs());
        // short: nothing evicted; the follower joins after the first discontinuity (msn 2), at msn 3
        let (rig, fol) = two_rendition_run(240, &[(100, 500), (175, 500)], 125, None);
        let out = fx.store.output(CID, SID);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, Some(800_000)));
        assert_eq!(ro.id(), "1");
        replay_all(&*out, &no_end(&rig.primary), &info);
        replay_all(&*po(&ro), &no_end(&fol), &info);
        let p = get(&fx.base(), &live(PL)).await.text();
        let f = get(&fx.base(), &r(1, PL)).await.text();
        assert_eq!(tag_value(&p, "#EXT-X-MEDIA-SEQUENCE"), "0");
        assert_eq!(tag_value(&p, "#EXT-X-DISCONTINUITY-SEQUENCE"), "0");
        assert_eq!(tag_value(&f, "#EXT-X-MEDIA-SEQUENCE"), "3");
        assert_eq!(tag_value(&f, "#EXT-X-DISCONTINUITY-SEQUENCE"), "1"); // discBefore of its first segment: msn 2 is a discontinuity
        let pe: std::collections::HashMap<u64, u64> =
            effective_discontinuities(&p).into_iter().collect();
        let fe = effective_discontinuities(&f);
        assert_eq!(fe.iter().map(|x| x.0).collect::<Vec<_>>(), [3, 4, 5]);
        for (msn, d) in &fe {
            assert_eq!(pe.get(msn), Some(d), "msn {msn}");
        }
        assert_eq!(fe.iter().map(|x| x.1).collect::<Vec<_>>(), [1, 2, 2]);
        fx.stop().await;
    })
    .await;
}

/// `long stream: both windows evict and end with the same MEDIA-SEQUENCE and DISCONTINUITY-SEQUENCE` (renditions-http.test.ts:91)
#[tokio::test]
async fn long_stream_both_windows_evict_and_end_with_the_same_media_sequence_and_discontinuity_sequence()
 {
    run(60000, async {
        let fx = start_hls(&[]).await;
        let info = info_of(configs());
        let (rig, fol) = two_rendition_run(700, &[(100, 500), (175, 500)], 125, None);
        let out = fx.store.output(CID, SID);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None));
        replay_all(&*out, &no_end(&rig.primary), &info);
        replay_all(&*po(&ro), &no_end(&fol), &info);
        let p = get(&fx.base(), &live(PL)).await.text();
        let f = get(&fx.base(), &r(1, PL)).await.text();
        assert!(
            tag_value(&p, "#EXT-X-MEDIA-SEQUENCE")
                .parse::<u64>()
                .unwrap()
                > 3
        ); // the first segments are gone
        assert_eq!(
            tag_value(&f, "#EXT-X-MEDIA-SEQUENCE"),
            tag_value(&p, "#EXT-X-MEDIA-SEQUENCE")
        );
        assert_eq!(
            tag_value(&f, "#EXT-X-DISCONTINUITY-SEQUENCE"),
            tag_value(&p, "#EXT-X-DISCONTINUITY-SEQUENCE")
        );
        assert_eq!(tag_value(&p, "#EXT-X-DISCONTINUITY-SEQUENCE"), "2");
        assert_eq!(effective_discontinuities(&f), effective_discontinuities(&p));
        fx.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V6 HTTP: gaps (D13)

struct GapRun {
    fx: HlsFixture,
    fol: Node,
    ro: Rc<dyn RenditionOutput>,
    first_gap: usize,
}

async fn gap_run(hls: &[(&'static str, u64)]) -> GapRun {
    let fx = start_hls(hls).await;
    let info = info_of(configs());
    let (rig, fol) = two_rendition_run(200, &[], 0, Some((2700, None)));
    let out = fx.store.output(CID, SID);
    let ro = out.add_rendition(spec(RenditionRole::Transcode, None));
    replay_all(&*out, &no_end(&rig.primary), &info);
    let events = fol.rec.events();
    let first_gap = events.iter().position(|e| e.is_gap_part()).unwrap();
    assert!(first_gap > 0);
    // up to and including the first gap part: in outage
    replay(&*po(&ro), &events, &info, 0, first_gap + 1);
    GapRun {
        fx,
        fol,
        ro,
        first_gap,
    }
}

/// `a gap part is EXT-X-PART ... GAP=YES and there is no preload hint while in outage` (renditions-http.test.ts:124)
#[tokio::test]
async fn a_gap_part_is_ext_x_part_gap_yes_and_there_is_no_preload_hint_while_in_outage() {
    run(60000, async {
        let g = gap_run(&[]).await;
        let mid = get(&g.fx.base(), &r(1, PL)).await.text();
        // /^#EXT-X-PART:DURATION=[0-9.]+,URI="part-1\.\d+\.m4s",GAP=YES$/m
        let re = |l: &str| {
            let Some(rest) = l.strip_prefix("#EXT-X-PART:DURATION=") else {
                return false;
            };
            let Some((dur, rest)) = rest.split_once(",URI=\"part-1.") else {
                return false;
            };
            let Some(idx) = rest.strip_suffix(".m4s\",GAP=YES") else {
                return false;
            };
            !dur.is_empty()
                && dur.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && !idx.is_empty()
                && idx.bytes().all(|b| b.is_ascii_digit())
        };
        assert!(mid.lines().any(re), "{mid}");
        assert!(!mid.contains("EXT-X-PRELOAD-HINT"));
        assert!(!mid.contains("ENDLIST"));
        // the follower sent hints before the outage, none after: the store invents none
        assert!(
            !g.fol.rec.events()[g.first_gap..]
                .iter()
                .any(|e| e.is_hint())
        );
        g.fx.stop().await;
    })
    .await;
}

/// `a segment with any gap part has #EXT-X-GAP right before its EXTINF; its segment and gap part URIs answer 404 no-store` (renditions-http.test.ts:134)
#[tokio::test]
async fn a_segment_with_any_gap_part_has_ext_x_gap_right_before_its_extinf_its_segment_and_gap_part_uris_answer_404_no_store()
 {
    run(60000, async {
        let g = gap_run(&[]).await;
        let (fx, fol, ro, first_gap) = (&g.fx, &g.fol, &g.ro, g.first_gap);
        let base = fx.base();
        replay(
            &*po(ro),
            &fol.rec.events(),
            &info_of(configs()),
            first_gap + 1,
            fol.rec.events().len(),
        );
        let text = get(&base, &r(1, PL)).await.text();
        let l = lines(&text);
        let extinf: Vec<usize> = l
            .iter()
            .enumerate()
            .filter(|(_, x)| x.starts_with("#EXTINF:"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(extinf.len(), 4);
        assert_eq!(
            extinf
                .iter()
                .map(|&i| l[i - 1] == "#EXT-X-GAP")
                .collect::<Vec<_>>(),
            [false, true, true, true]
        );
        // GAP tags occur nowhere else, and nowhere in the primary
        assert_eq!(l.iter().filter(|x| *x == "#EXT-X-GAP").count(), 3);
        assert!(!get(&base, &live(PL)).await.text().contains("GAP"));
        // gap segment: the segment URI after the last part line; segments 1..3 are gaps, 0 is media
        assert_eq!(get(&base, &r(1, "seg-0.m4s")).await.status, 200);
        for msn in [1, 2, 3] {
            let s = get(&base, &r(1, &format!("seg-{msn}.m4s"))).await;
            assert_eq!(s.status, 404, "seg-{msn}");
            assert_eq!(s.header("cache-control"), Some("no-store"));
        }
        // every gap part answers 404 no-store, every media part 200 (segment 1 has both)
        let (mut gaps, mut media) = (0, 0);
        for x in l.iter().filter(|y| y.starts_with("#EXT-X-PART:")) {
            let uri = x.split("URI=\"").nth(1).unwrap().split('"').next().unwrap();
            let res = get(&base, &r(1, uri)).await;
            if x.contains("GAP=YES") {
                gaps += 1;
                assert_eq!(res.status, 404, "{uri}");
                assert_eq!(res.header("cache-control"), Some("no-store"), "{uri}");
            } else {
                media += 1;
                assert_eq!(res.status, 200, "{uri}");
            }
        }
        assert!(gaps > 3);
        assert!(media > 4);
        // the init and the primary's media are unaffected
        assert_eq!(get(&base, &r(1, "init-0.mp4")).await.status, 200);
        assert_eq!(get(&base, &live("seg-1.m4s")).await.status, 200);
        fx.stop().await;
    })
    .await;
}

/// `a held request for a part that becomes a gap part gets 404 no-store at once; a held request for a media part is served` (renditions-http.test.ts:174)
#[tokio::test]
async fn a_held_request_for_a_part_that_becomes_a_gap_part_gets_404_no_store_at_once_a_held_request_for_a_media_part_is_served()
 {
    run(60000, async {
        let f = start_hls(&[("holdTimeoutMs", 20000)]).await;
        let out = f.store.output(CID, SID);
        Producer::new(out.clone()).up_to(1);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None));
        let p = Producer::new(po(&ro));
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        p.hint(0, 1);
        let a = held(&f, &r(1, "part-0.1.m4s")).await;
        let t0 = Instant::now();
        ro.part(PipelinePart {
            msn: 0,
            index: 1,
            duration_sec: 0.5,
            independent: false,
            bytes: Bytes::new(),
            gap: true,
        });
        let res = a.await.unwrap();
        assert!(t0.elapsed() < Duration::from_millis(1000));
        assert_eq!(res.status, 404);
        assert_eq!(res.header("cache-control"), Some("no-store"));
        // a held request for a media part still works
        ro.hint(Hint { msn: 0, index: 2 });
        let b = held(&f, &r(1, "part-0.2.m4s")).await;
        p.part(0, 2);
        assert_eq!(b.await.unwrap().status, 200);
        // a gap part is never held: a request for a gap part that is not the hint is 404 at once
        assert_eq!(get(&f.base(), &r(1, "part-0.1.m4s")).await.status, 404);
        f.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V6 HTTP: removal (D12)

/// `releases a held playlist request (ENDLIST) and a held part request (404) at once; the rendition leaves master.m3u8 but its media stays readable` (renditions-http.test.ts:209)
#[tokio::test]
async fn releases_a_held_playlist_request_endlist_and_a_held_part_request_404_at_once_the_rendition_leaves_master_m3u8_but_its_media_stays_readable()
 {
    run(60000, async {
        let f = start_hls(&[("holdTimeoutMs", 20000)]).await;
        let base = f.base();
        let out = f.store.output(CID, SID);
        let pp = Producer::new(out.clone());
        pp.up_to(2);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, Some(500_000)));
        let p = Producer::new(po(&ro));
        p.up_to(1); // r1: segment 0 complete, segment 1 open with its hint (1, 0)
        p.part(1, 0);
        p.hint(1, 1);
        assert_eq!(
            get(&base, &live("master.m3u8"))
                .await
                .text()
                .matches("#EXT-X-STREAM-INF")
                .count(),
            2
        );

        let n0 = f.http.held_requests();
        let pl = get_task(
            &base,
            &r(1, &format!("{PL}?_HLS_msn=1&_HLS_part=3")),
            ReqInit::default(),
        );
        let pt = get_task(&base, &r(1, "part-1.1.m4s"), ReqInit::default());
        let other = get_task(
            &base,
            &live(&format!("{PL}?_HLS_msn=2")),
            ReqInit::default(),
        ); // the primary: stays held
        wait_until(|| f.http.held_requests() == n0 + 3, 2000, "three held").await;
        let t0 = Instant::now();
        ro.end();
        let (a, b) = (pl.await.unwrap(), pt.await.unwrap());
        assert!(t0.elapsed() < Duration::from_millis(1000)); // the hold timeout is 20 s
        assert_eq!(a.status, 200);
        assert_eq!(lines(&a.text()).last().unwrap(), "#EXT-X-ENDLIST");
        assert!(!a.text().contains("PRELOAD-HINT"));
        assert!(a.text().contains("seg-1.m4s")); // the open segment was completed by the removal
        assert_eq!(b.status, 404);
        assert_eq!(b.header("cache-control"), Some("no-store"));
        assert_eq!(f.http.held_requests(), 1); // the primary's request is not affected

        // gone from master.m3u8, still readable
        let master = get(&base, &live("master.m3u8")).await.text();
        assert_eq!(master.matches("#EXT-X-STREAM-INF").count(), 1);
        assert!(!master.contains("r1/"));
        let pl2 = get(&base, &r(1, PL)).await;
        assert_eq!(pl2.status, 200);
        assert_eq!(lines(&pl2.text()).last().unwrap(), "#EXT-X-ENDLIST");
        for file in [
            "init-0.mp4",
            "seg-0.m4s",
            "seg-1.m4s",
            "part-0.0.m4s",
            "part-1.0.m4s",
        ] {
            assert_eq!(get(&base, &r(1, file)).await.status, 200, "{file}");
        }
        // later feeding of the removed rendition is ignored; removing again is a no-op
        p.part(1, 1);
        assert_eq!(get(&base, &r(1, "part-1.1.m4s")).await.status, 404);
        assert!(!f.store.remove_rendition(CID, "1"));
        assert!(!f.store.remove_rendition(CID, "0"));
        assert!(!f.store.remove_rendition(CID, "9"));
        // the primary goes on and ends with its own request
        pp.complete_with(
            2,
            4,
            CompleteOpts {
                last: true,
                ..Default::default()
            },
        );
        assert_eq!(other.await.unwrap().status, 200);
        // the connection's end does not touch the removed rendition's playlist (still one ENDLIST, no extra segment)
        out.end();
        assert_eq!(get(&base, &r(1, PL)).await.text(), pl2.text());
        f.stop().await;
    })
    .await;
}

/// `store.removeRendition(cid, id) does the same as the rendition's end()` (renditions-http.test.ts:262)
#[tokio::test]
async fn store_remove_rendition_cid_id_does_the_same_as_the_rendition_s_end() {
    run(60000, async {
        let f = start_hls(&[("holdTimeoutMs", 20000)]).await;
        let out = f.store.output(CID, SID);
        Producer::new(out.clone()).up_to(1);
        let ro = out.add_rendition(spec(RenditionRole::Compat, None));
        let p = Producer::new(po(&ro));
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        let pt = held(&f, &r(1, "part-1.1.m4s")).await;
        assert!(f.store.remove_rendition(CID, &ro.id()));
        assert_eq!(pt.await.unwrap().status, 404);
        assert_eq!(
            f.store
                .get(CID)
                .unwrap()
                .master_entries()
                .iter()
                .map(|e| e.dir.clone())
                .collect::<Vec<_>>(),
            [""]
        );
        f.stop().await;
    })
    .await;
}

/// `a rendition that never announced a segment can be removed silently and is never served` (renditions-http.test.ts:279)
#[tokio::test]
async fn a_rendition_that_never_announced_a_segment_can_be_removed_silently_and_is_never_served() {
    run(60000, async {
        let fx = start_hls(&[]).await;
        let out = fx.store.output(CID, SID);
        Producer::new(out.clone()).up_to(1);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None));
        ro.init(0, Bytes::from_static(b"x"), info_of(configs()));
        ro.end();
        assert_eq!(get(&fx.base(), &r(1, PL)).await.status, 404);
        assert_eq!(get(&fx.base(), &r(1, "init-0.mp4")).await.status, 404);
        assert_eq!(
            fx.store
                .snapshot(CID)
                .unwrap()
                .renditions
                .iter()
                .map(|x| x.id.clone())
                .collect::<Vec<_>>(),
            ["0"]
        );
        fx.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V6 HTTP: master.m3u8 (D12)

fn info(codecs: &str, width: u32, height: u32) -> InitInfo {
    InitInfo {
        codecs: codecs.into(),
        width,
        height,
        channels: 2,
        sample_rate: 48000,
    }
}

#[derive(Default, Clone, Copy)]
struct SegO {
    complete: bool,
    frame_rate: Option<f64>,
    gap: bool,
}

/// A segment of `msn` with parts of the given byte sizes (0.5 s each) and, when `complete`, its end with `frameRate`.
fn seg(out: &dyn PipelineOutput, msn: u64, sizes: &[usize], o: SegO) {
    out.segment_start(PipelineSegmentStart {
        msn,
        init_version: 0,
        discontinuity: false,
        program_date_time: utc_2026_01_01(msn as i64),
        disc_before: None,
    });
    for (i, n) in sizes.iter().enumerate() {
        out.part(PipelinePart {
            msn,
            index: i as u32,
            duration_sec: 0.5,
            independent: i == 0,
            bytes: Bytes::from(vec![0u8; *n]),
            gap: o.gap,
        });
    }
    if o.complete {
        out.segment_end(PipelineSegmentEnd {
            msn,
            duration_sec: sizes.len() as f64 * 0.5,
            frame_rate: o.frame_rate.unwrap_or(0.0),
            gap: o.gap,
        });
    }
}

/// `BANDWIDTH: highest complete segment, else the target, else the emitted parts; CODECS, RESOLUTION, FRAME-RATE; relative URIs; cache headers` (renditions-http.test.ts:301)
#[tokio::test]
async fn bandwidth_highest_complete_segment_else_the_target_else_the_emitted_parts_codecs_resolution_frame_rate_relative_uris_cache_headers()
 {
    run(60000, async {
        let f = start_hls(&[]).await;
        let base = f.base();
        assert_eq!(get(&base, &live("master.m3u8")).await.status, 404); // no output yet
        let out = f.store.output(CID, SID);
        out.init(0, Bytes::from_static(b"i"), info("avc1.640028,mp4a.40.2", 1920, 1080));
        assert_eq!(get(&base, &live("master.m3u8")).await.status, 404); // an init alone is no output
        seg(&*out, 0, &[10000, 5000], SegO { complete: true, frame_rate: Some(29.97), gap: false }); // 15000 B in 1 s = 120000
        seg(&*out, 1, &[30000, 20000], SegO { complete: true, frame_rate: Some(30.0), gap: false }); //  50000 B in 1 s = 400000
        seg(&*out, 2, &[100], SegO::default()); // open
        let a = out.add_rendition(spec(RenditionRole::Transcode, Some(800_000)));
        a.init(0, Bytes::from_static(b"i"), info("avc1.4d401f,mp4a.40.2", 1280, 720));
        seg(&*po(&a), 0, &[1000], SegO::default()); // no complete segment: the target
        let b = out.add_rendition(RenditionSpec { role: RenditionRole::Track, track: Some(1), target_bitrate: None });
        b.init(0, Bytes::from_static(b"i"), info("avc1.42c01e,mp4a.40.2", 640, 360));
        seg(&*po(&b), 0, &[1000, 1000], SegO::default()); // no target, no complete segment: (2000 B * 8) / 1 s = 16000
        let c = out.add_rendition(spec(RenditionRole::Compat, Some(6_000_000)));
        c.init(0, Bytes::from_static(b"i"), info("avc1.640028,mp4a.40.2", 1920, 1080));
        seg(&*po(&c), 0, &[1000, 1000], SegO { complete: true, frame_rate: Some(25.0), gap: false }); // 2000 B in 1 s = 16000: a complete segment beats the target
        let d = out.add_rendition(spec(RenditionRole::Transcode, None));
        d.init(0, Bytes::from_static(b"i"), info("avc1.42c00d,mp4a.40.2", 320, 180));
        seg(&*po(&d), 0, &[0, 0], SegO { gap: true, ..Default::default() }); // gap parts only, no target: no bandwidth, not listed
        let res = get(&base, &live("master.m3u8")).await;
        assert_eq!(res.status, 200);
        assert_eq!(res.header("content-type"), Some("application/vnd.apple.mpegurl"));
        assert_eq!(res.header("cache-control"), Some("no-cache"));
        assert_eq!(
            res.text(),
            [
                "#EXTM3U",
                "#EXT-X-VERSION:6",
                "#EXT-X-INDEPENDENT-SEGMENTS",
                "#EXT-X-STREAM-INF:BANDWIDTH=400000,CODECS=\"avc1.640028,mp4a.40.2\",RESOLUTION=1920x1080,FRAME-RATE=30.000",
                "llhls.m3u8",
                "#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"avc1.4d401f,mp4a.40.2\",RESOLUTION=1280x720",
                "r1/llhls.m3u8",
                "#EXT-X-STREAM-INF:BANDWIDTH=16000,CODECS=\"avc1.42c01e,mp4a.40.2\",RESOLUTION=640x360",
                "r2/llhls.m3u8",
                "#EXT-X-STREAM-INF:BANDWIDTH=16000,CODECS=\"avc1.640028,mp4a.40.2\",RESOLUTION=1920x1080,FRAME-RATE=25.000",
                "r3/llhls.m3u8",
                "",
            ]
            .join("\n")
        );
        // the renderer is what the store's entries produce; a prefix goes before every URI
        assert!(render_master(&f.store.get(CID).unwrap().master_entries(), "http://m/").contains("\nhttp://m/r3/llhls.m3u8\n"));
        // r4 (d) has no playlist problem: it is served, just not listed
        assert_eq!(get(&base, &r(4, PL)).await.status, 200);
        // a rendition that has output later joins the list; after the connection ended the non-removed ones stay listed
        seg(&*po(&d), 1, &[4000, 4000], SegO { complete: true, ..Default::default() });
        out.end();
        let after = get(&base, &live("master.m3u8")).await.text();
        assert_eq!(after.matches("#EXT-X-STREAM-INF").count(), 5);
        assert!(after.contains("BANDWIDTH=64000,CODECS=\"avc1.42c00d,mp4a.40.2\",RESOLUTION=320x180\nr4/llhls.m3u8"));
        // master is only at the connection level, and the codec of a later init is used
        assert_eq!(get(&base, &r(1, "master.m3u8")).await.status, 404);
        assert_eq!(get(&base, "/live/unknown/master.m3u8").await.status, 404);
        f.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V6 HTTP: paths

/// `r0/ is 404 (no alias); unknown, non-canonical and not yet started renditions are 404; rendition paths serve their own media` (renditions-http.test.ts:360)
#[tokio::test]
async fn r0_is_404_no_alias_unknown_non_canonical_and_not_yet_started_renditions_are_404_rendition_paths_serve_their_own_media()
 {
    run(60000, async {
        let fx = start_hls(&[]).await;
        let base = fx.base();
        let out = fx.store.output(CID, SID);
        Producer::new(out.clone()).up_to(1);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None));
        let p = Producer::new(po(&ro));
        p.init(0);
        for path in [
            r(0, PL),
            r(0, "init-0.mp4"),
            r(0, "part-0.0.m4s"),
            r(0, "seg-0.m4s"),
            r(1, PL),
            r(1, "init-0.mp4"),
            r(1, "part-0.0.m4s"),
        ] {
            let res = get(&base, &path).await;
            assert_eq!(res.status, 404, "{path}"); // r1 has no segment yet
            assert_eq!(res.header("cache-control"), Some("no-store"), "{path}");
        }
        p.segment_start(0, SegOpts::default());
        p.part(0, 0);
        assert_eq!(get(&base, &r(1, PL)).await.status, 200);
        assert_eq!(
            get(&base, &r(1, "part-0.0.m4s")).await.body,
            bytes_of(0, 0).to_vec()
        );
        assert_eq!(get(&base, &r(1, "init-0.mp4")).await.text(), "INIT-0");
        for path in [
            r(0, PL),
            r("01", PL),
            r(2, PL),
            format!("/live/{CID}/r1"),
            format!("/live/{CID}/r/{PL}"),
            format!("/live/{CID}/r1/r1/{PL}"),
        ] {
            assert_eq!(get(&base, &path).await.status, 404, "{path}");
        }
        // the primary is unchanged at its own path
        assert_eq!(get(&base, &live(PL)).await.status, 200);
        tick(1).await;
        fx.stop().await;
    })
    .await;
}

/// `renditions are numbered in creation order, whatever order they announce their first segment` (renditions-http.test.ts:384)
#[tokio::test]
async fn renditions_are_numbered_in_creation_order_whatever_order_they_announce_their_first_segment()
 {
    run(60000, async {
        let fx = start_hls(&[]).await;
        let out = fx.store.output(CID, SID);
        Producer::new(out.clone()).up_to(1);
        let a = out.add_rendition(spec(RenditionRole::Transcode, None));
        let b = out.add_rendition(spec(RenditionRole::Transcode, None));
        assert_eq!([a.id(), b.id()], ["1", "2"]);
        let pb = Producer::new(po(&b));
        pb.init(0);
        pb.segment_start(0, SegOpts::default());
        let pa = Producer::new(po(&a));
        pa.init(0);
        pa.segment_start(0, SegOpts::default());
        assert_eq!(
            fx.store
                .snapshot(CID)
                .unwrap()
                .renditions
                .iter()
                .map(|x| x.id.clone())
                .collect::<Vec<_>>(),
            ["0", "1", "2"]
        );
        fx.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V6 HTTP: connection end

/// `ends every rendition: ENDLIST on each, held requests of each released` (renditions-http.test.ts:402)
#[tokio::test]
async fn ends_every_rendition_endlist_on_each_held_requests_of_each_released() {
    run(60000, async {
        let f = start_hls(&[("holdTimeoutMs", 20000)]).await;
        let base = f.base();
        let out = f.store.output(CID, SID);
        Producer::new(out.clone()).up_to(1);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None));
        let p = Producer::new(po(&ro));
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        let pl = get_task(
            &base,
            &r(1, &format!("{PL}?_HLS_msn=3")),
            ReqInit::default(),
        );
        let pt = get_task(&base, &r(1, "part-1.1.m4s"), ReqInit::default());
        wait_until(|| f.http.held_requests() == 2, 2000, "held").await;
        out.end();
        let (a, b) = (pl.await.unwrap(), pt.await.unwrap());
        assert_eq!(lines(&a.text()).last().unwrap(), "#EXT-X-ENDLIST");
        assert_eq!(b.status, 404);
        assert_eq!(b.header("cache-control"), Some("no-store"));
        assert_eq!(
            lines(&get(&base, &live(PL)).await.text()).last().unwrap(),
            "#EXT-X-ENDLIST"
        );
        // events after the connection ended are ignored
        p.part(1, 1);
        assert_eq!(get(&base, &r(1, "part-1.1.m4s")).await.status, 404);
        let late = f.store.output(CID, SID).add_rendition(RenditionSpec {
            role: RenditionRole::Track,
            track: None,
            target_bitrate: None,
        });
        assert_eq!(late.id(), "");
        f.stop().await;
    })
    .await;
}
