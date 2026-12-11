//! Translation of `test/metadata-v2.test.ts` of the Node engine (v0.1.0): P9 V7, metadata protocol v2 (D14). 6 `it` cases,
//! 6 Rust tests, no templated title. Deviations of the helpers (reducer in the builder bridge, `Pipe` instead of `FakeRes`) are
//! described in `tests/helpers/metadata.rs`. `toEqual`/`toMatchObject` on messages compare JSON values; `toMatchObject` is
//! written as the listed fields compared one by one.

mod helpers;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::OnceLock;

use helpers::hls::{CID, Producer, SID, SegOpts};
use helpers::in_local;
use helpers::media::hls;
use helpers::metadata::{
    HubFixture, HubFixtureOptions, Mode, Pipe, SubOpts, Subscriber, metadata_config, settle, sleep,
    start_hub_server, type_of, until,
};
use helpers::renditions::{Configs, Ev, Rig, info_of, make_configs, make_frames, replay};
use neolab_media_engine::hls::playlist::{render_master, render_playlist};
use neolab_media_engine::hls::store::{HlsStore, StoreChange, StoreObserver, StoreOptions};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::rendition::{
    InitInfo, PipelineOutput, RenditionRole, RenditionSpec, as_pipeline_output,
};
use neolab_media_engine::metadata::messages::{change_message, stream_message};
use neolab_media_engine::metadata::{MetadataHub, MetadataHubOptions};
use serde_json::{Value, json};

fn configs() -> &'static Configs {
    static C: OnceLock<Configs> = OnceLock::new();
    C.get_or_init(make_configs)
}

fn spec(role: RenditionRole, track: Option<u32>, target: Option<u64>) -> RenditionSpec {
    RenditionSpec {
        role,
        track,
        target_bitrate: target,
    }
}

fn po(
    ro: &Rc<dyn neolab_media_engine::media::rendition::RenditionOutput>,
) -> Rc<dyn PipelineOutput> {
    as_pipeline_output(Rc::clone(ro))
}

async fn open(f: &HubFixture, body: Value, mode: Option<Mode>) -> Subscriber {
    let s = Subscriber::open(f, &body, mode.map_or_else(SubOpts::default, SubOpts::mode)).await;
    s.wait_for(|| s.snapshot_ended(), 5000, "snapshot_end")
        .await;
    s
}

fn default_body() -> Value {
    json!({"streamIds": [SID]})
}

/// The engine's master playlist text (None when empty: the HTTP layer answers 404).
fn engine_master(f: &HubFixture, cid: &str) -> Option<String> {
    let e = f.store.get(cid).unwrap().master_entries();
    if e.is_empty() {
        None
    } else {
        Some(render_master(&e, ""))
    }
}

/// Waits until the subscriber has applied everything of `cid`, then compares every rendition's playlist and the master
/// playlist with the engine's.
async fn converged(f: &HubFixture, s: &Subscriber, cid: &str) {
    let ver = || f.store.snapshot(cid).unwrap().ver;
    s.wait_for(
        || s.last_ver(cid) == Some(ver()),
        5000,
        &format!("ver {} of {cid}", ver()),
    )
    .await;
    assert_eq!(s.error(), None);
    let conn = s.conn(cid);
    let visible: Vec<_> = f
        .store
        .get(cid)
        .unwrap()
        .renditions()
        .into_iter()
        .filter(|r| r.visible())
        .collect();
    let mut keys: Vec<String> = conn["renditions"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        visible.iter().map(|r| r.id.clone()).collect::<Vec<_>>()
    );
    for r in &visible {
        assert_eq!(
            s.render(cid, &r.id),
            render_playlist(&r.view()),
            "rendition {}",
            r.id
        );
    }
    assert_eq!(s.render_master(cid), engine_master(f, cid));
}

fn of_rendition(msgs: &[Value], r: &str) -> Vec<Value> {
    msgs.iter()
        .filter(|m| m["rendition"] == json!(r))
        .cloned()
        .collect()
}

fn ver_of(m: &Value) -> u64 {
    m["ver"].as_u64().unwrap()
}

/// What the client sees of a message: `JSON.parse(JSON.stringify(m))` (the in-memory value keeps `2.0` where the wire has `2`).
fn wire(m: &Value) -> Value {
    serde_json::from_str(&neolab_media_engine::jsfmt::json_stringify(m, &|_| false)).unwrap()
}

fn sorted_keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn is_part_uri(u: &str) -> bool {
    // /^part-\d+\.\d+\.m4s$/
    let Some(rest) = u.strip_prefix("part-").and_then(|r| r.strip_suffix(".m4s")) else {
        return false;
    };
    let mut it = rest.split('.');
    let digits =
        |s: Option<&str>| s.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    digits(it.next()) && digits(it.next()) && it.next().is_none()
}

/// `V7: protocol v2 messages with two renditions, a gap and a removal` / snapshot and incremental messages: consecutive ver, rendition_added before its init, no gap in ver, reduced playlists equal the engine's (test/metadata-v2.test.ts:60)
#[tokio::test]
async fn snapshot_and_incremental_messages_consecutive_ver_rendition_added_before_its_init_no_gap_in_ver_reduced_playlists_equal_the_engine_s()
 {
    in_local(async {
        let configs = configs();
        let f = start_hub_server(HubFixtureOptions {
            t: 1,
            hls: Some(Box::new(|h| {
                h.max_segment_duration_sec = 4;
                h.window_sec = 12;
                h.retention_ms = 60000;
            })),
            ..Default::default()
        })
        .await;
        let info = info_of(configs);
        // the primary, and a follower that joins at msn 2 after a discontinuity and suffers an outage in its segment 3
        let rig = Rig::new(configs.clone());
        let frames = make_frames(320, &[(60, 500)]);
        rig.at_jump(frames[60].wall);
        rig.feed_primary(&frames[..100]);
        rig.run();
        let fol = rig.add_follower(300);
        let f1 = fol.r.clone();
        rig.at(7000, move || f1.set_outage(true).unwrap());
        let f2 = fol.r.clone();
        rig.at(9000, move || f2.set_outage(false).unwrap());
        rig.feed_primary(&frames[100..]);
        rig.feed(&fol, &frames);
        rig.run();
        rig.close();
        let pe: Vec<Ev> = rig.primary.rec.events().into_iter().filter(|e| !e.is_end()).collect();
        let fe = fol.rec.events();
        assert!(fe.last().unwrap().is_end());
        let first_gap = fe.iter().position(|e| e.is_gap_part()).unwrap();
        let last_gap = fe.iter().rposition(|e| e.is_gap_part()).unwrap();
        assert!(first_gap > 0);

        let a = open(&f, default_body(), None).await; // before anything exists
        assert_eq!(a.messages().iter().map(|m| type_of(m).to_string()).collect::<Vec<_>>(), ["hello", "snapshot_end"]);
        assert_eq!(a.messages()[0]["type"], json!("hello"));
        assert_eq!(a.messages()[0]["protocolVersion"], json!(2));

        let out = f.store.output(CID, SID);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None, Some(1_500_000)));
        // an init alone reports nothing; neither does a rendition without any event
        replay(&*po(&ro), &fe, &info, 0, 1);
        assert!(matches!(fe[0], Ev::Init { .. }));
        replay(&*out, &pe, &info, 0, 4); // init, segmentStart, ... the connection is announced with the primary
        a.wait_for(|| a.connection_ids().iter().any(|c| c == CID), 5000, "connection").await;
        assert_eq!(of_rendition(&a.of(CID), "1"), Vec::<Value>::new());
        assert_eq!(a.of(CID)[0]["type"], json!("stream"));
        let rs: Vec<Value> = a.of(CID)[0]["renditions"].as_array().unwrap().iter().map(|r| r["rendition"].clone()).collect();
        assert_eq!(rs, vec![json!("0")]);
        replay(&*out, &pe, &info, 4, pe.len());
        converged(&f, &a, CID).await;
        assert_eq!(of_rendition(&a.of(CID), "1"), Vec::<Value>::new()); // still nothing: no segmentStart of rendition 1 yet

        // rendition 1: the first events (init was reported above and held back), up to the middle of the outage
        replay(&*po(&ro), &fe, &info, 1, first_gap + 1);
        converged(&f, &a, CID).await;
        let mid = a.of(CID);
        let i_added = mid.iter().position(|m| m["type"] == json!("rendition_added")).unwrap();
        let added = &mid[i_added];
        assert!(added["discontinuitySequence"].is_u64());
        assert_eq!(
            added,
            &json!({
                "type": "rendition_added", "ver": ver_of(added), "connectionId": CID, "rendition": "1", "base": format!("live/{CID}/r1/"),
                "role": "transcode", "targetBitrate": 1_500_000, "discontinuitySequence": added["discontinuitySequence"],
            })
        );
        // consecutive: rendition_added, init, segment_start
        let (m1, m2) = (&mid[i_added + 1], &mid[i_added + 2]);
        assert_eq!((type_of(m1), m1["rendition"].clone(), type_of(m2), m2["rendition"].clone()), ("init", json!("1"), "segment_start", json!("1")));
        assert_eq!([ver_of(m1), ver_of(m2)], [ver_of(added) + 1, ver_of(added) + 2]);
        assert_eq!((m1["uri"].clone(), m1["version"].clone()), (json!("init-0.mp4"), json!(0)));
        // nothing of rendition 1 before its rendition_added
        assert!(!mid[..i_added].iter().any(|m| m["rendition"] == json!("1")));
        // the discontinuity sequence at its first segment equals the primary's count before it
        let first_seg = m2["msn"].as_u64().unwrap();
        let prior_disc = f.store.get(CID).unwrap().primary().view().segments.iter().filter(|s| s.msn < first_seg && s.discontinuity).count();
        assert_eq!(added["discontinuitySequence"], json!(prior_disc));
        assert!(mid.iter().any(|m| m["type"] == json!("part") && m["rendition"] == json!("1") && m["gap"] == json!(true))); // the first gap part, mid-outage
        assert!(!a.render(CID, "1").contains("PRELOAD-HINT")); // no hint in outage

        // the outage, recovery, and the removal at the end of the follower's input
        replay(&*po(&ro), &fe, &info, first_gap + 1, last_gap + 1);
        converged(&f, &a, CID).await;
        replay(&*po(&ro), &fe, &info, last_gap + 1, fe.len() - 1);
        converged(&f, &a, CID).await;
        replay(&*po(&ro), &fe, &info, fe.len() - 1, fe.len()); // end() = removal
        converged(&f, &a, CID).await;
        let removed = a.of_type("rendition_removed");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0], json!({"type": "rendition_removed", "ver": ver_of(&removed[0]), "connectionId": CID, "rendition": "1"}));
        let r1 = &a.conn(CID)["renditions"]["1"];
        assert_eq!((r1["ended"].clone(), r1["removed"].clone(), r1["hint"].clone()), (json!(true), json!(true), Value::Null));
        assert!(!a.render_master(CID).unwrap().contains("r1/"));
        assert_eq!(a.of_type("closed"), Vec::<Value>::new()); // the connection is still live

        // every incremental message names its rendition; gap parts and gap segments are flagged, media is not
        let inc: Vec<Value> = a.of(CID)[1..].to_vec();
        for m in &inc {
            if ["init", "segment_start", "part", "hint", "segment_end"].contains(&type_of(m)) {
                assert!(m["rendition"] == json!("0") || m["rendition"] == json!("1"), "{}", type_of(m));
            }
        }
        let gap_parts: Vec<&Value> = inc.iter().filter(|m| m["type"] == json!("part") && m["gap"] == json!(true)).collect();
        assert!(gap_parts.len() > 3);
        for g in gap_parts {
            assert_eq!((g["rendition"].clone(), g["bytes"].clone(), g["independent"].clone()), (json!("1"), json!(0), json!(false)));
            assert!(is_part_uri(g["uri"].as_str().unwrap()), "{}", g["uri"]);
        }
        assert!(inc.iter().filter(|m| m["type"] == json!("part") && m["rendition"] == json!("0")).all(|m| m.get("gap").is_none()));
        let gap_ends: Vec<&Value> = inc.iter().filter(|m| m["type"] == json!("segment_end") && m["gap"] == json!(true)).collect();
        assert!(!gap_ends.is_empty());
        assert!(gap_ends.iter().all(|m| m["rendition"] == json!("1")));
        assert!(inc.iter().filter(|m| m["type"] == json!("segment_end") && m["rendition"] == json!("1") && m.get("gap").is_none()).count() > 0);
        // rendition_removed follows every message of rendition 1, ver contiguous over the whole connection
        let mine = a.of(CID);
        let i_removed = mine.iter().position(|m| m["type"] == json!("rendition_removed")).unwrap();
        assert!(!mine[i_removed + 1..].iter().any(|m| m["rendition"] == json!("1")));
        for i in 1..mine.len() {
            assert_eq!(ver_of(&mine[i]), ver_of(&mine[i - 1]) + 1, "message {i} {}", type_of(&mine[i]));
        }

        // a second subscription after the removal: stream with both renditions, the removed one ended
        let b = open(&f, json!({"shard": {"k": 0, "n": 1}}), None).await;
        assert_eq!(b.messages().iter().map(|m| type_of(m).to_string()).collect::<Vec<_>>(), ["hello", "stream", "snapshot_end"]);
        let st = b.of_type("stream")[0].clone();
        assert_eq!(sorted_keys(&st), ["base", "connectionId", "ended", "partTarget", "renditions", "streamId", "targetDuration", "type", "ver"]);
        let rs = st["renditions"].as_array().unwrap();
        assert_eq!(rs.iter().map(|r| r["rendition"].clone()).collect::<Vec<_>>(), vec![json!("0"), json!("1")]);
        assert_eq!(sorted_keys(&rs[0]), ["base", "discontinuitySequence", "ended", "hint", "inits", "mediaSequence", "rendition", "role", "segments"]);
        assert_eq!(
            sorted_keys(&rs[1]),
            ["base", "discontinuitySequence", "ended", "hint", "inits", "mediaSequence", "removed", "rendition", "role", "segments", "targetBitrate"]
        );
        let rows: Vec<Value> = rs.iter().map(|r| json!([r["base"], r["role"], r["ended"]])).collect();
        assert_eq!(rows, vec![json!([format!("live/{CID}/"), "source", false]), json!([format!("live/{CID}/r1/"), "transcode", true])]);
        assert_eq!((rs[1]["removed"].clone(), rs[1]["hint"].clone(), rs[1]["targetBitrate"].clone()), (json!(true), Value::Null, json!(1_500_000)));
        let gap_seg: Vec<&Value> = rs[1]["segments"].as_array().unwrap().iter().filter(|s| s["parts"].as_array().unwrap().iter().any(|p| p["gap"] == json!(true))).collect();
        assert!(!gap_seg.is_empty());
        for s in gap_seg {
            for p in s["parts"].as_array().unwrap().iter().filter(|x| x["gap"] == json!(true)) {
                assert_eq!((p["gap"].clone(), p["bytes"].clone()), (json!(true), json!(0)));
            }
        }
        converged(&f, &b, CID).await;

        // the connection ends: closed once; the removed rendition stays removed and out of the master
        out.end();
        converged(&f, &a, CID).await;
        converged(&f, &b, CID).await;
        assert_eq!(a.of_type("closed").len(), 1);
        assert_eq!(b.of_type("closed").len(), 1);
        let conn = a.conn(CID);
        assert!(conn["renditions"].as_object().unwrap().values().all(|r| r["ended"] == json!(true)));
        assert!(a.render(CID, "0").ends_with("#EXT-X-ENDLIST\n"));
        let master = a.render_master(CID).unwrap();
        assert!(!master.contains("r1/"));
        // a subscription after the end: stream (ended) + closed, same master
        let c = open(&f, default_body(), None).await;
        assert_eq!(c.messages().iter().map(|m| type_of(m).to_string()).collect::<Vec<_>>(), ["hello", "stream", "closed", "snapshot_end"]);
        converged(&f, &c, CID).await;
        assert_eq!(c.render_master(CID).unwrap(), master);
        assert_eq!(master.matches("STREAM-INF").count(), 1);
        f.stop().await;
    })
    .await;
}

/// `V7: protocol v2 messages with two renditions, a gap and a removal` / a rendition announced later gets rendition_added + init + segment_start with consecutive ver; two renditions, hint and eviction converge (test/metadata-v2.test.ts:190)
#[tokio::test]
async fn a_rendition_announced_later_gets_rendition_added_init_segment_start_with_consecutive_ver_two_renditions_hint_and_eviction_converge()
 {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions {
            t: 1,
            ..Default::default()
        })
        .await; // 1 s TARGETDURATION: the window evicts after 3 s
        let a = open(&f, default_body(), None).await;
        let out = f.store.output(CID, SID);
        let p = Producer::new(out.clone());
        p.up_to(2);
        converged(&f, &a, CID).await;
        let ro = out.add_rendition(spec(RenditionRole::Compat, None, Some(6_000_000)));
        let q = Producer::new(po(&ro));
        q.init(0);
        q.init(1); // two inits before the first segment: both are reported, in order, before its segment_start
        q.segment_start(
            2,
            SegOpts {
                init_version: Some(1),
                ..Default::default()
            },
        );
        q.hint(2, 0);
        converged(&f, &a, CID).await;
        let mine = a.of(CID);
        let i = mine
            .iter()
            .position(|m| m["type"] == json!("rendition_added"))
            .unwrap();
        let got: Vec<Value> = mine[i..i + 4]
            .iter()
            .map(|m| {
                json!([
                    m["type"],
                    m.get("version")
                        .or(m.get("msn"))
                        .cloned()
                        .unwrap_or(Value::Null)
                ])
            })
            .collect();
        assert_eq!(
            got,
            vec![
                json!(["rendition_added", null]),
                json!(["init", 0]),
                json!(["init", 1]),
                json!(["segment_start", 2])
            ]
        );
        let vers: Vec<u64> = mine[i..i + 4].iter().map(ver_of).collect();
        assert_eq!(
            vers,
            [
                ver_of(&mine[i]),
                ver_of(&mine[i]) + 1,
                ver_of(&mine[i]) + 2,
                ver_of(&mine[i]) + 3
            ]
        );
        assert_eq!(
            (mine[i]["role"].clone(), mine[i]["targetBitrate"].clone()),
            (json!("compat"), json!(6_000_000))
        );
        assert!(mine[i].get("track").is_none());
        // both renditions run: parts, hints, segment ends with eviction
        for m in 2..9u64 {
            p.complete(m, 2);
            q.part(m, 0);
            q.hint(m, 1);
            q.part(m, 1);
            q.segment_end_fr(m, 1.0, 25.0);
            q.segment_start(
                m + 1,
                SegOpts {
                    init_version: Some(1),
                    ..Default::default()
                },
            );
            q.hint(m + 1, 0);
        }
        converged(&f, &a, CID).await;
        let ms = f
            .store
            .get(CID)
            .unwrap()
            .rendition("1")
            .unwrap()
            .view()
            .media_sequence;
        assert!(ms > 2); // evicted on its own
        assert_eq!(a.conn(CID)["renditions"]["1"]["mediaSequence"], json!(ms));
        // later subscriber, same state; track number is carried
        let t = out.add_rendition(spec(RenditionRole::Track, Some(3), None));
        Producer::new(po(&t)).init(0);
        Producer::new(po(&t)).segment_start(0, SegOpts::default());
        converged(&f, &a, CID).await;
        let last = a.of_type("rendition_added").pop().unwrap();
        assert_eq!(
            (
                last["rendition"].clone(),
                last["role"].clone(),
                last["track"].clone()
            ),
            (json!("2"), json!("track"), json!(3))
        );
        let b = open(&f, default_body(), None).await;
        converged(&f, &b, CID).await;
        let rows: Vec<(Value, Option<Value>)> = b.of_type("stream")[0]["renditions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["rendition"].clone(), r.get("track").cloned()))
            .collect();
        assert_eq!(
            rows,
            vec![
                (json!("0"), None),
                (json!("1"), None),
                (json!("2"), Some(json!(3)))
            ]
        );
        f.stop().await;
    })
    .await;
}

/// `V7: protocol v2 messages with two renditions, a gap and a removal` / the v1 filter and a connection that never became visible are unchanged by renditions (test/metadata-v2.test.ts:235)
#[tokio::test]
async fn the_v1_filter_and_a_connection_that_never_became_visible_are_unchanged_by_renditions() {
    in_local(async {
        let f = start_hub_server(HubFixtureOptions {
            t: 1,
            ..Default::default()
        })
        .await;
        let s = open(&f, json!({"streamIds": ["other"]}), None).await;
        let out = f.store.output(CID, SID);
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None, None));
        Producer::new(po(&ro)).up_to(1); // a rendition with output, but no primary output: the connection is not visible
        out.end();
        Producer::new(f.store.output("c2", "other")).up_to(1);
        s.wait_for(|| s.connection_ids().iter().any(|c| c == "c2"), 5000, "c2")
            .await;
        assert_eq!(s.of(CID), Vec::<Value>::new());
        assert!(f.store.snapshot(CID).is_none());
        let c2 = f.store.output("c2", "other");
        let ro2 = c2.add_rendition(spec(RenditionRole::Transcode, None, None));
        Producer::new(po(&ro2)).up_to(1);
        converged(&f, &s, "c2").await;
        assert!(s.of("c2").iter().all(|m| m["connectionId"] == json!("c2")));
        let none = open(&f, json!({"streamIds": ["nobody"]}), None).await;
        sleep(30).await;
        assert_eq!(
            none.messages()
                .iter()
                .map(|m| type_of(m).to_string())
                .collect::<Vec<_>>(),
            ["hello", "snapshot_end"]
        );
        f.stop().await;
    })
    .await;
}

/// A store whose observer is NOT the hub: the hub only learns of the connection through `change` calls made by the test.
async fn rig() -> (HlsStore, MetadataHub, Pipe) {
    let logger = create_logger(Some(Rc::new(|_: &str| {})), None, None);
    let mut cfg = hls();
    cfg.max_segment_duration_sec = 1;
    cfg.window_sec = 3;
    let store = HlsStore::new(StoreOptions {
        hls: cfg,
        logger: Some(logger.clone()),
        mono: None,
    });
    let hub = MetadataHub::new(MetadataHubOptions {
        node_id: "n".into(),
        boot_id: "b".into(),
        metadata: metadata_config(100, 1, 30000, 60000),
        store: Rc::new(store.clone()),
        logger,
        backlog_threshold_bytes: None,
        mono: None,
    })
    .unwrap();
    let res = Pipe::subscribe(&hub, &json!({"streamIds": [SID]}).to_string()).await;
    (store, hub, res)
}

fn changes() -> Vec<StoreChange> {
    let r = || "1".to_string();
    vec![
        StoreChange::RenditionAdded {
            rendition: r(),
            role: RenditionRole::Transcode,
            track: None,
            target_bitrate: None,
            discontinuity_sequence: 0,
        },
        StoreChange::RenditionRemoved { rendition: r() },
        StoreChange::Init {
            rendition: r(),
            version: 0,
            info: InitInfo {
                codecs: "c".into(),
                width: 1,
                height: 2,
                channels: 2,
                sample_rate: 48000,
            },
        },
        StoreChange::SegmentStart {
            rendition: r(),
            msn: 0,
            init_version: 0,
            discontinuity: false,
            program_date_time: 0,
        },
        StoreChange::Part {
            rendition: r(),
            msn: 0,
            index: 0,
            duration_sec: 0.5,
            independent: false,
            bytes: 0,
            gap: true,
        },
        StoreChange::Hint {
            rendition: r(),
            msn: 0,
            index: 1,
        },
        StoreChange::SegmentEnd {
            rendition: r(),
            msn: 0,
            duration_sec: 1.0,
            bitrate: 0.0,
            frame_rate: 0.0,
            media_sequence: 0,
            discontinuity_sequence: 0,
            gap: true,
        },
    ]
}

fn types(v: &[Value]) -> Vec<String> {
    v.iter().map(|m| type_of(m).to_string()).collect()
}

/// `V7: the hub's unknown-connection rule applies to every change type` / an unknown connection gets its stream snapshot first (nothing else); afterwards contained changes are dropped and newer ones sent (test/metadata-v2.test.ts:278)
#[tokio::test]
async fn an_unknown_connection_gets_its_stream_snapshot_first_nothing_else_afterwards_contained_changes_are_dropped_and_newer_ones_sent()
 {
    in_local(async {
        for (i, change) in changes().iter().enumerate() {
            let (store, hub, res) = rig().await;
            let cid = format!("c{i}");
            let out = store.output(&cid, SID);
            Producer::new(out.clone()).up_to(1);
            let ro = out.add_rendition(spec(RenditionRole::Transcode, None, None));
            Producer::new(po(&ro)).up_to(1);
            let snap = store.snapshot(&cid).unwrap();
            let before = res.lines().len();
            let flat = |res: &Pipe| -> Vec<Value> {
                res.lines()[before..].iter().flatten().cloned().collect()
            };
            // an unknown connection: the stream snapshot (which contains the change) and nothing else, whatever the change type
            StoreObserver::change(&hub, &cid, SID, snap.ver, change).unwrap();
            sleep(15).await;
            let first = flat(&res);
            assert_eq!(types(&first), ["stream"], "unknown {}", change.type_name());
            assert_eq!(first[0], wire(&stream_message(&cid, &snap)));
            // now known: a change contained in the snapshot is not sent again, a newer one is, as its own message
            StoreObserver::change(&hub, &cid, SID, snap.ver, change).unwrap();
            sleep(15).await;
            assert_eq!(
                types(&flat(&res)),
                ["stream"],
                "contained {}",
                change.type_name()
            );
            StoreObserver::change(&hub, &cid, SID, snap.ver + 1, change).unwrap();
            sleep(15).await;
            let rest = flat(&res);
            let want = change_message(&cid, 0, change);
            assert_eq!(
                types(&rest),
                ["stream".to_string(), type_of(&want).to_string()],
                "newer {}",
                change.type_name()
            );
            assert_eq!(rest[1], wire(&change_message(&cid, snap.ver + 1, change)));
            hub.close(100).await;
        }
    })
    .await;
}

/// `V7: the hub's unknown-connection rule applies to every change type` / an ended change for an unknown connection: stream, then closed (test/metadata-v2.test.ts:306)
#[tokio::test]
async fn an_ended_change_for_an_unknown_connection_stream_then_closed() {
    in_local(async {
        let (store, hub, res) = rig().await;
        let out = store.output("e1", SID);
        Producer::new(out.clone()).up_to(1);
        out.end();
        let snap = store.snapshot("e1").unwrap();
        let before = res.lines().len();
        StoreObserver::change(&hub, "e1", SID, snap.ver, &StoreChange::Ended).unwrap();
        sleep(15).await;
        let got: Vec<Value> = res.lines()[before..].iter().flatten().cloned().collect();
        assert_eq!(types(&got), ["stream", "closed"]);
        hub.close(100).await;
    })
    .await;
}

/// `V7: coalescing with renditions (slow subscriber, real TCP)` / a non-reading client: latest stream with all renditions after resuming; a rendition removed and one added while coalescing converge (test/metadata-v2.test.ts:323)
#[tokio::test]
async fn a_non_reading_client_latest_stream_with_all_renditions_after_resuming_a_rendition_removed_and_one_added_while_coalescing_converge()
 {
    in_local(async {
        let live = format!("live-{}", "x".repeat(1500));
        let f = start_hub_server(HubFixtureOptions {
            n: 20,
            t: 5,
            backlog_threshold_bytes: Some(65536),
            hls: Some(Box::new(|h| {
                h.max_segment_duration_sec = 4;
                h.window_sec = 12;
            })),
            ..Default::default()
        })
        .await;
        let out = f.store.output(&live, "live-stream");
        let ro = out.add_rendition(spec(RenditionRole::Transcode, None, Some(900_000)));
        let pp = Producer::new(out.clone());
        let rp = Producer::new(po(&ro));
        for p in [&pp, &rp] {
            p.init(0);
            p.segment_start(0, SegOpts::default());
            p.hint(0, 0);
        }
        let (msn, idx, ops) = (Cell::new(0u64), Cell::new(0u32), Cell::new(0u64));
        let step = || {
            for p in [&pp, &rp] {
                p.part(msn.get(), idx.get());
                if idx.get() < 3 {
                    p.hint(msn.get(), idx.get() + 1);
                } else {
                    p.segment_end(msn.get(), 2.0);
                }
            }
            if idx.get() < 3 {
                idx.set(idx.get() + 1);
            } else {
                msn.set(msn.get() + 1);
                idx.set(0);
                for p in [&pp, &rp] {
                    p.segment_start(msn.get(), SegOpts::default());
                    p.hint(msn.get(), 0);
                }
            }
            ops.set(ops.get() + 1);
        };
        let sub = Subscriber::open(
            &f,
            &json!({"streamIds": ["live-stream"]}),
            SubOpts::mode(Mode::Paused),
        )
        .await;
        until(|| f.hub.stats().len() == 1, 3000, "subscription").await;
        let coalescing = || f.hub.stats()[0].coalescing;
        while !coalescing() {
            assert!(ops.get() <= 200000, "no backpressure");
            for _ in 0..10 {
                step();
            }
            settle().await;
        }
        // while coalescing: rendition 1 is removed, rendition 2 appears, the stream goes on
        po(&ro).end();
        let r2 = out.add_rendition(spec(RenditionRole::Track, Some(1), None));
        let r2p = Producer::new(po(&r2));
        r2p.init(0);
        r2p.segment_start(msn.get(), SegOpts::default());
        r2p.part(msn.get(), 0);
        for i in 0..100 {
            // only the primary goes on (rendition 1 is removed)
            pp.part(msn.get(), idx.get());
            if idx.get() < 3 {
                idx.set(idx.get() + 1);
                pp.hint(msn.get(), idx.get());
            } else {
                pp.segment_end(msn.get(), 2.0);
                msn.set(msn.get() + 1);
                idx.set(0);
                pp.segment_start(msn.get(), SegOpts::default());
                pp.hint(msn.get(), 0);
            }
            if i % 20 == 0 {
                settle().await;
            }
        }
        assert!(coalescing());
        assert_eq!(f.hub.stats()[0].queued, 0);
        sub.resume();
        sub.wait_for(|| !coalescing(), 15000, "leave coalescing")
            .await;
        let ver = || f.store.snapshot(&live).unwrap().ver;
        sub.wait_for(|| sub.last_ver(&live) == Some(ver()), 15000, "converge")
            .await;
        assert_eq!(sub.error(), None);
        converged(&f, &sub, &live).await;
        let conn = sub.conn(&live);
        let keys: Vec<&String> = conn["renditions"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["0", "1", "2"]);
        assert_eq!(
            (
                conn["renditions"]["1"]["ended"].clone(),
                conn["renditions"]["1"]["removed"].clone()
            ),
            (json!(true), json!(true))
        );
        assert_eq!(conn["renditions"]["2"]["ended"], json!(false));
        assert!(
            sub.of(&live)
                .iter()
                .filter(|m| m["type"] == json!("stream"))
                .count()
                >= 2
        );
        // incrementals apply again on all renditions
        r2p.part(msn.get(), 1);
        sub.wait_for(
            || sub.last_ver(&live) == Some(ver()),
            5000,
            "post-resume incrementals",
        )
        .await;
        converged(&f, &sub, &live).await;
        assert_eq!(sub.error(), None);
        // closed is never lost
        out.end();
        sub.wait_for(|| sub.of_type("closed").len() == 1, 5000, "closed")
            .await;
        assert_eq!(
            sub.of(&live)
                .iter()
                .filter(|m| m["type"] == json!("closed"))
                .count(),
            1
        );
        assert!(
            sub.conn(&live)["renditions"]
                .as_object()
                .unwrap()
                .values()
                .all(|r| r["ended"] == json!(true))
        );
        f.stop().await;
    })
    .await;
}
