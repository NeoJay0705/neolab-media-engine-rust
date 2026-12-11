//! RO: `src/http/{server,h1,bearer}.rs` against the Node engine (`$NODE_ENGINE_DIR/dist/http/server.js` + a Node `HlsStore`).
//! A long-lived `node` subprocess runs two Node HTTP servers (A: no bearer; B: `http.shieldSecret` ["OLD", "NEW"]) over one Node
//! store; the Rust side runs the two equivalent servers over a Rust store. Both stores get the same operations (`helpers/hlsops.rs`).
//!
//! The same raw bytes are sent over TCP to the Rust and to the Node server, and for each request the test compares the raw
//! response bytes (every status line, header name and value, the framing and the body, with only the value of the `Date`
//! header replaced; the `Date` value is checked separately: IMF-fixdate, within 5 s of the clock) and whether the server
//! closed the connection. Header names are compared as sent (the Node and Rust header order and case are the same, which is
//! stricter than the "names case-insensitive" requirement). Every request and its result is printed.
//!
//! Requests: playlist, part, segment, init, master, extra rendition (media, gap part / gap segment), 404 / 400 paths,
//! non-canonical numbers and URLs, blocking `_HLS_msn` / `_HLS_part` (immediate, held until an event, held until the hold
//! timeout, beyond the limit), bad / absent / good bearer, HEAD and the other methods, malformed request lines and headers,
//! oversized headers, HTTP versions, `Expect`, request bodies, pipelining, keep-alive with several requests on one socket,
//! after the connection ended, and the keep-alive idle timeout (Node: 5 s + 1 s).

mod helpers;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use helpers::harness::p2_required;
use helpers::hlsops::{APPLY_JS, Op, op_json};
use helpers::in_local;
use helpers::media::Ev;
use helpers::node::node_dir;
use neolab_media_engine::config::parse_config;
use neolab_media_engine::hls::store::{ConnectionOutput, HlsStore, StoreOptions};
use neolab_media_engine::http::server::{HttpServer, HttpServerOptions, create_http_server};
use neolab_media_engine::log::create_logger;
use neolab_media_engine::media::cutter::Hint;
use neolab_media_engine::media::rendition::{
    InitInfo, PipelineOutput, PipelinePart, PipelineSegmentEnd, PipelineSegmentStart,
    RenditionRole, RenditionSpec, as_pipeline_output,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const CLOCK: i64 = 1_000_000;

// ---------------------------------------------------------------- the Node process

const NODE_BODY: &str = r#"
const { createHttpServer } = await import(dir + "/dist/http/server.js");
const { HlsStore } = await import(dir + "/dist/hls/store.js");
const { parseConfig } = await import(dir + "/dist/config/index.js");
const { createLogger } = await import(dir + "/dist/log/index.js");
const { createInterface } = await import("node:readline");
const rl = createInterface({ input: process.stdin });
const lines = rl[Symbol.asyncIterator]();
const first = JSON.parse((await lines.next()).value);
const logger = createLogger(() => {});
const store = new HlsStore({ hls: parseConfig(first.configs[0]).hls, logger, now: () => first.now });
const servers = first.configs.map((c) => createHttpServer({ config: parseConfig(c), logger, store }));
const ports = [];
for (const s of servers) ports.push((await s.listen()).port);
const ctx = { store, outs: [store.output("c1", "s1")], setNow: () => {} };
process.stdout.write(JSON.stringify({ ports }) + "\n");
for await (const line of lines) {
  const op = JSON.parse(line);
  if (op.op === "held") { process.stdout.write(JSON.stringify({ held: servers.reduce((n, s) => n + s.heldRequests(), 0) }) + "\n"); continue; }
  if (op.op === "quit") { store.close(); for (const s of servers) await s.close(); process.stdout.write('{"bye":true}\n'); process.exit(0); }
  try { await applyOp(op, ctx); process.stdout.write('{"ok":true}\n'); } catch (e) { process.stdout.write(JSON.stringify({ error: String(e) }) + "\n"); }
}
"#;

struct NodeProc {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::UnboundedReceiver<String>,
}

impl NodeProc {
    fn start(first: &Value) -> NodeProc {
        let script = format!("const dir = process.argv[1];\n{APPLY_JS}\n{NODE_BODY}");
        let mut child = Command::new("node")
            .args(["--input-type=module", "-e", &script, &node_dir()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("node");
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            for l in BufReader::new(stdout).lines() {
                let Ok(l) = l else { break };
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        writeln!(stdin, "{first}").unwrap();
        NodeProc { child, stdin, rx }
    }

    async fn recv(&mut self) -> Value {
        let l = tokio::time::timeout(Duration::from_secs(30), self.rx.recv())
            .await
            .expect("node reply timeout")
            .expect("node exited");
        serde_json::from_str(&l).unwrap_or_else(|e| panic!("node said {l:?}: {e}"))
    }

    async fn call(&mut self, op: &Value) -> Value {
        writeln!(self.stdin, "{op}").unwrap();
        self.recv().await
    }

    async fn held(&mut self) -> u64 {
        self.call(&json!({ "op": "held" })).await["held"]
            .as_u64()
            .unwrap()
    }
}

impl Drop for NodeProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- the pair

struct Pair {
    rust_ports: [u16; 2],
    node_ports: [u16; 2],
    node: NodeProc,
    store: HlsStore,
    servers: Vec<HttpServer>,
    conn: Rc<ConnectionOutput>,
    outs: Vec<Rc<dyn PipelineOutput>>,
}

/// The Rust engine rejects `hls.extraWindowSegments` (removed); Node needs it at 0 (its store never evicts without it).
fn rust_config(c: &Value) -> Value {
    let mut c = c.clone();
    c["hls"]
        .as_object_mut()
        .unwrap()
        .remove("extraWindowSegments");
    c
}

fn config(shield: bool) -> Value {
    let mut http = json!({ "host": "127.0.0.1", "port": 0 });
    if shield {
        http["shieldSecret"] = json!(["OLD", "NEW"]);
    }
    let mut raw = json!({
        "nodeId": "node-test",
        "hook": { "url": "http://127.0.0.1:1/hook", "secret": "s" },
        "http": http,
        "hls": { "partTargetMs": 500, "segmentTargetMs": 2000, "maxSegmentDurationSec": 4, "extraWindowSegments": 0, "holdTimeoutMs": 300, "retentionMs": 60000 },
    });
    for (k, v) in p2_required().as_object().unwrap() {
        raw[k] = v.clone();
    }
    raw
}

impl Pair {
    async fn start() -> Pair {
        let configs = [config(false), config(true)];
        let mut node = NodeProc::start(&json!({ "now": CLOCK, "configs": configs }));
        let ports = node.recv().await;
        let node_ports = [
            ports["ports"][0].as_u64().unwrap() as u16,
            ports["ports"][1].as_u64().unwrap() as u16,
        ];
        let logger = create_logger(Some(Rc::new(|_: &str| {})), None, None);
        let cfgs: Vec<Rc<_>> = configs
            .iter()
            .map(|c| Rc::new(parse_config(&rust_config(c)).unwrap()))
            .collect();
        let store = HlsStore::new(StoreOptions {
            hls: cfgs[0].hls.clone(),
            logger: Some(logger.clone()),
            mono: Some(Rc::new(|| CLOCK)),
        });
        let mut servers = Vec::new();
        let mut rust_ports = [0u16; 2];
        for (i, c) in cfgs.iter().enumerate() {
            let s = create_http_server(HttpServerOptions {
                config: c.clone(),
                logger: logger.clone(),
                store: store.clone(),
                tls: None,
                credentials: None,
                metrics: None,
                h1: None,
            })
            .unwrap();
            rust_ports[i] = s.listen().await.unwrap().port;
            servers.push(s);
        }
        let conn = store.output("c1", "s1");
        let outs: Vec<Rc<dyn PipelineOutput>> = vec![conn.clone()];
        Pair {
            rust_ports,
            node_ports,
            node,
            store,
            servers,
            conn,
            outs,
        }
    }

    /// The operation on both stores.
    async fn apply(&mut self, op: &Op) {
        match op {
            Op::AddRendition(spec) => {
                let ro = self.conn.add_rendition(*spec);
                self.outs.push(as_pipeline_output(ro));
            }
            Op::RemoveRendition(id) => {
                self.store.remove_rendition("c1", id);
            }
            Op::Call(r, ev) => {
                let o = &self.outs[*r];
                match ev {
                    Ev::Init {
                        version,
                        bytes,
                        info,
                    } => o.init(*version, bytes.clone(), info.clone()),
                    Ev::SegmentStart(s) => o.segment_start(s.clone()),
                    Ev::Part(p) => o.part(p.clone()),
                    Ev::Hint(x) => o.hint(*x),
                    Ev::SegmentEnd(s) => o.segment_end(s.clone()),
                    Ev::End => o.end(),
                    other => panic!("{other:?}"),
                }
            }
            Op::Clock(_) | Op::Sleep(_) => unreachable!(),
        }
        let r = self.node.call(&op_json(op)).await;
        assert_eq!(r, json!({ "ok": true }), "node: {op:?}");
    }

    async fn apply_all(&mut self, ops: &[Op]) {
        for op in ops {
            self.apply(op).await;
        }
    }

    fn rust_held(&self) -> usize {
        self.servers.iter().map(|s| s.held_requests()).sum()
    }
}

// ---------------------------------------------------------------- the data both stores get

fn info(codecs: &str, w: u32) -> InitInfo {
    InitInfo {
        codecs: codecs.into(),
        width: w,
        height: 360,
        channels: 2,
        sample_rate: 48000,
    }
}

/// `size` bytes of a pattern that tells parts apart.
fn payload(msn: u64, index: u32, size: usize) -> Bytes {
    let unit = format!("PART-{msn}.{index}|");
    Bytes::from(
        unit.as_bytes()
            .iter()
            .copied()
            .cycle()
            .take(size)
            .collect::<Vec<u8>>(),
    )
}

fn call(r: usize, ev: Ev) -> Op {
    Op::Call(r, ev)
}

fn seg_start(
    r: usize,
    msn: u64,
    init_version: u32,
    discontinuity: bool,
    disc_before: Option<u64>,
) -> Op {
    call(
        r,
        Ev::SegmentStart(PipelineSegmentStart {
            msn,
            init_version,
            discontinuity,
            program_date_time: 1_767_225_600_000 + msn as i64 * 2000,
            disc_before,
        }),
    )
}

fn part(r: usize, msn: u64, index: u32, size: usize) -> Op {
    call(
        r,
        Ev::Part(PipelinePart {
            msn,
            index,
            duration_sec: 0.5,
            independent: index == 0,
            bytes: payload(msn, index, size),
            gap: false,
        }),
    )
}

fn gap_part(r: usize, msn: u64, index: u32) -> Op {
    call(
        r,
        Ev::Part(PipelinePart {
            msn,
            index,
            duration_sec: 0.5,
            independent: false,
            bytes: Bytes::new(),
            gap: true,
        }),
    )
}

fn hint(r: usize, msn: u64, index: u32) -> Op {
    call(r, Ev::Hint(Hint { msn, index }))
}

fn seg_end(r: usize, msn: u64, dur: f64, fr: f64, gap: bool) -> Op {
    call(
        r,
        Ev::SegmentEnd(PipelineSegmentEnd {
            msn,
            duration_sec: dur,
            frame_rate: fr,
            gap,
        }),
    )
}

fn init(r: usize, version: u32, w: u32) -> Op {
    call(
        r,
        Ev::Init {
            version,
            bytes: Bytes::from(format!("INIT-{version}-{}", "i".repeat(100))),
            info: info("avc1.640028,mp4a.40.2", w),
        },
    )
}

/// Primary: init 0 and 1; segments 0 (complete), 1 (complete, discontinuity, init 1, one 300 kB part), 2 (open: parts 0, 1;
/// hint (2,2)). Rendition 1: segment 0 complete, segment 1 with a gap part and a gap end, segment 2 open with a hint.
fn base_ops() -> Vec<Op> {
    let mut v = vec![init(0, 0, 640)];
    v.push(seg_start(0, 0, 0, false, None));
    for i in 0..4 {
        v.push(part(0, 0, i, 1000 + i as usize * 37));
        if i < 3 {
            v.push(hint(0, 0, i + 1));
        }
    }
    v.push(seg_end(0, 0, 2.0, 29.97, false));
    v.push(init(0, 1, 641));
    v.push(seg_start(0, 1, 1, true, None));
    v.push(hint(0, 1, 0));
    for (i, size) in [(0, 5000), (1, 300_000), (2, 0), (3, 17)] {
        v.push(part(0, 1, i, size));
        if i < 3 {
            v.push(hint(0, 1, i + 1));
        }
    }
    v.push(seg_end(0, 1, 2.0, 30.0, false));
    v.push(seg_start(0, 2, 1, false, None));
    v.push(part(0, 2, 0, 2048));
    v.push(hint(0, 2, 1));
    v.push(part(0, 2, 1, 4096));
    v.push(hint(0, 2, 2));
    v.push(Op::AddRendition(RenditionSpec {
        role: RenditionRole::Transcode,
        track: None,
        target_bitrate: Some(800_000),
    }));
    v.push(init(1, 0, 320));
    v.push(seg_start(1, 0, 0, false, Some(0)));
    for i in 0..4 {
        v.push(part(1, 0, i, 600 + i as usize));
        if i < 3 {
            v.push(hint(1, 0, i + 1));
        }
    }
    v.push(seg_end(1, 0, 2.0, 25.0, false));
    v.push(seg_start(1, 1, 0, false, None));
    v.push(part(1, 1, 0, 700));
    v.push(hint(1, 1, 1));
    v.push(gap_part(1, 1, 1));
    v.push(gap_part(1, 1, 2));
    v.push(seg_end(1, 1, 1.5, 0.0, true));
    v.push(seg_start(1, 2, 0, false, None));
    v.push(part(1, 2, 0, 800));
    v.push(hint(1, 2, 1));
    v
}

// ---------------------------------------------------------------- requests and responses

/// One request: `bytes` sent on a connection to server `server` (0: A, 1: B); `responses` final responses (status >= 200) are
/// awaited after the bytes are sent.
#[derive(Clone)]
struct Step {
    bytes: Vec<u8>,
    responses: usize,
}

#[derive(Clone)]
struct Case {
    name: String,
    server: usize,
    steps: Vec<Step>,
    /// Which of the requests (in order, over all steps) are HEAD (their responses have no body).
    head: Vec<bool>,
    /// Operations applied on both stores once the request is held on both sides (a blocking request).
    during: Vec<Op>,
}

fn raw(method: &str, target: &str, version: &str, headers: &[(&str, &str)]) -> Vec<u8> {
    let mut s = format!("{method} {target} {version}\r\nHost: localhost\r\n");
    for (k, v) in headers {
        s.push_str(&format!("{k}: {v}\r\n"));
    }
    s.push_str("\r\n");
    s.into_bytes()
}

fn close_hdr() -> [(&'static str, &'static str); 1] {
    [("Connection", "close")]
}

fn case(name: &str, bytes: Vec<u8>, responses: usize) -> Case {
    Case {
        name: name.into(),
        server: 0,
        steps: vec![Step { bytes, responses }],
        head: vec![],
        during: vec![],
    }
}

/// `GET target` with `Connection: close` (one final response).
fn get(target: &str) -> Case {
    case(
        &format!("GET {target}"),
        raw("GET", target, "HTTP/1.1", &close_hdr()),
        1,
    )
}

fn get_b(target: &str, auth: Option<&str>, label: &str) -> Case {
    let mut h = close_hdr().to_vec();
    if let Some(a) = auth {
        h.push(("Authorization", a));
    }
    let mut c = case(
        &format!("GET {target} [server B, {label}]"),
        raw("GET", target, "HTTP/1.1", &h),
        1,
    );
    c.server = 1;
    c
}

fn blocking(name: &str, target: &str, during: Vec<Op>) -> Case {
    let mut c = get(target);
    c.name = format!("{name}: GET {target}");
    c.during = during;
    c
}

/// A response with the body decoded, for the "is it complete" check and for the report.
struct Parsed {
    status: u16,
    /// The raw status line (`HTTP/1.1 413 Payload Too Large`): the reason phrase is part of what is compared.
    line: String,
}

/// The responses (status >= 200) complete in `raw`, with `heads[k]` telling that request k was HEAD; `eof`: the peer closed.
fn complete_responses(raw: &[u8], heads: &[bool], eof: bool) -> Vec<Parsed> {
    let mut out = Vec::new();
    let mut pos = 0;
    let mut k = 0;
    while let Some(he) = raw[pos..].windows(4).position(|w| w == b"\r\n\r\n") {
        let head = String::from_utf8_lossy(&raw[pos..pos + he]).to_string();
        let mut it = head.split("\r\n");
        let line = it.next().unwrap_or("").to_string();
        let status: u16 = match line.split(' ').nth(1).and_then(|s| s.parse().ok()) {
            Some(s) => s,
            None => break,
        };
        let hdrs: Vec<(String, String)> = it
            .filter_map(|l| l.split_once(':'))
            .map(|(a, b)| (a.to_ascii_lowercase(), b.trim().to_string()))
            .collect();
        let body_start = pos + he + 4;
        if status < 200 {
            pos = body_start; // 100 Continue: no body, not a final response
            continue;
        }
        let is_head = heads.get(k).copied().unwrap_or(false);
        let cl = hdrs
            .iter()
            .find(|(n, _)| n == "content-length")
            .and_then(|(_, v)| v.parse::<usize>().ok());
        let chunked = hdrs
            .iter()
            .any(|(n, v)| n == "transfer-encoding" && v.contains("chunked"));
        let end;
        if is_head || status == 204 || status == 304 {
            end = body_start;
        } else if chunked {
            let mut p = body_start;
            loop {
                let Some(le) = raw[p..].windows(2).position(|w| w == b"\r\n") else {
                    return out;
                };
                let size =
                    usize::from_str_radix(String::from_utf8_lossy(&raw[p..p + le]).trim(), 16)
                        .unwrap_or(0);
                p += le + 2;
                if size == 0 {
                    if raw.len() >= p + 2 {
                        p += 2;
                        break;
                    }
                    return out;
                }
                if raw.len() < p + size + 2 {
                    return out;
                }
                p += size + 2;
            }
            end = p;
        } else if let Some(n) = cl {
            if raw.len() < body_start + n {
                break;
            }
            end = body_start + n;
        } else if eof {
            end = raw.len();
        } else {
            break;
        }
        out.push(Parsed { status, line });
        pos = end;
        k += 1;
    }
    out
}

struct Outcome {
    raw: Vec<u8>,
    /// The peer closed the connection (within the observation time after the last response).
    closed: bool,
    timed_out: bool,
}

/// Observation time for "does the server close the connection" after the last awaited response.
const CLOSE_WAIT_MS: u64 = 250;

/// Sends the steps over a new connection to `port`.
async fn exchange(port: u16, steps: &[Step], head: &[bool], wait_cap_ms: u64) -> Outcome {
    let mut s = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let mut raw: Vec<u8> = Vec::new();
    let mut eof = false;
    let mut timed_out = false;
    let mut awaited = 0;
    let mut buf = vec![0u8; 65536];
    let deadline = Instant::now() + Duration::from_millis(wait_cap_ms);
    'steps: for st in steps {
        let _ = s.write_all(&st.bytes).await; // the server may close early (431)
        awaited += st.responses;
        loop {
            if complete_responses(&raw, head, eof).len() >= awaited || eof {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                timed_out = true;
                break 'steps;
            }
            match tokio::time::timeout(left, s.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => eof = true,
                Ok(Ok(n)) => raw.extend_from_slice(&buf[..n]),
                Err(_) => {
                    timed_out = true;
                    break 'steps;
                }
            }
        }
    }
    // closed after the last response?
    let until = Instant::now() + Duration::from_millis(CLOSE_WAIT_MS);
    while !eof {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, s.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => eof = true,
            Ok(Ok(n)) => raw.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    Outcome {
        raw,
        closed: eof,
        timed_out,
    }
}

const DATE_RE_LEN: usize = 29;

/// Replaces the value of every `Date` header with `<date>`; returns the dates found.
fn mask_dates(raw: &[u8]) -> (Vec<u8>, Vec<String>) {
    let mut out = Vec::new();
    let mut dates = Vec::new();
    let mut i = 0;
    let tag = b"\r\nDate: ";
    while i < raw.len() {
        if raw[i..].starts_with(tag) {
            out.extend_from_slice(tag);
            i += tag.len();
            let end = raw[i..]
                .windows(2)
                .position(|w| w == b"\r\n")
                .map(|p| i + p)
                .unwrap_or(raw.len());
            dates.push(String::from_utf8_lossy(&raw[i..end]).to_string());
            out.extend_from_slice(b"<date>");
            i = end;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    (out, dates)
}

/// `Sun, 06 Nov 1994 08:49:37 GMT` and within 5 s of now.
fn date_ok(d: &str) -> bool {
    let b = d.as_bytes();
    if b.len() != DATE_RE_LEN || &d[3..5] != ", " || &d[25..] != " GMT" {
        return false;
    }
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (Some(mon), true) = (
        MONTHS.iter().position(|m| *m == &d[8..11]),
        DAYS.contains(&&d[..3]),
    ) else {
        return false;
    };
    let num = |r: std::ops::Range<usize>| d[r].parse::<i64>().ok();
    let (Some(day), Some(year), Some(h), Some(mi), Some(se)) = (
        num(5..7),
        num(12..16),
        num(17..19),
        num(20..22),
        num(23..25),
    ) else {
        return false;
    };
    // days since the epoch (civil from days, Howard Hinnant)
    let (y, m) = if mon < 2 {
        (year - 1, mon as i64 + 10)
    } else {
        (year, mon as i64 - 2)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let t = days * 86400 + h * 3600 + mi * 60 + se;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    (t - now).abs() <= 5
}

fn show(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw).replace("\r\n", "\\r\\n");
    if s.len() > 900 {
        let (a, b) = (
            s.char_indices().nth(450).map(|x| x.0).unwrap_or(450),
            s.char_indices().rev().nth(449).map(|x| x.0).unwrap_or(0),
        );
        format!("{} … {} ({} bytes)", &s[..a], &s[b..], raw.len())
    } else {
        s
    }
}

fn status_summary(raw: &[u8], heads: &[bool]) -> String {
    let r = complete_responses(raw, heads, true);
    if r.is_empty() {
        return format!("no response ({} bytes)", raw.len());
    }
    r.iter()
        .map(|p| p.status.to_string())
        .collect::<Vec<_>>()
        .join("+")
}

struct Totals {
    cases: usize,
    failures: Vec<String>,
}

/// Runs one case on the Rust and on the Node server, compares and reports.
async fn run_case(p: &mut Pair, c: &Case, t: &mut Totals) {
    let cap = 6000;
    let (rust, node);
    if c.during.is_empty() {
        rust = exchange(p.rust_ports[c.server], &c.steps, &c.head, cap).await;
        node = exchange(p.node_ports[c.server], &c.steps, &c.head, cap).await;
    } else {
        // a blocking request: both servers hold it, then the events arrive (if any), then both answer
        let (rp, np) = (p.rust_ports[c.server], p.node_ports[c.server]);
        let (steps, head) = (c.steps.clone(), c.head.clone());
        let (s2, h2) = (steps.clone(), head.clone());
        let rt = tokio::task::spawn_local(async move { exchange(rp, &steps, &head, cap).await });
        let nt = tokio::task::spawn_local(async move { exchange(np, &s2, &h2, cap).await });
        let t0 = Instant::now();
        loop {
            let nh = p.node.held().await;
            if p.rust_held() >= 1 && nh >= 1 {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(3),
                "{}: not held (rust {}, node {nh})",
                c.name,
                p.rust_held()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ops = c.during.clone();
        p.apply_all(&ops).await;
        rust = rt.await.unwrap();
        node = nt.await.unwrap();
    }
    let (rm, rd) = mask_dates(&rust.raw);
    let (nm, nd) = mask_dates(&node.raw);
    let mut problems = Vec::new();
    if rm != nm {
        problems.push(format!(
            "response bytes differ\n  node: {}\n  rust: {}",
            show(&nm),
            show(&rm)
        ));
    }
    // The raw status lines, response by response (a difference in the reason phrase alone shows here by name).
    let (nl, rl): (Vec<String>, Vec<String>) = (
        complete_responses(&node.raw, &c.head, true)
            .into_iter()
            .map(|p| p.line)
            .collect(),
        complete_responses(&rust.raw, &c.head, true)
            .into_iter()
            .map(|p| p.line)
            .collect(),
    );
    if nl != rl {
        problems.push(format!(
            "status lines differ\n  node: {nl:?}\n  rust: {rl:?}"
        ));
    }
    if rust.closed != node.closed {
        problems.push(format!(
            "connection closed by the server: node {}, rust {}",
            node.closed, rust.closed
        ));
    }
    if rust.timed_out != node.timed_out {
        problems.push(format!(
            "timed out: node {}, rust {}",
            node.timed_out, rust.timed_out
        ));
    }
    for (side, dates) in [("rust", &rd), ("node", &nd)] {
        for d in dates {
            if !date_ok(d) {
                problems.push(format!("{side}: bad Date value {d:?}"));
            }
        }
    }
    if rd.len() != nd.len() {
        problems.push(format!(
            "Date headers: node {}, rust {}",
            nd.len(),
            rd.len()
        ));
    }
    t.cases += 1;
    let heads = &c.head;
    let verdict = if problems.is_empty() {
        "same"
    } else {
        "DIFFERENT"
    };
    println!(
        "[{:3}] {verdict:9} {}: node {} / rust {} ({} bytes, closed {}){}",
        t.cases,
        c.name,
        status_summary(&node.raw, heads),
        status_summary(&rust.raw, heads),
        node.raw.len(),
        node.closed,
        if node.timed_out { " TIMEOUT" } else { "" }
    );
    for pr in problems {
        println!("      {pr}");
        t.failures.push(format!("{}: {pr}", c.name));
    }
}

// ---------------------------------------------------------------- the requests

const P: &str = "/live/c1/llhls.m3u8";

/// Requests answered from the state `base_ops()` builds (nothing blocks).
fn static_cases() -> Vec<Case> {
    let mut v: Vec<Case> = Vec::new();
    // -- playlists, media, master
    for t in [
        P,
        "/live/c1/master.m3u8",
        "/live/c1/r1/llhls.m3u8",
        "/live/c1/init-0.mp4",
        "/live/c1/init-1.mp4",
        "/live/c1/init-2.mp4",
        "/live/c1/r1/init-0.mp4",
        "/live/c1/part-0.0.m4s",
        "/live/c1/part-0.3.m4s",
        "/live/c1/part-1.1.m4s",
        "/live/c1/part-1.2.m4s",
        "/live/c1/part-2.1.m4s",
        "/live/c1/seg-0.m4s",
        "/live/c1/seg-1.m4s",
        "/live/c1/seg-2.m4s",
        "/live/c1/r1/seg-0.m4s",
        "/live/c1/r1/seg-1.m4s",
        "/live/c1/r1/part-0.0.m4s",
        "/live/c1/r1/part-1.0.m4s",
        "/live/c1/r1/part-1.1.m4s",
        "/live/c1/r1/part-1.2.m4s",
        "/live/c1/r1/part-2.0.m4s",
    ] {
        v.push(get(t));
    }
    // -- playlist directives that are answered at once
    for q in [
        "_HLS_msn=0",
        "_HLS_msn=1",
        "_HLS_msn=0&_HLS_part=2",
        "_HLS_msn=1&_HLS_part=3",
        "_HLS_msn=2&_HLS_part=0",
        "_HLS_msn=2&_HLS_part=1",
        "_HLS_part=1&_HLS_msn=2",
        "_HLS_skip=YES",
        "_HLS_skip=v2&_HLS_msn=1",
        "foo=bar",
        "_HLS_msn=1&foo=bar&_HLS_part=0",
        "",
    ] {
        v.push(get(&format!("{P}?{q}")));
    }
    // -- 400: invalid or beyond-the-limit directives
    for q in [
        "_HLS_part=0",
        "_HLS_part=1",
        "_HLS_msn=abc",
        "_HLS_msn=-1",
        "_HLS_msn=1.5",
        "_HLS_msn=",
        "_HLS_msn=01",
        "_HLS_msn=+1",
        "_HLS_msn=1e3",
        "_HLS_msn=0x1",
        "_HLS_msn=%31",
        "_HLS_msn=1&_HLS_msn=2",
        "_HLS_msn=1&_HLS_part=x",
        "_HLS_msn=1&_HLS_part=-1",
        "_HLS_msn=1&_HLS_part=01",
        "_HLS_msn=1&_HLS_part=",
        "_HLS_msn=1&_HLS_part=1&_HLS_part=2",
        "_HLS_msn=9007199254740993",
        "_HLS_msn=1234567890123456",
        "_HLS_msn=123456789012345",
        "_HLS_msn=5",
        "_HLS_msn=2&_HLS_part=30",
        "_HLS_msn=2&_HLS_part=8",
        "_HLS_msn=4&_HLS_part=0",
        "_HLS_msn=3&_HLS_part=7",
        "_HLS_msn=3&_HLS_part=99999999999999",
    ] {
        v.push(get(&format!("{P}?{q}")));
    }
    // -- 404 paths and non-canonical numbers
    for t in [
        "/",
        "/live",
        "/live/",
        "/live/c1",
        "/live/c1/",
        "/live/c1/nothing.txt",
        "/live/c1/llhls.m3u8/",
        "/live/c1/llhls.m3u8/x",
        "/live/c1//llhls.m3u8",
        "//live/c1/llhls.m3u8",
        "/live//llhls.m3u8",
        "/LIVE/c1/llhls.m3u8",
        "/live/C1/llhls.m3u8",
        "/live/c2/llhls.m3u8",
        "/live/unknown/master.m3u8",
        "/live/c1/r0/llhls.m3u8",
        "/live/c1/r01/llhls.m3u8",
        "/live/c1/r2/llhls.m3u8",
        "/live/c1/r1",
        "/live/c1/r/llhls.m3u8",
        "/live/c1/r1/r1/llhls.m3u8",
        "/live/c1/r1/master.m3u8",
        "/live/c1/r1234567890123456/llhls.m3u8",
        "/live/c1/r123456789012345/llhls.m3u8",
        "/live/c1/part-00.0.m4s",
        "/live/c1/part-0.00.m4s",
        "/live/c1/part-0.0.m4s/",
        "/live/c1/part-0.m4s",
        "/live/c1/part--1.0.m4s",
        "/live/c1/part-1e0.0.m4s",
        "/live/c1/part-0.0.mp4",
        "/live/c1/seg-01.m4s",
        "/live/c1/seg-0.mp4",
        "/live/c1/seg-.m4s",
        "/live/c1/seg-1234567890123456.m4s",
        "/live/c1/init-00.mp4",
        "/live/c1/init-0.m4s",
        "/live/c1/init-.mp4",
        "/live/c1/part-9.9.m4s",
        "/live/c1/seg-9.m4s",
        "/live/c1/llhls.m3u8x",
        "/live/c1/LLHLS.m3u8",
        "/live/c%31/llhls.m3u8",
        "/live/c1/llhls%2em3u8",
        "/live/c1/part-0.0.m4s?_HLS_msn=1",
        "/live/c1/seg-0.m4s?x=1",
        "/live/c1/master.m3u8?_HLS_msn=99",
        "/live/c1/llhls.m3u8#frag",
        "/live/c1/..%2fc1/llhls.m3u8",
        "/live/c1/../c1/llhls.m3u8",
        "/live/c1/./llhls.m3u8",
        "/live/c1/llhls.m3u8?",
        "/live/c1/llhls.m3u8??_HLS_msn=0",
        "/live/\u{e9}/llhls.m3u8",
        "/live/c1/llhls.m3u8?a=%ff",
        "*",
        "http://localhost/live/c1/llhls.m3u8",
        "http://other.example/live/c1/llhls.m3u8",
        "HTTP://localhost/live/c1/llhls.m3u8",
        "ftp://localhost/live/c1/llhls.m3u8",
        "/live/c1/llhls.m3u8%00",
        "/live/c1/llhls.m3u8%0d%0aX-Injected:1",
    ] {
        if t.is_ascii() {
            v.push(get(t));
        } else {
            let mut c = case(
                &format!("GET {t}"),
                raw("GET", t, "HTTP/1.1", &close_hdr()),
                1,
            );
            c.name = format!("GET {t:?}");
            v.push(c);
        }
    }
    // -- bearer (server B)
    v.push(get_b(P, None, "no Authorization"));
    v.push(get_b(P, Some("Bearer OLD"), "Bearer OLD"));
    v.push(get_b(P, Some("Bearer NEW"), "Bearer NEW"));
    v.push(get_b(P, Some("Bearer OTHER"), "wrong"));
    v.push(get_b(P, Some("Bearer OLDNEW"), "prefix of both"));
    v.push(get_b(P, Some("OLD"), "no scheme"));
    v.push(get_b(P, Some("bearer OLD"), "lower-case scheme"));
    v.push(get_b(
        P,
        Some("Bearer OLD "),
        "trailing space (the value is trimmed by the parser)",
    ));
    v.push(get_b(P, Some(""), "empty"));
    v.push(get_b(P, Some("Bearer"), "scheme only"));
    v.push(get_b(P, Some("Basic T0xE"), "Basic"));
    v.push(get_b(
        "/live/c1/nothing.txt",
        None,
        "unknown path, no Authorization",
    ));
    v.push(get_b(
        "/live/c1/nothing.txt",
        Some("Bearer OLD"),
        "unknown path, good",
    ));
    v.push(get_b(
        "/live/c1/master.m3u8",
        Some("Bearer NEW"),
        "master, good",
    ));
    v.push(get_b(
        "/live/c1/seg-0.m4s",
        Some("Bearer NEW"),
        "segment, good",
    ));
    v.push(get_b("/live/c1/seg-0.m4s", None, "segment, none"));
    v.push(get_b("/", None, "root, none"));
    v.push(get_b(
        &format!("{P}?_HLS_msn=9"),
        None,
        "invalid directive, none",
    ));
    v.push(get_b(
        &format!("{P}?_HLS_msn=9"),
        Some("Bearer OLD"),
        "invalid directive, good",
    ));
    let mut dup = case(
        "GET playlist [server B, two Authorization headers: good then wrong]",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[
                ("Authorization", "Bearer OLD"),
                ("Authorization", "Bearer BAD"),
                ("Connection", "close"),
            ],
        ),
        1,
    );
    dup.server = 1;
    v.push(dup);
    let mut dup2 = case(
        "GET playlist [server B, two Authorization headers: wrong then good]",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[
                ("Authorization", "Bearer BAD"),
                ("Authorization", "Bearer OLD"),
                ("Connection", "close"),
            ],
        ),
        1,
    );
    dup2.server = 1;
    v.push(dup2);
    let mut opt = case(
        "OPTIONS playlist [server B, no Authorization]",
        raw("OPTIONS", P, "HTTP/1.1", &close_hdr()),
        1,
    );
    opt.server = 1;
    v.push(opt);
    // -- methods
    for m in [
        "HEAD", "POST", "PUT", "DELETE", "OPTIONS", "PATCH", "TRACE", "FOO", "PROPFIND",
        "M-SEARCH", "LINK", "PURGE", "QUERY",
    ] {
        let mut c = case(
            &format!("{m} playlist"),
            raw(m, P, "HTTP/1.1", &close_hdr()),
            1,
        );
        c.head = vec![m == "HEAD"];
        v.push(c);
    }
    for (m, t) in [
        ("HEAD", "/live/c1/seg-0.m4s"),
        ("HEAD", "/live/c1/part-0.0.m4s"),
        ("HEAD", "/live/c1/master.m3u8"),
        ("HEAD", "/nothing"),
        ("HEAD", "/live/c1/init-0.mp4"),
        ("POST", "/nothing"),
        ("OPTIONS", "*"),
    ] {
        let mut c = case(&format!("{m} {t}"), raw(m, t, "HTTP/1.1", &close_hdr()), 1);
        c.head = vec![m == "HEAD"];
        v.push(c);
    }
    v.push(case(
        "lower-case method `get`",
        raw("get", P, "HTTP/1.1", &close_hdr()),
        1,
    ));
    v.push(case(
        "CONNECT (no response, destroyed)",
        raw("CONNECT", "localhost:80", "HTTP/1.1", &close_hdr()),
        0,
    ));
    v.push(case(
        "CONNECT with a path",
        raw("CONNECT", P, "HTTP/1.1", &close_hdr()),
        0,
    ));
    // -- request line and head syntax
    for (name, bytes) in [
        ("garbage line", b"GARBAGE\r\n\r\n".to_vec()),
        ("garbage without end of line then the head end", b"\x00\x01\x02\r\n\r\n".to_vec()),
        ("no Host (HTTP/1.1)", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nConnection: close\r\n\r\n".to_vec()),
        ("no Host, bare path", b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n".to_vec()),
        ("extra token in the request line", b"GET /live/c1/llhls.m3u8 HTTP/1.1 extra\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("two spaces before the target", b"GET  /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("no version", b"GET /live/c1/llhls.m3u8\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("tab in the request line", b"GET\t/live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("lower-case http", b"GET /live/c1/llhls.m3u8 http/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("HTTP/1.2", b"GET /live/c1/llhls.m3u8 HTTP/1.2\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("HTTP/1.01", b"GET /live/c1/llhls.m3u8 HTTP/1.01\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("HTTP/3.0", b"GET /live/c1/llhls.m3u8 HTTP/3.0\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("HTTP/2.0", b"GET /live/c1/llhls.m3u8 HTTP/2.0\r\nHost: localhost\r\n\r\n".to_vec()),
        ("HTTP/1.0", b"GET /live/c1/llhls.m3u8 HTTP/1.0\r\nHost: localhost\r\n\r\n".to_vec()),
        ("HTTP/1.0 without Host", b"GET /live/c1/llhls.m3u8 HTTP/1.0\r\n\r\n".to_vec()),
        ("HTTP/1.0 keep-alive", b"GET /live/c1/llhls.m3u8 HTTP/1.0\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n".to_vec()),
        ("HTTP/0.9", b"GET /live/c1/llhls.m3u8 HTTP/0.9\r\nHost: localhost\r\n\r\n".to_vec()),
        ("header without a colon", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nBadHeader\r\nConnection: close\r\n\r\n".to_vec()),
        ("space before the colon", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost : localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("space in a header name", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX Y: 1\r\nConnection: close\r\n\r\n".to_vec()),
        ("empty header name", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\n: v\r\nConnection: close\r\n\r\n".to_vec()),
        ("obs-fold continuation line", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX-A: 1\r\n  2\r\nConnection: close\r\n\r\n".to_vec()),
        ("leading continuation line", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\n Host: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("bare LF line ends", b"GET /live/c1/llhls.m3u8 HTTP/1.1\nHost: localhost\nConnection: close\n\n".to_vec()),
        ("bare LF in the head only", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\nConnection: close\r\n\r\n".to_vec()),
        ("bare CR inside a value", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX-A: a\rb\r\nConnection: close\r\n\r\n".to_vec()),
        ("NUL in a value", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX-A: a\x00b\r\nConnection: close\r\n\r\n".to_vec()),
        ("control char 0x01 in a value", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX-A: a\x01b\r\nConnection: close\r\n\r\n".to_vec()),
        ("DEL in a value", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX-A: a\x7fb\r\nConnection: close\r\n\r\n".to_vec()),
        ("0x80 in a value", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX-A: a\x80b\r\nConnection: close\r\n\r\n".to_vec()),
        ("tab in a value", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nX-A: a\tb\r\nConnection: close\r\n\r\n".to_vec()),
        ("space in the target", b"GET /live/c1/a b HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("0x80 in the target", b"GET /live/\x80/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_vec()),
        ("empty Host", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost:\r\nConnection: close\r\n\r\n".to_vec()),
        ("two Host headers", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: a\r\nHost: b\r\nConnection: close\r\n\r\n".to_vec()),
        ("Host with a bad value", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: a b/c\r\nConnection: close\r\n\r\n".to_vec()),
        ("lower-case header names", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n".to_vec()),
        ("Connection: close, TE", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: TE, close\r\n\r\n".to_vec()),
        ("Connection: Close (capital)", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: Close\r\n\r\n".to_vec()),
        ("Connection: upgrade with Upgrade: websocket", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n".to_vec()),
        ("Upgrade: h2c with Connection: close", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade, close\r\nUpgrade: h2c\r\n\r\n".to_vec()),
        ("Content-Length: abc", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nContent-Length: abc\r\nConnection: close\r\n\r\n".to_vec()),
        ("Content-Length: -1", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nContent-Length: -1\r\nConnection: close\r\n\r\n".to_vec()),
        ("two different Content-Length", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\nContent-Length: 2\r\nConnection: close\r\n\r\nxx".to_vec()),
        ("Content-Length and Transfer-Encoding", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n".to_vec()),
        ("GET with Content-Length: 5 body", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_vec()),
        ("POST with Content-Length: 5 body", b"POST /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_vec()),
        ("GET with a chunked body", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec()),
        ("POST with a bad chunk size", b"POST /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZ\r\nhello\r\n0\r\n\r\n".to_vec()),
        ("Transfer-Encoding: gzip", b"POST /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: gzip\r\nConnection: close\r\n\r\n".to_vec()),
        ("Expect: 100-continue", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n".to_vec()),
        ("Expect: foo", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nExpect: foo\r\nConnection: close\r\n\r\n".to_vec()),
        ("Expect: 100-continue on HTTP/1.0", b"GET /live/c1/llhls.m3u8 HTTP/1.0\r\nHost: localhost\r\nExpect: 100-continue\r\n\r\n".to_vec()),
        ("Range request", b"GET /live/c1/seg-0.m4s HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-9\r\nConnection: close\r\n\r\n".to_vec()),
        ("If-None-Match", b"GET /live/c1/seg-0.m4s HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: *\r\nConnection: close\r\n\r\n".to_vec()),
        ("Accept-Encoding: gzip", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip, br\r\nConnection: close\r\n\r\n".to_vec()),
        ("Origin header (CORS)", b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nOrigin: http://example.org\r\nConnection: close\r\n\r\n".to_vec()),
        ("CORS preflight", b"OPTIONS /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\nOrigin: http://example.org\r\nAccess-Control-Request-Method: GET\r\nConnection: close\r\n\r\n".to_vec()),
    ] {
        let responses = if name.starts_with("CONNECT") { 0 } else { 1 };
        v.push(case(name, bytes, responses));
    }
    // -- oversized heads
    let big = |n: usize| "a".repeat(n);
    v.push(case(
        "one 8000-byte header value",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[("X-Big", &big(8000)), ("Connection", "close")],
        ),
        1,
    ));
    v.push(case(
        "one 16000-byte header value",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[("X-Big", &big(16000)), ("Connection", "close")],
        ),
        1,
    ));
    v.push(case(
        "head of 16384 bytes of names + values",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[("X-Big", &big(16300)), ("Connection", "close")],
        ),
        1,
    ));
    v.push(case(
        "one 17000-byte header value (431)",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[("X-Big", &big(17000)), ("Connection", "close")],
        ),
        1,
    ));
    v.push(case(
        "one 100000-byte header value (431)",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[("X-Big", &big(100_000)), ("Connection", "close")],
        ),
        1,
    ));
    v.push(case(
        "one 1 MB header value (431)",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[("X-Big", &big(1_000_000)), ("Connection", "close")],
        ),
        1,
    ));
    v.push(case(
        "target of 15000 bytes",
        raw(
            "GET",
            &format!("/live/c1/{}", big(15000)),
            "HTTP/1.1",
            &close_hdr(),
        ),
        1,
    ));
    v.push(case(
        "target of 20000 bytes (431)",
        raw(
            "GET",
            &format!("/live/c1/{}", big(20000)),
            "HTTP/1.1",
            &close_hdr(),
        ),
        1,
    ));
    v.push(case(
        "target of 70000 bytes (431)",
        raw(
            "GET",
            &format!("/live/c1/{}", big(70000)),
            "HTTP/1.1",
            &close_hdr(),
        ),
        1,
    ));
    v.push(case(
        "name of 17000 bytes (431)",
        raw(
            "GET",
            P,
            "HTTP/1.1",
            &[(&format!("X-{}", big(17000)), "1"), ("Connection", "close")],
        ),
        1,
    ));
    for n in [200usize, 998, 999, 1000, 1100] {
        let names: Vec<(String, &str)> = (0..n).map(|i| (format!("X-H{i}"), "1")).collect();
        let mut h: Vec<(&str, &str)> = names.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        h.push(("Connection", "close"));
        v.push(case(
            &format!("{n} extra headers"),
            raw("GET", P, "HTTP/1.1", &h),
            1,
        ));
    }
    let whole = raw("GET", P, "HTTP/1.1", &close_hdr());
    v.push(Case {
        name: "head split in two TCP writes".into(),
        server: 0,
        steps: vec![
            Step {
                bytes: whole[..20].to_vec(),
                responses: 0,
            },
            Step {
                bytes: whole[20..].to_vec(),
                responses: 1,
            },
        ],
        head: vec![],
        during: vec![],
    });
    v
}

/// Keep-alive, pipelining and several requests on one socket.
fn connection_cases() -> Vec<Case> {
    let g = |t: &str| raw("GET", t, "HTTP/1.1", &[]);
    let gc = |t: &str| raw("GET", t, "HTTP/1.1", &[("Connection", "close")]);
    let step = |bytes: Vec<u8>, responses: usize| Step { bytes, responses };
    let mk = |name: &str, steps: Vec<Step>, head: Vec<bool>| Case {
        name: name.into(),
        server: 0,
        steps,
        head,
        during: vec![],
    };
    vec![
        mk("keep-alive (no Connection header): playlist", vec![step(g(P), 1)], vec![]),
        mk("keep-alive: part", vec![step(g("/live/c1/part-0.0.m4s"), 1)], vec![]),
        mk("keep-alive: segment with several parts (300 kB part inside)", vec![step(g("/live/c1/seg-1.m4s"), 1)], vec![]),
        mk("keep-alive: 404", vec![step(g("/nothing"), 1)], vec![]),
        mk("keep-alive: 400 from a directive", vec![step(g(&format!("{P}?_HLS_msn=9")), 1)], vec![]),
        mk("keep-alive: 405", vec![step(raw("POST", P, "HTTP/1.1", &[]), 1)], vec![]),
        mk("keep-alive: HEAD", vec![step(raw("HEAD", P, "HTTP/1.1", &[]), 1)], vec![true]),
        mk(
            "a bad request pipelined behind a held request (parse error while the response is in flight, head not sent)",
            vec![step(g(&format!("{P}?_HLS_msn=2&_HLS_part=3")), 0), step(b"GARBAGE\r\n\r\n".to_vec(), 1)],
            vec![],
        ),
        mk(
            "a valid request pipelined behind a held request (answered in order after the hold timeout)",
            vec![step(g(&format!("{P}?_HLS_msn=2&_HLS_part=3")), 0), step(gc("/live/c1/seg-0.m4s"), 2)],
            vec![],
        ),
        mk("keep-alive: explicit `Connection: keep-alive`", vec![step(raw("GET", P, "HTTP/1.1", &[("Connection", "keep-alive")]), 1)], vec![]),
        mk("two requests on one socket (playlist, then segment)", vec![step(g(P), 1), step(g("/live/c1/seg-0.m4s"), 1)], vec![]),
        mk("three requests on one socket, the last with Connection: close", vec![step(g(P), 1), step(g("/live/c1/master.m3u8"), 1), step(gc("/live/c1/part-0.1.m4s"), 1)], vec![]),
        mk("two requests on one socket with a HEAD in between", vec![step(g(P), 1), step(raw("HEAD", "/live/c1/seg-0.m4s", "HTTP/1.1", &[]), 1), step(g("/live/c1/init-0.mp4"), 1)], vec![false, true, false]),
        mk("404 then 200 on one socket", vec![step(g("/nothing"), 1), step(g(P), 1)], vec![]),
        mk("400 (directive) then 200 on one socket", vec![step(g(&format!("{P}?_HLS_part=1")), 1), step(g(P), 1)], vec![]),
        mk("pipelined: three requests in one write", vec![step([g(P), g("/live/c1/seg-0.m4s"), gc("/live/c1/init-0.mp4")].concat(), 3)], vec![]),
        mk("pipelined: Connection: close first, the second is not answered", vec![step([gc(P), g("/live/c1/seg-0.m4s")].concat(), 1)], vec![]),
        mk("pipelined: HEAD then GET", vec![step([raw("HEAD", P, "HTTP/1.1", &[]), g(P)].concat(), 2)], vec![true, false]),
        mk("a bad second request on the same socket (after a good one)", vec![step(g(P), 1), step(b"GARBAGE\r\n\r\n".to_vec(), 0)], vec![]),
        mk("a request with a 400 after a good one in the same write", vec![step([g(P), b"GARBAGE\r\n\r\n".to_vec()].concat(), 1)], vec![]),
        mk("a request without Host after a good one", vec![step(g(P), 1), step(b"GET / HTTP/1.1\r\n\r\n".to_vec(), 1)], vec![]),
        mk("HTTP/1.0 keep-alive then a second request", vec![step(b"GET /live/c1/llhls.m3u8 HTTP/1.0\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n".to_vec(), 1), step(g(P), 1)], vec![]),
        mk("POST with a body then GET on the same socket", vec![step(b"POST /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\n\r\nabc".to_vec(), 1), step(g(P), 1)], vec![]),
        mk("POST with an unread chunked body then GET", vec![step(b"POST /x HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n".to_vec(), 1), step(g(P), 1)], vec![]),
        mk("Expect: 100-continue with a POST body", vec![step(b"POST /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\nExpect: 100-continue\r\n\r\n".to_vec(), 0), step(b"abc".to_vec(), 1)], vec![]),
        mk("request split in the middle of a header name", vec![step(b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHo".to_vec(), 0), step(b"st: localhost\r\n\r\n".to_vec(), 1)], vec![]),
        mk("request split before the final CRLF", vec![step(b"GET /live/c1/llhls.m3u8 HTTP/1.1\r\nHost: localhost\r\n\r".to_vec(), 0), step(b"\n".to_vec(), 1)], vec![]),
    ]
}

/// Blocking requests; each one's events are applied once both servers hold the request. The timeout cases need none.
fn blocking_cases() -> Vec<Case> {
    let mut v = Vec::new();
    // held until the hold timeout (300 ms): 503
    let mut a = get(&format!("{P}?_HLS_msn=2&_HLS_part=3"));
    a.name = format!("held until the hold timeout: {}", a.name);
    v.push(a);
    let mut b = get("/live/c1/part-2.2.m4s");
    b.name = format!("hinted part held until the hold timeout: {}", b.name);
    v.push(b);
    let mut c = get("/live/c1/r1/part-2.1.m4s");
    c.name = format!(
        "hinted part of a rendition held until the hold timeout: {}",
        c.name
    );
    v.push(c);
    let mut d = get_b(
        &format!("{P}?_HLS_msn=3"),
        Some("Bearer NEW"),
        "held until the hold timeout",
    );
    d.name = format!("held until the hold timeout: {}", d.name);
    v.push(d);
    // held until the events arrive
    v.push(blocking(
        "held until part (2,2)",
        &format!("{P}?_HLS_msn=2&_HLS_part=2"),
        vec![part(0, 2, 2, 3000), hint(0, 2, 3)],
    ));
    v.push(blocking(
        "hinted part (2,3) held until produced",
        "/live/c1/part-2.3.m4s",
        vec![part(0, 2, 3, 1234), hint(0, 2, 4)],
    ));
    v.push(blocking(
        "part of a rendition held until produced",
        "/live/c1/r1/part-2.1.m4s",
        vec![part(1, 2, 1, 777), hint(1, 2, 2)],
    ));
    v.push(blocking(
        "a hinted rendition part that becomes a gap part",
        "/live/c1/r1/part-2.2.m4s",
        vec![gap_part(1, 2, 2)],
    ));
    v.push(blocking(
        "held until segment 3 is complete",
        &format!("{P}?_HLS_msn=3"),
        vec![
            part(0, 2, 4, 100),
            seg_end(0, 2, 2.5, 30.0, false),
            seg_start(0, 3, 1, false, None),
            hint(0, 3, 0),
            part(0, 3, 0, 10),
            hint(0, 3, 1),
            part(0, 3, 1, 20),
            hint(0, 3, 2),
            part(0, 3, 2, 30),
            hint(0, 3, 3),
            part(0, 3, 3, 40),
            seg_end(0, 3, 2.0, 30.0, false),
            seg_start(0, 4, 1, false, None),
            hint(0, 4, 0),
        ],
    ));
    v.push(blocking(
        "held until part (4,1) of the next segment",
        &format!("{P}?_HLS_msn=4&_HLS_part=1"),
        vec![
            part(0, 4, 0, 50),
            hint(0, 4, 1),
            part(0, 4, 1, 60),
            hint(0, 4, 2),
        ],
    ));
    let mut bb = get_b(
        &format!("{P}?_HLS_msn=4&_HLS_part=2"),
        Some("Bearer OLD"),
        "held until part (4,2)",
    );
    bb.name = format!("held: {}", bb.name);
    bb.during = vec![part(0, 4, 2, 70), hint(0, 4, 3)];
    v.push(bb);
    v
}

/// After the connection ended: ENDLIST, directives ignored, the hint never produced, the master.
fn ended_cases() -> Vec<Case> {
    let mut v = vec![];
    for t in [
        P.to_string(),
        "/live/c1/master.m3u8".to_string(),
        "/live/c1/r1/llhls.m3u8".to_string(),
        format!("{P}?_HLS_msn=999&_HLS_part=5"),
        format!("{P}?_HLS_msn=999"),
        format!("{P}?_HLS_part=1"),
        "/live/c1/part-4.3.m4s".to_string(),
        "/live/c1/part-4.2.m4s".to_string(),
        "/live/c1/seg-4.m4s".to_string(),
        "/live/c1/seg-3.m4s".to_string(),
        "/live/c1/r1/part-2.1.m4s".to_string(),
        "/live/c1/r1/seg-2.m4s".to_string(),
    ] {
        v.push(get(&t));
    }
    v
}

async fn run_list(p: &mut Pair, cases: &[Case], t: &mut Totals) {
    for c in cases {
        run_case(p, c, t).await;
    }
}

#[tokio::test]
async fn http_server_equals_node_for_raw_requests() {
    in_local(async {
        let mut p = Pair::start().await;
        let base = base_ops();
        p.apply_all(&base).await;
        let mut t = Totals {
            cases: 0,
            failures: Vec::new(),
        };
        let t0 = Instant::now();
        run_list(&mut p, &static_cases(), &mut t).await;
        run_list(&mut p, &connection_cases(), &mut t).await;
        run_list(&mut p, &blocking_cases(), &mut t).await;
        // the connection ends: both primary and rendition (the primary's end ends every rendition)
        p.apply(&Op::Call(0, Ev::End)).await;
        run_list(&mut p, &ended_cases(), &mut t).await;
        println!(
            "{} requests compared in {:?}, {} differences",
            t.cases,
            t0.elapsed(),
            t.failures.len()
        );
        assert!(
            t.failures.is_empty(),
            "{} differences:\n{}",
            t.failures.len(),
            t.failures.join("\n")
        );
        p.node.call(&json!({ "op": "quit" })).await;
        for s in &p.servers {
            s.close().await;
        }
        p.store.close();
    })
    .await;
}

/// The keep-alive idle timeout (Node: `keepAliveTimeout` 5 s + the 1 s buffer of `_http_server.js`): both servers close an
/// idle connection after its last response at the same time, ~6 s (measured on Node 22: 6009 ms).
#[tokio::test]
async fn keep_alive_idle_timeout_equals_node() {
    in_local(async {
        let mut p = Pair::start().await;
        p.apply_all(&base_ops()).await;
        let req = raw("GET", P, "HTTP/1.1", &[]);
        let mut times = Vec::new();
        for port in [p.node_ports[0], p.rust_ports[0]] {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(&req).await.unwrap();
            let mut raw = Vec::new();
            let mut buf = vec![0u8; 65536];
            let mut t_resp = None;
            let t_end;
            loop {
                let n = tokio::time::timeout(Duration::from_secs(10), s.read(&mut buf))
                    .await
                    .expect("no close within 10 s")
                    .unwrap_or(0);
                if n == 0 {
                    t_end = Instant::now();
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if t_resp.is_none() && !complete_responses(&raw, &[], false).is_empty() {
                    t_resp = Some(Instant::now());
                }
            }
            let t_resp = t_resp.expect("a response");
            times.push(t_end.duration_since(t_resp));
            let (m, _) = mask_dates(&raw);
            assert!(
                String::from_utf8_lossy(&m)
                    .contains("Connection: keep-alive\r\nKeep-Alive: timeout=5\r\n")
            );
        }
        println!(
            "idle keep-alive connection closed after: node {:?}, rust {:?}",
            times[0], times[1]
        );
        for (who, d) in [("node", times[0]), ("rust", times[1])] {
            assert!(
                d >= Duration::from_millis(5900) && d <= Duration::from_millis(6200),
                "{who}: {d:?}"
            );
        }
        let diff = times[0].abs_diff(times[1]);
        assert!(
            diff < Duration::from_millis(100),
            "node {:?} vs rust {:?}",
            times[0],
            times[1]
        );
        p.node.call(&json!({ "op": "quit" })).await;
        for s in &p.servers {
            s.close().await;
        }
        p.store.close();
    })
    .await;
}
