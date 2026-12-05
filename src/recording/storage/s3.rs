//! Port of `src/recording/storage/s3.ts`: SigV4 signing and `S3Store` (one signed PUT per object; S3, GCS with HMAC keys).
//!
//! M4 addendum M4-D2: the request goes through a `hyper-util` legacy client with the hook client's connector
//! (`hyper-rustls`, `webpki-roots`, http and https). Its body ([`ChunkBody`]) is the segment's list of part `Bytes` with an
//! exact size hint (design §4: no concatenation). The whole request (URI and every header, `Host` = the signed host,
//! `Content-Length` also when 0) is built by [`build_put_request`], which the tests inspect because the Node case that
//! mocks `fetch` sees no wire. Redirects are not followed, the response body is always read, and the abort signal ends the
//! request at any point (before the send, while waiting for the headers, while reading the body).

use std::cell::OnceCell;
use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use sha2::{Digest, Sha256};

use super::types::{ObjectStore, PutFuture, PutOptions, StoreError};
use crate::config::S3StorageConfig;
use crate::log::{Clock, iso_string, system_clock};

/// `S3Options` (the `prefix` of the config section is the recorder's business, not the store's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Options {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
}

impl From<&S3StorageConfig> for S3Options {
    fn from(c: &S3StorageConfig) -> S3Options {
        S3Options {
            endpoint: c.endpoint.clone(),
            region: c.region.clone(),
            bucket: c.bucket.clone(),
            access_key_id: c.access_key_id.clone(),
            secret_access_key: c.secret_access_key.clone(),
            path_style: c.path_style,
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    m.update(data.as_bytes());
    m.finalize().into_bytes().to_vec()
}

/// SigV4 URI encoding of one path segment: everything but A-Z a-z 0-9 - _ . ~ is %XX (upper-case hex, UTF-8 bytes).
pub fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Encodes each "/"-separated segment, keeps the "/".
pub fn encode_key(key: &str) -> String {
    key.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Target {
    /// Request URL (already encoded).
    pub url: String,
    /// Value of the Host header (with a non-default port).
    pub host: String,
    /// Canonical URI: the encoded path of the URL.
    pub path: String,
}

/// Path-style `endpoint/bucket/key` or virtual-hosted `bucket.host/key`. Fails like `new URL(endpoint)` (`TypeError`).
pub fn s3_target(
    endpoint: &str,
    bucket: &str,
    key: &str,
    path_style: bool,
) -> Result<S3Target, StoreError> {
    let e = url::Url::parse(endpoint).map_err(|_| StoreError::named("TypeError", "Invalid URL"))?;
    let base = e.path().trim_end_matches('/');
    let path = if path_style {
        format!("{base}/{}/{}", encode_segment(bucket), encode_key(key))
    } else {
        format!("{base}/{}", encode_key(key))
    };
    // `URL.host`: the host and, unless it is the default port of the scheme, `:port`.
    let e_host = match (e.host_str(), e.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        (None, _) => String::new(),
    };
    // Lowercased like the Host header fetch sends (WHATWG URL), so the signed host matches.
    let host = if path_style {
        e_host
    } else {
        format!("{}.{e_host}", bucket.to_lowercase())
    };
    Ok(S3Target {
        url: format!("{}://{host}{path}", e.scheme()),
        host,
        path,
    })
}

pub struct SigV4Input {
    pub method: String,
    /// Canonical (already encoded) URI.
    pub path: String,
    /// Canonical query string (no leading "?").
    pub query: String,
    /// Headers to sign, names in lower case, values trimmed. Must include host.
    pub headers: BTreeMap<String, String>,
    /// Hex SHA-256 of the body (the x-amz-content-sha256 value).
    pub payload_hash: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub region: String,
    pub service: String,
    /// `YYYYMMDDTHHMMSSZ`.
    pub amz_date: String,
}

pub struct SigV4Output {
    pub authorization: String,
    pub signature: String,
    pub signed_headers: String,
}

/// AWS Signature Version 4, header-based (the `Authorization` value).
pub fn sign_v4(i: &SigV4Input) -> SigV4Output {
    // BTreeMap iterates in byte order, which is the JS sort order for the ASCII names used here.
    let canonical_headers: String = i
        .headers
        .iter()
        .map(|(n, v)| format!("{n}:{v}\n"))
        .collect();
    let signed_headers = i.headers.keys().cloned().collect::<Vec<_>>().join(";");
    let canonical_request = [
        i.method.as_str(),
        &i.path,
        &i.query,
        &canonical_headers,
        &signed_headers,
        &i.payload_hash,
    ]
    .join("\n");
    let day = &i.amz_date[..8];
    let scope = format!("{day}/{}/{}/aws4_request", i.region, i.service);
    let string_to_sign = [
        "AWS4-HMAC-SHA256",
        &i.amz_date,
        &scope,
        &sha256_hex(canonical_request.as_bytes()),
    ]
    .join("\n");
    let k_date = hmac(format!("AWS4{}", i.secret_access_key).as_bytes(), day);
    let k_signing = hmac(&hmac(&hmac(&k_date, &i.region), &i.service), "aws4_request");
    let signature = hex(&hmac(&k_signing, &string_to_sign));
    SigV4Output {
        authorization: format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            i.access_key_id
        ),
        signature,
        signed_headers,
    }
}

/// `d.toISOString().replace(/[-:]/g, "").replace(/\.\d{3}/, "")` for the time `ms` (milliseconds since the epoch).
pub fn amz_date_of(ms: i64) -> String {
    let iso: String = iso_string(ms)
        .chars()
        .filter(|c| *c != '-' && *c != ':')
        .collect();
    match iso.find('.') {
        Some(i) if iso.len() >= i + 4 && iso[i + 1..i + 4].bytes().all(|b| b.is_ascii_digit()) => {
            format!("{}{}", &iso[..i], &iso[i + 4..])
        }
        _ => iso,
    }
}

/// The request body: the segment's part `Bytes`, sent as they are (exact size hint, so `Content-Length` is known).
pub struct ChunkBody {
    chunks: VecDeque<Bytes>,
    remaining: u64,
}

impl ChunkBody {
    pub fn new(parts: Vec<Bytes>) -> ChunkBody {
        let remaining = parts.iter().map(|p| p.len() as u64).sum();
        ChunkBody {
            chunks: parts.into(),
            remaining,
        }
    }

    /// The parts not sent yet.
    pub fn chunks(&self) -> impl Iterator<Item = &Bytes> {
        self.chunks.iter()
    }

    /// The bytes not sent yet.
    pub fn len(&self) -> u64 {
        self.remaining
    }

    pub fn is_empty(&self) -> bool {
        self.remaining == 0
    }
}

impl Body for ChunkBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        while let Some(c) = self.chunks.pop_front() {
            if c.is_empty() {
                continue;
            }
            self.remaining -= c.len() as u64;
            return Poll::Ready(Some(Ok(Frame::data(c))));
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

fn type_error(message: impl Into<String>) -> StoreError {
    StoreError::named("TypeError", message)
}

/// The signed PUT of `S3Store::put`, as the request that goes on the wire: the URI, `Host` (the signed host),
/// `Content-Length` (always), `Cache-Control`, `Content-Type`, `x-amz-content-sha256`, `x-amz-date` and `Authorization`.
/// `now_ms` is the time the signature carries.
pub fn build_put_request(
    o: &S3Options,
    now_ms: i64,
    key: &str,
    body: Vec<Bytes>,
    opts: &PutOptions,
) -> Result<http::Request<ChunkBody>, StoreError> {
    let t = s3_target(&o.endpoint, &o.bucket, key, o.path_style)?;
    let mut h = Sha256::new();
    let mut len: u64 = 0;
    for part in &body {
        h.update(part);
        len += part.len() as u64;
    }
    let payload_hash = hex(&h.finalize());
    let amz_date = amz_date_of(now_ms);
    let signed: BTreeMap<String, String> = [
        ("cache-control", opts.cache_control.as_str()),
        ("content-type", opts.content_type.as_str()),
        ("host", t.host.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
        ("x-amz-date", amz_date.as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let authorization = sign_v4(&SigV4Input {
        method: "PUT".to_string(),
        path: t.path.clone(),
        query: String::new(),
        headers: signed,
        payload_hash: payload_hash.clone(),
        access_key_id: o.access_key_id.clone(),
        secret_access_key: o.secret_access_key.clone(),
        region: o.region.clone(),
        service: "s3".to_string(),
        amz_date: amz_date.clone(),
    })
    .authorization;
    // `fetch` parses the URL it is given (WHATWG), then sends what the parse made of it.
    let url = url::Url::parse(&t.url)
        .map_err(|_| type_error(format!("Failed to parse URL from {}", t.url)))?;
    let mut b = http::Request::builder().method("PUT").uri(url.as_str());
    for (name, value) in [
        ("host", t.host.as_str()),
        ("cache-control", opts.cache_control.as_str()),
        ("content-type", opts.content_type.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
        ("x-amz-date", amz_date.as_str()),
        ("authorization", authorization.as_str()),
    ] {
        let v = http::HeaderValue::from_str(value).map_err(|_| {
            type_error(format!(
                "Headers.append: \"{value}\" is an invalid header value."
            ))
        })?;
        b = b.header(name, v);
    }
    b = b.header("content-length", len);
    b.body(ChunkBody::new(body))
        .map_err(|e| type_error(e.to_string()))
}

type S3Client = Client<HttpsConnector<HttpConnector>, ChunkBody>;

fn client() -> S3Client {
    thread_local! {
        static CLIENT: OnceCell<S3Client> = const { OnceCell::new() };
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

/// The first 200 UTF-16 code units of `text` (`text.slice(0, 200)`); a surrogate pair that the cut would split is left out.
fn slice_200(text: &str) -> &str {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        units += c.len_utf16();
        if units > 200 {
            return &text[..i];
        }
    }
    text
}

/// The request, the whole response body (always read, so the connection is released) and the status check.
async fn send(key: &str, req: http::Request<ChunkBody>) -> Result<(), StoreError> {
    let res = client()
        .request(req)
        .await
        .map_err(|_| type_error("fetch failed"))?;
    let status = res.status().as_u16();
    let bytes = res
        .into_body()
        .collect()
        .await
        .map_err(|_| type_error("terminated"))?
        .to_bytes();
    // Response.text(): UTF-8 decode, a leading BOM removed.
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if !(200..=299).contains(&status) {
        let detail = if text.is_empty() {
            String::new()
        } else {
            format!(" {}", slice_200(text))
        };
        // The error text never contains credentials.
        return Err(StoreError::http(
            format!("S3 PUT {key} failed: HTTP {status}{detail}"),
            status,
        ));
    }
    Ok(())
}

struct Inner {
    o: S3Options,
    now: Clock,
}

/// P10 D12: one signed PUT per object (S3, GCS with HMAC keys).
pub struct S3Store {
    inner: std::rc::Rc<Inner>,
}

impl S3Store {
    /// `new S3Store(o)`: the time is the system clock.
    pub fn new(o: S3Options) -> S3Store {
        S3Store::with_now(o, system_clock())
    }

    /// `new S3Store(o, now)`: `now` is milliseconds since the epoch.
    pub fn with_now(o: S3Options, now: Clock) -> S3Store {
        S3Store {
            inner: std::rc::Rc::new(Inner { o, now }),
        }
    }
}

impl ObjectStore for S3Store {
    fn put(&self, key: &str, body: Vec<Bytes>, opts: PutOptions) -> PutFuture {
        let inner = self.inner.clone();
        let key = key.to_string();
        Box::pin(async move {
            if let Some(s) = &opts.signal {
                s.throw_if_aborted()?;
            }
            let req = build_put_request(&inner.o, (inner.now)(), &key, body, &opts)?;
            let work = send(&key, req);
            match &opts.signal {
                None => work.await,
                Some(s) => {
                    tokio::select! {
                        biased;
                        () = s.aborted() => Err(s.reason().map(StoreError::from)
                            .unwrap_or_else(|| StoreError::new("aborted"))),
                        r = work => r,
                    }
                }
            }
        })
    }
}
