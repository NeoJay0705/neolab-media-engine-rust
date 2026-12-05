//! Translation of `test/ertmp-connect.test.ts` (Node engine v0.1.0): E-RTMP signalling on `connect` and in the `_result`
//! (design P9 §6, D6, R3.20). All 5 cases are translated: lines 29, 46 (M3-T3: encoder cpu / gpu), 54, 59 and 76.

mod helpers;

use helpers::harness::*;
use helpers::rtmp_client::{RawRtmpClient, amf_to_json};
use neolab_media_engine::rtmp::amf0::{Amf0Object, Amf0Value as V, decode_all};
use serde_json::{Value, json};

struct Connected {
    engine: Engine,
    client: RawRtmpClient,
    result: Vec<V>,
    info: V,
}

impl Connected {
    /// The `afterEach` cleanups, in reverse order of registration: the client, then the engine.
    async fn finish(self) {
        self.client.destroy();
        self.engine.stop().await;
    }
}

fn obj(a: Vec<(&str, V)>) -> V {
    let mut o = Amf0Object::new();
    for (k, v) in a {
        o.insert(k, v);
    }
    V::Object(o)
}

fn s(x: &str) -> V {
    V::String(x.to_string())
}

async fn connect_with_config(transcode: Value) -> Connected {
    connect_with(vec![], Some(transcode)).await
}

async fn connect_with(extra: Vec<(&str, V)>, transcode: Option<Value>) -> Connected {
    let engine = start_engine(EngineOptions {
        hook_url: Some("http://127.0.0.1:1/hook".into()),
        transcode,
        ..Default::default()
    })
    .await;
    let client = RawRtmpClient::connect(engine.port).await.unwrap();
    client.handshake().await;
    let mut app = vec![("app", s("live")), ("tcUrl", s("rtmp://127.0.0.1/live"))];
    app.extend(extra);
    client.send_command(0, &[s("connect"), V::Number(1.0), obj(app)]);
    wait_until(
        || client.messages().iter().any(|m| m.type_id == 20),
        10000,
        "connect result",
    )
    .await;
    let result = decode_all(
        &client
            .messages()
            .iter()
            .find(|m| m.type_id == 20)
            .unwrap()
            .payload,
    )
    .unwrap();
    let info = result[3].clone();
    Connected {
        engine,
        client,
        result,
        info,
    }
}

fn caps(r: &[V]) -> &V {
    &r[2]
}

fn caps_field(r: &[V], name: &str) -> V {
    match caps(r) {
        V::Object(o) => o.get(name).cloned().unwrap(),
        _ => panic!("caps is not an object"),
    }
}

fn sorted_keys(v: &V) -> Vec<String> {
    let V::Object(o) = v else {
        panic!("not an object")
    };
    let mut k: Vec<String> = o.keys().into_iter().map(String::from).collect();
    k.sort();
    k
}

/// `a plain (legacy) connect: _result keeps fmsVer / capabilities / status and adds the server's E-RTMP support` (ertmp-connect.test.ts:29)
#[tokio::test]
async fn a_plain_legacy_connect_result_keeps_fms_ver_capabilities_status_and_adds_the_servers_e_rtmp_support()
 {
    run(5000, async {
        let c = connect_with(vec![], None).await;
        assert_eq!(c.result[0], s("_result"));
        assert_eq!(c.result[1], V::Number(1.0));
        assert_match_object(
            &amf_to_json(&c.info),
            json!({ "level": "status", "code": "NetConnection.Connect.Success", "objectEncoding": 0 }),
        );
        assert_match_object(
            &amf_to_json(caps(&c.result)),
            json!({
                "fmsVer": "FMS/3,0,1,123",
                "capabilities": 31,
                "capsEx": 6, // ModEx (4) + Multitrack (2)
                "videoFourCcInfoMap": { "avc1": 4, "hvc1": 4, "av01": 4 }, // CanForward
                "audioFourCcInfoMap": { "mp4a": 4 },
            }),
        );
        // nothing else is advertised
        assert_eq!(
            sorted_keys(&caps_field(&c.result, "videoFourCcInfoMap")),
            ["av01", "avc1", "hvc1"]
        );
        let V::Object(a) = caps_field(&c.result, "audioFourCcInfoMap") else {
            panic!()
        };
        assert_eq!(a.keys(), ["mp4a"]);
        c.finish().await;
    })
    .await;
}

/// `with transcode.encoder cpu or gpu the _result adds Opus, fLaC and ac-3 as CanDecode (1); mp4a stays CanForward (4); the video map is unchanged (D6, R3.18)` (ertmp-connect.test.ts:46)
#[tokio::test]
async fn with_transcode_encoder_cpu_or_gpu_the_result_adds_opus_f_lac_and_ac_3_as_can_decode_1_mp4a_stays_can_forward_4_the_video_map_is_unchanged_d6_r3_18()
 {
    run(5000, async {
        for encoder in ["cpu", "gpu"] {
            let e = connect_with_config(json!({ "encoder": encoder, "maxEncoders": 1 })).await;
            assert_match_object(
                &amf_to_json(caps(&e.result)),
                json!({
                    "capsEx": 6,
                    "videoFourCcInfoMap": { "avc1": 4, "hvc1": 4, "av01": 4 },
                    "audioFourCcInfoMap": { "mp4a": 4, "Opus": 1, "fLaC": 1, "ac-3": 1 },
                }),
            );
            assert_eq!(
                sorted_keys(&caps_field(&e.result, "audioFourCcInfoMap")),
                ["Opus", "ac-3", "fLaC", "mp4a"]
            );
            e.finish().await;
        }
    })
    .await;
}

/// `with transcode.encoder none (explicit) the audio map is mp4a only` (ertmp-connect.test.ts:54)
#[tokio::test]
async fn with_transcode_encoder_none_explicit_the_audio_map_is_mp4a_only() {
    run(5000, async {
        let e = connect_with_config(json!({ "encoder": "none" })).await;
        assert_eq!(
            caps_field(&e.result, "audioFourCcInfoMap"),
            obj(vec![("mp4a", V::Number(4.0))])
        );
        e.finish().await;
    })
    .await;
}

/// `fourCcList, videoFourCcInfoMap, audioFourCcInfoMap and capsEx from the client are accepted and ignored (same _result)` (ertmp-connect.test.ts:59)
#[tokio::test]
async fn four_cc_list_video_four_cc_info_map_audio_four_cc_info_map_and_caps_ex_from_the_client_are_accepted_and_ignored_same_result()
 {
    run(5000, async {
        let plain = connect_with(vec![], None).await;
        let e = connect_with(
            vec![
                (
                    "fourCcList",
                    V::Array(
                        [
                            "av01", "vp09", "vp08", "hvc1", "avc1", "ac-3", "ec-3", "Opus", ".mp3",
                            "fLaC", "mp4a", "*",
                        ]
                        .iter()
                        .map(|x| s(x))
                        .collect(),
                    ),
                ),
                (
                    "videoFourCcInfoMap",
                    obj(vec![
                        ("*", V::Number(4.0)),
                        ("vp09", V::Number(3.0)),
                        ("av01", V::Number(7.0)),
                    ]),
                ),
                (
                    "audioFourCcInfoMap",
                    obj(vec![("*", V::Number(4.0)), ("Opus", V::Number(3.0))]),
                ),
                ("capsEx", V::Number(15.0)),
            ],
            None,
        )
        .await;
        assert_eq!(e.result[0], s("_result"));
        assert_match_object(
            &amf_to_json(&e.info),
            json!({ "code": "NetConnection.Connect.Success" }),
        );
        assert_eq!(caps(&e.result), caps(&plain.result));
        // the connection stays usable
        e.client
            .send_command(0, &[s("createStream"), V::Number(2.0), V::Null]);
        wait_until(
            || {
                e.client
                    .messages()
                    .iter()
                    .filter(|m| m.type_id == 20)
                    .count()
                    >= 2
            },
            10000,
            "createStream result",
        )
        .await;
        assert!(!e.client.closed());
        e.finish().await;
        plain.finish().await;
    })
    .await;
}

/// `odd client values (a non-array fourCcList, scalar maps) do not close the connection either` (ertmp-connect.test.ts:76)
#[tokio::test]
async fn odd_client_values_a_non_array_four_cc_list_scalar_maps_do_not_close_the_connection_either()
{
    run(5000, async {
        let e = connect_with(
            vec![
                ("fourCcList", s("av01")),
                ("videoFourCcInfoMap", V::Number(5.0)),
                ("audioFourCcInfoMap", V::Null),
                ("capsEx", s("x")),
            ],
            None,
        )
        .await;
        assert_match_object(
            &amf_to_json(&e.info),
            json!({ "code": "NetConnection.Connect.Success" }),
        );
        assert!(!e.client.closed());
        e.finish().await;
    })
    .await;
}
