//! Translation of `test/hls-http.test.ts` (Node engine v0.1.0): playlist rendering (V3), HTTP headers / methods / routing,
//! blocking reload, the window and the close / retention behaviour: 32 `it` cases, 32 Rust tests. No title is templated; the
//! loops inside a case (`for (const file of [...])`) stay loops. Each doc comment gives the exact Node title and its line.
//! Real time and the Node timeouts are kept. `fetch` of the Node tests is the raw client of `helpers/hls.rs`.

mod helpers;

use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::harness::{run, wait_until};
use helpers::hls::*;
use tokio::task::JoinHandle;

type Fx = (HlsFixture, Producer);

async fn setup(hls: &[(&'static str, u64)]) -> Fx {
    let f = start_hls(hls).await;
    let p = Producer::new(f.store.output(CID, SID));
    (f, p)
}

fn url(file: &str) -> String {
    format!("/live/{CID}/{file}")
}

const PL: &str = "llhls.m3u8";
const ACAO: &str = "access-control-allow-origin";

/// Starts a request and returns its task, once the server holds it.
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

fn extinfs(t: &str) -> Vec<f64> {
    lines(t)
        .iter()
        .filter(|l| l.starts_with("#EXTINF:"))
        .map(|l| l[8..].trim_end_matches(',').parse().unwrap())
        .collect()
}

fn contains(l: &[String], s: &str) -> bool {
    l.iter().any(|x| x == s)
}

fn count(l: &[String], f: impl Fn(&String) -> bool) -> usize {
    l.iter().filter(|x| f(x)).count()
}

fn index_of(l: &[String], s: &str) -> Option<usize> {
    l.iter().position(|x| x == s)
}

async fn g(f: &HlsFixture, path: &str) -> Res {
    get(&f.base(), path).await
}

fn seg(initv: u32, disc: bool) -> SegOpts {
    SegOpts {
        init_version: Some(initv),
        discontinuity: Some(disc),
        pdt: None,
    }
}

// ---------------------------------------------------------------- V3 playlist rendering

/// `tags and values, relative URIs, INDEPENDENT, preload hint` (hls-http.test.ts:31)
#[tokio::test]
async fn tags_and_values_relative_uris_independent_preload_hint() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(2);
        p.part(2, 0);
        p.hint(2, 1);
        let r = g(&f, &url(PL)).await;
        assert_eq!(r.status, 200);
        let text = r.text();
        let l = lines(&text);
        assert_eq!(l[0], "#EXTM3U");
        assert!(contains(&l, "#EXT-X-VERSION:6"));
        assert!(contains(&l, "#EXT-X-TARGETDURATION:4"));
        assert!(contains(
            &l,
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.50000"
        )); // 3 x PART-TARGET
        assert!(contains(&l, "#EXT-X-PART-INF:PART-TARGET=0.50000"));
        assert!(contains(&l, "#EXT-X-MEDIA-SEQUENCE:0"));
        assert!(contains(&l, "#EXT-X-DISCONTINUITY-SEQUENCE:0"));
        assert_eq!(count(&l, |x| x.starts_with("#EXT-X-VERSION")), 1);
        assert_eq!(
            l[index_of(&l, "#EXT-X-VERSION:6").unwrap() + 1],
            "#EXT-X-INDEPENDENT-SEGMENTS"
        ); // R5.1
        assert_eq!(count(&l, |x| x == "#EXT-X-INDEPENDENT-SEGMENTS"), 1);
        // MAP and PROGRAM-DATE-TIME precede the first part of the first segment
        let i_map = index_of(&l, "#EXT-X-MAP:URI=\"init-0.mp4\"").unwrap();
        let i_pdt = index_of(&l, "#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00.000Z").unwrap();
        let i_part = l
            .iter()
            .position(|x| x.starts_with("#EXT-X-PART:"))
            .unwrap();
        assert!(i_map > 0);
        assert!(i_pdt > i_map);
        assert!(i_part > i_pdt);
        assert_eq!(count(&l, |x| x.starts_with("#EXT-X-MAP")), 1);
        assert_eq!(count(&l, |x| x.starts_with("#EXT-X-PROGRAM-DATE-TIME")), 1);
        assert_eq!(count(&l, |x| x == "#EXT-X-DISCONTINUITY"), 0);
        // parts of segment 0 and the first part of the open segment 2
        assert!(contains(
            &l,
            "#EXT-X-PART:DURATION=0.50000,URI=\"part-0.0.m4s\",INDEPENDENT=YES"
        ));
        assert!(contains(
            &l,
            "#EXT-X-PART:DURATION=0.50000,URI=\"part-0.1.m4s\""
        ));
        assert!(contains(
            &l,
            "#EXT-X-PART:DURATION=0.50000,URI=\"part-2.0.m4s\",INDEPENDENT=YES"
        ));
        assert_eq!(count(&l, |x| x.contains("INDEPENDENT=YES")), 3); // only the first part of each segment
        assert!(contains(&l, "#EXTINF:2.00000,"));
        assert!(contains(&l, "seg-0.m4s"));
        assert!(contains(&l, "seg-1.m4s"));
        assert!(!contains(&l, "seg-2.m4s")); // open: no EXTINF / URI yet
        // the hint is the next part and is the last line
        assert_eq!(
            l.last().unwrap(),
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part-2.1.m4s\""
        );
        assert_eq!(count(&l, |x| x.starts_with("#EXT-X-PRELOAD-HINT")), 1);
        assert!(!contains(&l, "#EXT-X-ENDLIST"));
        // relative URIs only
        let mut uris: Vec<String> = Vec::new();
        let mut rest = text.as_str();
        while let Some(i) = rest.find("URI=\"") {
            rest = &rest[i + 5..];
            let j = rest.find('"').unwrap();
            uris.push(rest[..j].to_string());
            rest = &rest[j..];
        }
        let bare: Vec<String> = l.iter().filter(|x| !x.starts_with('#')).cloned().collect();
        assert!(uris.len() + bare.len() > 5);
        for u in uris.iter().chain(bare.iter()) {
            assert!(is_media_uri(u), "{u}");
        }
        assert!(!text.contains("http:") && !text.contains("https:") && !text.contains("//"));
        f.stop().await;
    })
    .await;
}

/// `/^(init-\d+\.mp4|seg-\d+\.m4s|part-\d+\.\d+\.m4s)$/`
fn is_media_uri(u: &str) -> bool {
    let d = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if let Some(v) = u.strip_prefix("init-").and_then(|r| r.strip_suffix(".mp4")) {
        return d(v);
    }
    if let Some(v) = u.strip_prefix("seg-").and_then(|r| r.strip_suffix(".m4s")) {
        return d(v);
    }
    if let Some((a, b)) = u
        .strip_prefix("part-")
        .and_then(|r| r.strip_suffix(".m4s"))
        .and_then(|r| r.split_once('.'))
    {
        return d(a) && d(b);
    }
    false
}

/// `an open segment without parts yet shows the hint of its part 0` (hls-http.test.ts:80)
#[tokio::test]
async fn an_open_segment_without_parts_yet_shows_the_hint_of_its_part_0() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        let l = lines(&g(&f, &url(PL)).await.text());
        assert_eq!(
            l.last().unwrap(),
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part-1.0.m4s\""
        );
        assert_eq!(count(&l, |x| x.starts_with("#EXT-X-PART:")), 4);
        f.stop().await;
    })
    .await;
}

/// `EXTINF rounded to an integer is <= TARGETDURATION` (hls-http.test.ts:88)
#[tokio::test]
async fn extinf_rounded_to_an_integer_is_le_targetduration() {
    run(5000, async {
        let (f, p) = setup(&[("maxSegmentDurationSec", 4)]).await;
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.complete_with(
            0,
            2,
            CompleteOpts {
                duration_sec: Some(4.4),
                ..Default::default()
            },
        ); // rounds to 4
        p.complete_with(
            1,
            4,
            CompleteOpts {
                duration_sec: Some(3.97),
                last: true,
                ..Default::default()
            },
        );
        let t = g(&f, &url(PL)).await.text();
        let td: f64 = t
            .split("#EXT-X-TARGETDURATION:")
            .nth(1)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let d = extinfs(&t);
        assert_eq!(d, vec![4.4, 3.97]);
        for x in d {
            assert!(helpers_round(x) <= td);
        }
        f.stop().await;
    })
    .await;
}

/// `Math.round`
fn helpers_round(x: f64) -> f64 {
    neolab_media_engine::media::js_round(x)
}

/// `a discontinuity renders DISCONTINUITY, a new MAP and PROGRAM-DATE-TIME before the first part of its segment` (hls-http.test.ts:101)
#[tokio::test]
async fn a_discontinuity_renders_discontinuity_a_new_map_and_program_date_time_before_the_first_part_of_its_segment()
 {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.init(1);
        p.complete_with(
            0,
            4,
            CompleteOpts {
                next: seg(1, true),
                ..Default::default()
            },
        );
        p.part(1, 0);
        let l = lines(&g(&f, &url(PL)).await.text());
        let i_disc = index_of(&l, "#EXT-X-DISCONTINUITY").unwrap();
        assert!(i_disc > 0);
        assert_eq!(l[i_disc + 1], "#EXT-X-MAP:URI=\"init-1.mp4\"");
        assert!(l[i_disc + 2].starts_with("#EXT-X-PROGRAM-DATE-TIME:"));
        assert!(
            l[i_disc + 3].starts_with("#EXT-X-PART:") && l[i_disc + 3].contains("part-1.0.m4s")
        );
        assert_eq!(l[i_disc - 1], "seg-0.m4s");
        assert_eq!(g(&f, &url("init-1.mp4")).await.text(), "INIT-1");
        f.stop().await;
    })
    .await;
}

/// `parts are listed only for segments within 3 x TARGETDURATION of the playlist end` (hls-http.test.ts:118)
#[tokio::test]
async fn parts_are_listed_only_for_segments_within_3_x_targetduration_of_the_playlist_end() {
    run(5000, async {
        let (f, p) = setup(&[("maxSegmentDurationSec", 2), ("windowSec", 26)]).await;
        p.up_to(6); // segments 0..5 complete (2 s each), 6 open
        let l = lines(&g(&f, &url(PL)).await.text());
        let parts_of = |m: u32| {
            count(&l, |x| {
                x.starts_with("#EXT-X-PART:") && x.contains(&format!("part-{m}."))
            })
        };
        // media after segment k: (5 - k) x 2 s; parts kept while <= 6 s
        assert_eq!(
            (0..=5).map(parts_of).collect::<Vec<_>>(),
            vec![0, 0, 4, 4, 4, 4]
        );
        assert!(contains(&l, "seg-0.m4s")); // the segments themselves stay listed
        f.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V3 HTTP: headers (§6.5), methods, routing

/// `headers on every response kind` (hls-http.test.ts:130)
#[tokio::test]
async fn headers_on_every_response_kind() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        let check = |r: &Res, status: u16, ct: Option<&str>, cc: &str| {
            assert_eq!(r.status, status);
            if let Some(ct) = ct {
                assert_eq!(r.header("content-type"), Some(ct));
            }
            assert_eq!(r.header("cache-control"), Some(cc));
            assert_eq!(r.header(ACAO), Some("*"));
        };
        let mp = Some("application/vnd.apple.mpegurl");
        check(&g(&f, &url(PL)).await, 200, mp, "no-cache");
        check(
            &g(&f, &url(&format!("{PL}?_HLS_msn=0"))).await,
            200,
            mp,
            "public, max-age=1",
        );
        check(
            &g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=0"))).await,
            200,
            mp,
            "public, max-age=1",
        );
        let imm = "public, max-age=31536000, immutable";
        check(
            &g(&f, &url("init-0.mp4")).await,
            200,
            Some("video/mp4"),
            imm,
        );
        check(&g(&f, &url("seg-0.m4s")).await, 200, Some("video/mp4"), imm);
        check(
            &g(&f, &url("part-0.1.m4s")).await,
            200,
            Some("video/mp4"),
            imm,
        );
        check(&g(&f, &url("master.m3u8")).await, 200, mp, "no-cache"); // P9 D12: the connection's master playlist
        // errors: no-store
        check(
            &g(&f, &url(&format!("{PL}?_HLS_part=1"))).await,
            400,
            None,
            "no-store",
        );
        check(
            &g(&f, &url(&format!("{PL}?_HLS_msn=99"))).await,
            400,
            None,
            "no-store",
        );
        check(&g(&f, &url("part-1.9.m4s")).await, 404, None, "no-store");
        check(&g(&f, &url("seg-1.m4s")).await, 404, None, "no-store");
        check(&g(&f, "/live/nope/llhls.m3u8").await, 404, None, "no-store");
        check(
            &g(&f, "/live/nope/master.m3u8").await,
            404,
            None,
            "no-store",
        );
        check(
            &g(&f, &format!("/live/{CID}/r0/{PL}")).await,
            404,
            None,
            "no-store",
        ); // rendition 0 is the primary at the connection's path only
        check(
            &g(&f, &format!("/live/{CID}/r1/{PL}")).await,
            404,
            None,
            "no-store",
        ); // no such rendition
        check(&g(&f, "/elsewhere").await, 404, None, "no-store");
        let post = || ReqInit {
            method: Some("POST"),
            ..Default::default()
        };
        check(
            &get_with(&f.base(), &url(PL), post()).await,
            405,
            None,
            "no-store",
        );
        check(
            &get_with(
                &f.base(),
                &url(PL),
                ReqInit {
                    method: Some("DELETE"),
                    ..Default::default()
                },
            )
            .await,
            405,
            None,
            "no-store",
        );
        check(
            &g(&f, &url(&format!("{PL}?_HLS_msn=2&_HLS_part=0"))).await,
            503,
            None,
            "no-store",
        ); // hold timeout (300 ms)
        assert_eq!(
            get_with(&f.base(), &url(PL), post()).await.header("allow"),
            Some("GET")
        );
        f.stop().await;
    })
    .await;
}

/// `media bytes: part, segment = concatenation of its parts, init` (hls-http.test.ts:166)
#[tokio::test]
async fn media_bytes_part_segment_concatenation_of_its_parts_init() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(2);
        assert_eq!(
            g(&f, &url("part-1.2.m4s")).await.body,
            bytes_of(1, 2).to_vec()
        );
        let seg = g(&f, &url("seg-1.m4s")).await;
        let want: Vec<u8> = (0..4).flat_map(|i| bytes_of(1, i).to_vec()).collect();
        assert_eq!(seg.body, want);
        assert_eq!(g(&f, &url("init-0.mp4")).await.text(), "INIT-0");
        let _: Bytes = bytes_of(0, 0);
        f.stop().await;
    })
    .await;
}

/// `non-canonical or malformed media URLs are 404` (hls-http.test.ts:175)
#[tokio::test]
async fn non_canonical_or_malformed_media_urls_are_404() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        for file in [
            "seg-00.m4s",
            "seg-0.mp4",
            "part-0.m4s",
            "part-0.01.m4s",
            "init-.mp4",
            "init-1.mp4",
            "x/y",
            "seg--1.m4s",
            "llhls.m3u8x",
        ] {
            let r = g(&f, &url(file)).await;
            assert_eq!(r.status, 404, "{file}");
            assert_eq!(r.header("cache-control"), Some("no-store"));
        }
        f.stop().await;
    })
    .await;
}

/// `unknown connection and a connection that has not announced a segment yet are 404` (hls-http.test.ts:185)
#[tokio::test]
async fn unknown_connection_and_a_connection_that_has_not_announced_a_segment_yet_are_404() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        assert_eq!(g(&f, "/live/other/llhls.m3u8").await.status, 404);
        p.init(0);
        assert_eq!(g(&f, &url(PL)).await.status, 404);
        assert_eq!(g(&f, &url("init-0.mp4")).await.status, 404);
        f.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V3 blocking reload (§6.3)

/// `400 for invalid parameters, _HLS_part without _HLS_msn` (hls-http.test.ts:195)
#[tokio::test]
async fn s400_for_invalid_parameters_hls_part_without_hls_msn() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        for q in [
            "_HLS_msn=abc",
            "_HLS_msn=-1",
            "_HLS_msn=1.5",
            "_HLS_msn=",
            "_HLS_msn=01",
            "_HLS_msn=1&_HLS_msn=2",
            "_HLS_msn=1&_HLS_part=x",
            "_HLS_msn=1&_HLS_part=-1",
            "_HLS_part=0",
        ] {
            let r = g(&f, &url(&format!("{PL}?{q}"))).await;
            assert_eq!(r.status, 400, "{q}");
            assert_eq!(r.header("cache-control"), Some("no-store"), "{q}");
        }
        assert_eq!(f.http.held_requests(), 0);
        f.stop().await;
    })
    .await;
}

/// `400 when _HLS_msn is beyond last msn + 2 and when _HLS_part is beyond the Advance Part Limit (3 / 0.5 s = 6)` (hls-http.test.ts:206)
#[tokio::test]
async fn s400_when_hls_msn_is_beyond_last_msn_2_and_when_hls_part_is_beyond_the_advance_part_limit_3_0_5_s_6()
 {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1); // last listed msn = 1 (open), last part = (0,3)
        assert_eq!(g(&f, &url(&format!("{PL}?_HLS_msn=4"))).await.status, 400);
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=3&_HLS_part=0")))
                .await
                .status,
            503
        ); // msn = last + 2 is accepted (held)
        // distance from (0,3) to (1,p) is at least p + 1 parts: 6 is at the limit, 7 is beyond it
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=7")))
                .await
                .status,
            400
        );
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=5")))
                .await
                .status,
            503
        );
        assert_eq!(g(&f, &url(&format!("{PL}?_HLS_msn=3"))).await.status, 503);
        f.stop().await;
    })
    .await;
}

/// `Advance Part Limit is measured from the last produced part: a trailing request after the next segment started is answered at once` (hls-http.test.ts:217)
#[tokio::test]
async fn advance_part_limit_is_measured_from_the_last_produced_part_a_trailing_request_after_the_next_segment_started_is_answered_at_once()
 {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.init(0);
        p.segment_start(0, SegOpts::default());
        p.complete(0, 10); // 10-part segment 0, then segment 1 started and hinted
        p.part(1, 0);
        p.hint(1, 1);
        let t0 = Instant::now();
        let r = g(&f, &url(&format!("{PL}?_HLS_msn=0&_HLS_part=8"))).await; // already satisfied (0,8) < (0,9): not a 400
        assert_eq!(r.status, 200);
        assert!(t0.elapsed() < Duration::from_millis(250));
        assert_eq!(r.header("cache-control"), Some("public, max-age=1"));
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=0&_HLS_part=9")))
                .await
                .status,
            200
        );
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=0")))
                .await
                .status,
            200
        );
        // far ahead in the next segment: from (1,0) to (1,8) is 8 parts > 6
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=8")))
                .await
                .status,
            400
        );
        // within the limit: held
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=6")))
                .await
                .status,
            503
        );
        assert_eq!(f.http.held_requests(), 0);
        f.stop().await;
    })
    .await;
}

/// `Advance Part Limit: next segment from a 10-part segment's last part` (hls-http.test.ts:238)
#[tokio::test]
async fn advance_part_limit_next_segment_from_a_10_part_segment_s_last_part() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.init(0);
        p.segment_start(0, SegOpts::default());
        for i in 0..10 {
            p.part(0, i);
            if i < 9 {
                p.hint(0, i + 1);
            }
        }
        // last produced (0,9), segment 0 still open
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=0&_HLS_part=8")))
                .await
                .status,
            200
        );
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=0&_HLS_part=15")))
                .await
                .status,
            503
        ); // 6 ahead: at the limit, held
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=0&_HLS_part=16")))
                .await
                .status,
            400
        ); // 7 ahead
        assert_eq!(
            g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=7")))
                .await
                .status,
            400
        ); // >= 8 parts ahead
        f.stop().await;
    })
    .await;
}

/// `_HLS_msn only: held until the segment is complete` (hls-http.test.ts:253)
#[tokio::test]
async fn hls_msn_only_held_until_the_segment_is_complete() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        let pending = held(&f, &url(&format!("{PL}?_HLS_msn=1"))).await;
        p.part(1, 1);
        p.hint(1, 2);
        tick(30).await;
        assert_eq!(f.http.held_requests(), 1); // parts alone do not complete the segment
        p.part(1, 2);
        p.hint(1, 3);
        p.part(1, 3);
        p.segment_end(1, 2.0);
        p.segment_start(2, SegOpts::default());
        p.hint(2, 0);
        let r = pending.await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("cache-control"), Some("public, max-age=1"));
        assert!(contains(&lines(&r.text()), "seg-1.m4s"));
        assert_eq!(f.http.held_requests(), 0);
        f.stop().await;
    })
    .await;
}

/// `_HLS_msn only: an already complete segment is answered at once; an older msn too` (hls-http.test.ts:276)
#[tokio::test]
async fn hls_msn_only_an_already_complete_segment_is_answered_at_once_an_older_msn_too() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(3);
        let t0 = Instant::now();
        assert_eq!(g(&f, &url(&format!("{PL}?_HLS_msn=2"))).await.status, 200);
        assert_eq!(g(&f, &url(&format!("{PL}?_HLS_msn=0"))).await.status, 200);
        assert!(t0.elapsed() < Duration::from_millis(250));
        f.stop().await;
    })
    .await;
}

/// `_HLS_msn + _HLS_part: held until that part exists; the playlist then lists it (and the new hint)` (hls-http.test.ts:285)
#[tokio::test]
async fn hls_msn_hls_part_held_until_that_part_exists_the_playlist_then_lists_it_and_the_new_hint()
{
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        let pending = held(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=2"))).await;
        p.part(1, 1);
        p.hint(1, 2);
        tick(30).await;
        assert_eq!(f.http.held_requests(), 1);
        p.part(1, 2);
        p.hint(1, 3);
        let r = pending.await.unwrap();
        assert_eq!(r.status, 200);
        let l = lines(&r.text());
        assert!(contains(
            &l,
            "#EXT-X-PART:DURATION=0.50000,URI=\"part-1.2.m4s\""
        ));
        assert_eq!(
            l.last().unwrap(),
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part-1.3.m4s\""
        ); // never a part without its following hint
        f.stop().await;
    })
    .await;
}

/// `a Part Index beyond the final part of a segment is treated as part 0 of the next segment (spec §6.2.5.2)` (hls-http.test.ts:304)
#[tokio::test]
async fn a_part_index_beyond_the_final_part_of_a_segment_is_treated_as_part_0_of_the_next_segment_spec_6_2_5_2()
 {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        p.part(1, 1);
        p.hint(1, 2);
        let pending = held(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=3"))).await;
        // segment 1 completes with only 2 parts; the hint is for (2,0)
        p.segment_end(1, 1.0);
        p.segment_start(2, SegOpts::default());
        p.hint(2, 0);
        tick(60).await;
        assert_eq!(f.http.held_requests(), 1); // spec: not released before (2,0) exists (design said: released at once)
        p.part(2, 0);
        p.hint(2, 1);
        let r = pending.await.unwrap();
        assert_eq!(r.status, 200);
        let l = lines(&r.text());
        assert!(contains(
            &l,
            "#EXT-X-PART:DURATION=0.50000,URI=\"part-2.0.m4s\",INDEPENDENT=YES"
        ));
        assert!(contains(&l, "seg-1.m4s"));
        f.stop().await;
    })
    .await;
}

/// `a hinted part is held until produced, then served with immutable headers` (hls-http.test.ts:326)
#[tokio::test]
async fn a_hinted_part_is_held_until_produced_then_served_with_immutable_headers() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        let pending = held(&f, &url("part-1.1.m4s")).await;
        p.part(1, 1);
        p.hint(1, 2);
        let r = pending.await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, bytes_of(1, 1).to_vec());
        assert_eq!(
            r.header("cache-control"),
            Some("public, max-age=31536000, immutable")
        );
        f.stop().await;
    })
    .await;
}

/// `any other unknown part or segment is 404 (not the hint, not produced)` (hls-http.test.ts:340)
#[tokio::test]
async fn any_other_unknown_part_or_segment_is_404_not_the_hint_not_produced() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        for file in [
            "part-1.2.m4s",
            "part-2.0.m4s",
            "part-9.9.m4s",
            "seg-1.m4s",
            "seg-7.m4s",
            "init-3.mp4",
        ] {
            assert_eq!(g(&f, &url(file)).await.status, 404, "{file}");
        }
        assert_eq!(f.http.held_requests(), 0);
        f.stop().await;
    })
    .await;
}

/// `hold timeout: 503 no-store, waiter and timer removed` (hls-http.test.ts:351)
#[tokio::test]
async fn hold_timeout_503_no_store_waiter_and_timer_removed() {
    run(5000, async {
        let (f, p) = setup(&[("holdTimeoutMs", 150)]).await;
        p.up_to(1);
        let t0 = Instant::now();
        let r = g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=0"))).await;
        assert!(t0.elapsed() >= Duration::from_millis(130));
        assert_eq!(r.status, 503);
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert_eq!(f.http.held_requests(), 0);
        let r2 = g(&f, &url("part-1.0.m4s")).await; // hinted, never produced
        assert_eq!(r2.status, 503);
        assert_eq!(r2.header("cache-control"), Some("no-store"));
        assert_eq!(f.http.held_requests(), 0);
        f.stop().await;
    })
    .await;
}

/// `the default hold timeout is 3 x TARGETDURATION when holdTimeoutMs is absent` (hls-http.test.ts:366; the Node case sets a 10000 ms timeout)
#[tokio::test]
async fn the_default_hold_timeout_is_3_x_targetduration_when_hold_timeout_ms_is_absent() {
    run(10000, async {
        let (f, p) = setup(&[
            ("holdTimeoutMs", 0),
            ("maxSegmentDurationSec", 1),
            ("segmentTargetMs", 1000),
        ])
        .await;
        assert!(f.config.hls.hold_timeout_ms.is_none());
        p.up_to(1);
        let t0 = Instant::now();
        let r = g(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=0"))).await;
        let dt = t0.elapsed();
        assert_eq!(r.status, 503);
        assert!(dt >= Duration::from_millis(2900));
        assert!(dt < Duration::from_millis(4500));
        f.stop().await;
    })
    .await;
}

/// `client disconnect removes the waiter` (hls-http.test.ts:378)
#[tokio::test]
async fn client_disconnect_removes_the_waiter() {
    run(5000, async {
        let (f, p) = setup(&[("holdTimeoutMs", 20000)]).await;
        p.up_to(1);
        let w1 = held(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=0"))).await;
        let w2 = held(&f, &url("part-1.0.m4s")).await;
        assert_eq!(f.http.held_requests(), 2);
        w1.abort(); // ac1.abort()
        wait_until(|| f.http.held_requests() == 1, 2000, "first waiter removed").await;
        w2.abort();
        wait_until(
            || f.http.held_requests() == 0,
            2000,
            "second waiter removed",
        )
        .await;
        // the stream is unaffected
        p.part(1, 0);
        p.hint(1, 1);
        assert_eq!(g(&f, &url(PL)).await.status, 200);
        f.stop().await;
    })
    .await;
}

/// `_HLS_skip is ignored (CAN-SKIP-UNTIL is not advertised)` (hls-http.test.ts:398)
#[tokio::test]
async fn hls_skip_is_ignored_can_skip_until_is_not_advertised() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        p.up_to(2);
        let r = g(&f, &url(&format!("{PL}?_HLS_skip=YES"))).await;
        assert_eq!(r.status, 200);
        assert!(!r.text().contains("EXT-X-SKIP"));
        assert!(!r.text().contains("CAN-SKIP-UNTIL"));
        assert_eq!(r.header("cache-control"), Some("no-cache"));
        assert_eq!(r.text(), g(&f, &url(PL)).await.text());
        f.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V3 window (§6.2)

async fn run_window(extra: u64) -> Fx {
    run_window_sec(6 + 2 * extra).await // 3 x TD = 6 s = 3 segments of 2 s, plus `extra` segments
}

async fn run_window_sec(window_sec: u64) -> Fx {
    let s = setup(&[("maxSegmentDurationSec", 2), ("windowSec", window_sec)]).await;
    s.1.init(0);
    s.1.segment_start(0, SegOpts::default());
    s
}

fn plan(m: u64) -> SegOpts {
    if m == 0 {
        seg(1, true)
    } else {
        SegOpts {
            init_version: Some(1),
            ..Default::default()
        }
    }
}

fn num_after(t: &str, tag: &str) -> u64 {
    t.split(tag)
        .nth(1)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// `keeps >= 3 x TARGETDURATION of complete segments after every eviction; MEDIA-SEQUENCE, DISCONTINUITY-SEQUENCE and MAP stay consistent` (hls-http.test.ts:419)
#[tokio::test]
async fn keeps_ge_3_x_targetduration_of_complete_segments_after_every_eviction_media_sequence_discontinuity_sequence_and_map_stay_consistent()
 {
    run(5000, async {
        let (f, p) = run_window(0).await;
        for m in 0..9u64 {
            if m == 0 {
                p.init(1);
            }
            p.complete_with(
                m,
                4,
                CompleteOpts {
                    next: plan(m),
                    ..Default::default()
                },
            );
            let t = g(&f, &url(PL)).await.text();
            let l = lines(&t);
            let d = extinfs(&t);
            let sum: f64 = d.iter().sum();
            let first = num_after(&t, "#EXT-X-MEDIA-SEQUENCE:");
            let dseq = num_after(&t, "#EXT-X-DISCONTINUITY-SEQUENCE:");
            if m >= 2 {
                assert!(sum >= 6.0, "after segment {m}"); // fewer than 3 segments exist before that
            }
            assert!(
                sum - d[0] < 6.0,
                "after segment {m}: nothing more could be evicted"
            );
            assert_eq!(first + d.len() as u64 - 1, m); // contiguous; last complete segment is m
            assert!(index_of(&l, &format!("seg-{first}.m4s")).unwrap() > 0);
            // the active MAP precedes the first listed segment (and its parts)
            let i_map = l.iter().position(|x| x.starts_with("#EXT-X-MAP")).unwrap();
            let i_first = l
                .iter()
                .position(|x| x.starts_with("#EXT-X-PART:") || x.starts_with("seg-"))
                .unwrap();
            assert!(i_map > 0);
            assert!(i_map < i_first);
            assert_eq!(
                l[i_map],
                format!(
                    "#EXT-X-MAP:URI=\"init-{}.mp4\"",
                    if first >= 1 { 1 } else { 0 }
                )
            );
            // segment 1 carries the only discontinuity; DISCONTINUITY-SEQUENCE counts it once it is evicted
            assert_eq!(dseq, if first > 1 { 1 } else { 0 });
            assert_eq!(
                count(&l, |x| x == "#EXT-X-DISCONTINUITY"),
                if first <= 1 { 1 } else { 0 }
            );
        }
        let t = g(&f, &url(PL)).await.text();
        assert!(t.contains("#EXT-X-MEDIA-SEQUENCE:6")); // 6,7,8 remain
        assert_eq!(extinfs(&t).len(), 3);
        f.stop().await;
    })
    .await;
}

/// `extraWindowSegments keeps more segments` (hls-http.test.ts:449), ported to `hls.windowSec`: with W = 9 s above
/// 3 x TD = 6 s the playlist lists the newest complete segments whose sum reaches W (5 x 2 s = 10 s).
#[tokio::test]
async fn window_sec_above_3_x_td_keeps_the_newest_segments_reaching_it() {
    run(5000, async {
        let (f, p) = run_window_sec(9).await;
        for m in 0..9u64 {
            if m == 0 {
                p.init(1);
            }
            p.complete_with(
                m,
                4,
                CompleteOpts {
                    next: plan(m),
                    ..Default::default()
                },
            );
        }
        let t = g(&f, &url(PL)).await.text();
        assert!(t.contains("#EXT-X-MEDIA-SEQUENCE:4")); // 4..8: 4 segments (8 s) < 9 s, 5 segments (10 s) >= 9 s
        assert_eq!(extinfs(&t).len(), 5);
        f.stop().await;
    })
    .await;
}

/// `nothing is evicted while the remaining segments would total < 3 x TARGETDURATION` (hls-http.test.ts:460)
#[tokio::test]
async fn nothing_is_evicted_while_the_remaining_segments_would_total_lt_3_x_targetduration() {
    run(5000, async {
        let (f, p) = run_window(0).await;
        p.complete(0, 4); // 2 s
        p.complete(1, 4); // 4 s
        p.complete(2, 4); // 6 s: exactly 3 x TD, nothing evicted
        let t = g(&f, &url(PL)).await.text();
        assert!(t.contains("#EXT-X-MEDIA-SEQUENCE:0"));
        assert_eq!(extinfs(&t).len(), 3);
        p.complete(3, 4);
        assert!(
            g(&f, &url(PL))
                .await
                .text()
                .contains("#EXT-X-MEDIA-SEQUENCE:1")
        );
        f.stop().await;
    })
    .await;
}

/// `evicted media stays downloadable for 3 x TARGETDURATION (spec §6.2.2), then 404; unused init versions are dropped` (hls-http.test.ts:472)
#[tokio::test]
async fn evicted_media_stays_downloadable_for_3_x_targetduration_spec_6_2_2_then_404_unused_init_versions_are_dropped()
 {
    run(5000, async {
        let (f, p) = run_window(0).await;
        for m in 0..6u64 {
            if m == 0 {
                p.init(1);
            }
            p.complete_with(
                m,
                4,
                CompleteOpts {
                    next: plan(m),
                    ..Default::default()
                },
            );
        }
        // segment 0 was evicted (window 3..5), but is still served within the grace period
        assert_eq!(g(&f, &url("part-0.0.m4s")).await.status, 200);
        assert_eq!(g(&f, &url("seg-0.m4s")).await.status, 200);
        assert_eq!(g(&f, &url("init-0.mp4")).await.status, 200);
        f.clock.set(f.clock.get() + 6000 + 1); // 3 x TD
        assert_eq!(g(&f, &url("part-0.0.m4s")).await.status, 404);
        assert_eq!(g(&f, &url("seg-0.m4s")).await.status, 404);
        assert_eq!(g(&f, &url("part-3.0.m4s")).await.status, 200); // in the window
        p.complete_with(
            6,
            4,
            CompleteOpts {
                next: plan(6),
                ..Default::default()
            },
        ); // eviction runs: init-0 no longer referenced
        assert_eq!(g(&f, &url("init-0.mp4")).await.status, 404);
        assert_eq!(g(&f, &url("init-1.mp4")).await.status, 200);
        f.stop().await;
    })
    .await;
}

// ---------------------------------------------------------------- V3 close behavior (§6.4) and retention

/// `held playlist requests get the final playlist, held part requests get 404 no-store; ENDLIST, no hint` (hls-http.test.ts:493)
#[tokio::test]
async fn held_playlist_requests_get_the_final_playlist_held_part_requests_get_404_no_store_endlist_no_hint()
 {
    run(5000, async {
        let (f, p) = setup(&[("holdTimeoutMs", 20000)]).await;
        let out = f.store.output(CID, SID);
        p.up_to(1);
        p.part(1, 0);
        p.hint(1, 1);
        let a = held(&f, &url(&format!("{PL}?_HLS_msn=3"))).await;
        let b = held(&f, &url(&format!("{PL}?_HLS_msn=1&_HLS_part=3"))).await;
        let c = held(&f, &url("part-1.1.m4s")).await;
        // final flush of the pipeline: the open segment is finalized, then end()
        p.segment_end(1, 0.5);
        neolab_media_engine::media::rendition::PipelineOutput::end(&*out);
        let (ra, rb, rc) = (a.await.unwrap(), b.await.unwrap(), c.await.unwrap());
        for r in [&ra, &rb] {
            assert_eq!(r.status, 200);
            let l = lines(&r.text());
            assert_eq!(l.last().unwrap(), "#EXT-X-ENDLIST");
            assert!(!r.text().contains("EXT-X-PRELOAD-HINT"));
            assert!(contains(&l, "seg-1.m4s"));
        }
        assert_eq!(rc.status, 404);
        assert_eq!(rc.header("cache-control"), Some("no-store"));
        assert_eq!(f.http.held_requests(), 0);
        // afterwards: the directives are ignored (spec §6.2.5.2) and the output stays readable
        let late = g(&f, &url(&format!("{PL}?_HLS_msn=999&_HLS_part=5"))).await;
        assert_eq!(late.status, 200);
        assert_eq!(late.text(), ra.text());
        assert_eq!(g(&f, &url(&format!("{PL}?_HLS_part=1"))).await.status, 400);
        assert_eq!(g(&f, &url("part-0.0.m4s")).await.status, 200);
        assert_eq!(g(&f, &url("seg-1.m4s")).await.status, 200);
        assert_eq!(g(&f, &url("part-1.1.m4s")).await.status, 404); // the hint was never produced
        f.stop().await;
    })
    .await;
}

/// `closed before ready: every request is 404 at once and the state is gone` (hls-http.test.ts:526)
#[tokio::test]
async fn closed_before_ready_every_request_is_404_at_once_and_the_state_is_gone() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        let out = f.store.output(CID, SID);
        p.init(0); // the pipeline emits nothing else before ready
        neolab_media_engine::media::rendition::PipelineOutput::end(&*out);
        for file in [PL, "init-0.mp4", "seg-0.m4s", "part-0.0.m4s"] {
            let r = g(&f, &url(file)).await;
            assert_eq!(r.status, 404, "{file}");
            assert_eq!(r.header("cache-control"), Some("no-store"));
        }
        assert_eq!(f.store.size(), 0);
        f.stop().await;
    })
    .await;
}

/// `closed before ready: a held request cannot exist; closing with nothing at all is harmless` (hls-http.test.ts:539)
#[tokio::test]
async fn closed_before_ready_a_held_request_cannot_exist_closing_with_nothing_at_all_is_harmless() {
    run(5000, async {
        let (f, _p) = setup(&[]).await;
        neolab_media_engine::media::rendition::PipelineOutput::end(
            &*f.store.output("never-started", SID),
        );
        assert_eq!(f.store.size(), 0);
        f.stop().await;
    })
    .await;
}

/// `after retention the output returns 404 no-store, and the state is removed` (hls-http.test.ts:545)
#[tokio::test]
async fn after_retention_the_output_returns_404_no_store_and_the_state_is_removed() {
    run(5000, async {
        let (f, p) = setup(&[("retentionMs", 250)]).await;
        let out = f.store.output(CID, SID);
        p.up_to(1);
        p.complete_with(
            1,
            2,
            CompleteOpts {
                last: true,
                ..Default::default()
            },
        );
        neolab_media_engine::media::rendition::PipelineOutput::end(&*out);
        assert_eq!(g(&f, &url(PL)).await.status, 200);
        tick(120).await;
        assert_eq!(g(&f, &url("part-1.0.m4s")).await.status, 200);
        wait_until(|| f.store.size() == 0, 3000, "retention expiry").await;
        for file in [PL, "init-0.mp4", "seg-0.m4s", "part-0.0.m4s"] {
            let r = g(&f, &url(file)).await;
            assert_eq!(r.status, 404, "{file}");
            assert_eq!(r.header("cache-control"), Some("no-store"));
        }
        f.stop().await;
    })
    .await;
}

/// `two connections are isolated; ending one does not affect the other` (hls-http.test.ts:562)
#[tokio::test]
async fn two_connections_are_isolated_ending_one_does_not_affect_the_other() {
    run(5000, async {
        let (f, p) = setup(&[]).await;
        let p2 = Producer::new(f.store.output("conn-2", SID));
        p.up_to(1);
        p2.up_to(1);
        neolab_media_engine::media::rendition::PipelineOutput::end(&*f.store.output(CID, SID));
        assert!(g(&f, &url(PL)).await.text().contains("#EXT-X-ENDLIST"));
        let other = g(&f, &format!("/live/conn-2/{PL}")).await;
        assert!(!other.text().contains("#EXT-X-ENDLIST"));
        p2.part(1, 0);
        assert!(
            g(&f, &format!("/live/conn-2/{PL}?_HLS_msn=1&_HLS_part=0"))
                .await
                .text()
                .contains("part-1.0.m4s")
        );
        f.stop().await;
    })
    .await;
}
