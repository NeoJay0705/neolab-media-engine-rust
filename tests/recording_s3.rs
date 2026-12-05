//! Translation of `test/e2e/recording-s3.test.ts` of the Node engine (RT, M4-D7): `S3Store` against a SigV4-validating S3
//! service, SeaweedFS `chrislusf/seaweedfs:4.56` in Docker. `#[ignore = "needs Docker"]`; run with
//! `cargo test --test recording_s3 -- --ignored --nocapture`.
//!
//! One driver test starts one container (Node: `beforeAll`), runs the five cases in order, reports each, and removes the
//! container also when a case or the start fails (Node: `afterAll`). Without Docker it fails with Node's message
//! (`recording-s3.test.ts:48-50`), it is not skipped.

mod helpers;

use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use helpers::in_local;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use neolab_media_engine::config::{S3StorageConfig, StorageConfig};
use neolab_media_engine::log::system_clock;
use neolab_media_engine::recording::storage::s3::SigV4Input;
use neolab_media_engine::recording::storage::{
    ObjectStore, PutOptions, S3Options, S3Store, amz_date_of, create_object_store, s3_target,
    sign_v4,
};
use sha2::{Digest, Sha256};

const IMAGE: &str = "chrislusf/seaweedfs:4.56"; // pinned: the version V1 was verified with
const ACCESS: &str = "AKIATESTKEYV1";
const SECRET: &str = "v1-test-secret-key-0123456789";
const REGION: &str = "us-east-1";
const BUCKET: &str = "v1-bucket";
const CACHE: &str = "public, max-age=31536000, immutable";

fn sha_hex(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// `docker <args>`: (exit status ok, stdout, stderr or the spawn error).
fn docker(args: &[&str]) -> Result<(bool, String, String), String> {
    let out = Command::new("docker")
        .args(args)
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "spawnSync docker ENOENT".to_string(),
            _ => e.to_string(),
        })?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// `afterAll`: removes the container and the temporary directory, however the test ends.
struct Cleanup {
    name: String,
    tmp: std::path::PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .output();
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

#[derive(Clone)]
struct Ctx {
    endpoint: String,
}

/// A signed request made without `S3Store` (bucket creation and read-back): (status, headers, body).
async fn signed_fetch(
    endpoint: &str,
    method: &str,
    path: &str,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    let e = url::Url::parse(endpoint).unwrap();
    let host = format!("{}:{}", e.host_str().unwrap(), e.port().unwrap());
    let empty_sha = sha_hex(b"");
    let amz_date = amz_date_of((system_clock())());
    let auth = sign_v4(&SigV4Input {
        method: method.into(),
        path: path.into(),
        query: String::new(),
        headers: [
            ("host", host.as_str()),
            ("x-amz-content-sha256", empty_sha.as_str()),
            ("x-amz-date", amz_date.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
        payload_hash: empty_sha.clone(),
        access_key_id: ACCESS.into(),
        secret_access_key: SECRET.into(),
        region: REGION.into(),
        service: "s3".into(),
        amz_date: amz_date.clone(),
    })
    .authorization;
    let req = http::Request::builder()
        .method(method)
        .uri(format!("{endpoint}{path}"))
        .header("x-amz-content-sha256", empty_sha)
        .header("x-amz-date", amz_date)
        .header("authorization", auth)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let res = client.request(req).await.map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let headers = res
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let body = res
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes()
        .to_vec();
    Ok((status, headers, body))
}

fn header<'a>(h: &'a [(String, String)], name: &str) -> Option<&'a str> {
    h.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn options(endpoint: &str) -> S3Options {
    S3Options {
        endpoint: endpoint.into(),
        region: REGION.into(),
        bucket: BUCKET.into(),
        access_key_id: ACCESS.into(),
        secret_access_key: SECRET.into(),
        path_style: true,
    }
}

fn store(c: &Ctx) -> S3Store {
    S3Store::new(options(&c.endpoint))
}

fn put_opts(content_type: &str) -> PutOptions {
    PutOptions {
        content_type: content_type.into(),
        cache_control: CACHE.into(),
        signal: None,
    }
}

/// `randomBytes(n)` (any bytes do).
fn random_bytes(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x2545_F491_4F6C_DD1D ^ (n as u64);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// `beforeAll`: starts the container, waits until it accepts the signed bucket creation.
async fn start(cleanup_slot: &mut Option<Cleanup>) -> Ctx {
    let v = docker(&["version", "--format", "{{.Server.Version}}"]);
    match &v {
        Ok((true, _, _)) => {}
        Ok((false, _, stderr)) => panic!(
            "V1 needs Docker (a SigV4-validating S3 service): `docker version` failed: {}",
            stderr.trim()
        ),
        Err(e) => {
            panic!("V1 needs Docker (a SigV4-validating S3 service): `docker version` failed: {e}")
        }
    }
    if !docker(&["image", "inspect", IMAGE]).is_ok_and(|r| r.0) {
        let pull = docker(&["pull", IMAGE]).unwrap();
        if !pull.0 {
            panic!("V1: cannot pull {IMAGE}: {}", pull.2.trim());
        }
    }
    let name = format!(
        "neolab-v1-s3-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let tmp = std::env::temp_dir().join(format!("v1-s3-{}-{}", std::process::id(), name.len()));
    std::fs::create_dir_all(&tmp).unwrap();
    // from here on the container (if it got started) and the directory are removed by the guard
    *cleanup_slot = Some(Cleanup {
        name: name.clone(),
        tmp: tmp.clone(),
    });
    let conf = tmp.join("s3.json");
    std::fs::write(
        &conf,
        serde_json::json!({"identities": [{
            "name": "v1",
            "credentials": [{"accessKey": ACCESS, "secretKey": SECRET}],
            "actions": ["Admin", "Read", "Write", "List", "Tagging"],
        }]})
        .to_string(),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let mount = format!("{}:/etc/s3.json:ro", conf.display());
    let run = docker(&[
        "run",
        "-d",
        "--name",
        &name,
        "-p",
        "127.0.0.1::8333",
        "-v",
        &mount,
        IMAGE,
        "server",
        "-s3",
        "-s3.config=/etc/s3.json",
        "-dir=/data",
    ])
    .unwrap();
    if !run.0 {
        panic!("V1: cannot start {IMAGE}: {}", run.2.trim());
    }
    let port_out = docker(&["port", &name, "8333/tcp"]).unwrap().1;
    let port = port_out
        .trim()
        .split('\n')
        .next()
        .and_then(|l| l.split(':').next_back())
        .unwrap_or("");
    if port.is_empty() {
        panic!("V1: no host port for the S3 container");
    }
    let endpoint = format!("http://127.0.0.1:{port}");

    // wait until the service accepts the (signed) bucket creation
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut last;
    loop {
        match signed_fetch(&endpoint, "PUT", &format!("/{BUCKET}")).await {
            Ok((status, _, body)) => {
                last = format!("HTTP {status} {}", String::from_utf8_lossy(&body));
                if status == 200 {
                    break;
                }
            }
            Err(e) => last = e, // only connection errors are retried
        }
        if Instant::now() > deadline {
            let logs = docker(&["logs", "--tail", "20", &name])
                .map(|r| r.1)
                .unwrap_or_default();
            panic!("V1: S3 service not ready: {last}\n{logs}");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ctx { endpoint }
}

// recording-s3.test.ts:93 "PUT with a prefix reads back with equal bytes, Content-Type and Cache-Control"
async fn case_put_with_a_prefix_reads_back(c: Ctx) {
    let body = random_bytes(300_000);
    let key = "rec-prefix/live/conn 1/r2/seg-5.m4s";
    // the segment as its list of part `Bytes` (three parts)
    let parts: Vec<Bytes> = body.chunks(100_000).map(Bytes::copy_from_slice).collect();
    store(&c)
        .put(key, parts, put_opts("video/iso.segment"))
        .await
        .unwrap();
    let path = s3_target(&c.endpoint, BUCKET, key, true).unwrap().path;
    let (status, headers, got) = signed_fetch(&c.endpoint, "GET", &path).await.unwrap();
    assert_eq!(status, 200);
    assert!(got == body);
    assert_eq!(header(&headers, "content-type"), Some("video/iso.segment"));
    assert_eq!(header(&headers, "cache-control"), Some(CACHE));
    println!(
        "V1 accepted: PUT {key} ({} bytes) -> read back equal, Content-Type={}, Cache-Control={}",
        body.len(),
        header(&headers, "content-type").unwrap(),
        header(&headers, "cache-control").unwrap()
    );
}

// recording-s3.test.ts:105 "an index object (application/json) and an empty body are accepted"
// (the Node body only puts the index object; the empty body of the title is added here, it is the `Content-Length: 0` case)
async fn case_an_index_object_and_an_empty_body_are_accepted(c: Ctx) {
    let json = br#"{"version":1,"seq":0}"#.to_vec();
    store(&c)
        .put(
            "rec-prefix/live/c1/index-0.json",
            vec![Bytes::from(json.clone())],
            put_opts("application/json"),
        )
        .await
        .unwrap();
    let (status, headers, got) = signed_fetch(
        &c.endpoint,
        "GET",
        &format!("/{BUCKET}/rec-prefix/live/c1/index-0.json"),
    )
    .await
    .unwrap();
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "content-type"), Some("application/json"));
    assert!(got == json);
    // added: an empty body
    store(&c)
        .put(
            "rec-prefix/live/c1/empty.bin",
            vec![],
            put_opts("video/mp4"),
        )
        .await
        .unwrap();
    let (status, _, got) = signed_fetch(
        &c.endpoint,
        "GET",
        &format!("/{BUCKET}/rec-prefix/live/c1/empty.bin"),
    )
    .await
    .unwrap();
    assert_eq!(status, 200);
    assert!(got.is_empty());
}

// recording-s3.test.ts:114 "the factory-built store works the same"
async fn case_the_factory_built_store_works_the_same(c: Ctx) {
    let s: Rc<dyn ObjectStore> = create_object_store(&StorageConfig::S3(S3StorageConfig {
        endpoint: c.endpoint.clone(),
        region: REGION.into(),
        bucket: BUCKET.into(),
        access_key_id: ACCESS.into(),
        secret_access_key: SECRET.into(),
        path_style: true,
        prefix: String::new(),
    }));
    s.put(
        "factory/x.bin",
        vec![Bytes::from_static(b"abc")],
        put_opts("video/mp4"),
    )
    .await
    .unwrap();
    let (_, _, got) = signed_fetch(&c.endpoint, "GET", &format!("/{BUCKET}/factory/x.bin"))
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&got), "abc");
}

// recording-s3.test.ts:121 "a wrong secret is rejected with 403 and stores nothing"
async fn case_a_wrong_secret_is_rejected_with_403_and_stores_nothing(c: Ctx) {
    let mut o = options(&c.endpoint);
    o.secret_access_key = format!("{SECRET}x");
    let err = S3Store::new(o)
        .put(
            "rec-prefix/denied.bin",
            vec![Bytes::from_static(b"nope")],
            put_opts("video/mp4"),
        )
        .await
        .unwrap_err();
    assert!(err.is_http());
    assert_eq!(err.status, Some(403));
    println!(
        "V1 rejected: wrong secret -> {}",
        err.message.chars().take(160).collect::<String>()
    );
    let (status, _, _) = signed_fetch(
        &c.endpoint,
        "GET",
        &format!("/{BUCKET}/rec-prefix/denied.bin"),
    )
    .await
    .unwrap();
    assert_eq!(status, 404);
}

// recording-s3.test.ts:130 "an unknown access key is rejected"
async fn case_an_unknown_access_key_is_rejected(c: Ctx) {
    let mut o = options(&c.endpoint);
    o.access_key_id = "AKIAUNKNOWN".into();
    let err = S3Store::new(o)
        .put(
            "rec-prefix/denied2.bin",
            vec![Bytes::from_static(b"n")],
            put_opts("video/mp4"),
        )
        .await
        .unwrap_err();
    assert!(err.is_http());
    assert!([Some(400), Some(403)].contains(&err.status), "{err}");
}

type Case = fn(Ctx) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

macro_rules! case {
    ($f:ident) => {
        |c| Box::pin($f(c))
    };
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn v1_s3store_against_a_sigv4_validating_s3_service() {
    let mut cleanup: Option<Cleanup> = None;
    in_local(async {
        let ctx = start(&mut cleanup).await;
        let cases: [(&str, Case); 5] = [
            (
                "PUT with a prefix reads back with equal bytes, Content-Type and Cache-Control",
                case!(case_put_with_a_prefix_reads_back),
            ),
            (
                "an index object (application/json) and an empty body are accepted",
                case!(case_an_index_object_and_an_empty_body_are_accepted),
            ),
            (
                "the factory-built store works the same",
                case!(case_the_factory_built_store_works_the_same),
            ),
            (
                "a wrong secret is rejected with 403 and stores nothing",
                case!(case_a_wrong_secret_is_rejected_with_403_and_stores_nothing),
            ),
            (
                "an unknown access key is rejected",
                case!(case_an_unknown_access_key_is_rejected),
            ),
        ];
        let mut failed = Vec::new();
        for (i, (title, f)) in cases.iter().enumerate() {
            // a panic inside a case is caught as a JoinError, so the remaining cases still run
            let r = tokio::task::spawn_local(f(ctx.clone())).await;
            match r {
                Ok(()) => println!("case {}/5 ok: {title}", i + 1),
                Err(e) => {
                    println!("case {}/5 FAILED: {title}: {e}", i + 1);
                    failed.push(*title);
                }
            }
        }
        assert!(failed.is_empty(), "failed cases: {failed:?}");
    })
    .await;
    drop(cleanup);
}
