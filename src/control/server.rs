//! Port of `node:src/control/server.ts`. Control listener (design §5): health endpoints (no authentication), the
//! control API (bearer `control.secret`) and the metadata subscribe route (bearer `metadata.secret`, P3 design §6.1).

use std::cell::Cell;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Instant;

use bytes::Bytes;
use serde_json::{Value, json};

use crate::config::Config;
use crate::http::bearer::bearer_check;
use crate::http::h1::{BodyError, H1Options, Handler, Request, ResponseHandle};
use crate::http::listener::{PlainHttpServer, pathname_of};
use crate::jsfmt::json_stringify;
use crate::log::Logger;
use crate::metadata::hub::MAX_SUBSCRIBE_BODY_BYTES;
use crate::metrics::engine::EngineMetrics;
use crate::reload::credentials::Credentials;
use crate::rtmp::lifecycle::Snapshot;
use crate::rtmp::server::RtmpServer;

/// `DrainMode`: `null | "api" | "signal"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainMode {
    None,
    Api,
    Signal,
}

impl DrainMode {
    /// The `mode` label of the metrics (`null` is "none").
    pub fn as_str(self) -> &'static str {
        match self {
            DrainMode::None => "none",
            DrainMode::Api => "api",
            DrainMode::Signal => "signal",
        }
    }

    /// The JSON value (`null`, `"api"`, `"signal"`).
    pub fn to_json(self) -> Value {
        match self {
            DrainMode::None => Value::Null,
            m => Value::String(m.as_str().to_string()),
        }
    }
}

/// Draining state shared by the control API, the signal handler and readiness (design §6).
pub struct DrainState {
    current: Cell<DrainMode>,
    on_change: Box<dyn Fn(DrainMode)>,
}

impl DrainState {
    pub fn new(on_change: impl Fn(DrainMode) + 'static) -> DrainState {
        DrainState {
            current: Cell::new(DrainMode::None),
            on_change: Box::new(on_change),
        }
    }

    pub fn mode(&self) -> DrainMode {
        self.current.get()
    }

    /// API request. Returns false (409) when a signal drain is active and the request wants to leave draining.
    pub fn set_api(&self, on: bool) -> bool {
        if self.current.get() == DrainMode::Signal {
            return on;
        }
        let next = if on { DrainMode::Api } else { DrainMode::None };
        if next != self.current.get() {
            self.current.set(next);
            (self.on_change)(next);
        }
        true
    }

    /// Enters signal draining. Returns false when it was already active.
    pub fn enter_signal(&self) -> bool {
        if self.current.get() == DrainMode::Signal {
            return false;
        }
        self.current.set(DrainMode::Signal);
        (self.on_change)(DrainMode::Signal);
        true
    }
}

impl Default for DrainState {
    fn default() -> DrainState {
        DrainState::new(|_| {})
    }
}

/// `Pick<RtmpServer, "list" | "get" | "terminate" | "isFull">`.
pub trait ControlRtmp {
    fn list(&self) -> Vec<Snapshot>;
    fn get(&self, connection_id: &str) -> Option<Snapshot>;
    fn terminate(&self, connection_id: &str) -> bool;
    fn is_full(&self) -> bool;
}

impl ControlRtmp for RtmpServer {
    fn list(&self) -> Vec<Snapshot> {
        RtmpServer::list(self)
    }
    fn get(&self, connection_id: &str) -> Option<Snapshot> {
        RtmpServer::get(self, connection_id)
    }
    fn terminate(&self, connection_id: &str) -> bool {
        RtmpServer::terminate(self, connection_id)
    }
    fn is_full(&self) -> bool {
        RtmpServer::is_full(self)
    }
}

/// `Pick<MetadataHub, "handleSubscribe">`.
pub trait SubscribeHandler {
    fn handle_subscribe(&self, req: Request, res: ResponseHandle);
}

pub struct ControlServerOptions {
    pub config: Rc<Config>,
    pub node_id: String,
    pub boot_id: String,
    pub logger: Logger,
    pub rtmp: Rc<dyn ControlRtmp>,
    pub drain: Rc<DrainState>,
    pub metadata: Rc<dyn SubscribeHandler>,
    /// Current secrets, read per request (P7 design D4); default: built from `config`.
    pub credentials: Option<Rc<Credentials>>,
    /// Request durations (P4 design §3); `None`: not measured.
    pub metrics: Option<Rc<EngineMetrics>>,
    /// Timeouts of the Node `http` server; `None`: Node's defaults (tests shorten them).
    pub h1: Option<H1Options>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listening {
    pub host: String,
    pub port: u16,
}

pub struct ControlServer {
    server: PlainHttpServer,
    host: String,
    port: u16,
}

pub const MAX_BODY_BYTES: usize = 4096;
pub const SUBSCRIBE_PATH: &str = "/v1/metadata/subscribe";

type Headers = Vec<(String, String)>;

fn hdrs(extra: &[(&str, &str)]) -> Headers {
    extra
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

/// `send(res, status, body, extra)`: `Cache-Control`, then `extra`, then (with a body) `Content-Type`, `Content-Length`.
fn send(res: &ResponseHandle, status: u16, body: Option<Value>, extra: &[(&str, &str)]) {
    let mut h = vec![("Cache-Control".to_string(), "no-store".to_string())];
    h.extend(hdrs(extra));
    match body {
        None => res.send(status, h, Vec::new()),
        Some(b) => {
            let buf = Bytes::from(json_stringify(&b, &|_| false));
            h.push(("Content-Type".into(), "application/json".into()));
            h.push(("Content-Length".into(), buf.len().to_string()));
            res.send(status, h, vec![buf]);
        }
    }
}

fn error(res: &ResponseHandle, status: u16, code: &str, extra: &[(&str, &str)]) {
    send(res, status, Some(json!({ "error": code })), extra);
}

fn snapshot_json(s: &Snapshot) -> Value {
    json!({
        "connectionId": s.connection_id,
        "streamId": s.stream_id,
        "state": s.state.as_str(),
        "stalled": s.stalled,
        "startedAt": s.started_at,
        "lastMediaAt": s.last_media_at,
    })
}

/// `decodeURIComponent(raw)`, or `raw` when it throws.
fn id_of(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = |c: Option<&u8>| c.and_then(|c| (*c as char).to_digit(16));
            match (hex(b.get(i + 1)), hex(b.get(i + 2))) {
                (Some(h), Some(l)) => out.push((h * 16 + l) as u8),
                _ => return raw.to_string(),
            }
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

/// `^/v1/connections/([^/]+)$` and `^/v1/connections/([^/]+)/terminate$`: the id and whether it is the terminate route.
fn connection_route(pathname: &str) -> Option<(&str, bool)> {
    let rest = pathname.strip_prefix("/v1/connections/")?;
    if let Some(id) = rest.strip_suffix("/terminate") {
        if !id.is_empty() && !id.contains('/') {
            return Some((id, true));
        }
    }
    (!rest.is_empty() && !rest.contains('/')).then_some((rest, false))
}

struct Ctx {
    node_id: String,
    boot_id: String,
    logger: Logger,
    rtmp: Rc<dyn ControlRtmp>,
    drain: Rc<DrainState>,
    metadata: Rc<dyn SubscribeHandler>,
    credentials: Rc<Credentials>,
    metrics: Option<Rc<EngineMetrics>>,
}

impl Ctx {
    fn handle_draining(self: &Rc<Self>, req: &Request, res: &ResponseHandle) {
        let (me, res2) = (Rc::clone(self), res.clone());
        req.body
            .read_all(MAX_BODY_BYTES, move |r| me.draining_body(&res2, r));
    }

    fn draining_body(&self, res: &ResponseHandle, r: Result<Vec<u8>, BodyError>) {
        let text = match r {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(BodyError::TooLarge) => {
                return error(res, 413, "payload_too_large", &[("Connection", "close")]);
            }
            Err(BodyError::Aborted) => return self.handler_failed(res, "aborted"),
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return error(res, 400, "invalid_body", &[]);
        };
        let draining = value.as_object().and_then(|o| o.get("draining"));
        let Some(Value::Bool(draining)) = draining else {
            return error(res, 400, "invalid_body", &[]);
        };
        if !self.drain.set_api(*draining) {
            return error(res, 409, "signal_draining", &[]);
        }
        self.logger
            .info("api draining", &[("draining", self.drain.mode().to_json())]);
        send(
            res,
            200,
            Some(
                json!({"nodeId": self.node_id, "bootId": self.boot_id, "draining": self.drain.mode().to_json()}),
            ),
            &[],
        );
    }

    /// The `catch` of `handle(req, res).catch(...)`.
    fn handler_failed(&self, res: &ResponseHandle, msg: &str) {
        self.logger
            .error("control handler failed", &[("error", json!(msg))]);
        if !res.headers_sent() {
            error(res, 500, "internal_error", &[]);
        } else {
            res.destroy();
        }
    }

    fn route(self: &Rc<Self>, req: Request, res: &ResponseHandle, pathname: &str) {
        let not_allowed = |allow: &str| error(res, 405, "method_not_allowed", &[("Allow", allow)]);
        let method = req.method.as_str();
        if pathname == SUBSCRIBE_PATH {
            if method != "POST" {
                return not_allowed("POST");
            }
            return self.metadata.handle_subscribe(req, res.clone());
        }
        if pathname == "/v1/node/draining" {
            if method != "PUT" {
                return not_allowed("PUT");
            }
            return self.handle_draining(&req, res);
        }
        if pathname == "/v1/connections" {
            if method != "GET" {
                return not_allowed("GET");
            }
            let list: Vec<Value> = self.rtmp.list().iter().map(snapshot_json).collect();
            return send(
                res,
                200,
                Some(json!({"nodeId": self.node_id, "bootId": self.boot_id, "connections": list})),
                &[],
            );
        }
        match connection_route(pathname) {
            Some((id, true)) => {
                if method != "POST" {
                    return not_allowed("POST");
                }
                if !self.rtmp.terminate(&id_of(id)) {
                    return error(res, 404, "not_found", &[]);
                }
                send(res, 204, None, &[]);
            }
            Some((id, false)) => {
                if method != "GET" {
                    return not_allowed("GET");
                }
                match self.rtmp.get(&id_of(id)) {
                    None => error(res, 404, "not_found", &[]),
                    Some(c) => send(
                        res,
                        200,
                        Some(
                            json!({"nodeId": self.node_id, "bootId": self.boot_id, "connection": snapshot_json(&c)}),
                        ),
                        &[],
                    ),
                }
            }
            None => error(res, 404, "not_found", &[]),
        }
    }

    fn handle(self: &Rc<Self>, req: Request, res: &ResponseHandle) {
        let pathname = pathname_of(&req.url);
        if matches!(pathname.as_deref(), Some("/health/live" | "/health/ready")) {
            if req.method != "GET" {
                return error(res, 405, "method_not_allowed", &[("Allow", "GET")]);
            }
            if pathname.as_deref() == Some("/health/live") {
                return send(res, 200, Some(json!({"status": "live"})), &[]);
            }
            // P5 design §5: draining wins over full.
            if self.drain.mode() != DrainMode::None {
                return error(res, 503, "draining", &[]);
            }
            return if self.rtmp.is_full() {
                error(res, 503, "full", &[])
            } else {
                send(res, 200, Some(json!({"status": "ready"})), &[])
            };
        }
        let subscribe = pathname.as_deref() == Some(SUBSCRIBE_PATH);
        let creds = self.credentials.current();
        let secrets = if subscribe {
            &creds.metadata_secrets
        } else {
            &creds.control_secrets
        };
        if !bearer_check(secrets)(req.header("authorization").as_deref()) {
            return error(res, 401, "unauthorized", &[("WWW-Authenticate", "Bearer")]);
        }
        if let Some(len) = req.header("content-length") {
            // `Number(len)`: the parser only lets digits through.
            let n: f64 = len.parse().unwrap_or(f64::NAN);
            let limit = if subscribe {
                MAX_SUBSCRIBE_BODY_BYTES
            } else {
                MAX_BODY_BYTES
            };
            if n > limit as f64 {
                return error(res, 413, "payload_too_large", &[("Connection", "close")]);
            }
        }
        let Some(p) = pathname else {
            return error(res, 400, "bad_request", &[]);
        };
        self.route(req, res, &p);
    }

    fn handler(self: &Rc<Self>, req: Request, res: ResponseHandle) {
        if let Some(m) = &self.metrics {
            let pathname = pathname_of(&req.url);
            // The metadata subscribe route is long-lived and excluded from the duration histogram.
            if pathname.as_deref() != Some(SUBSCRIBE_PATH) {
                let t0 = Instant::now();
                let done = Rc::new(Cell::new(false));
                let observe = {
                    let (m, done) = (Rc::clone(m), Rc::clone(&done));
                    Rc::new(move || {
                        if done.replace(true) {
                            return;
                        }
                        m.control_request(t0.elapsed().as_secs_f64());
                    })
                };
                let o2 = Rc::clone(&observe);
                res.on_finish(move || observe());
                res.on_close(move || o2());
            }
            // P5 design §6: health endpoints are excluded; the subscribe route is counted when it ends.
            if !matches!(pathname.as_deref(), Some("/health/live" | "/health/ready")) {
                let counted = Rc::new(Cell::new(false));
                let count = {
                    // Weak: the callback sits in the response's own listener lists.
                    let (m, r) = (Rc::clone(m), res.downgrade());
                    Rc::new(move || {
                        let Some(r) = r.upgrade() else {
                            return;
                        };
                        if counted.get() || !r.headers_sent() {
                            return;
                        }
                        counted.set(true);
                        use crate::http::server::HttpMetrics;
                        m.http_response("control", r.status_code());
                    })
                };
                let c2 = Rc::clone(&count);
                res.on_finish(move || count());
                res.on_close(move || c2());
            }
        }
        let r = catch_unwind(AssertUnwindSafe(|| self.handle(req, &res)));
        if let Err(p) = r {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            self.handler_failed(&res, &msg);
        }
    }
}

/// `createControlServer`.
pub fn create_control_server(opts: ControlServerOptions) -> ControlServer {
    let credentials = opts
        .credentials
        .unwrap_or_else(|| Rc::new(Credentials::from_config(&opts.config)));
    let ctx = Rc::new(Ctx {
        node_id: opts.node_id,
        boot_id: opts.boot_id,
        logger: opts.logger.clone(),
        rtmp: opts.rtmp,
        drain: opts.drain,
        metadata: opts.metadata,
        credentials,
        metrics: opts.metrics,
    });
    let handler: Handler = Rc::new(move |req, res| ctx.handler(req, res));
    ControlServer {
        server: PlainHttpServer::new(handler, opts.h1, opts.logger, "control server error"),
        host: opts.config.control.host.clone(),
        port: opts.config.control.port,
    }
}

impl ControlServer {
    /// Binds `config.control.host:port`; resolves with the bound port (error: the bind error).
    pub async fn listen(&self) -> io::Result<Listening> {
        let port = self.server.listen(&self.host, self.port).await?;
        Ok(Listening {
            host: self.host.clone(),
            port,
        })
    }

    pub async fn close(&self) {
        self.server.close().await;
    }
}
