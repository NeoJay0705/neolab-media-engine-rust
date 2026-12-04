//! RT: translation of `test/transcode-plan.test.ts` (Node engine v0.1.0). Case names follow the Node titles.
//! P9c T7: V8 (hook ladder validation, T2 plan, compatibility rendition, resolution change).
//!
//! The Node file has 11 `it` blocks; the `for (const [name, ladder] of invalid)` loop (24 rows, one generated test each)
//! is one Rust test here that runs every row (the failing row is named in the assertion message).

mod helpers;

use helpers::{StubReply, in_local, start_stub_hook};
use neolab_media_engine::admission::hook::{HookDenyDetail, HookRequest, HookResult, call_hook};
use neolab_media_engine::config::HookConfig;
use neolab_media_engine::transcode::plan::{
    AudioCodec, PlanOptions, PlanSource, PlannedAudio, PlannedRendition, RenditionRole, Size,
    VideoCodec, plan_has_work, plan_transcode, plan_units, update_plan,
};
use neolab_media_engine::transcode::types::LadderEntry;
use serde_json::{Value, json};

async fn hook(body: Value) -> HookResult {
    let s = start_stub_hook(move |_| StubReply::json(&body)).await;
    let r = call_hook(
        &HookConfig {
            url: s.url.clone(),
            secret: "s".into(),
            timeout_ms: 2000,
            max_concurrent: 100,
        },
        &HookRequest {
            connection_id: "c".into(),
            node_id: "n".into(),
            boot_id: "b".into(),
            app: "live".into(),
            stream_key: "k".into(),
            remote_address: "r".into(),
        },
        None,
    )
    .await;
    s.close();
    r
}

fn e() -> Value {
    json!({ "height": 720, "bitrate": 2_500_000, "maxFrameRate": 30 })
}

/// `{ ...E, <key>: <value> }`
fn e_with(key: &str, value: Value) -> Value {
    let mut o = e();
    o[key] = value;
    o
}

fn allow(transcode: Value) -> Value {
    json!({ "allow": true, "streamId": "s1", "transcode": transcode })
}

fn le(height: u32, bitrate: u32, max_frame_rate: u32) -> LadderEntry {
    LadderEntry {
        height,
        bitrate,
        max_frame_rate,
    }
}

fn allowed(transcode: Vec<LadderEntry>) -> HookResult {
    HookResult::Allowed {
        stream_id: "s1".into(),
        transcode,
        record: false,
    }
}

// ---------------------------------------------------------------- V8 hook ladder (R4.6, D19)

/// Node: "a valid ladder is returned as parsed; absent and [] mean no transcoding" (test/transcode-plan.test.ts:30)
#[tokio::test]
async fn a_valid_ladder_is_returned_as_parsed_absent_and_mean_no_transcoding() {
    in_local(async {
        let ladder = json!([e(), { "height": 480, "bitrate": 1_200_000, "maxFrameRate": 30 }]);
        assert_eq!(
            hook(allow(ladder)).await,
            allowed(vec![le(720, 2_500_000, 30), le(480, 1_200_000, 30)])
        );
        assert_eq!(
            hook(json!({ "allow": true, "streamId": "s1" })).await,
            allowed(vec![])
        );
        assert_eq!(hook(allow(json!([]))).await, allowed(vec![]));
    })
    .await;
}

/// Node: "the bounds themselves are valid: heights 144 and 4320, bitrates 100000 and 50000000, frame rates 1 and 120, 8 entries" (test/transcode-plan.test.ts:37)
#[tokio::test]
async fn the_bounds_themselves_are_valid_heights_144_and_4320_bitrates_100000_and_50000000_frame_rates_1_and_120_8_entries()
 {
    in_local(async {
        let edge = json!([
            { "height": 144, "bitrate": 100_000, "maxFrameRate": 1 },
            { "height": 4320, "bitrate": 50_000_000, "maxFrameRate": 120 },
        ]);
        assert_eq!(
            hook(allow(edge)).await,
            allowed(vec![le(144, 100_000, 1), le(4320, 50_000_000, 120)])
        );
        let eight = Value::Array((0..8).map(|_| e()).collect());
        assert!(matches!(
            hook(allow(eight)).await,
            HookResult::Allowed { .. }
        ));
    })
    .await;
}

/// Node: "invalid: ${name} -> deny hook_invalid" (test/transcode-plan.test.ts:74, generated for the 24 rows of `invalid` at :48-71)
#[tokio::test]
async fn invalid_name_deny_hook_invalid() {
    let nine = Value::Array((0..9).map(|_| e()).collect());
    let invalid: Vec<(&str, Value)> = vec![
        ("not an array (object)", json!({})),
        ("not an array (string)", json!("720")),
        ("null", Value::Null),
        ("a number", json!(3)),
        ("9 entries", nine),
        ("entry null", json!([null])),
        ("entry number", json!([720])),
        ("entry array", json!([[720, 1, 1]])),
        (
            "height missing",
            json!([{ "bitrate": 1_000_000, "maxFrameRate": 30 }]),
        ),
        (
            "bitrate missing",
            json!([{ "height": 720, "maxFrameRate": 30 }]),
        ),
        (
            "maxFrameRate missing",
            json!([{ "height": 720, "bitrate": 1_000_000 }]),
        ),
        ("height fractional", json!([e_with("height", json!(720.5))])),
        ("height string", json!([e_with("height", json!("720"))])),
        ("height odd", json!([e_with("height", json!(721))])),
        ("height below 144", json!([e_with("height", json!(142))])),
        ("height above 4320", json!([e_with("height", json!(4322))])),
        (
            "bitrate fractional",
            json!([e_with("bitrate", json!(1_000_000.5))]),
        ),
        (
            "bitrate below 100000",
            json!([e_with("bitrate", json!(99_999))]),
        ),
        (
            "bitrate above 50000000",
            json!([e_with("bitrate", json!(50_000_001))]),
        ),
        ("bitrate null", json!([e_with("bitrate", Value::Null)])),
        ("maxFrameRate 0", json!([e_with("maxFrameRate", json!(0))])),
        (
            "maxFrameRate 121",
            json!([e_with("maxFrameRate", json!(121))]),
        ),
        (
            "maxFrameRate fractional (29.97)",
            json!([e_with("maxFrameRate", json!(29.97))]),
        ),
        (
            "one bad entry among good ones",
            json!([e(), e_with("height", json!(143)), e()]),
        ),
    ];
    assert_eq!(invalid.len(), 24);
    in_local(async {
        for (name, ladder) in invalid {
            assert_eq!(
                hook(allow(ladder)).await,
                HookResult::Denied {
                    detail: HookDenyDetail::HookInvalid
                },
                "invalid: {name} -> deny hook_invalid"
            );
        }
    })
    .await;
}

// ---------------------------------------------------------------- V8 T2 plan (D19, R5.9, R5.10)

const OPTS: PlanOptions = PlanOptions {
    compat_bitrate_kbps: 6000,
    audio_bitrate_kbps: 128,
};

fn ladder() -> Vec<LadderEntry> {
    vec![
        le(720, 2_500_000, 30),
        le(480, 1_200_000, 30),
        le(360, 700_000, 30),
    ]
}

/// Node `src(o)`: defaults `{ width: 1280, height: 720, videoCodec: "avc1", audioCodec: "aac", multitrack: false, h264Tracks: [] }`.
fn src() -> PlanSource {
    PlanSource {
        width: 1280,
        height: 720,
        video_codec: VideoCodec::Avc1,
        audio_codec: AudioCodec::Aac,
        multitrack: false,
        h264_tracks: vec![],
    }
}

fn size(width: u32, height: u32) -> PlanSource {
    PlanSource {
        width,
        height,
        ..src()
    }
}

fn transcode_r(key: &str, width: u32, height: u32, bitrate: u64, fps: u32) -> PlannedRendition {
    PlannedRendition {
        key: key.into(),
        role: RenditionRole::Transcode,
        width,
        height,
        bitrate,
        max_frame_rate: Some(fps),
    }
}

fn compat_r(width: u32, height: u32, bitrate: u64) -> PlannedRendition {
    PlannedRendition {
        key: "compat".into(),
        role: RenditionRole::Compat,
        width,
        height,
        bitrate,
        max_frame_rate: None,
    }
}

fn role_height(p: &[PlannedRendition]) -> Vec<(RenditionRole, u32)> {
    p.iter().map(|r| (r.role, r.height)).collect()
}

use RenditionRole::{Compat, Transcode};

/// Node: "a 720p H.264 source drops the 720 entry and keeps 480 and 360 (widths follow the source aspect, even); no compat, AAC passes" (test/transcode-plan.test.ts:89)
#[test]
fn a_720p_h264_source_drops_the_720_entry_and_keeps_480_and_360_widths_follow_the_source_aspect_even_no_compat_aac_passes()
 {
    let p = plan_transcode(&ladder(), &src(), &OPTS);
    assert_eq!(
        p.renditions,
        vec![
            transcode_r("t1", 854, 480, 1_200_000, 30),
            transcode_r("t2", 640, 360, 700_000, 30),
        ]
    );
    assert!(!p.audio.transcode);
    assert_eq!(plan_units(&p), 2);
}

/// Node: "entries at or above the source height are dropped (equal height too); nothing above the source is ever produced" (test/transcode-plan.test.ts:99)
#[test]
fn entries_at_or_above_the_source_height_are_dropped_equal_height_too_nothing_above_the_source_is_ever_produced()
 {
    let mut l = vec![le(1080, 5_000_000, 30)];
    l.extend(ladder());
    let p = plan_transcode(&l, &size(1920, 1080), &OPTS);
    assert_eq!(
        p.renditions.iter().map(|r| r.height).collect::<Vec<_>>(),
        vec![720, 480, 360]
    );
    assert_eq!(
        plan_transcode(&ladder(), &size(640, 360), &OPTS).renditions,
        vec![]
    );
    assert_eq!(
        plan_units(&plan_transcode(&ladder(), &size(640, 360), &OPTS)),
        0
    );
}

/// Node: "HEVC and AV1 sources get a compat rendition at the source size with compatBitrateKbps and the source frame rate (first, then the ladder)" (test/transcode-plan.test.ts:106)
#[test]
fn hevc_and_av1_sources_get_a_compat_rendition_at_the_source_size_with_compat_bitrate_kbps_and_the_source_frame_rate_first_then_the_ladder()
 {
    for video_codec in [VideoCodec::Hvc1, VideoCodec::Av01] {
        let p = plan_transcode(
            &ladder(),
            &PlanSource {
                video_codec,
                ..size(1920, 1080)
            },
            &PlanOptions {
                compat_bitrate_kbps: 4000,
                ..OPTS
            },
        );
        assert_eq!(p.renditions[0], compat_r(1920, 1080, 4_000_000));
        assert_eq!(
            role_height(&p.renditions[1..]),
            vec![(Transcode, 720), (Transcode, 480), (Transcode, 360)]
        );
        assert_eq!(plan_units(&p), 4);
    }
    let roles: Vec<_> = plan_transcode(
        &[],
        &PlanSource {
            video_codec: VideoCodec::Hvc1,
            ..src()
        },
        &OPTS,
    )
    .renditions
    .iter()
    .map(|r| r.role)
    .collect();
    assert_eq!(roles, vec![Compat]);
}

/// Node: "non-AAC audio needs the AAC encoder: +1 unit and audio.transcode, at the configured bitrate" (test/transcode-plan.test.ts:116)
#[test]
fn non_aac_audio_needs_the_aac_encoder_1_unit_and_audio_transcode_at_the_configured_bitrate() {
    for audio_codec in [AudioCodec::Opus, AudioCodec::Flac, AudioCodec::Ac3] {
        let p = plan_transcode(
            &[],
            &PlanSource {
                audio_codec,
                ..src()
            },
            &PlanOptions {
                audio_bitrate_kbps: 96,
                ..OPTS
            },
        );
        assert_eq!(
            p.audio,
            PlannedAudio {
                transcode: true,
                bitrate: 96_000
            }
        );
        assert_eq!(plan_units(&p), 1);
        assert!(plan_has_work(&p));
    }
    assert!(!plan_has_work(&plan_transcode(&[], &src(), &OPTS)));
}

/// Node: "multitrack input ignores the ladder (R5.9); H.264 primary: nothing to do" (test/transcode-plan.test.ts:126)
#[test]
fn multitrack_input_ignores_the_ladder_r5_9_h264_primary_nothing_to_do() {
    let p = plan_transcode(
        &ladder(),
        &PlanSource {
            multitrack: true,
            ..size(1920, 1080)
        },
        &OPTS,
    );
    assert_eq!(p.renditions, vec![]);
    assert!(!plan_has_work(&p));
}

/// Node: "multitrack whose top-resolution track is not H.264 gets compat; an H.264 track at the primary's size makes it unnecessary" (test/transcode-plan.test.ts:132)
#[test]
fn multitrack_whose_top_resolution_track_is_not_h264_gets_compat_an_h264_track_at_the_primarys_size_makes_it_unnecessary()
 {
    let hevc_top = PlanSource {
        video_codec: VideoCodec::Hvc1,
        multitrack: true,
        ..size(1920, 1080)
    };
    assert_eq!(
        role_height(&plan_transcode(&ladder(), &hevc_top, &OPTS).renditions),
        vec![(Compat, 1080)]
    );
    // a lower H.264 track is not at the top resolution
    let lower = PlanSource {
        h264_tracks: vec![Size {
            width: 1280,
            height: 720,
        }],
        ..hevc_top.clone()
    };
    assert_eq!(
        plan_transcode(&ladder(), &lower, &OPTS)
            .renditions
            .iter()
            .map(|r| r.role)
            .collect::<Vec<_>>(),
        vec![Compat]
    );
    let top = PlanSource {
        h264_tracks: vec![Size {
            width: 1920,
            height: 1080,
        }],
        ..hevc_top
    };
    assert_eq!(plan_transcode(&ladder(), &top, &OPTS).renditions, vec![]);
}

// ---------------------------------------------------------------- V8 source resolution change (D19 plan.update)

/// Node: "compat follows the new resolution; renditions no longer below the source are removed (they release units); none are added" (test/transcode-plan.test.ts:141)
#[test]
fn compat_follows_the_new_resolution_renditions_no_longer_below_the_source_are_removed_they_release_units_none_are_added()
 {
    let hevc = |w, h| PlanSource {
        video_codec: VideoCodec::Hvc1,
        ..size(w, h)
    };
    let plan = plan_transcode(&ladder(), &hevc(1920, 1080), &OPTS); // compat 1080 + 720 + 480 + 360
    assert_eq!(plan_units(&plan), 4);

    let down = update_plan(&plan, &hevc(854, 480));
    assert_eq!(
        down.removed.iter().map(|r| r.height).collect::<Vec<_>>(),
        vec![720, 480]
    );
    assert_eq!(down.retargeted, Some(compat_r(854, 480, 6_000_000)));
    assert_eq!(
        down.plan
            .renditions
            .iter()
            .map(|r| (r.role, r.height, r.width))
            .collect::<Vec<_>>(),
        vec![(Compat, 480, 854), (Transcode, 360, 640)]
    );
    assert_eq!(plan_units(&down.plan), 2);
    assert_eq!(down.plan.source.height, 480);

    // back up: the removed ones do not come back; compat follows
    let up = update_plan(&down.plan, &hevc(3840, 2160));
    assert_eq!(up.removed, vec![]);
    assert_eq!(
        role_height(&up.plan.renditions),
        vec![(Compat, 2160), (Transcode, 360)]
    );
}

/// Node: "a plan without compat only loses renditions; the audio decision is kept" (test/transcode-plan.test.ts:158)
#[test]
fn a_plan_without_compat_only_loses_renditions_the_audio_decision_is_kept() {
    let opus = |w, h| PlanSource {
        audio_codec: AudioCodec::Opus,
        ..size(w, h)
    };
    let plan = plan_transcode(&ladder(), &opus(1280, 720), &OPTS); // 480, 360 + audio
    let u = update_plan(&plan, &opus(640, 360));
    assert_eq!(u.retargeted, None);
    assert_eq!(
        u.removed.iter().map(|r| r.height).collect::<Vec<_>>(),
        vec![480, 360]
    );
    assert_eq!(u.plan.renditions, vec![]);
    assert!(u.plan.audio.transcode);
    assert_eq!(plan_units(&u.plan), 1);
}
