//! Translation of `test/recording-storage.test.ts` of the Node engine (RT): the same 20 cases, inputs and expected values.
//! Each test names the Node title and line. Where the Node file mocks `fetch` (virtual-hosted case) the request that
//! `build_put_request` produces is inspected instead (M4-D2). `toBeInstanceOf(DirStore / S3Store)` becomes the behaviour of
//! the store the factory built (a Rust trait object has no instance check). Real time and real sockets, as in Node.

mod helpers;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::in_local;
use helpers::s3_server::{Reply, S3Server};
use hmac::{Hmac, Mac};
use neolab_media_engine::config::{DirStorageConfig, S3StorageConfig, StorageConfig};
use neolab_media_engine::evloop::AbortSignal;
use neolab_media_engine::recording::storage::s3::{S3Target, SigV4Input};
use neolab_media_engine::recording::storage::s3::{build_put_request, encode_segment};
use neolab_media_engine::recording::storage::{
    DirStore, ObjectStore, PutOptions, S3Options, S3Store, StoreError, create_object_store,
    encode_key, s3_target, sign_v4,
};
use sha2::{Digest, Sha256};

const CACHE: &str = "public, max-age=31536000, immutable";

fn opts() -> PutOptions {
    PutOptions {
        content_type: "video/mp4".into(),
        cache_control: CACHE.into(),
        signal: None,
    }
}

fn opts_with(signal: AbortSignal) -> PutOptions {
    PutOptions {
        signal: Some(signal),
        ..opts()
    }
}

/// `Buffer` as the list of part `Bytes` (one part).
fn buf(b: &[u8]) -> Vec<Bytes> {
    vec![Bytes::copy_from_slice(b)]
}

/// `mkdtempSync` + `rmSync(recursive)` at the end.
struct Tmp(PathBuf);

impl Tmp {
    fn new(prefix: &str) -> Tmp {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "{prefix}{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
    fn s(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `readdirSync` names, sorted.
fn ls(p: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(p)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// `randomBytes(n)` (any bytes do).
fn random_bytes(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ (n as u64);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn sha(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn hm(k: &[u8], d: &str) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(k).unwrap();
    m.update(d.as_bytes());
    m.finalize().into_bytes().to_vec()
}

// ---- DirStore (P10 D13) ------------------------------------------------------------------------------------------------------------

// recording-storage.test.ts:17 "writes <path>/<key> with equal content, creating nested directories"
#[tokio::test]
async fn writes_path_key_with_equal_content_creating_nested_directories() {
    in_local(async {
        let root = Tmp::new("dirstore-");
        let store = DirStore::new(root.s());
        let a = random_bytes(1000);
        let b = b"seg".to_vec();
        store
            .put("rec/live/c1/init-0.mp4", buf(&a), opts())
            .await
            .unwrap();
        store
            .put("rec/live/c1/r2/seg-5.m4s", buf(&b), opts())
            .await
            .unwrap();
        store.put("top.json", buf(&[]), opts()).await.unwrap();
        assert_eq!(
            std::fs::read(root.join("rec/live/c1/init-0.mp4")).unwrap(),
            a
        );
        assert_eq!(
            std::fs::read(root.join("rec/live/c1/r2/seg-5.m4s")).unwrap(),
            b
        );
        assert_eq!(std::fs::metadata(root.join("top.json")).unwrap().len(), 0);
    })
    .await;
}

// recording-storage.test.ts:29 "overwrites an existing object and leaves no temporary file"
#[tokio::test]
async fn overwrites_an_existing_object_and_leaves_no_temporary_file() {
    in_local(async {
        let root = Tmp::new("dirstore-");
        let store = DirStore::new(root.s());
        store.put("o/x.bin", buf(b"one"), opts()).await.unwrap();
        // the segment as several parts is written in order
        let parts = vec![
            Bytes::from_static(b"two"),
            Bytes::new(),
            Bytes::from_static(b"!"),
        ];
        store.put("o/x.bin", parts, opts()).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("o/x.bin")).unwrap(),
            "two!"
        );
        assert_eq!(ls(&root.join("o")), ["x.bin"]);
    })
    .await;
}

// recording-storage.test.ts:37 "rejects keys that would leave the directory and writes nothing"
#[tokio::test]
async fn rejects_keys_that_would_leave_the_directory_and_writes_nothing() {
    in_local(async {
        let outer = Tmp::new("dirstore-out-");
        let store = DirStore::new(outer.join("root").to_str().unwrap());
        for key in [
            "../evil",
            "a/../../evil",
            "a/..",
            "/abs/evil",
            "",
            "a//b",
            "./a",
            "a/./b",
            "a\\..\\b",
            "a\0b",
            "a/",
        ] {
            let err = store.put(key, buf(b"x"), opts()).await.unwrap_err();
            assert!(err.message.contains("invalid object key"), "{key:?}: {err}");
            assert_eq!(
                err.message,
                format!(
                    "invalid object key: {}",
                    serde_json::to_string(key).unwrap()
                ),
                "{key:?}"
            );
        }
        assert!(!outer.join("evil").exists());
        assert_eq!(ls(&outer.0), Vec::<String>::new());
    })
    .await;
}

// recording-storage.test.ts:51 "honors an already-aborted signal and writes nothing"
#[tokio::test]
async fn honors_an_already_aborted_signal_and_writes_nothing() {
    in_local(async {
        let dir = Tmp::new("dirstore-abort-");
        let sig = AbortSignal::new();
        sig.abort_with("stop");
        let err = DirStore::new(dir.s())
            .put("a/b", buf(b"x"), opts_with(sig))
            .await
            .unwrap_err();
        assert!(err.message.contains("stop"), "{err}");
        assert_eq!(ls(&dir.0), Vec::<String>::new());
    })
    .await;
}

// recording-storage.test.ts:63 "rejects when the destination cannot be written"
#[tokio::test]
async fn rejects_when_the_destination_cannot_be_written() {
    in_local(async {
        let dir = Tmp::new("dirstore-err-");
        // a dangling link where a directory is needed
        std::os::unix::fs::symlink(dir.join("missing-target"), dir.join("link")).unwrap();
        let r = DirStore::new(dir.s())
            .put("link/x", buf(b"x"), opts())
            .await;
        assert!(r.is_err());
    })
    .await;
}

fn creds() -> (&'static str, &'static str, &'static str, &'static str) {
    ("eu-central-1", "my-bucket", "AKIDEXAMPLE", "secret/key+1")
}

fn s3_opts(endpoint: &str, path_style: bool) -> S3Options {
    let (region, bucket, key, secret) = creds();
    S3Options {
        endpoint: endpoint.into(),
        region: region.into(),
        bucket: bucket.into(),
        access_key_id: key.into(),
        secret_access_key: secret.into(),
        path_style,
    }
}

// recording-storage.test.ts:73 "the factory builds a DirStore and an S3Store from the config sections"
#[tokio::test]
async fn the_factory_builds_a_dirstore_and_an_s3store_from_the_config_sections() {
    in_local(async {
        let root = Tmp::new("dirstore-");
        let d = create_object_store(&StorageConfig::Dir(DirStorageConfig {
            path: root.s().into(),
            prefix: String::new(),
        }));
        d.put("f/k.bin", buf(b"dir"), opts()).await.unwrap();
        assert_eq!(std::fs::read(root.join("f/k.bin")).unwrap(), b"dir");

        let server = S3Server::start().await;
        let s = create_object_store(&StorageConfig::S3(S3StorageConfig {
            endpoint: server.endpoint.clone(),
            region: "r".into(),
            bucket: "b".into(),
            access_key_id: "k".into(),
            secret_access_key: "s".into(),
            path_style: true,
            prefix: String::new(),
        }));
        s.put("f/k.bin", buf(b"s3"), opts()).await.unwrap();
        let seen = server.seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            (seen[0].method.as_str(), seen[0].url.as_str()),
            ("PUT", "/b/f/k.bin")
        );
        assert_eq!(seen[0].body, b"s3");
    })
    .await;
}

// ---- SigV4 -------------------------------------------------------------------------------------------------------------------------

// recording-storage.test.ts:85 "matches the AWS documented example (S3 'PUT Object', header-based authentication)"
#[test]
fn matches_the_aws_documented_example_s3_put_object_header_based_authentication() {
    let body = "Welcome to Amazon S3.";
    let headers: BTreeMap<String, String> = [
        ("date", "Fri, 24 May 2013 00:00:00 GMT"),
        ("host", "examplebucket.s3.amazonaws.com"),
        ("x-amz-content-sha256", &sha(body.as_bytes())),
        ("x-amz-date", "20130524T000000Z"),
        ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let r = sign_v4(&SigV4Input {
        method: "PUT".into(),
        path: format!("/{}", encode_key("test$file.text")),
        query: String::new(),
        headers,
        payload_hash: sha(body.as_bytes()),
        access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        region: "us-east-1".into(),
        service: "s3".into(),
        amz_date: "20130524T000000Z".into(),
    });
    assert_eq!(
        sha(body.as_bytes()),
        "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
    );
    assert_eq!(
        r.signature,
        "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
    );
    assert_eq!(
        r.authorization,
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class, Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
    );
}

// recording-storage.test.ts:112 "URI-encodes each key segment by the SigV4 rules and keeps '/'"
#[test]
fn uri_encodes_each_key_segment_by_the_sigv4_rules_and_keeps_slash() {
    assert_eq!(encode_key("live/c 1/seg-0.m4s"), "live/c%201/seg-0.m4s");
    assert_eq!(
        encode_key("a$b&c=d+e,f;g:h@i!j'k(l)m*n~o_p-q.r"),
        "a%24b%26c%3Dd%2Be%2Cf%3Bg%3Ah%40i%21j%27k%28l%29m%2An~o_p-q.r"
    );
    assert_eq!(encode_key("é/日"), "%C3%A9/%E6%97%A5");
    assert_eq!(encode_segment("a b"), "a%20b");
}

// ---- s3Target ----------------------------------------------------------------------------------------------------------------------

// recording-storage.test.ts:120 "path-style: endpoint/bucket/key, Host with the port"
#[test]
fn s3target_path_style_endpoint_bucket_key_host_with_the_port() {
    let t = s3_target(
        "http://127.0.0.1:9000",
        "bkt",
        "pre/live/c 1/init-0.mp4",
        true,
    )
    .unwrap();
    assert_eq!(
        t,
        S3Target {
            url: "http://127.0.0.1:9000/bkt/pre/live/c%201/init-0.mp4".into(),
            host: "127.0.0.1:9000".into(),
            path: "/bkt/pre/live/c%201/init-0.mp4".into(),
        }
    );
}

// recording-storage.test.ts:125 "virtual-hosted: bucket.host/key; default ports are dropped; a trailing slash on the endpoint is ignored"
#[test]
fn s3target_virtual_hosted_bucket_host_key_default_ports_dropped_trailing_slash_ignored() {
    assert_eq!(
        s3_target(
            "https://s3.eu-west-1.amazonaws.com",
            "bkt",
            "live/c1/seg-0.m4s",
            false
        )
        .unwrap(),
        S3Target {
            url: "https://bkt.s3.eu-west-1.amazonaws.com/live/c1/seg-0.m4s".into(),
            host: "bkt.s3.eu-west-1.amazonaws.com".into(),
            path: "/live/c1/seg-0.m4s".into(),
        }
    );
    assert_eq!(
        s3_target("https://storage.googleapis.com/", "b", "k", false)
            .unwrap()
            .url,
        "https://b.storage.googleapis.com/k"
    );
    assert_eq!(
        s3_target("http://minio.local:9000/", "b", "k", true)
            .unwrap()
            .url,
        "http://minio.local:9000/b/k"
    );
    // The signed host equals the Host header fetch sends (lowercased by URL parsing).
    let v = s3_target("https://s3.example.com", "MyBucket", "k", false).unwrap();
    let parsed = url::Url::parse(&v.url).unwrap();
    let parsed_host = match parsed.port() {
        Some(p) => format!("{}:{p}", parsed.host_str().unwrap()),
        None => parsed.host_str().unwrap().to_string(),
    };
    assert_eq!(v.host, parsed_host);
    assert_eq!(v.host, "mybucket.s3.example.com");
}

// ---- S3Store against a local HTTP server ---------------------------------------------------------------------------------------------

const NOW_MS: i64 = 1_772_600_767_890; // 2026-03-04T05:06:07.890Z

fn store(server: &S3Server, path_style: bool) -> S3Store {
    S3Store::with_now(s3_opts(&server.endpoint, path_style), Rc::new(|| NOW_MS))
}

fn server_host(server: &S3Server) -> String {
    server.endpoint.trim_start_matches("http://").to_string()
}

/// `vi.waitFor` (default: 1000 ms, every 50 ms).
async fn wait_for(mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_millis(1000);
    while !cond() {
        assert!(Instant::now() < end, "timeout");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The signature the independent recomputation of the Node cases gives for these header values.
fn recompute(
    path: &str,
    cache: &str,
    ctype: &str,
    host: &str,
    payload: &str,
    amz_date: &str,
    secret: &str,
) -> String {
    let canonical = [
        "PUT",
        path,
        "",
        &format!("cache-control:{cache}\ncontent-type:{ctype}\nhost:{host}\nx-amz-content-sha256:{payload}\nx-amz-date:{amz_date}\n"),
        "cache-control;content-type;host;x-amz-content-sha256;x-amz-date",
        payload,
    ]
    .join("\n");
    let sts = format!(
        "AWS4-HMAC-SHA256\n20260304T050607Z\n20260304/eu-central-1/s3/aws4_request\n{}",
        sha(canonical.as_bytes())
    );
    let key = hm(
        &hm(
            &hm(
                &hm(format!("AWS4{secret}").as_bytes(), "20260304"),
                "eu-central-1",
            ),
            "s3",
        ),
        "aws4_request",
    );
    hm(&key, &sts).iter().map(|x| format!("{x:02x}")).collect()
}

// recording-storage.test.ts:181 "sends one PUT to endpoint/bucket/key with the body, Content-Type, Cache-Control and the SigV4 headers"
#[tokio::test]
async fn sends_one_put_to_endpoint_bucket_key_with_the_body_content_type_cache_control_and_the_sigv4_headers()
 {
    in_local(async {
        let server = S3Server::start().await;
        let body = random_bytes(5000);
        // the segment as a list of parts: 1200 + 0 + 3800 bytes
        let parts = vec![
            Bytes::copy_from_slice(&body[..1200]),
            Bytes::new(),
            Bytes::copy_from_slice(&body[1200..]),
        ];
        store(&server, true)
            .put(
                "pre/live/c 1/seg-7.m4s",
                parts,
                PutOptions {
                    content_type: "video/iso.segment".into(),
                    cache_control: CACHE.into(),
                    signal: None,
                },
            )
            .await
            .unwrap();
        let seen = server.seen.borrow();
        assert_eq!(seen.len(), 1);
        let s = &seen[0];
        assert_eq!(s.method, "PUT");
        assert_eq!(s.url, "/my-bucket/pre/live/c%201/seg-7.m4s");
        assert_eq!(s.body, body);
        assert_eq!(s.header("content-type"), Some("video/iso.segment"));
        assert_eq!(s.header("cache-control"), Some(CACHE));
        assert_eq!(s.header("content-length"), Some("5000"));
        assert_eq!(s.header("x-amz-date"), Some("20260304T050607Z"));
        assert_eq!(s.header("x-amz-content-sha256"), Some(sha(&body).as_str()));
        assert_eq!(s.header("host"), Some(server_host(&server).as_str()));
        let auth = s.header("authorization").unwrap();
        let prefix = "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260304/eu-central-1/s3/aws4_request, SignedHeaders=cache-control;content-type;host;x-amz-content-sha256;x-amz-date, Signature=";
        assert!(auth.starts_with(prefix), "{auth}");
        let sig = &auth[prefix.len()..];
        assert!(sig.len() == 64 && sig.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{auth}");
    })
    .await;
}

// recording-storage.test.ts:200 "the signature equals an independent recomputation from the request as received"
#[tokio::test]
async fn the_signature_equals_an_independent_recomputation_from_the_request_as_received() {
    in_local(async {
        let server = S3Server::start().await;
        let body = b"hello object";
        store(&server, true)
            .put("a/b$c.txt", buf(body), opts())
            .await
            .unwrap();
        let first = server.seen.borrow()[0].clone();
        let want = recompute(
            "/my-bucket/a/b%24c.txt",
            first.header("cache-control").unwrap(),
            first.header("content-type").unwrap(),
            first.header("host").unwrap(),
            first.header("x-amz-content-sha256").unwrap(),
            first.header("x-amz-date").unwrap(),
            creds().3,
        );
        assert_eq!(
            sha(&first.body),
            first.header("x-amz-content-sha256").unwrap()
        );
        let auth = first.header("authorization").unwrap().to_string();
        assert!(auth.ends_with(&format!("Signature={want}")));
        // a different secret gives a different signature
        let mut o = s3_opts(&server.endpoint, true);
        o.secret_access_key = "other".into();
        S3Store::with_now(o, Rc::new(|| NOW_MS))
            .put("a/b$c.txt", buf(body), opts())
            .await
            .unwrap();
        assert_ne!(
            server.seen.borrow()[1].header("authorization").unwrap(),
            auth
        );
    })
    .await;
}

// recording-storage.test.ts:222 "virtual-hosted style requests bucket.host/key and signs that host"
// (the Node case mocks `fetch`; here the request that goes on the wire is built by `build_put_request` and inspected)
#[test]
fn virtual_hosted_style_requests_bucket_host_key_and_signs_that_host() {
    let o = s3_opts("https://s3.example.com", false);
    let req = build_put_request(&o, NOW_MS, "pre/live/c1/init-0.mp4", buf(b"x"), &opts()).unwrap();
    assert_eq!(
        req.uri().to_string(),
        "https://my-bucket.s3.example.com/pre/live/c1/init-0.mp4"
    );
    assert_eq!(req.method(), "PUT");
    let h = |n: &str| {
        req.headers()
            .get(n)
            .map(|v| v.to_str().unwrap().to_string())
    };
    // the Host header is the signed host
    assert_eq!(h("host").as_deref(), Some("my-bucket.s3.example.com"));
    assert_eq!(h("content-length").as_deref(), Some("1"));
    assert_eq!(h("cache-control").as_deref(), Some(CACHE));
    assert_eq!(h("content-type").as_deref(), Some("video/mp4"));
    assert_eq!(h("x-amz-date").as_deref(), Some("20260304T050607Z"));
    assert_eq!(
        h("x-amz-content-sha256").as_deref(),
        Some(sha(b"x").as_str())
    );
    let want = recompute(
        "/pre/live/c1/init-0.mp4",
        CACHE,
        "video/mp4",
        "my-bucket.s3.example.com",
        &sha(b"x"),
        "20260304T050607Z",
        creds().3,
    );
    assert!(
        h("authorization")
            .unwrap()
            .ends_with(&format!("Signature={want}"))
    );
    // the body is the part list, as given
    let chunks: Vec<&Bytes> = hyper_body_chunks(&req);
    assert_eq!(chunks, [&Bytes::from_static(b"x")]);
    // Content-Length is set also for an empty body
    let empty = build_put_request(&o, NOW_MS, "k", vec![], &opts()).unwrap();
    assert_eq!(empty.headers().get("content-length").unwrap(), "0");
}

fn hyper_body_chunks(
    req: &http::Request<neolab_media_engine::recording::storage::s3::ChunkBody>,
) -> Vec<&Bytes> {
    req.body().chunks().collect()
}

// recording-storage.test.ts:246 "rejects on a non-2xx status with the status in the error (403, 500, 307)"
#[tokio::test]
async fn rejects_on_a_non_2xx_status_with_the_status_in_the_error_403_500_307() {
    in_local(async {
        let server = S3Server::start().await;
        for status in [403u16, 500, 307] {
            let headers = if status == 307 {
                vec![("location".to_string(), "http://127.0.0.1:1/x".to_string())]
            } else {
                vec![]
            };
            server.respond(Reply::Status(
                status,
                headers,
                b"<Error><Code>SignatureDoesNotMatch</Code></Error>".to_vec(),
            ));
            let err: StoreError = store(&server, true).put("k", buf(b"x"), opts()).await.unwrap_err();
            assert!(err.is_http());
            assert_eq!(err.name, "StoreHttpError");
            assert_eq!(err.status, Some(status));
            assert!(err.message.contains(&format!("HTTP {status}")));
            assert!(!err.message.contains(creds().3));
            assert_eq!(
                err.message,
                format!("S3 PUT k failed: HTTP {status} <Error><Code>SignatureDoesNotMatch</Code></Error>")
            );
        }
        // a redirect is not followed: three requests, none to the Location
        assert_eq!(server.seen.borrow().len(), 3);
    })
    .await;
}

// recording-storage.test.ts:257 "accepts any 2xx"
#[tokio::test]
async fn accepts_any_2xx() {
    in_local(async {
        let server = S3Server::start().await;
        server.respond(Reply::Status(204, vec![], vec![]));
        assert_eq!(
            store(&server, true).put("k", buf(b"x"), opts()).await,
            Ok(())
        );
    })
    .await;
}

// recording-storage.test.ts:262 "rejects on a network error"
#[tokio::test]
async fn rejects_on_a_network_error() {
    in_local(async {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let s = S3Store::new(s3_opts(&format!("http://127.0.0.1:{port}"), true));
        assert!(s.put("k", buf(b"x"), opts()).await.is_err());
    })
    .await;
}

// recording-storage.test.ts:270 "rejects on an already-aborted signal without sending"
#[tokio::test]
async fn rejects_on_an_already_aborted_signal_without_sending() {
    in_local(async {
        let server = S3Server::start().await;
        let sig = AbortSignal::new();
        sig.abort();
        let r = store(&server, true)
            .put("k", buf(b"x"), opts_with(sig))
            .await;
        assert!(r.is_err());
        assert_eq!(server.seen.borrow().len(), 0);
    })
    .await;
}

// recording-storage.test.ts:277 "rejects when the signal aborts while the server does not answer"
#[tokio::test]
async fn rejects_when_the_signal_aborts_while_the_server_does_not_answer() {
    in_local(async {
        let server = S3Server::start().await;
        server.respond(Reply::Never); // never answers
        let sig = AbortSignal::new();
        let p = tokio::task::spawn_local(store(&server, true).put(
            "k",
            buf(b"x"),
            opts_with(sig.clone()),
        ));
        let seen: Rc<RefCell<_>> = server.seen.clone();
        wait_for(|| seen.borrow().len() == 1).await;
        sig.abort_with("shutdown");
        let err = p.await.unwrap().unwrap_err();
        assert!(err.message.contains("shutdown"), "{err}");
    })
    .await;
}

// recording-storage.test.ts:286 "rejects on a timeout signal (the recorder's requestTimeoutMs)"
#[tokio::test]
async fn rejects_on_a_timeout_signal_the_recorders_request_timeout_ms() {
    in_local(async {
        let server = S3Server::start().await;
        server.respond(Reply::Never);
        let t0 = Instant::now();
        let err = store(&server, true)
            .put("k", buf(b"x"), opts_with(AbortSignal::timeout(150)))
            .await
            .unwrap_err();
        assert_eq!(err.name, "TimeoutError");
        assert!(t0.elapsed() < Duration::from_millis(3000));
    })
    .await;
}

// recording-storage.test.ts:294 "rejects when the signal aborts while the response body is still open"
#[tokio::test]
async fn rejects_when_the_signal_aborts_while_the_response_body_is_still_open() {
    in_local(async {
        let server = S3Server::start().await;
        // incomplete body; the connection stays open
        server.respond(Reply::Partial);
        let r = store(&server, true)
            .put("k", buf(b"x"), opts_with(AbortSignal::timeout(150)))
            .await;
        assert_eq!(r.unwrap_err().name, "TimeoutError");
    })
    .await;
}

// RO (M4-D2): what `build_put_request` builds is what reaches the wire through a hyper legacy client: the explicit `Host`
// (the signed virtual-hosted host, not the URI authority) and `Content-Length: 0` for an empty body.
#[tokio::test]
async fn the_explicit_host_and_content_length_zero_reach_the_wire() {
    use http_body_util::BodyExt;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;
    in_local(async {
        let server = S3Server::start().await;
        let port = server_host(&server).rsplit(':').next().unwrap().to_string();
        let o = s3_opts(&format!("http://localhost:{port}"), false);
        let (mut parts, body) = build_put_request(&o, NOW_MS, "k/e", vec![], &opts())
            .unwrap()
            .into_parts();
        assert_eq!(
            parts.headers.get("host").unwrap(),
            &format!("my-bucket.localhost:{port}")
        );
        // connect to the test server, keep every header
        parts.uri = format!("{}/k/e", server.endpoint).parse().unwrap();
        let client: Client<_, neolab_media_engine::recording::storage::s3::ChunkBody> =
            Client::builder(TokioExecutor::new()).build_http();
        let res = client
            .request(http::Request::from_parts(parts, body))
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        res.into_body().collect().await.unwrap();
        let seen = server.seen.borrow();
        assert_eq!(
            seen[0].header("host"),
            Some(format!("my-bucket.localhost:{port}").as_str())
        );
        assert_eq!(seen[0].header("content-length"), Some("0"));
        assert!(seen[0].body.is_empty());
    })
    .await;
}
