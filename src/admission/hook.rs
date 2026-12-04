//! Port of `node:src/admission/hook.ts`: the publish-admission HTTP hook client.
//!
//! The request is what Node's `fetch` sends: `POST`, `Content-Type: application/json`, `Authorization: Bearer <secret>`
//! plus undici's fixed headers (`accept`, `accept-language`, `sec-fetch-mode`, `user-agent: node`); no `accept-encoding`
//! (no decompression here, the answer is read as sent). The whole call (connect, headers, body) is limited by
//! `hook.timeoutMs`. `redirect: "manual"`: a 3xx answer is not followed; it is not 200, so it is `hook_status`.
//! The client keeps connections alive and pools them (one pool per engine thread), as undici does.

use std::cell::OnceCell;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http_body_util::{BodyExt, Full};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;

use crate::config::HookConfig;
use crate::evloop::AbortSignal;
use crate::jsfmt::{json_quote, number_to_f64};
use crate::transcode::types::LadderEntry;

pub struct HookRequest {
    pub connection_id: String,
    pub node_id: String,
    pub boot_id: String,
    pub app: String,
    pub stream_key: String,
    pub remote_address: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookDenyDetail {
    HookUnreachable,
    HookTimeout,
    HookStatus,
    HookInvalid,
    HookDenied,
}

impl HookDenyDetail {
    /// The detail string of the Node code.
    pub fn as_str(self) -> &'static str {
        match self {
            HookDenyDetail::HookUnreachable => "hook_unreachable",
            HookDenyDetail::HookTimeout => "hook_timeout",
            HookDenyDetail::HookStatus => "hook_status",
            HookDenyDetail::HookInvalid => "hook_invalid",
            HookDenyDetail::HookDenied => "hook_denied",
        }
    }
}

/// `transcode`: the validated ladder (P9 D19), empty when none was requested. `record`: R4.9 (absent = false).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookResult {
    Allowed {
        stream_id: String,
        transcode: Vec<LadderEntry>,
        record: bool,
    },
    Denied {
        detail: HookDenyDetail,
    },
}

/// D19 limits.
const MAX_LADDER: usize = 8;

/// `typeof v === "number" && Number.isInteger(v) && v >= min && v <= max`.
fn int_in(v: Option<&Value>, min: f64, max: f64) -> Option<u32> {
    let Some(Value::Number(n)) = v else {
        return None;
    };
    let x = number_to_f64(n);
    (x.is_finite() && x.trunc() == x && x >= min && x <= max).then_some(x as u32)
}

/// Validates a hook `transcode` list (R4.6, D19); `None` when any form is invalid.
fn parse_ladder(v: &Value) -> Option<Vec<LadderEntry>> {
    let Value::Array(a) = v else {
        return None;
    };
    if a.len() > MAX_LADDER {
        return None;
    }
    let mut out = Vec::with_capacity(a.len());
    for e in a {
        let Value::Object(o) = e else {
            return None;
        };
        let height = int_in(o.get("height"), 144.0, 4320.0)?;
        if height % 2 != 0 {
            return None;
        }
        let bitrate = int_in(o.get("bitrate"), 100_000.0, 50_000_000.0)?;
        let max_frame_rate = int_in(o.get("maxFrameRate"), 1.0, 120.0)?;
        out.push(LadderEntry {
            height,
            bitrate,
            max_frame_rate,
        });
    }
    Some(out)
}

fn deny(detail: HookDenyDetail) -> HookResult {
    HookResult::Denied { detail }
}

pub(crate) type HookClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

pub(crate) fn client() -> HookClient {
    thread_local! {
        static CLIENT: OnceCell<HookClient> = const { OnceCell::new() };
    }
    CLIENT.with(|c| {
        c.get_or_init(|| {
            let https = HttpsConnectorBuilder::new()
                .with_webpki_roots()
                .https_or_http()
                .enable_http1()
                .build();
            Client::builder(TokioExecutor::new()).build(https)
        })
        .clone()
    })
}

/// `JSON.stringify` of the request body, fields in the Node order.
fn request_body(req: &HookRequest) -> String {
    let mut out = String::from("{");
    let fields = [
        ("connectionId", &req.connection_id),
        ("nodeId", &req.node_id),
        ("bootId", &req.boot_id),
        ("app", &req.app),
        ("streamKey", &req.stream_key),
        ("remoteAddress", &req.remote_address),
    ];
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_quote(k, &mut out);
        out.push(':');
        json_quote(v, &mut out);
    }
    out.push('}');
    out
}

/// The `Authorization` value `fetch` would build: a ByteString (every char <= 0xFF, latin1 bytes) with leading and trailing
/// HTTP whitespace removed; `None` where `fetch` throws (a char above 0xFF, a control character).
pub(crate) fn authorization_value(secret: &str) -> Option<HeaderValue> {
    let value = format!("Bearer {secret}");
    if value.chars().any(|c| c as u32 > 0xFF) {
        return None;
    }
    let bytes: Vec<u8> = value.chars().map(|c| c as u32 as u8).collect();
    let trimmed = bytes.as_slice().trim_ascii_end().trim_ascii_start();
    HeaderValue::from_bytes(trimmed).ok()
}

/// What can go wrong before a status code is known or while reading the body.
enum CallError {
    /// `fetch` threw (not a timeout): connection error, bad URL, aborted by the signal.
    Failed,
}

/// The status check and the body, or the error `fetch` would throw.
async fn fetch_hook(cfg: &HookConfig, req: &HookRequest) -> Result<Option<Vec<u8>>, CallError> {
    let mut url = url::Url::parse(&cfg.url).map_err(|_| CallError::Failed)?;
    // fetch: "Request cannot be constructed from a URL that includes credentials", and only http(s).
    if !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.scheme(), "http" | "https")
    {
        return Err(CallError::Failed);
    }
    url.set_fragment(None);
    let auth = authorization_value(&cfg.secret).ok_or(CallError::Failed)?;
    let mut builder = http::Request::builder().method("POST").uri(url.as_str());
    {
        let h = builder.headers_mut().ok_or(CallError::Failed)?;
        let mut put =
            |name: &'static str, v: HeaderValue| h.append(HeaderName::from_static(name), v);
        put("content-type", HeaderValue::from_static("application/json"));
        put("authorization", auth);
        put("accept", HeaderValue::from_static("*/*"));
        put("accept-language", HeaderValue::from_static("*"));
        put("sec-fetch-mode", HeaderValue::from_static("cors"));
        put("user-agent", HeaderValue::from_static("node"));
    }
    let request = builder
        .body(Full::new(Bytes::from(request_body(req))))
        .map_err(|_| CallError::Failed)?;
    let res = client()
        .request(request)
        .await
        .map_err(|_| CallError::Failed)?;
    if res.status().as_u16() != 200 {
        return Ok(None); // the body is dropped (cancelled), not read
    }
    let body = res
        .into_body()
        .collect()
        .await
        .map_err(|_| CallError::Failed)?;
    Ok(Some(body.to_bytes().to_vec()))
}

/// `Response.text()` (UTF-8 decode, a leading BOM removed) and `JSON.parse`; `None` on a syntax error.
fn parse_json(body: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let text = crate::config::replace_lone_surrogate_escapes(text);
    serde_json::from_str(&text).ok()
}

/// Validates the 200 answer of the hook.
fn interpret(body: &[u8]) -> HookResult {
    let Some(Value::Object(b)) = parse_json(body) else {
        return deny(HookDenyDetail::HookInvalid);
    };
    match b.get("allow") {
        Some(Value::Bool(false)) => return deny(HookDenyDetail::HookDenied),
        Some(Value::Bool(true)) => {}
        _ => return deny(HookDenyDetail::HookInvalid),
    }
    let stream_id = match b.get("streamId") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return deny(HookDenyDetail::HookInvalid),
    };
    let mut transcode = Vec::new();
    if let Some(t) = b.get("transcode") {
        match parse_ladder(t) {
            Some(l) => transcode = l,
            None => return deny(HookDenyDetail::HookInvalid),
        }
    }
    let record = match b.get("record") {
        None => false,
        Some(Value::Bool(r)) => *r,
        Some(_) => return deny(HookDenyDetail::HookInvalid),
    };
    HookResult::Allowed {
        stream_id,
        transcode,
        record,
    }
}

/// Asks the backend whether a publish is admitted. Never fails, never retries, never caches.
/// `signal` (optional) additionally aborts the call, e.g. when the RTMP connection is gone (then `hook_unreachable`,
/// as in Node where only the own timeout is a `hook_timeout`).
pub async fn call_hook(
    cfg: &HookConfig,
    req: &HookRequest,
    signal: Option<&AbortSignal>,
) -> HookResult {
    let work = async {
        match fetch_hook(cfg, req).await {
            Ok(None) => deny(HookDenyDetail::HookStatus),
            Ok(Some(body)) => interpret(&body),
            Err(CallError::Failed) => deny(HookDenyDetail::HookUnreachable),
        }
    };
    let limited = async {
        match tokio::time::timeout(std::time::Duration::from_millis(cfg.timeout_ms), work).await {
            Ok(r) => r,
            Err(_) => deny(HookDenyDetail::HookTimeout),
        }
    };
    match signal {
        None => limited.await,
        Some(sig) => {
            tokio::select! {
                biased;
                () = sig.aborted() => deny(HookDenyDetail::HookUnreachable),
                r = limited => r,
            }
        }
    }
}
