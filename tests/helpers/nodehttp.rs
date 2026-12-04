//! A tiny HTTP server that runs on Node (`http.createServer` with the timeouts shortened) and its twin on the Rust `H1Server`,
//! with the same routes, plus a raw client; for the tests that compare the timeouts and the flood behaviour of `src/http/h1.rs`
//! with Node's `http` module (the Node engine itself cannot be given other timeouts than Node's defaults).
//!
//! Routes (both servers): `PUT` / `POST`: the handler reads the body, answers `200` `body <n>`; `/nb`: answers `early` at once
//! without reading the body; `/slow?ms=<n>`: `200`, chunked, `a` at once and `b` + end after n ms; anything else: `200` `ok`.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use neolab_media_engine::evloop;
use neolab_media_engine::http::h1::{H1Options, H1Server, Handler};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::net::tcp::OwnedWriteHalf;

const SERVER_JS: &str = r#"
import http from "node:http";
const o = JSON.parse(process.argv[1]);
const srv = http.createServer(o, (req, res) => {
  const url = new URL(req.url, "http://x");
  if (url.pathname === "/nb") { res.end("early"); return; }
  if (req.method === "PUT" || req.method === "POST") {
    let n = 0;
    req.on("data", (d) => { n += d.length; });
    req.on("end", () => res.end("body " + n));
    return;
  }
  if (url.pathname === "/slow") {
    res.writeHead(200); res.write("a");
    setTimeout(() => res.end("b"), Number(url.searchParams.get("ms")));
    return;
  }
  res.end("ok");
});
srv.listen(0, "127.0.0.1", () => console.log(srv.address().port));
"#;

/// The Node server (killed when dropped).
pub struct NodeHttp {
    child: Child,
    pub port: u16,
}

impl NodeHttp {
    /// `opts`: the options of `http.createServer` (`headersTimeout`, `requestTimeout`, `connectionsCheckingInterval`,
    /// `keepAliveTimeout`).
    pub fn start(opts: &H1Options) -> NodeHttp {
        let o = serde_json::json!({
            "keepAliveTimeout": opts.keep_alive_ms,
            "headersTimeout": opts.headers_timeout_ms,
            "requestTimeout": opts.request_timeout_ms,
            "connectionsCheckingInterval": opts.check_interval_ms,
        });
        let mut child = Command::new("node")
            .args(["--input-type=module", "-e", SERVER_JS, &o.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("node");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        NodeHttp {
            child,
            port: line.trim().parse().expect("the port of the node server"),
        }
    }
}

impl Drop for NodeHttp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The same routes on the Rust `H1Server` (must be created inside a `LocalSet`).
pub struct RustHttp {
    pub port: u16,
    pub server: Rc<H1Server>,
    accept: tokio::task::JoinHandle<()>,
}

impl RustHttp {
    pub async fn start(opts: H1Options) -> RustHttp {
        let handler: Handler = Rc::new(|req, res| {
            let path = req.url.split('?').next().unwrap_or("").to_string();
            let ok = |res: &neolab_media_engine::http::h1::ResponseHandle, body: String| {
                res.send(
                    200,
                    vec![("Content-Length".into(), body.len().to_string())],
                    vec![Bytes::from(body)],
                );
            };
            if path == "/nb" {
                return ok(&res, "early".into());
            }
            if req.method == "PUT" || req.method == "POST" {
                req.body.read_all(usize::MAX, move |r| {
                    let n = r.map_or(0, |b| b.len());
                    ok(&res, format!("body {n}"));
                });
                return;
            }
            if path == "/slow" {
                let ms: f64 = req
                    .url
                    .split("ms=")
                    .nth(1)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0.0);
                res.write_head(200, vec![]);
                res.write(Bytes::from_static(b"a"));
                let r = res.clone();
                evloop::set_timeout_oneshot(ms, move || {
                    r.write(Bytes::from_static(b"b"));
                    r.end();
                });
                return;
            }
            ok(&res, "ok".into());
        });
        let server = H1Server::new(handler, opts);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let s = Rc::clone(&server);
        let accept = tokio::task::spawn_local(async move {
            while let Ok((c, peer)) = listener.accept().await {
                s.serve_from(c, peer.ip().to_string());
            }
        });
        RustHttp {
            port,
            server,
            accept,
        }
    }
}

impl Drop for RustHttp {
    fn drop(&mut self) {
        self.accept.abort();
        self.server.close_all_connections();
    }
}

/// A raw client connection: everything it receives and when the server closed it.
pub struct Client {
    pub raw: Rc<RefCell<Vec<u8>>>,
    pub closed_at: Rc<Cell<Option<Instant>>>,
    pub opened: Instant,
    w: OwnedWriteHalf,
}

impl Client {
    pub async fn open(port: u16) -> Client {
        let s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let (mut r, w) = s.into_split();
        let raw: Rc<RefCell<Vec<u8>>> = Rc::default();
        let closed_at: Rc<Cell<Option<Instant>>> = Rc::default();
        let (raw2, closed2) = (Rc::clone(&raw), Rc::clone(&closed_at));
        tokio::task::spawn_local(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                match r.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw2.borrow_mut().extend_from_slice(&buf[..n]),
                }
            }
            closed2.set(Some(Instant::now()));
        });
        Client {
            raw,
            closed_at,
            opened: Instant::now(),
            w,
        }
    }

    /// False when the connection is gone.
    pub async fn send(&mut self, b: &[u8]) -> bool {
        self.w.write_all(b).await.is_ok()
    }

    /// `byte` repeated `total` bytes (sent in 1 MiB writes); false when the connection went away before it was all sent.
    pub async fn flood(&mut self, byte: &[u8], total: usize) -> bool {
        let chunk: Vec<u8> = byte.iter().copied().cycle().take(1 << 20).collect();
        let mut sent = 0;
        while sent < total {
            let n = chunk.len().min(total - sent);
            if !self.send(&chunk[..n]).await {
                return false;
            }
            sent += n;
        }
        true
    }

    pub fn is_closed(&self) -> bool {
        self.closed_at.get().is_some()
    }

    /// Waits until the server closed the connection (`None` after `cap`); the time since `opened`.
    pub async fn wait_closed(&self, cap: Duration) -> Option<Duration> {
        let end = Instant::now() + cap;
        while self.closed_at.get().is_none() {
            if Instant::now() > end {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.closed_at.get().map(|t| t.duration_since(self.opened))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.raw.borrow()).into_owned()
    }

    /// The status lines of the responses received so far, in order (a body is never taken for one).
    pub fn status_lines(&self) -> Vec<String> {
        let t = self.text();
        t.match_indices("HTTP/1.1 ")
            .map(|(i, _)| t[i..].split("\r\n").next().unwrap_or("").to_string())
            .collect()
    }
}
