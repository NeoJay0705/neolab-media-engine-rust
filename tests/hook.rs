//! RO: the hook client (`src/admission/hook.rs`, Node `src/admission/hook.ts`) against the stub hook server.
//! The expected reason strings are those of the Node source; the 3xx, BOM, credentials and abort behaviours were
//! checked by running Node's `callHook` (v0.1.0 build) against an equivalent stub. Real time (sockets), short timeouts.

mod helpers;

use std::time::{Duration, Instant};

use helpers::{Stub, StubReply, closed_port_url, in_local, start_stub_hook};
use neolab_media_engine::admission::hook::{HookDenyDetail, HookRequest, HookResult, call_hook};
use neolab_media_engine::config::HookConfig;
use neolab_media_engine::evloop::AbortSignal;
use serde_json::json;

fn cfg(url: &str, timeout_ms: u64) -> HookConfig {
    HookConfig {
        url: url.to_string(),
        secret: "s3cret".into(),
        timeout_ms,
        max_concurrent: 100,
    }
}

fn req() -> HookRequest {
    HookRequest {
        connection_id: "c".into(),
        node_id: "n".into(),
        boot_id: "b".into(),
        app: "live".into(),
        stream_key: "k".into(),
        remote_address: "r".into(),
    }
}

fn denied(d: HookDenyDetail) -> HookResult {
    HookResult::Denied { detail: d }
}

async fn call(stub: &Stub, timeout_ms: u64) -> HookResult {
    call_hook(&cfg(&stub.url, timeout_ms), &req(), None).await
}

#[tokio::test]
async fn the_request_has_the_node_method_headers_and_body() {
    in_local(async {
        let s = start_stub_hook(|_| StubReply::json(&json!({"allow": true, "streamId": "x", "record": true}))).await;
        let r = call(&s, 2000).await;
        assert_eq!(
            r,
            HookResult::Allowed {
                stream_id: "x".into(),
                transcode: vec![],
                record: true
            }
        );
        let reqs = s.requests.borrow();
        assert_eq!(reqs.len(), 1);
        let q = &reqs[0];
        assert_eq!(q.method, "POST");
        assert_eq!(q.path, "/hook");
        assert_eq!(q.header("authorization"), Some("Bearer s3cret"));
        assert_eq!(q.header("content-type"), Some("application/json"));
        assert_eq!(q.header("accept"), Some("*/*"));
        assert_eq!(q.header("user-agent"), Some("node"));
        // JSON.stringify of the Node object literal: the six fields in this order, no spaces.
        assert_eq!(
            q.body,
            r#"{"connectionId":"c","nodeId":"n","bootId":"b","app":"live","streamKey":"k","remoteAddress":"r"}"#
        );
        assert_eq!(q.header("content-length"), Some(q.body.len().to_string().as_str()));
        drop(reqs);
        s.close();
    })
    .await;
}

#[tokio::test]
async fn body_strings_are_quoted_like_json_stringify() {
    in_local(async {
        let s = start_stub_hook(|_| StubReply::json(&json!({"allow": false}))).await;
        let mut r = req();
        r.stream_key = "a\"b\\c\n\u{1}é\u{2028}".into();
        let res = call_hook(&cfg(&s.url, 2000), &r, None).await;
        assert_eq!(res, denied(HookDenyDetail::HookDenied));
        assert_eq!(
            s.requests.borrow()[0].body,
            "{\"connectionId\":\"c\",\"nodeId\":\"n\",\"bootId\":\"b\",\"app\":\"live\",\"streamKey\":\"a\\\"b\\\\c\\n\\u0001é\u{2028}\",\"remoteAddress\":\"r\"}"
        );
        s.close();
    })
    .await;
}

#[tokio::test]
async fn timeout_gives_hook_timeout() {
    in_local(async {
        let s = start_stub_hook(|_| StubReply::Hang).await;
        let t = Instant::now();
        assert_eq!(call(&s, 150).await, denied(HookDenyDetail::HookTimeout));
        let e = t.elapsed();
        assert!(
            e >= Duration::from_millis(150) && e < Duration::from_millis(1500),
            "{e:?}"
        );
        assert_eq!(HookDenyDetail::HookTimeout.as_str(), "hook_timeout");
        s.close();
    })
    .await;
}

#[tokio::test]
async fn a_3xx_answer_is_not_followed_and_gives_hook_status() {
    in_local(async {
        for status in [301u16, 302, 303, 307, 308] {
            let s = start_stub_hook(move |q| {
                // The Location points back at the stub: following it would be a second request.
                StubReply::status(
                    status,
                    &[("location", "/elsewhere")],
                    &format!("moved from {}", q.path),
                )
            })
            .await;
            assert_eq!(
                call(&s, 2000).await,
                denied(HookDenyDetail::HookStatus),
                "{status}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(s.requests.borrow().len(), 1, "{status}: redirect followed");
            s.close();
        }
    })
    .await;
}

#[tokio::test]
async fn a_non_200_answer_gives_hook_status() {
    in_local(async {
        for status in [204u16, 400, 401, 404, 500, 503] {
            let s = start_stub_hook(move |_| {
                StubReply::status(status, &[], r#"{"allow":true,"streamId":"x"}"#)
            })
            .await;
            assert_eq!(
                call(&s, 2000).await,
                denied(HookDenyDetail::HookStatus),
                "{status}"
            );
            s.close();
        }
    })
    .await;
}

#[tokio::test]
async fn an_invalid_json_answer_gives_hook_invalid() {
    in_local(async {
        for body in [
            "",
            "not json",
            "{",
            "1",
            "\"x\"",
            "null",
            "[]",
            "[{\"allow\":true}]",
            "{\"allow\":true}",
            "{\"allow\":\"yes\",\"streamId\":\"x\"}",
            "{\"allow\":true,\"streamId\":\"\"}",
            "{\"allow\":true,\"streamId\":1}",
            "{\"allow\":true,\"streamId\":\"x\",\"record\":1}",
        ] {
            let s = start_stub_hook(move |_| StubReply::status(200, &[], body)).await;
            assert_eq!(
                call(&s, 2000).await,
                denied(HookDenyDetail::HookInvalid),
                "body {body:?}"
            );
            s.close();
        }
    })
    .await;
}

// RT: the `record` bodies of `test/recording-process.test.ts:74-92` ("hook `record` field (D2)": "is passed through when boolean,
// absent means false, non-boolean is hook_invalid"): the six hook answers and Node's expected results, in Node's order.
#[tokio::test]
async fn the_record_field_is_passed_through_when_boolean_absent_means_false_non_boolean_is_hook_invalid()
 {
    in_local(async {
        let allowed = |record: bool| HookResult::Allowed {
            stream_id: "s1".into(),
            transcode: vec![],
            record,
        };
        let cases: [(&str, HookResult); 6] = [
            (
                r#"{"allow":true,"streamId":"s1","record":true}"#,
                allowed(true),
            ),
            (
                r#"{"allow":true,"streamId":"s1","record":false}"#,
                allowed(false),
            ),
            (r#"{"allow":true,"streamId":"s1"}"#, allowed(false)),
            (
                r#"{"allow":true,"streamId":"s1","record":"yes"}"#,
                denied(HookDenyDetail::HookInvalid),
            ),
            (
                r#"{"allow":true,"streamId":"s1","record":1}"#,
                denied(HookDenyDetail::HookInvalid),
            ),
            (
                r#"{"allow":true,"streamId":"s1","record":null}"#,
                denied(HookDenyDetail::HookInvalid),
            ),
        ];
        let mut results = Vec::new();
        for (body, _) in &cases {
            let body = *body;
            let s = start_stub_hook(move |_| {
                StubReply::status(200, &[("Content-Type", "application/json")], body)
            })
            .await;
            results.push(call(&s, 2000).await);
            s.close();
        }
        let expected: Vec<HookResult> = cases.iter().map(|(_, r)| r.clone()).collect();
        assert_eq!(results, expected);
    })
    .await;
}

#[tokio::test]
async fn allow_false_gives_hook_denied_and_a_bom_is_stripped() {
    in_local(async {
        let s =
            start_stub_hook(|_| StubReply::status(200, &[], r#"{"allow":false,"streamId":"x"}"#))
                .await;
        assert_eq!(call(&s, 2000).await, denied(HookDenyDetail::HookDenied));
        s.close();
        let s = start_stub_hook(|_| {
            StubReply::status(200, &[], "\u{feff}{\"allow\":true,\"streamId\":\"x\"}")
        })
        .await;
        assert_eq!(
            call(&s, 2000).await,
            HookResult::Allowed {
                stream_id: "x".into(),
                transcode: vec![],
                record: false
            }
        );
        s.close();
    })
    .await;
}

#[tokio::test]
async fn an_unreachable_hook_gives_hook_unreachable_for_http_and_https() {
    in_local(async {
        for url in [
            closed_port_url(),
            "https://127.0.0.1:1/hook".to_string(),
            "http://u:p@127.0.0.1:1/hook".to_string(),
            "nope".to_string(),
        ] {
            let r = call_hook(&cfg(&url, 2000), &req(), None).await;
            assert_eq!(r, denied(HookDenyDetail::HookUnreachable), "{url}");
        }
        // a secret fetch rejects as a header value (char above U+00FF)
        let mut c = cfg(&closed_port_url(), 2000);
        c.secret = "s\u{100}".into();
        assert_eq!(
            call_hook(&c, &req(), None).await,
            denied(HookDenyDetail::HookUnreachable)
        );
    })
    .await;
}

#[tokio::test]
async fn the_abort_signal_aborts_the_call_as_unreachable_not_timeout() {
    in_local(async {
        let s = start_stub_hook(|_| StubReply::Hang).await;
        let sig = AbortSignal::new();
        let s2 = sig.clone();
        tokio::task::spawn_local(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            s2.abort();
        });
        let t = Instant::now();
        let r = call_hook(&cfg(&s.url, 5000), &req(), Some(&sig)).await;
        assert_eq!(r, denied(HookDenyDetail::HookUnreachable));
        assert!(t.elapsed() < Duration::from_millis(2000));
        // already aborted before the call
        let r = call_hook(&cfg(&s.url, 5000), &req(), Some(&sig)).await;
        assert_eq!(r, denied(HookDenyDetail::HookUnreachable));
        s.close();
    })
    .await;
}

#[tokio::test]
async fn repeated_calls_work_on_the_pooled_client() {
    in_local(async {
        let s =
            start_stub_hook(|_| StubReply::json(&json!({"allow": true, "streamId": "x"}))).await;
        for _ in 0..3 {
            assert!(matches!(call(&s, 2000).await, HookResult::Allowed { .. }));
        }
        assert_eq!(s.requests.borrow().len(), 3);
        s.close();
    })
    .await;
}
