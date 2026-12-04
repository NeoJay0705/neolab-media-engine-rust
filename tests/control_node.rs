//! RO: `src/control/server.rs` (+ `DrainState`) against the Node engine (`$NODE_ENGINE_DIR/dist/control/server.js`). One `node`
//! subprocess starts the Node control server (stub RTMP server and metadata handler, the same secrets) and sends the scripted
//! requests with the `node:http` client; the Rust control server gets the same requests over a raw TCP client. Compared per
//! request: the status and the reason phrase (the raw status line), the headers the server sets (`cache-control`, `content-type`, `content-length`, `allow`,
//! `www-authenticate`; `connection` only where the code sets it, the 413s) and the body.
//!
//! Script: health live/ready (all methods, `full`, draining), the draining API (valid and invalid bodies, oversize, methods,
//! signal draining: 409 and 200), the connection list / one connection / terminate (found, not found, percent-encoded and
//! malformed ids, wrong methods, trailing slash), unknown paths and queries, authentication of the control and the subscribe
//! route (missing, wrong scheme, other route's secret, the second of two secrets), the subscribe hand-off (method, size limit
//! 64 KiB vs 4 KiB, bad path encodings).
//!
//! The metrics (`controlRequest`, `httpResponse`) are covered by `tests/metrics_node.rs` for the values and are not part of this
//! comparison. The test prints the number of requests compared.

mod helpers;

use std::cell::Cell;
use std::rc::Rc;

use bytes::Bytes;
use helpers::in_local;
use helpers::node::run_node;
use neolab_media_engine::config::parse_config;
use neolab_media_engine::control::server::{
    ControlRtmp, ControlServerOptions, DrainState, SubscribeHandler, create_control_server,
};
use neolab_media_engine::http::h1::{Request, ResponseHandle};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::reload::credentials::{CredentialSnapshot, Credentials};
use neolab_media_engine::rtmp::lifecycle::{Snapshot, SnapshotState};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn conns() -> Vec<Snapshot> {
    vec![
        Snapshot {
            connection_id: "c1".into(),
            stream_id: Some("s1".into()),
            state: SnapshotState::Ready,
            stalled: false,
            started_at: 1_700_000_000_000,
            last_media_at: Some(1_700_000_001_500),
        },
        Snapshot {
            connection_id: "a/b".into(),
            stream_id: None,
            state: SnapshotState::Admitting,
            stalled: true,
            started_at: 1_700_000_002_000,
            last_media_at: None,
        },
        Snapshot {
            connection_id: "ünï c".into(),
            stream_id: Some("s3".into()),
            state: SnapshotState::Publishing,
            stalled: false,
            started_at: 1,
            last_media_at: Some(2),
        },
    ]
}

fn conn_json(s: &Snapshot) -> Value {
    json!({"connectionId": s.connection_id, "streamId": s.stream_id, "state": s.state.as_str(), "stalled": s.stalled,
           "startedAt": s.started_at, "lastMediaAt": s.last_media_at})
}

fn req(method: &str, path: &str, auth: Option<&str>, body: Option<String>) -> Value {
    let mut headers = serde_json::Map::new();
    if let Some(a) = auth {
        headers.insert("Authorization".into(), json!(a));
    }
    json!({"op": "req", "method": method, "path": path, "headers": headers, "body": body})
}

fn script() -> Vec<Value> {
    let c = Some("Bearer ctl-1");
    let m = Some("Bearer meta-1");
    let put = |body: &str| req("PUT", "/v1/node/draining", c, Some(body.to_string()));
    let mut v = vec![];
    // health
    for method in ["GET", "POST", "PUT", "HEAD"] {
        v.push(req(method, "/health/live", None, None));
        v.push(req(method, "/health/ready", None, None));
    }
    v.push(json!({"op": "full", "on": true}));
    v.push(req("GET", "/health/ready", None, None));
    v.push(req("GET", "/health/live?x=1", None, None));
    v.push(req("GET", "/health/ready?probe", None, None));
    v.push(req("GET", "/health/%6Cive", None, None));
    v.push(req("GET", "/health/live/", None, None));
    // draining API
    v.push(req("GET", "/v1/node/draining", c, None));
    v.push(req(
        "PUT",
        "/v1/node/draining",
        None,
        Some("{\"draining\":true}".into()),
    ));
    for body in [
        "{\"draining\":true}",
        "{\"draining\":true}",
        "{\"draining\":false}",
        "{\"draining\":false}",
        "{}",
        "[]",
        "null",
        "5",
        "\"x\"",
        "not json",
        "",
        "{\"draining\":\"yes\"}",
        "{\"draining\":1}",
        "{\"draining\":null}",
        "{\"draining\":true,\"x\":1}",
        "[{\"draining\":true}]",
    ] {
        v.push(put(body));
    }
    v.push(put("{\"draining\":true}"));
    v.push(req("GET", "/health/ready", None, None));
    v.push(json!({"op": "full", "on": false}));
    v.push(req("GET", "/health/ready", None, None));
    v.push(put(&format!(
        "{{\"draining\":true,\"pad\":\"{}\"}}",
        "x".repeat(4100)
    )));
    v.push(put(&format!(
        "{{\"draining\":false,\"pad\":\"{}\"}}",
        "x".repeat(4000)
    )));
    v.push(req(
        "POST",
        "/v1/node/draining",
        c,
        Some("{\"draining\":false}".into()),
    ));
    v.push(req("DELETE", "/v1/node/draining", c, None));
    // signal draining: leaving is refused (409), staying is ok
    v.push(json!({"op": "signal"}));
    v.push(put("{\"draining\":false}"));
    v.push(put("{\"draining\":true}"));
    v.push(req("GET", "/health/ready", None, None));
    v.push(json!({"op": "signal"}));
    // connections
    v.push(req("GET", "/v1/connections", c, None));
    v.push(req("GET", "/v1/connections?x=1", c, None));
    v.push(req("POST", "/v1/connections", c, None));
    v.push(req("GET", "/v1/connections", None, None));
    v.push(req("GET", "/v1/connections", m, None));
    v.push(req("GET", "/v1/connections", Some("Bearer ctl-2"), None));
    v.push(req("GET", "/v1/connections", Some("bearer ctl-1"), None));
    v.push(req("GET", "/v1/connections", Some("Bearer  ctl-1"), None));
    v.push(req("GET", "/v1/connections", Some("Basic ctl-1"), None));
    v.push(req("GET", "/v1/connections", Some("ctl-1"), None));
    v.push(req("GET", "/v1/connections", Some("Bearer ctl-1 "), None));
    v.push(req("GET", "/v1/connections/c1", c, None));
    v.push(req("GET", "/v1/connections/c1?x=1", c, None));
    v.push(req("GET", "/v1/connections/nope", c, None));
    v.push(req("GET", "/v1/connections/a%2Fb", c, None));
    v.push(req("GET", "/v1/connections/a/b", c, None));
    v.push(req("GET", "/v1/connections/%C3%BCn%C3%AF%20c", c, None));
    v.push(req("GET", "/v1/connections/%zz", c, None));
    v.push(req("GET", "/v1/connections/%C3", c, None));
    v.push(req("GET", "/v1/connections/", c, None));
    v.push(req("POST", "/v1/connections/c1", c, None));
    v.push(req("POST", "/v1/connections/c1/terminate", c, None));
    v.push(req("POST", "/v1/connections/nope/terminate", c, None));
    v.push(req("POST", "/v1/connections/a%2Fb/terminate", c, None));
    v.push(req("GET", "/v1/connections/c1/terminate", c, None));
    v.push(req("POST", "/v1/connections//terminate", c, None));
    v.push(req("POST", "/v1/connections/c1/terminate/", c, None));
    v.push(req("POST", "/v1/connections/c1/terminate", None, None));
    v.push(req("GET", "/", c, None));
    v.push(req("GET", "/v1", c, None));
    v.push(req("GET", "/nope", None, None));
    v.push(req("GET", "//v1/connections", c, None));
    v.push(req("GET", "/v1/Connections", c, None));
    // subscribe route
    v.push(req(
        "POST",
        "/v1/metadata/subscribe",
        m,
        Some("{\"shard\":{\"k\":0,\"n\":1}}".into()),
    ));
    v.push(req(
        "POST",
        "/v1/metadata/subscribe?a=b",
        Some("Bearer meta-2"),
        Some("{}".into()),
    ));
    v.push(req("POST", "/v1/metadata/subscribe", c, Some("{}".into())));
    v.push(req(
        "POST",
        "/v1/metadata/subscribe",
        None,
        Some("{}".into()),
    ));
    v.push(req("GET", "/v1/metadata/subscribe", m, None));
    v.push(req("PUT", "/v1/metadata/subscribe", m, Some("{}".into())));
    v.push(req(
        "POST",
        "/v1/metadata/subscribe",
        m,
        Some("x".repeat(65537)),
    ));
    v.push(req(
        "POST",
        "/v1/metadata/subscribe",
        m,
        Some("x".repeat(65536)),
    ));
    v.push(req("POST", "/v1/metadata/subscribe/", m, Some("{}".into())));
    v.push(req("POST", "/v1/connections", m, Some("{}".into())));
    v.push(req("POST", "/v1/connections", c, Some("x".repeat(4097))));
    v
}

const NODE_BODY: &str = r#"
const { createControlServer, DrainState } = await import(dir + "/dist/control/server.js");
const { Credentials } = await import(dir + "/dist/reload/credentials.js");
const { createLogger } = await import(dir + "/dist/log/index.js");
const http = await import("node:http");
let full = false;
const drain = new DrainState();
const rtmp = {
  list: () => input.conns,
  get: (id) => input.conns.find((c) => c.connectionId === id),
  terminate: (id) => input.conns.some((c) => c.connectionId === id),
  isFull: () => full,
};
const metadata = { handleSubscribe: async (req, res) => { for await (const _ of req) { /* body */ } res.writeHead(200, { "Content-Type": "text/plain" }); res.end("sub"); } };
const credentials = new Credentials({ hookSecret: "h", controlSecrets: input.control, metadataSecrets: input.metadata });
const server = createControlServer({
  config: { control: { host: "127.0.0.1", port: 0 } }, nodeId: "node-test", bootId: "boot-test",
  logger: createLogger(() => {}), rtmp, drain, metadata, credentials,
});
const { port } = await server.listen();
const KEEP = ["cache-control", "content-type", "content-length", "allow", "www-authenticate"];
const send = (op) => new Promise((resolve) => {
  const body = op.body === null ? undefined : Buffer.from(op.body);
  const headers = { ...op.headers };
  if (body !== undefined) headers["Content-Length"] = String(body.length);
  const r = http.request({ host: "127.0.0.1", port, method: op.method, path: op.path, headers, agent: false }, (res) => {
    const chunks = [];
    res.on("data", (c) => chunks.push(c));
    res.on("end", () => {
      const h = {};
      for (const k of KEEP) if (res.headers[k] !== undefined) h[k] = res.headers[k];
      if (res.statusCode === 413) h.connection = res.headers.connection ?? null;
      resolve({ status: res.statusCode, reason: res.statusMessage, headers: h, body: Buffer.concat(chunks).toString("utf8") });
    });
    res.on("error", () => resolve({ error: true }));
  });
  r.on("error", () => resolve({ error: true }));
  if (body !== undefined) r.write(body);
  r.end();
});
const out = [];
for (const op of input.ops) {
  if (op.op === "full") full = op.on;
  else if (op.op === "signal") out.push({ op: "signal", entered: drain.enterSignal(), mode: drain.mode });
  else out.push(await send(op));
}
await server.close();
process.stdout.write(JSON.stringify(out));
"#;

struct Rtmp {
    full: Rc<Cell<bool>>,
}

impl ControlRtmp for Rtmp {
    fn list(&self) -> Vec<Snapshot> {
        conns()
    }
    fn get(&self, id: &str) -> Option<Snapshot> {
        conns().into_iter().find(|c| c.connection_id == id)
    }
    fn terminate(&self, id: &str) -> bool {
        conns().iter().any(|c| c.connection_id == id)
    }
    fn is_full(&self) -> bool {
        self.full.get()
    }
}

struct Sub;
impl SubscribeHandler for Sub {
    fn handle_subscribe(&self, req: Request, res: ResponseHandle) {
        req.body.read_all(usize::MAX, move |_| {
            res.send(
                200,
                vec![("Content-Type".into(), "text/plain".into())],
                vec![Bytes::from_static(b"sub")],
            );
        });
    }
}

/// One request over a fresh connection (`Connection: close`); returns the parsed response.
async fn send(port: u16, op: &Value) -> Value {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let body = op["body"].as_str();
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n",
        op["method"].as_str().unwrap(),
        op["path"].as_str().unwrap()
    );
    for (k, v) in op["headers"].as_object().unwrap() {
        head += &format!("{k}: {}\r\n", v.as_str().unwrap());
    }
    if let Some(b) = body {
        head += &format!("Content-Length: {}\r\n", b.len());
    }
    head += "\r\n";
    let _ = s.write_all(head.as_bytes()).await;
    if let Some(b) = body {
        let _ = s.write_all(b.as_bytes()).await;
    }
    let mut raw = vec![];
    let mut buf = [0u8; 8192];
    loop {
        match s.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (h, b) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no response to {op}: {text:?}"));
    let mut lines = h.split("\r\n");
    // The raw status line is compared: the code and the reason phrase (`res.statusMessage` on the Node side).
    let status_line = lines.next().unwrap();
    let mut parts = status_line.splitn(3, ' ');
    assert_eq!(parts.next(), Some("HTTP/1.1"), "{status_line:?}");
    let status: u64 = parts.next().unwrap().parse().unwrap();
    let reason = parts.next().unwrap_or("");
    let mut headers = serde_json::Map::new();
    for l in lines {
        let (k, v) = l.split_once(": ").unwrap();
        let k = k.to_ascii_lowercase();
        if [
            "cache-control",
            "content-type",
            "content-length",
            "allow",
            "www-authenticate",
        ]
        .contains(&k.as_str())
            || (status == 413 && k == "connection")
        {
            headers.insert(k, json!(v));
        }
    }
    if status == 413 && !headers.contains_key("connection") {
        headers.insert("connection".into(), Value::Null);
    }
    json!({"status": status, "reason": reason, "headers": headers, "body": b})
}

/// RO: the control server of Rust and of Node answer the same scripted requests alike.
#[tokio::test]
async fn control_server_matches_node() {
    in_local(async {
        let ops = script();
        let list: Vec<Value> = conns().iter().map(conn_json).collect();
        let input = json!({"ops": ops, "conns": list, "control": ["ctl-1", "ctl-2"], "metadata": ["meta-1", "meta-2"]});
        let node = run_node(NODE_BODY, &input);
        let node = node.as_array().unwrap();

        let mut raw = helpers::harness::p2_required();
        raw["nodeId"] = json!("node-test");
        raw["rtmp"] = json!({"host": "127.0.0.1", "port": 0});
        raw["hook"] = json!({"url": "http://127.0.0.1:1/hook", "secret": "h"});
        let config = Rc::new(parse_config(&raw).unwrap_or_else(|e| panic!("config: {e}")));
        let full = Rc::new(Cell::new(false));
        let drain = Rc::new(DrainState::default());
        let server = create_control_server(ControlServerOptions {
            config,
            node_id: "node-test".into(),
            boot_id: "boot-test".into(),
            logger: create_logger(Some(Rc::new(|_: &str| {})), None, None),
            rtmp: Rc::new(Rtmp { full: Rc::clone(&full) }),
            drain: Rc::clone(&drain),
            metadata: Rc::new(Sub),
            credentials: Some(Rc::new(Credentials::new(CredentialSnapshot {
                hook_secret: "h".into(),
                control_secrets: vec!["ctl-1".into(), "ctl-2".into()],
                shield_secrets: None,
                metadata_secrets: vec!["meta-1".into(), "meta-2".into()],
            }))),
            metrics: None,
            h1: None,
        });
        let port = server.listen().await.unwrap().port;
        let mut rust = vec![];
        for op in &ops {
            match op["op"].as_str().unwrap() {
                "full" => full.set(op["on"].as_bool().unwrap()),
                "signal" => {
                    let entered = drain.enter_signal();
                    rust.push(json!({"op": "signal", "entered": entered, "mode": drain.mode().to_json()}));
                }
                _ => rust.push(send(port, op).await),
            }
        }
        server.close().await;
        assert_eq!(rust.len(), node.len());
        let mut diffs = vec![];
        let mut head_ops = ops.iter().filter(|o| o["op"] != "full");
        for (i, (n, r)) in node.iter().zip(&rust).enumerate() {
            let op = head_ops.next().unwrap();
            if n != r {
                diffs.push(format!("request {i} {} {}:\n  node: {n}\n  rust: {r}", op["method"], op["path"]));
            }
        }
        println!("control_node: {} requests compared", rust.len());
        assert!(diffs.is_empty(), "{} differences:\n{}", diffs.len(), diffs.iter().take(12).cloned().collect::<Vec<_>>().join("\n"));
    })
    .await;
}
