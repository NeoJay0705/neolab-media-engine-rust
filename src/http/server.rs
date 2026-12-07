//! Port of `node:src/http/server.ts`: the HTTP layer (design §6.3, §6.5). Spec: draft-pantos-hls-rfc8216bis-22 §6.2.5.2:
//!  - _HLS_part without _HLS_msn: 400.
//!  - A request already satisfied is answered at once. Otherwise: _HLS_msn > last listed msn + 2, or a requested part
//!    more than the Advance Part Limit (3 / PART-TARGET when PART-TARGET < 1 s, else 3) parts after the last produced
//!    part: 400 ("SHOULD immediately return Bad Request").
//!  - Held longer than 3 x TARGETDURATION: 503 ("SHOULD return Service Unavailable").
//!  - With EXT-X-ENDLIST the directives are ignored and the playlist is returned at once.
//!  - _HLS_skip is ignored: CAN-SKIP-UNTIL is not advertised (§6.2.5.1).
//!
//! The Node `http` / `https` server is `h1::H1Server` (see there for the behaviours reproduced); `https` accepts with
//! tokio-rustls and the handshake timeout is `rtmp.idleTimeoutMs` (`node:src/http/server.ts:244`).
//!
//! Data path (design §4): a segment response is the list of the segment's part `Bytes` (`RenditionState::get_segment`)
//! handed to `ResponseHandle::send`, which writes them with one vectored write; no concatenation copy is made.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::task::AbortHandle;
use tokio_rustls::TlsAcceptor;

use super::bearer::bearer_check;
use super::close::{HttpCloseTarget, close_http_server};
use super::h1::{H1Options, H1Server, Request, ResponseHandle};
use crate::config::Config;
use crate::evloop;
use crate::hls::playlist::{render_master, render_playlist};
use crate::hls::store::{HlsStore, RenditionState};
use crate::hls::waiters::{Check, Held, Outcome, Verdict, Waiters, part_check, playlist_check};
use crate::log::Logger;
use crate::reload::credentials::Credentials;
use crate::rtmp::server::{SecureContext, create_secure_context};
use crate::tls::TlsMaterial;

/// `MediaKind` of `node:src/metrics/engine.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Playlist,
    BlockingPlaylist,
    Media,
    Other,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Playlist => "playlist",
            MediaKind::BlockingPlaylist => "blocking_playlist",
            MediaKind::Media => "media",
            MediaKind::Other => "other",
        }
    }
}

/// The part of `EngineMetrics` the HTTP layer uses (`Pick<EngineMetrics, "outputBytes" | "mediaRequest" | "httpResponse">`);
/// T7's metrics implement it. `None` in the options: not measured.
pub trait HttpMetrics {
    /// Body bytes of a successful response (`sendOk` only).
    fn output_bytes(&self, n: usize);
    /// Once per request, at `finish` or `close` of the response; `seconds` since the request arrived.
    fn media_request(&self, kind: MediaKind, seconds: f64);
    /// Once per response, when headers were sent (`listener` is "media"; a request dropped while held is not a response).
    fn http_response(&self, listener: &str, code: u16);
}

pub struct HttpServerOptions {
    pub config: Rc<Config>,
    pub logger: Logger,
    pub store: HlsStore,
    /// Serve HTTPS (HTTP/1.1) with this material instead of cleartext HTTP (design §7).
    pub tls: Option<TlsMaterial>,
    /// Current secrets, read per request (P7 design D4); default: built from `config`.
    pub credentials: Option<Rc<Credentials>>,
    /// Output bytes and request durations (P4 design §3); `None`: not measured.
    pub metrics: Option<Rc<dyn HttpMetrics>>,
    /// Timeouts of the Node `http` server; `None`: Node's defaults (tests shorten them).
    pub h1: Option<H1Options>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listening {
    pub host: String,
    pub port: u16,
}

const PLAYLIST_TYPE: &str = "application/vnd.apple.mpegurl";
const MEDIA_TYPE: &str = "video/mp4";
const CACHE_MEDIA: &str = "public, max-age=31536000, immutable";
const CACHE_BLOCKING: &str = "public, max-age=1";
const CACHE_PLAYLIST: &str = "no-cache";
const CACHE_ERROR: &str = "no-store";

/// `CANONICAL_INT = /^(0|[1-9][0-9]{0,14})$/`: canonical decimal only, so one resource has exactly one URL (cacheability).
fn canon(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let ok = match b {
        [b'0'] => true,
        [first, rest @ ..] => {
            (b'1'..=b'9').contains(first) && rest.len() <= 14 && rest.iter().all(u8::is_ascii_digit)
        }
        [] => false,
    };
    ok.then(|| s.parse().expect("at most 15 digits"))
}

/// `PATH_RE = /^\/live\/([^/]+)\/(?:r([1-9][0-9]{0,14})\/)?([^/]+)$/`: `live/<cid>/<file>` (rendition "0") or
/// `live/<cid>/r<id>/<file>`; there is no `r0/` alias (P9 D12). Returns (connection id, rendition suffix, file).
fn match_path(path: &str) -> Option<(&str, Option<&str>, &str)> {
    let rest = path.strip_prefix("/live/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    match parts.as_slice() {
        [id, file] => Some((id, None, file)),
        [id, rend, file] => {
            let digits = rend.strip_prefix('r')?;
            canon(digits).filter(|v| *v >= 1 && !digits.starts_with('0'))?;
            Some((id, Some(digits), file))
        }
        _ => None,
    }
}

/// `MEDIA_FILE_RE = /^(init-[0-9]+\.mp4|seg-[0-9]+\.m4s|part-[0-9]+\.[0-9]+\.m4s)$/`
fn media_file(file: &str) -> Option<MediaFile> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if let Some(v) = file
        .strip_prefix("init-")
        .and_then(|r| r.strip_suffix(".mp4"))
    {
        return digits(v).then(|| MediaFile::Init(v.to_string()));
    }
    if let Some(v) = file
        .strip_prefix("seg-")
        .and_then(|r| r.strip_suffix(".m4s"))
    {
        return digits(v).then(|| MediaFile::Seg(v.to_string()));
    }
    if let Some(v) = file
        .strip_prefix("part-")
        .and_then(|r| r.strip_suffix(".m4s"))
    {
        let (a, b) = v.split_once('.')?;
        return (digits(a) && digits(b)).then(|| MediaFile::Part(a.to_string(), b.to_string()));
    }
    None
}

enum MediaFile {
    Init(String),
    Seg(String),
    Part(String, String),
}

type Headers = Vec<(String, String)>;

fn send_error(res: &ResponseHandle, status: u16, message: &str, extra: &[(&str, &str)]) {
    let body = Bytes::from(format!("{message}\n"));
    let mut h: Headers = vec![
        ("Content-Type".into(), "text/plain; charset=utf-8".into()),
        ("Content-Length".into(), body.len().to_string()),
        ("Cache-Control".into(), CACHE_ERROR.into()),
        ("Access-Control-Allow-Origin".into(), "*".into()),
    ];
    h.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
    );
    res.send(status, h, vec![body]);
}

struct Ctx {
    logger: Logger,
    store: HlsStore,
    waiters: Rc<Waiters>,
    credentials: Rc<Credentials>,
    metrics: Option<Rc<dyn HttpMetrics>>,
    advance_part_limit: f64,
}

impl Ctx {
    /// `sendOk` + the byte count of the successful response (design §3). `body` is the list of parts sent as they are.
    fn ok(&self, res: &ResponseHandle, content_type: &str, cache_control: &str, body: Vec<Bytes>) {
        let len: usize = body.iter().map(Bytes::len).sum();
        let h: Headers = vec![
            ("Content-Type".into(), content_type.into()),
            ("Content-Length".into(), len.to_string()),
            ("Cache-Control".into(), cache_control.into()),
            ("Access-Control-Allow-Origin".into(), "*".into()),
        ];
        res.send(200, h, body);
        if let Some(m) = &self.metrics {
            m.output_bytes(len);
        }
    }

    fn serve_playlist(&self, res: &ResponseHandle, state: &RenditionState, blocking: bool) {
        let body = Bytes::from(state.with_view(render_playlist));
        self.ok(
            res,
            PLAYLIST_TYPE,
            if blocking {
                CACHE_BLOCKING
            } else {
                CACHE_PLAYLIST
            },
            vec![body],
        );
    }

    fn hold(
        self: &Rc<Self>,
        res: &ResponseHandle,
        id: &str,
        rid: &str,
        check: Check,
        on_ready: impl FnOnce(&Rc<RenditionState>) + 'static,
    ) {
        let me = Rc::clone(self);
        let (r, id2, rid2) = (res.clone(), id.to_string(), rid.to_string());
        let held: Held = self.waiters.hold(id, rid, check, move |outcome| {
            if outcome == Outcome::Timeout {
                return send_error(&r, 503, "hold timeout", &[("Retry-After", "1")]);
            }
            let s = me.store.get_rendition(&id2, &rid2);
            match s {
                Some(s) if outcome != Outcome::Gone => on_ready(&s),
                _ => send_error(&r, 404, "not found", &[]),
            }
        });
        // Client went away while held: drop the waiter and its timer.
        res.on_close(move || held.cancel());
    }

    fn handle_playlist(
        self: &Rc<Self>,
        res: &ResponseHandle,
        id: &str,
        rid: &str,
        params: &[(String, String)],
    ) {
        let read = |name: &str| -> Result<Option<u64>, ()> {
            let all: Vec<&str> = params
                .iter()
                .filter(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .collect();
            match all.as_slice() {
                [] => Ok(None),
                [one] => canon(one).map(Some).ok_or(()),
                _ => Err(()),
            }
        };
        let (Ok(msn), Ok(part)) = (read("_HLS_msn"), read("_HLS_part")) else {
            return send_error(res, 400, "invalid _HLS_msn / _HLS_part", &[]);
        };
        if part.is_some() && msn.is_none() {
            return send_error(res, 400, "_HLS_part requires _HLS_msn", &[]);
        }
        let Some(state) = self.store.get_rendition(id, rid) else {
            return send_error(res, 404, "not found", &[]);
        };
        let blocking = msn.is_some();
        let Some(msn) = msn else {
            return self.serve_playlist(res, &state, blocking);
        };
        if state.ended() {
            return self.serve_playlist(res, &state, blocking);
        }
        // Already satisfied (also a slightly trailing request): answered at once, before any limit check.
        let check = playlist_check(msn, part);
        if check(Some(&state)) == Verdict::Ready {
            return self.serve_playlist(res, &state, true);
        }
        let last_msn = state.last_msn();
        if msn as i64 > last_msn + 2 {
            return send_error(res, 400, "_HLS_msn too far ahead", &[]);
        }
        if let Some(part) = part {
            // Distance in parts from the last produced part to the requested one. Same segment: part - lastIndex. A later
            // segment: at least the remaining part of the current one plus one part for every segment in between, i.e.
            // part + (msn - lastMsn) (a lower bound: it never rejects a request that could be the next part).
            let (lm, li) = match state.last_part() {
                Some((m, i)) => (m as i64, i64::from(i)),
                None => (last_msn, -1),
            };
            let (msn_i, part_i) = (msn as i64, part as i64);
            let distance = if msn_i == lm {
                part_i - li
            } else {
                part_i + (msn_i - lm)
            };
            if distance as f64 > self.advance_part_limit {
                return send_error(res, 400, "_HLS_part too far ahead", &[]);
            }
        }
        let me = Rc::clone(self);
        let r = res.clone();
        self.hold(res, id, rid, check, move |s| me.serve_playlist(&r, s, true));
    }

    /// `master.m3u8` (P9 D12): the non-removed renditions with output; 404 until the connection has output.
    fn handle_master(&self, res: &ResponseHandle, id: &str) {
        let entries = self
            .store
            .get(id)
            .map(|c| c.master_entries())
            .unwrap_or_default();
        if entries.is_empty() {
            return send_error(res, 404, "not found", &[]);
        }
        self.ok(
            res,
            PLAYLIST_TYPE,
            CACHE_PLAYLIST,
            vec![Bytes::from(render_master(&entries, ""))],
        );
    }

    fn handle_media(self: &Rc<Self>, res: &ResponseHandle, id: &str, rid: &str, file: &str) {
        let Some(state) = self.store.get_rendition(id, rid) else {
            return send_error(res, 404, "not found", &[]);
        };
        let send = {
            let (me, res) = (Rc::clone(self), res.clone());
            move |b: Option<Vec<Bytes>>| match b {
                Some(b) => me.ok(&res, MEDIA_TYPE, CACHE_MEDIA, b),
                None => send_error(&res, 404, "not found", &[]),
            }
        };
        match media_file(file) {
            Some(MediaFile::Init(v)) => send(canon(&v).and_then(|v| {
                state
                    .get_init(v as u32)
                    .filter(|_| v <= u64::from(u32::MAX))
                    .map(|b| vec![b])
            })),
            Some(MediaFile::Seg(m)) => send(canon(&m).and_then(|m| state.get_segment(m))),
            Some(MediaFile::Part(m, i)) => {
                let (Some(msn), Some(index)) = (canon(&m), canon(&i)) else {
                    return send_error(res, 404, "not found", &[]);
                };
                let Ok(index) = u32::try_from(index) else {
                    return send_error(res, 404, "not found", &[]);
                };
                let check = part_check(msn, index);
                match check(Some(&state)) {
                    Verdict::Gone => send_error(res, 404, "not found", &[]),
                    // "ready" or a hinted part that is not produced yet: held until it exists.
                    Verdict::Ready => send(state.get_part(msn, index).map(|b| vec![b])),
                    Verdict::Wait => self.hold(res, id, rid, check, move |s| {
                        send(s.get_part(msn, index).map(|b| vec![b]))
                    }),
                }
            }
            None => send_error(res, 404, "not found", &[]),
        }
    }

    fn handler(self: &Rc<Self>, req: Request, res: ResponseHandle) {
        let mut kind = MediaKind::Other;
        let kind_cell = Rc::new(Cell::new(kind));
        if let Some(m) = &self.metrics {
            let t0 = Instant::now();
            let done = Rc::new(Cell::new(false));
            let observe = {
                let (m, done, kc) = (Rc::clone(m), Rc::clone(&done), Rc::clone(&kind_cell));
                Rc::new(move || {
                    if done.replace(true) {
                        return;
                    }
                    m.media_request(kc.get(), t0.elapsed().as_secs_f64());
                })
            };
            let (o1, o2) = (Rc::clone(&observe), observe);
            res.on_finish(move || o1());
            res.on_close(move || o2());
            // P5 design §6: counted once per response, when headers were sent (a request dropped while held is not a response).
            let counted = Rc::new(Cell::new(false));
            let count = {
                // Weak: the callback sits in the response's own listener lists.
                let (m, r, counted) = (Rc::clone(m), res.downgrade(), counted);
                Rc::new(move || {
                    let Some(r) = r.upgrade() else {
                        return;
                    };
                    if counted.get() || !r.headers_sent() {
                        return;
                    }
                    counted.set(true);
                    m.http_response("media", r.status_code());
                })
            };
            let (c1, c2) = (Rc::clone(&count), count);
            res.on_finish(move || c1());
            res.on_close(move || c2());
        }
        let r = catch_unwind(AssertUnwindSafe(|| {
            kind = self.route(&req, &res, &kind_cell);
            kind_cell.set(kind);
        }));
        if let Err(p) = r {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".into());
            self.logger
                .error("http handler failed", &[("error", json!(msg))]);
            if !res.headers_sent() {
                send_error(&res, 500, "internal error", &[]);
            } else {
                res.destroy();
            }
        }
    }

    /// The body of Node's `handler` inside its `try`; the kind is stored in `kind` as soon as it is known.
    fn route(
        self: &Rc<Self>,
        req: &Request,
        res: &ResponseHandle,
        kind: &Rc<Cell<MediaKind>>,
    ) -> MediaKind {
        // Shield credential (design §7): checked before the method and the route.
        // Read per request (P7 design D4); the check's on/off state never changes at runtime (design D5).
        let snapshot = self.credentials.current();
        if let Some(shield) = &snapshot.shield_secrets {
            let auth = req.header("authorization");
            if !bearer_check(shield)(auth.as_deref()) {
                send_error(res, 401, "unauthorized", &[("WWW-Authenticate", "Bearer")]);
                return MediaKind::Other;
            }
        }
        if req.method != "GET" {
            send_error(res, 405, "method not allowed", &[("Allow", "GET")]);
            return MediaKind::Other;
        }
        let base = url::Url::parse("http://engine.invalid").expect("static url");
        let Ok(url) = url::Url::options().base_url(Some(&base)).parse(&req.url) else {
            send_error(res, 400, "bad request", &[]);
            return MediaKind::Other;
        };
        let Some((id, rend, file)) = match_path(url.path()) else {
            send_error(res, 404, "not found", &[]);
            return MediaKind::Other;
        };
        let rid = rend.unwrap_or("0");
        if file == "master.m3u8" {
            if rend.is_some() {
                send_error(res, 404, "not found", &[]);
                return MediaKind::Other;
            }
            kind.set(MediaKind::Playlist);
            self.handle_master(res, id);
            return MediaKind::Playlist;
        }
        let params: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if file == "llhls.m3u8" {
            let k = if params.iter().any(|(k, _)| k == "_HLS_msn") {
                MediaKind::BlockingPlaylist
            } else {
                MediaKind::Playlist
            };
            kind.set(k);
            self.handle_playlist(res, id, rid, &params);
            return k;
        }
        let mut k = MediaKind::Other;
        if media_file(file).is_some() {
            k = MediaKind::Media;
            kind.set(k);
        }
        self.handle_media(res, id, rid, file);
        k
    }
}

/// A TLS handshake in progress: its task and its timeout timer (empty once the timer fired).
type Handshake = (AbortHandle, Rc<Cell<Option<evloop::TimerId>>>);

struct ListenerHandle {
    stop: oneshot::Sender<()>,
    stopped: oneshot::Receiver<()>,
}

struct Inner {
    config: Rc<Config>,
    logger: Logger,
    waiters: Rc<Waiters>,
    h1: Rc<H1Server>,
    tls: RefCell<Option<SecureContext>>,
    https: bool,
    listener: RefCell<Option<ListenerHandle>>,
    listening: Cell<bool>,
    /// TLS handshakes in progress (raw sockets the HTTP server does not track yet): abort handle and timeout timer by id.
    handshakes: RefCell<BTreeMap<u64, Handshake>>,
    next_handshake: Cell<u64>,
    handshakes_changed: Notify,
}

#[derive(Clone)]
pub struct HttpServer {
    inner: Rc<Inner>,
}

/// `http.createServer` / `https.createServer` with the engine's handler. Errors: `http.tls` is configured but no TLS
/// material was given, or the material is unusable.
pub fn create_http_server(opts: HttpServerOptions) -> Result<HttpServer, String> {
    let config = opts.config;
    let hold_timeout_ms = config
        .hls
        .hold_timeout_ms
        .unwrap_or(3 * config.hls.max_segment_duration_sec * 1000);
    let waiters = Waiters::new(&opts.store, hold_timeout_ms);
    let part_target_sec = config.hls.part_target_ms as f64 / 1000.0;
    let advance_part_limit = if part_target_sec < 1.0 {
        3.0 / part_target_sec
    } else {
        3.0
    };
    let credentials = opts
        .credentials
        .unwrap_or_else(|| Rc::new(Credentials::from_config(&config)));
    let ctx = Rc::new(Ctx {
        logger: opts.logger.clone(),
        store: opts.store,
        waiters: Rc::clone(&waiters),
        credentials,
        metrics: opts.metrics,
        advance_part_limit,
    });
    let handler: super::h1::Handler = Rc::new(move |req, res| ctx.handler(req, res));
    let https = config.http.tls.is_some();
    let tls = if https {
        let Some(m) = &opts.tls else {
            return Err("http.tls is configured but no TLS material was given".into());
        };
        Some(http_secure_context(m)?)
    } else {
        None
    };
    Ok(HttpServer {
        inner: Rc::new(Inner {
            config,
            logger: opts.logger,
            waiters,
            h1: H1Server::new(handler, opts.h1.unwrap_or_default()),
            tls: RefCell::new(tls),
            https,
            listener: RefCell::new(None),
            listening: Cell::new(false),
            handshakes: RefCell::new(BTreeMap::new()),
            next_handshake: Cell::new(0),
            handshakes_changed: Notify::new(),
        }),
    })
}

/// The `https` server's secure context: `create_secure_context` plus Node's default ALPN `http/1.1`.
pub(crate) fn http_secure_context(m: &TlsMaterial) -> Result<SecureContext, String> {
    let ctx = create_secure_context(m)?;
    let mut cfg = (*ctx).clone();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

impl Inner {
    fn accept(self: &Rc<Self>, raw: TcpStream) {
        let _ = raw.set_nodelay(true);
        if !self.https {
            self.h1.serve(raw);
            return;
        }
        let Some(ctx) = self.tls.borrow().clone() else {
            return;
        };
        let id = self.next_handshake.get();
        self.next_handshake.set(id + 1);
        let acceptor = TlsAcceptor::from(ctx);
        let timer: Rc<Cell<Option<evloop::TimerId>>> = Rc::new(Cell::new(None));
        let (me, timer_task) = (Rc::clone(self), Rc::clone(&timer));
        let task = crate::task::spawn(async move {
            let res = acceptor.accept(raw).await;
            evloop::run_callback(|| {
                if let Some(t) = timer_task.take() {
                    evloop::clear_timeout(t);
                }
                me.end_handshake(id);
                // Failed handshakes (scanners, timeouts, bad clients) are not engine errors; the socket is dropped.
                if let Ok(tls) = res {
                    me.h1.serve(tls);
                }
            });
        });
        self.handshakes
            .borrow_mut()
            .insert(id, (task.abort_handle(), Rc::clone(&timer)));
        let w = Rc::downgrade(self);
        let timer_cb = Rc::clone(&timer);
        // `handshakeTimeout: config.rtmp.idleTimeoutMs`
        timer.set(Some(evloop::set_timeout_oneshot(
            self.config.rtmp.idle_timeout_ms as f64,
            move || {
                timer_cb.set(None);
                if let Some(i) = w.upgrade() {
                    i.abort_handshake(id);
                }
            },
        )));
    }

    fn end_handshake(&self, id: u64) {
        self.handshakes.borrow_mut().remove(&id);
        self.handshakes_changed.notify_waiters();
    }

    fn abort_handshake(&self, id: u64) {
        let h = self.handshakes.borrow_mut().remove(&id);
        if let Some((h, timer)) = h {
            // The timeout timer goes with the handshake (when it fired itself the cell is empty already).
            if let Some(t) = timer.take() {
                evloop::clear_timeout(t);
            }
            h.abort();
        }
        self.handshakes_changed.notify_waiters();
    }

    fn spawn_listener(self: &Rc<Self>, listener: TcpListener) {
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (stopped_tx, stopped_rx) = oneshot::channel::<()>();
        let me = Rc::clone(self);
        crate::task::spawn(async move {
            let mut error_log = crate::listen::AcceptErrorLog::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    r = listener.accept() => match r {
                        Ok((stream, _)) => evloop::run_callback(|| me.accept(stream)),
                        Err(e) => {
                            // Post-listen errors are logged (rate limited) instead of crashing the process.
                            if let Some(count) = error_log.record(std::time::Instant::now()) {
                                let code = crate::netsock::io_error_code(&e).unwrap_or_else(|| e.to_string());
                                me.logger.error("http server error", &[("error", json!(format!("accept {code}"))), ("count", json!(count))]);
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    },
                }
            }
            drop(listener);
            let _ = stopped_tx.send(());
        });
        *self.listener.borrow_mut() = Some(ListenerHandle {
            stop: stop_tx,
            stopped: stopped_rx,
        });
    }
}

impl HttpCloseTarget for Inner {
    fn listening(&self) -> bool {
        self.listening.get()
    }
    fn close_idle_connections(&self) {
        self.h1.close_idle_connections();
    }
    fn close_all_connections(&self) {
        self.h1.close_all_connections();
    }
    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        self.listening.set(false);
        let handle = self.listener.borrow_mut().take();
        let stopped = handle.map(|h| {
            let _ = h.stop.send(());
            h.stopped
        });
        Box::pin(async move {
            if let Some(s) = stopped {
                let _ = s.await;
            }
            loop {
                let changed = self.handshakes_changed.notified();
                if self.handshakes.borrow().is_empty() {
                    break;
                }
                changed.await;
            }
            self.h1.wait_no_connections().await;
        })
    }
}

impl HttpServer {
    /// Binds `config.http.host:port`; resolves with the bound port (error: the bind error, e.g. EADDRINUSE).
    pub async fn listen(&self) -> io::Result<Listening> {
        let cfg = &self.inner.config;
        let l = crate::listen::bind_listener(cfg.http.host.as_str(), cfg.http.port).await?;
        let port = l.local_addr()?.port();
        self.inner.listening.set(true);
        self.inner.spawn_listener(l);
        Ok(Listening {
            host: cfg.http.host.clone(),
            port,
        })
    }

    /// Stops accepting, closes idle connections, destroys the rest after the grace (`closeHttpServer`); also releases the held requests.
    pub async fn close(&self) {
        self.inner.waiters.close();
        let target: Rc<dyn HttpCloseTarget> = self.inner.clone();
        let inner = Rc::clone(&self.inner);
        // `rawSockets`: sockets still in the TLS handshake are not reached by `closeAllConnections()`.
        let on_grace: Rc<dyn Fn()> = Rc::new(move || {
            let ids: Vec<u64> = inner.handshakes.borrow().keys().copied().collect();
            for id in ids {
                inner.abort_handshake(id);
            }
        });
        close_http_server(target, None, Some(on_grace)).await;
    }

    /// Number of requests currently held.
    pub fn held_requests(&self) -> usize {
        self.inner.waiters.size()
    }

    /// Replaces the certificate and key presented by later TLS handshakes; open connections keep theirs (P7 design D8).
    /// Error for a cleartext server.
    pub fn set_tls(&self, material: &TlsMaterial) -> Result<(), String> {
        if self.inner.config.http.tls.is_none() {
            return Err("http.tls is not configured".into());
        }
        *self.inner.tls.borrow_mut() = Some(http_secure_context(material)?);
        Ok(())
    }

    /// Open HTTP connections (not counting TLS handshakes in progress).
    pub fn connection_count(&self) -> usize {
        self.inner.h1.connection_count()
    }
}
