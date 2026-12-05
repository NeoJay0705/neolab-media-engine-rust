//! RO: `main` start failures through the binary: a config with `recording.storage` starts and stops (M4);
//! the failures that Node has too (a missing TLS file, a port in use) have the same stderr bytes as
//! `node $NODE_ENGINE_DIR/dist/main.js --config <file>` for the same file.

mod helpers;

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

use helpers::harness::test_tls_files;
use helpers::node::node_dir;

const BIN: &str = env!("CARGO_BIN_EXE_neolab-media-engine");

fn example() -> Value {
    serde_json::from_str(&std::fs::read_to_string("config.example.json").unwrap()).unwrap()
}

/// A config that starts: every port 0 on 127.0.0.1, metrics on.
fn startable() -> Value {
    let mut c = example();
    c["rtmp"]["host"] = json!("127.0.0.1");
    c["rtmp"]["port"] = json!(0);
    c["http"]["host"] = json!("127.0.0.1");
    c["http"]["port"] = json!(0);
    c["http"]["shieldSecret"] = json!("shield-secret");
    c["control"]["host"] = json!("127.0.0.1");
    c["control"]["port"] = json!(0);
    c["metrics"] = json!({ "enabled": true, "host": "127.0.0.1", "port": 0 });
    c
}

struct Cfg(PathBuf);
impl Cfg {
    fn new(name: &str, c: &Value) -> Cfg {
        let p = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("main-start-{}-{name}.json", std::process::id()));
        std::fs::write(&p, serde_json::to_string(c).unwrap()).unwrap();
        Cfg(p)
    }
}
impl Drop for Cfg {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run(cmd: &mut Command, cfg: &Cfg) -> Output {
    let child = cmd
        .arg("--config")
        .arg(&cfg.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.wait_with_output().unwrap()
}

fn rust(cfg: &Cfg) -> Output {
    run(&mut Command::new(BIN), cfg)
}

fn node(cfg: &Cfg) -> Output {
    let mut c = Command::new("node");
    c.arg(format!("{}/dist/main.js", node_dir()));
    run(&mut c, cfg)
}

fn stdout_msgs(o: &Output) -> Vec<String> {
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["msg"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

/// M4: a config with `recording.storage` starts (the N6 rejection ended with M4-T3): every listener is bound, and SIGTERM
/// exits 0 (the recorder closes first, with nothing to flush).
#[test]
fn recording_storage_starts_and_stops_with_exit_0() {
    use std::io::{BufRead, BufReader};
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("main-start-recording");
    for (i, storage) in [
        json!({ "type": "dir", "path": dir }),
        json!({ "type": "s3", "endpoint": "https://s3.example.com", "region": "r", "bucket": "b", "accessKeyId": "k", "secretAccessKey": "s" }),
    ]
    .into_iter()
    .enumerate()
    {
        let mut c = startable();
        c["recording"] = json!({ "storage": storage });
        c["transcode"] = json!({ "encoder": "none" });
        let cfg = Cfg::new(&format!("storage-{i}"), &c);
        let mut child = Command::new(BIN)
            .arg("--config")
            .arg(&cfg.0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut msgs = Vec::new();
        loop {
            let mut line = String::new();
            if out.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let m = serde_json::from_str::<Value>(&line).unwrap()["msg"]
                .as_str()
                .unwrap()
                .to_string();
            let done = m == "rtmp listening";
            msgs.push(m);
            if done {
                break;
            }
        }
        assert_eq!(
            msgs,
            [
                "engine starting",
                "http listening",
                "control listening",
                "metrics listening",
                "rtmp listening"
            ],
            "storage-{i}"
        );
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let o = child.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(0), "storage-{i}");
        assert!(o.stderr.is_empty(), "storage-{i}");
    }
}

#[test]
fn missing_config_argument_exits_1() {
    let o = Command::new(BIN).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "error: missing --config <path>\n"
    );
    assert!(o.stdout.is_empty());
}

#[test]
fn missing_tls_cert_path_has_the_stderr_of_node() {
    let (_, key) = test_tls_files();
    let missing = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-such-cert.pem");
    // RTMPS and HTTPS, each with a missing certificate and with a missing key.
    let mut cases: Vec<(&str, Value)> = Vec::new();
    let mut c = startable();
    c["rtmps"] = json!({ "host": "127.0.0.1", "port": 0, "certPath": missing, "keyPath": key });
    cases.push(("rtmps-cert", c));
    let mut c = startable();
    c["http"]["tls"] = json!({ "certPath": missing, "keyPath": key });
    cases.push(("http-cert", c));
    let (cert, _) = test_tls_files();
    let mut c = startable();
    c["rtmps"] = json!({ "host": "127.0.0.1", "port": 0, "certPath": cert, "keyPath": missing });
    cases.push(("rtmps-key", c));
    for (name, c) in cases {
        let cfg = Cfg::new(name, &c);
        let (r, n) = (rust(&cfg), node(&cfg));
        assert_eq!(n.status.code(), Some(1), "{name}: Node exits 1");
        assert_eq!(r.status.code(), Some(1), "{name}");
        assert!(!n.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&r.stderr),
            String::from_utf8_lossy(&n.stderr),
            "{name}: stderr"
        );
        assert_eq!(r.stderr, n.stderr, "{name}: stderr bytes");
        // The same lines on stdout (up to the random bootId): the failure comes right after `engine starting`.
        assert_eq!(stdout_msgs(&r), ["engine starting"], "{name}");
        assert_eq!(stdout_msgs(&n), ["engine starting"], "{name}");
    }
}

#[test]
fn a_port_in_use_has_the_stderr_of_node() {
    let (cert, key) = test_tls_files();
    for which in ["http", "control", "metrics", "rtmp", "rtmps"] {
        let blocker = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = blocker.local_addr().unwrap().port();
        let mut c = startable();
        c["rtmps"] = json!({ "host": "127.0.0.1", "port": 0, "certPath": cert, "keyPath": key });
        match which {
            "http" | "control" | "rtmp" => c[which]["port"] = json!(port),
            "metrics" => c["metrics"]["port"] = json!(port),
            _ => c["rtmps"]["port"] = json!(port),
        }
        let cfg = Cfg::new(&format!("inuse-{which}"), &c);
        let (r, n) = (rust(&cfg), node(&cfg));
        assert_eq!(n.status.code(), Some(1), "{which}: Node exits 1");
        assert_eq!(r.status.code(), Some(1), "{which}");
        let expect = format!("error: listen EADDRINUSE: address already in use 127.0.0.1:{port}\n");
        assert_eq!(String::from_utf8_lossy(&n.stderr), expect, "{which}: Node");
        assert_eq!(String::from_utf8_lossy(&r.stderr), expect, "{which}: Rust");
        // The listeners bound before the failing one were logged, in the same order, and none after it.
        // (`rtmp listening` is logged after both RTMP listeners are bound, so an RTMPS failure logs neither.)
        let order = ["http", "control", "metrics", "rtmp"];
        let upto = order.iter().position(|w| *w == which).unwrap_or(3);
        let mut want = vec!["engine starting".to_string()];
        want.extend(order[..upto].iter().map(|w| format!("{w} listening")));
        assert_eq!(stdout_msgs(&r), want, "{which}: Rust stdout");
        assert_eq!(stdout_msgs(&n), want, "{which}: Node stdout");
    }
}

/// Rust-only difference check (review finding R2-01): a DER certificate is accepted by `loadTlsMaterial` but rejected when the
/// TLS context is built (OpenSSL reads PEM only), so the start fails like Node: `error: <openssl message>`, exit 1, after
/// `engine starting` only (the HTTP server is created before the RTMP one, and neither listens yet).
#[test]
fn a_der_certificate_has_the_stderr_of_node() {
    let (cert, key) = test_tls_files();
    let der = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("main-start-{}-cert.der", std::process::id()));
    let out = Command::new("openssl")
        .args(["x509", "-in", &cert, "-outform", "DER", "-out"])
        .arg(&der)
        .output()
        .expect("openssl CLI");
    assert!(out.status.success());
    let mut cases: Vec<(&str, Value)> = Vec::new();
    let mut c = startable();
    c["http"]["tls"] = json!({ "certPath": der, "keyPath": key });
    cases.push(("der-http", c));
    let mut c = startable();
    c["rtmps"] = json!({ "host": "127.0.0.1", "port": 0, "certPath": der, "keyPath": key });
    cases.push(("der-rtmps", c));
    for (name, c) in cases {
        let cfg = Cfg::new(name, &c);
        let (r, n) = (rust(&cfg), node(&cfg));
        assert_eq!(n.status.code(), Some(1), "{name}: Node exits 1");
        assert_eq!(r.status.code(), Some(1), "{name}");
        assert_eq!(
            String::from_utf8_lossy(&n.stderr),
            "error: error:0480006C:PEM routines::no start line\n",
            "{name}: Node"
        );
        assert_eq!(r.stderr, n.stderr, "{name}: stderr bytes");
        assert_eq!(stdout_msgs(&r), ["engine starting"], "{name}");
        assert_eq!(stdout_msgs(&n), ["engine starting"], "{name}");
    }
    let _ = std::fs::remove_file(&der);
}
