//! Port of `node:src/rtmp/server.ts`: the RTMP and RTMPS listeners, the connection registry and the limits.
//!
//! The PROXY protocol (`readProxyHeader`, `wrapRaw`) is read per listener flag (`rtmp.proxyProtocol` / `rtmps.proxyProtocol`)
//! straight from the TCP stream; RTMPS runs TLS over `prefixed::PrefixedStream` (the bytes read behind the header, then the socket).
//!
//! Ownership: the server state is `Rc<Inner>`; everything that outlives a call (connection dependencies, accept tasks,
//! timers) holds a `Weak` or a clone, and the cycles through the connection set end when the connections close.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use bytes::Bytes;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio_rustls::TlsAcceptor;

pub use super::connection::AdmissionResult;
use super::connection::{AdmissionCallback, ConnectionDeps, RtmpConnection};
use super::lifecycle::NoopObserver;
pub use super::lifecycle::{LifecycleObserver, Snapshot};
use super::prefixed::PrefixedStream;
use super::proxy::{ProxyParser, ProxyResult};
pub use super::sink::{CloseReason, IngestInfo, MediaSink, SinkControl, SinkFactory};
use crate::config::Config;
use crate::evloop::{self, TimerId};
use crate::log::{Clock, Logger, MonoClock, mono_clock, system_clock};
use crate::netsock::{self, Socket};
use crate::reload::credentials::Credentials;
use crate::tls::TlsMaterial;
use crate::transcode::capacity::TranscodeCapacity;

/// `tls.SecureContext`: what every later RTMPS handshake uses.
pub type SecureContext = Arc<rustls::ServerConfig>;

/// `tls.createSecureContext({ cert, key })` for validated material (`tls::load_tls_material`).
#[allow(deprecated)] // the ring provider has no post-quantum groups; TLS 1.2/1.3 with classical groups is what Node serves here
pub fn create_secure_context(material: &TlsMaterial) -> Result<SecureContext, String> {
    // OpenSSL reads `cert` as PEM only; `load_tls_material` also accepts a DER certificate (R2-01).
    if CertificateDer::pem_slice_iter(&material.cert)
        .filter_map(Result::ok)
        .next()
        .is_none()
    {
        return Err("error:0480006C:PEM routines::no start line".into());
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(material.chain.clone(), material.private_key.clone_key())
        .map_err(|e| e.to_string())?;
    Ok(Arc::new(cfg))
}

pub struct RtmpServerOptions {
    pub config: Rc<Config>,
    pub node_id: String,
    pub boot_id: String,
    pub logger: Logger,
    pub sink_factory: SinkFactory,
    /// Lifecycle notifications; default: no-op.
    pub observer: Option<Rc<dyn LifecycleObserver>>,
    /// With `config.rtmps`: certificate and key of the RTMPS listener (design §8).
    pub tls: Option<TlsMaterial>,
    /// Current secrets (P7 design D4); default: built from `config`.
    pub credentials: Option<Rc<Credentials>>,
    /// Called with the length of every socket `data` event (P4 design §3); absent: not counted.
    pub on_ingest_bytes: Option<Rc<dyn Fn(usize)>>,
    /// Called for every TCP connection closed at accept because of `rtmp.maxConnections`.
    pub on_tcp_rejected: Option<Rc<dyn Fn()>>,
    /// Called when an admission outcome is applied; the seconds are the hook call duration (`None` for pre-hook rejections).
    pub on_admission: Option<AdmissionCallback>,
    /// P9 D20 T1: the node's transcoding capacity; absent: a hook ladder with entries is rejected with `transcode_capacity`.
    pub transcode_capacity: Option<Rc<TranscodeCapacity>>,
    /// Wall clock for `startedAt` / `lastMediaAt`; default: the system clock.
    pub now: Option<Clock>,
    /// Monotonic clock for connection durations (R1.7); default: [`mono_clock`].
    pub mono: Option<MonoClock>,
}

impl RtmpServerOptions {
    /// The required options; the optional ones are absent.
    pub fn new(
        config: Rc<Config>,
        node_id: impl Into<String>,
        boot_id: impl Into<String>,
        logger: Logger,
        sink_factory: SinkFactory,
    ) -> RtmpServerOptions {
        RtmpServerOptions {
            config,
            node_id: node_id.into(),
            boot_id: boot_id.into(),
            logger,
            sink_factory,
            observer: None,
            tls: None,
            credentials: None,
            on_ingest_bytes: None,
            on_tcp_rejected: None,
            on_admission: None,
            transcode_capacity: None,
            now: None,
            mono: None,
        }
    }
}

/// The ports `listen()` bound; `tls_port` is set only with RTMPS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listening {
    pub port: u16,
    pub tls_port: Option<u16>,
}

struct ListenerHandle {
    stop: oneshot::Sender<()>,
    stopped: oneshot::Receiver<()>,
}

struct Inner {
    config: Rc<Config>,
    node_id: String,
    boot_id: String,
    logger: Logger,
    sink_factory: SinkFactory,
    observer: Rc<dyn LifecycleObserver>,
    credentials: Rc<Credentials>,
    on_ingest_bytes: Option<Rc<dyn Fn(usize)>>,
    on_tcp_rejected: Option<Rc<dyn Fn()>>,
    on_admission: Option<AdmissionCallback>,
    transcode_capacity: Option<Rc<TranscodeCapacity>>,
    now: Clock,
    mono: MonoClock,
    /// Every RtmpConnection, for teardown.
    connections: RefCell<Vec<Rc<RtmpConnection>>>,
    /// Connections with a connectionId that are not logically closed (insertion order, as a JS `Map`).
    registry: RefCell<Vec<(String, Rc<RtmpConnection>)>>,
    /// Every accepted raw TCP socket of both listeners until it closes: the open-socket count (R3.7) and the teardown list.
    /// The value destroys the socket (or the handshake that owns it).
    raw_sockets: RefCell<BTreeMap<u64, Rc<dyn Fn()>>>,
    next_raw: Cell<u64>,
    raw_changed: Notify,
    draining: Cell<bool>,
    hooks_in_flight: Cell<u64>,
    /// Read when each TLS handshake starts (P7 design D8).
    secure_context: RefCell<Option<SecureContext>>,
    listeners: RefCell<Vec<ListenerHandle>>,
}

#[derive(Clone)]
pub struct RtmpServer {
    inner: Rc<Inner>,
}

/// `errCode(e)` of a failed TLS handshake: the Node `code`, else the message. A peer that closes during the handshake is
/// `socket_closed` (the `end`/`close` handler of Node).
fn tls_error_code(e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        return "socket_closed".to_string();
    }
    io_code_or_message(e)
}

/// `errCode(e)` of a failed read: the Node `code`, else the message.
fn io_code_or_message(e: &io::Error) -> String {
    netsock::io_error_code(e).unwrap_or_else(|| e.to_string())
}

/// Node's socket read size: one read of the PROXY header takes at most this many bytes.
const READ_SIZE: usize = 64 * 1024;

/// A socket in the PROXY header read or the TLS handshake: its timeout and whether the phase has ended (header done,
/// rejected, timed out, handshake done, or destroyed by `close()`).
#[derive(Default)]
struct Phase {
    timer: Cell<Option<TimerId>>,
    done: Cell<bool>,
}

impl Phase {
    /// Ends the phase and clears its timer. False when the phase had ended already.
    fn finish(&self) -> bool {
        if self.done.replace(true) {
            return false;
        }
        if let Some(t) = self.timer.take() {
            evloop::clear_timeout(t);
        }
        true
    }
}

/// `createRtmpServer`. Errors: `rtmps` is configured but no TLS material was given.
pub fn create_rtmp_server(opts: RtmpServerOptions) -> Result<RtmpServer, String> {
    let rtmps = opts.config.rtmps.as_ref();
    let secure_context = match (rtmps, &opts.tls) {
        (Some(_), None) => return Err("rtmps is configured but no TLS material was given".into()),
        (Some(_), Some(m)) => Some(create_secure_context(m)?),
        (None, _) => None,
    };
    let credentials = opts
        .credentials
        .unwrap_or_else(|| Rc::new(Credentials::from_config(&opts.config)));
    let observer = opts
        .observer
        .unwrap_or_else(|| Rc::new(NoopObserver) as Rc<dyn LifecycleObserver>);
    Ok(RtmpServer {
        inner: Rc::new(Inner {
            config: opts.config,
            node_id: opts.node_id,
            boot_id: opts.boot_id,
            logger: opts.logger,
            sink_factory: opts.sink_factory,
            observer,
            credentials,
            on_ingest_bytes: opts.on_ingest_bytes,
            on_tcp_rejected: opts.on_tcp_rejected,
            on_admission: opts.on_admission,
            transcode_capacity: opts.transcode_capacity,
            now: opts.now.unwrap_or_else(system_clock),
            mono: opts.mono.unwrap_or_else(mono_clock),
            connections: RefCell::new(Vec::new()),
            registry: RefCell::new(Vec::new()),
            raw_sockets: RefCell::new(BTreeMap::new()),
            next_raw: Cell::new(0),
            raw_changed: Notify::new(),
            draining: Cell::new(false),
            hooks_in_flight: Cell::new(0),
            secure_context: RefCell::new(secure_context),
            listeners: RefCell::new(Vec::new()),
        }),
    })
}

impl Inner {
    fn is_full(&self) -> bool {
        self.config
            .rtmp
            .max_streams
            .is_some_and(|m| self.registry.borrow().len() as u64 >= m)
    }

    /// `initial`: bytes read behind a PROXY header, ingested after the socket was resumed (plain RTMP only).
    fn start_connection(self: &Rc<Self>, socket: Rc<Socket>, remote_address: &str, initial: Bytes) {
        let w: Weak<Inner> = Rc::downgrade(self);
        let (w_closed, w_full, w_drain, w_acq, w_rel, w_reg, w_unreg) = (
            w.clone(),
            w.clone(),
            w.clone(),
            w.clone(),
            w.clone(),
            w.clone(),
            w.clone(),
        );
        let credentials = Rc::clone(&self.credentials);
        let conn = RtmpConnection::new(
            Rc::clone(&socket),
            ConnectionDeps {
                config: Rc::clone(&self.config),
                node_id: self.node_id.clone(),
                boot_id: self.boot_id.clone(),
                logger: self.logger.clone(),
                sink_factory: Rc::clone(&self.sink_factory),
                remote_address: remote_address.to_string(),
                on_closed: Rc::new(move |c| {
                    if let Some(i) = w_closed.upgrade() {
                        i.connections.borrow_mut().retain(|x| !Rc::ptr_eq(x, c));
                    }
                }),
                observer: Rc::clone(&self.observer),
                is_draining: Rc::new(move || w_drain.upgrade().is_some_and(|i| i.draining.get())),
                is_full: Rc::new(move || w_full.upgrade().is_some_and(|i| i.is_full())),
                hook_secret: Rc::new(move || credentials.current().hook_secret.clone()),
                try_acquire_hook: Rc::new(move || {
                    let Some(i) = w_acq.upgrade() else {
                        return false;
                    };
                    if i.hooks_in_flight.get() >= i.config.hook.max_concurrent {
                        return false;
                    }
                    i.hooks_in_flight.set(i.hooks_in_flight.get() + 1);
                    true
                }),
                release_hook: Rc::new(move || {
                    if let Some(i) = w_rel.upgrade() {
                        i.hooks_in_flight.set(i.hooks_in_flight.get() - 1);
                    }
                }),
                on_admission: self.on_admission.clone(),
                transcode_capacity: self.transcode_capacity.clone(),
                now: Rc::clone(&self.now),
                mono: Rc::clone(&self.mono),
                on_ingest_bytes: self.on_ingest_bytes.clone(),
                register: Rc::new(move |c, id| {
                    if let Some(i) = w_reg.upgrade() {
                        let mut r = i.registry.borrow_mut();
                        match r.iter_mut().find(|(k, _)| k == id) {
                            Some(slot) => slot.1 = Rc::clone(c),
                            None => r.push((id.to_string(), Rc::clone(c))),
                        }
                    }
                }),
                unregister: Rc::new(move |id| {
                    if let Some(i) = w_unreg.upgrade() {
                        i.registry.borrow_mut().retain(|(k, _)| k != id);
                    }
                }),
            },
        );
        self.connections.borrow_mut().push(Rc::clone(&conn));
        // After a PROXY header the raw socket was paused; a no-op for a socket that is already flowing.
        // Resume BEFORE ingesting: if the leftover bytes start admission, the connection pauses the socket
        // synchronously and that pause must stay in force while the hook is pending.
        socket.resume();
        if !initial.is_empty() {
            conn.ingest(initial);
        }
    }

    fn add_raw(&self, destroy: Rc<dyn Fn()>) -> u64 {
        let id = self.next_raw.get();
        self.next_raw.set(id + 1);
        self.raw_sockets.borrow_mut().insert(id, destroy);
        id
    }

    fn set_raw_destroy(&self, id: u64, destroy: Rc<dyn Fn()>) {
        if let Some(slot) = self.raw_sockets.borrow_mut().get_mut(&id) {
            *slot = destroy;
        }
    }

    /// The raw socket closed: its slot is free again.
    fn free_raw(&self, id: u64) {
        self.raw_sockets.borrow_mut().remove(&id);
        self.raw_changed.notify_one();
    }

    /// Both listeners: the TCP limit, accounting, the PROXY header, and for RTMPS the TLS handshake (design §3.1).
    fn accept(self: &Rc<Self>, raw: TcpStream, addr: SocketAddr, secure: bool) {
        let remote = crate::nodenet::peer_address(&addr);
        if self.raw_sockets.borrow().len() as u64 >= self.config.rtmp.max_connections {
            drop(raw);
            if let Some(f) = &self.on_tcp_rejected {
                f();
            }
            self.logger.debug(
                "tcp rejected",
                &[
                    ("remoteAddress", json!(remote)),
                    ("detail", json!("max_connections")),
                ],
            );
            return;
        }
        let _ = raw.set_nodelay(true);
        // Counted from accept until the raw socket closes; the destroy hook is replaced as the socket moves on.
        let id = self.add_raw(Rc::new(|| {}));
        let proxy = match (&self.config.rtmps, secure) {
            (Some(r), true) => r.proxy_protocol,
            _ => self.config.rtmp.proxy_protocol,
        };
        if proxy {
            self.read_proxy_header(id, raw, remote, secure);
        } else {
            self.hand_over(id, raw, Vec::new(), remote, secure);
        }
    }

    /// The raw socket slot `id` is freed in the next immediate phase (Node: the `close` event after a destroy).
    fn free_raw_soon(self: &Rc<Self>, id: u64) {
        let w = Rc::downgrade(self);
        evloop::set_immediate(move || {
            if let Some(i) = w.upgrade() {
                i.free_raw(id);
            }
        });
    }

    /// `readProxyHeader` (design §3.3): reads the header straight from the TCP stream (not through a `Socket`, whose
    /// read-ahead could take bytes that belong to TLS or RTMP) with a timeout; hands `(address, rest)` over.
    fn read_proxy_header(self: &Rc<Self>, id: u64, raw: TcpStream, remote: String, secure: bool) {
        let phase = Rc::new(Phase::default());
        let me = Rc::clone(self);
        let (phase_task, remote_task) = (Rc::clone(&phase), remote.clone());
        let task = crate::task::spawn(async move {
            let mut raw = raw;
            let mut parser = ProxyParser::new();
            let mut buf = vec![0u8; READ_SIZE];
            let outcome: Result<(Option<String>, Vec<u8>), String> = loop {
                match raw.read(&mut buf).await {
                    Ok(0) => break Err("socket_closed".to_string()),
                    Err(e) => break Err(io_code_or_message(&e)),
                    Ok(n) => match parser.push(&buf[..n]) {
                        Err(e) => break Err(e.message),
                        Ok(ProxyResult::NotDone) => {}
                        Ok(ProxyResult::Done { address, rest }) => break Ok((address, rest)),
                    },
                }
            };
            evloop::run_callback(|| {
                if !phase_task.finish() {
                    return;
                }
                match outcome {
                    Ok((address, rest)) => {
                        me.hand_over(id, raw, rest, address.unwrap_or(remote_task), secure);
                    }
                    Err(detail) => {
                        me.logger.debug(
                            "proxy header rejected",
                            &[
                                ("remoteAddress", json!(remote_task)),
                                ("detail", json!(detail)),
                            ],
                        );
                        drop(raw);
                        me.free_raw_soon(id);
                    }
                }
            });
        });
        let abort = task.abort_handle();
        // close(): destroys the socket; Node logs from the raw `close` event (the `end` / `close` handler of the read).
        let destroy: Rc<dyn Fn()> = {
            let (w, phase, abort, remote) = (
                Rc::downgrade(self),
                Rc::clone(&phase),
                abort.clone(),
                remote.clone(),
            );
            Rc::new(move || {
                if !phase.finish() {
                    return;
                }
                abort.abort();
                let (w, remote) = (w.clone(), remote.clone());
                evloop::set_immediate(move || {
                    if let Some(i) = w.upgrade() {
                        i.logger.debug(
                            "proxy header rejected",
                            &[
                                ("remoteAddress", json!(remote)),
                                ("detail", json!("socket_closed")),
                            ],
                        );
                        i.free_raw(id);
                    }
                });
            })
        };
        self.set_raw_destroy(id, destroy);
        // setTimeout(() => reject("timeout"), rtmp.idleTimeoutMs)
        let (w, phase_timer) = (Rc::downgrade(self), Rc::clone(&phase));
        phase.timer.set(Some(evloop::set_timeout_oneshot(
            self.config.rtmp.idle_timeout_ms as f64,
            move || {
                phase_timer.timer.set(None);
                if !phase_timer.finish() {
                    return;
                }
                abort.abort();
                if let Some(i) = w.upgrade() {
                    i.logger.debug(
                        "proxy header rejected",
                        &[
                            ("remoteAddress", json!(remote)),
                            ("detail", json!("timeout")),
                        ],
                    );
                    i.free_raw_soon(id);
                }
            },
        )));
    }

    /// The socket is past the PROXY header (or has none): `rest` are the bytes read behind the header, `address` the
    /// `remoteAddress`. Plain RTMP starts the connection on the socket; RTMPS runs TLS over the prefixed stream.
    fn hand_over(
        self: &Rc<Self>,
        id: u64,
        raw: TcpStream,
        rest: Vec<u8>,
        address: String,
        secure: bool,
    ) {
        if !secure {
            let sock = Socket::new(Box::new(raw));
            let s = Rc::clone(&sock);
            self.set_raw_destroy(id, Rc::new(move || s.destroy()));
            let w = Rc::downgrade(self);
            sock.once_close(move || {
                if let Some(i) = w.upgrade() {
                    i.free_raw(id);
                }
            });
            self.start_connection(sock, &address, Bytes::from(rest));
            return;
        }
        // Read when each handshake starts, after the PROXY header (P7 design D8).
        let ctx = self.secure_context.borrow().clone();
        match ctx {
            // Node: `raw.destroy()`
            None => {
                drop(raw);
                self.free_raw_soon(id);
            }
            Some(ctx) => self.start_tls(id, PrefixedStream::new(rest, raw), address, ctx),
        }
    }

    /// RTMPS (design D6): server-side TLS over the (prefixed) raw socket, then the connection takes over.
    fn start_tls(
        self: &Rc<Self>,
        id: u64,
        stream: PrefixedStream<TcpStream>,
        remote: String,
        ctx: SecureContext,
    ) {
        let acceptor = TlsAcceptor::from(ctx);
        let phase = Rc::new(Phase::default());
        let me = Rc::clone(self);
        let (phase_task, remote_task) = (Rc::clone(&phase), remote.clone());
        let task = crate::task::spawn(async move {
            let res = acceptor.accept(stream).await;
            evloop::run_callback(|| {
                if !phase_task.finish() {
                    return;
                }
                match res {
                    Ok(tls) => {
                        let sock = Socket::new(Box::new(tls));
                        let s = Rc::clone(&sock);
                        me.set_raw_destroy(id, Rc::new(move || s.destroy()));
                        let w = Rc::downgrade(&me);
                        sock.once_close(move || {
                            if let Some(i) = w.upgrade() {
                                i.free_raw(id);
                            }
                        });
                        me.start_connection(sock, &remote_task, Bytes::new());
                    }
                    Err(e) => {
                        me.logger.debug(
                            "tls handshake failed",
                            &[
                                ("remoteAddress", json!(remote_task)),
                                ("detail", json!(tls_error_code(&e))),
                            ],
                        );
                        me.free_raw_soon(id);
                    }
                }
            });
        });
        let abort = task.abort_handle();
        // close(): destroys the handshake and its raw socket. Node logs from the `close` of the TLS socket, which the
        // `close` of the raw socket destroys (the `end` / `close` handler of the handshake).
        let destroy: Rc<dyn Fn()> = {
            let (w, phase, abort, remote) = (
                Rc::downgrade(self),
                Rc::clone(&phase),
                abort.clone(),
                remote.clone(),
            );
            Rc::new(move || {
                if !phase.finish() {
                    return;
                }
                abort.abort();
                let (w, remote) = (w.clone(), remote.clone());
                evloop::set_immediate(move || {
                    if let Some(i) = w.upgrade() {
                        i.logger.debug(
                            "tls handshake failed",
                            &[
                                ("remoteAddress", json!(remote)),
                                ("detail", json!("socket_closed")),
                            ],
                        );
                        i.free_raw(id);
                    }
                });
            })
        };
        self.set_raw_destroy(id, destroy);
        // setTimeout(() => fail("handshake_timeout"), rtmp.idleTimeoutMs)
        let (w, phase_timer) = (Rc::downgrade(self), Rc::clone(&phase));
        phase.timer.set(Some(evloop::set_timeout_oneshot(
            self.config.rtmp.idle_timeout_ms as f64,
            move || {
                phase_timer.timer.set(None);
                if !phase_timer.finish() {
                    return;
                }
                abort.abort();
                if let Some(i) = w.upgrade() {
                    i.logger.debug(
                        "tls handshake failed",
                        &[
                            ("remoteAddress", json!(remote)),
                            ("detail", json!("handshake_timeout")),
                        ],
                    );
                    i.free_raw_soon(id);
                }
            },
        )));
    }

    fn spawn_listener(self: &Rc<Self>, listener: TcpListener, secure: bool) {
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (stopped_tx, stopped_rx) = oneshot::channel::<()>();
        let me = Rc::clone(self);
        let label = if secure { "rtmps" } else { "rtmp" };
        crate::task::spawn(async move {
            let mut error_log = crate::listen::AcceptErrorLog::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    r = listener.accept() => match r {
                        Ok((stream, addr)) => evloop::run_callback(|| me.accept(stream, addr, secure)),
                        Err(e) => {
                            // Post-listen errors are logged (rate limited) instead of crashing the process.
                            if let Some(count) = error_log.record(std::time::Instant::now()) {
                                let code = netsock::io_error_code(&e).unwrap_or_else(|| e.to_string());
                                me.logger.error(&format!("{label} server error"), &[("error", json!(format!("accept {code}"))), ("count", json!(count))]);
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    },
                }
            }
            drop(listener);
            let _ = stopped_tx.send(());
        });
        self.listeners.borrow_mut().push(ListenerHandle {
            stop: stop_tx,
            stopped: stopped_rx,
        });
    }
}

impl RtmpServer {
    /// Connections that have a connectionId and are not logically closed.
    pub fn list(&self) -> Vec<Snapshot> {
        let conns: Vec<_> = self
            .inner
            .registry
            .borrow()
            .iter()
            .map(|(_, c)| Rc::clone(c))
            .collect();
        conns
            .iter()
            .map(|c| c.snapshot().expect("a registered connection has an id"))
            .collect()
    }

    pub fn get(&self, connection_id: &str) -> Option<Snapshot> {
        let c = self
            .inner
            .registry
            .borrow()
            .iter()
            .find(|(k, _)| k == connection_id)
            .map(|(_, c)| Rc::clone(c))?;
        c.snapshot()
    }

    /// Closes the connection with `terminated` (any state). False when not registered.
    pub fn terminate(&self, connection_id: &str) -> bool {
        let c = self
            .inner
            .registry
            .borrow()
            .iter()
            .find(|(k, _)| k == connection_id)
            .map(|(_, c)| Rc::clone(c));
        match c {
            None => false,
            Some(c) => {
                c.terminate();
                true
            }
        }
    }

    /// Closes every registered connection with `shutdown` (drain wait expired). The listener stays open.
    pub fn shutdown_connections(&self) {
        let all: Vec<_> = self
            .inner
            .registry
            .borrow()
            .iter()
            .map(|(_, c)| Rc::clone(c))
            .collect();
        for c in all {
            c.shutdown();
        }
    }

    /// While on, new publishes are rejected before any hook call.
    pub fn set_draining(&self, on: bool) {
        self.inner.draining.set(on);
    }

    pub fn connection_count(&self) -> usize {
        self.inner.registry.borrow().len()
    }

    /// True when the stream count is at `rtmp.maxStreams` (readiness `full`).
    pub fn is_full(&self) -> bool {
        self.inner.is_full()
    }

    /// `rtmp.maxStreams`; `None` when unlimited.
    pub fn max_streams(&self) -> Option<u64> {
        self.inner.config.rtmp.max_streams
    }

    /// Replaces the secure context used for every later RTMPS handshake; open TLS sockets keep theirs (P7 design D8).
    pub fn set_secure_context(&self, ctx: SecureContext) {
        *self.inner.secure_context.borrow_mut() = Some(ctx);
    }

    /// Binds plain RTMP and, with `config.rtmps`, RTMPS.
    pub async fn listen(&self) -> io::Result<Listening> {
        self.listen_labeled().await.map_err(|(_, e)| e)
    }

    /// `listen()` whose error says which listener failed (`true`: the RTMPS one), so that the caller can name its host and
    /// port in the Node error text (`node:src/rtmp/server.ts:241-279`, one `listenOn` per listener).
    pub async fn listen_labeled(&self) -> Result<Listening, (bool, io::Error)> {
        let cfg = &self.inner.config;
        let l = crate::listen::bind_listener(cfg.rtmp.host.as_str(), cfg.rtmp.port)
            .await
            .map_err(|e| (false, e))?;
        let port = l.local_addr().map_err(|e| (false, e))?.port();
        self.inner.spawn_listener(l, false);
        let Some(rtmps) = &cfg.rtmps else {
            return Ok(Listening {
                port,
                tls_port: None,
            });
        };
        let l = crate::listen::bind_listener(rtmps.host.as_str(), rtmps.port)
            .await
            .map_err(|e| (true, e))?;
        let tls_port = l.local_addr().map_err(|e| (true, e))?.port();
        self.inner.spawn_listener(l, true);
        Ok(Listening {
            port,
            tls_port: Some(tls_port),
        })
    }

    /// Server shutdown: all connections close with reason `shutdown`; resolves when every socket is closed.
    pub async fn close(&self) {
        let handles: Vec<ListenerHandle> = self.inner.listeners.borrow_mut().drain(..).collect();
        let mut stopped = Vec::new();
        for h in handles {
            let _ = h.stop.send(());
            stopped.push(h.stopped);
        }
        for s in stopped {
            let _ = s.await;
        }
        let conns: Vec<_> = self.inner.connections.borrow().clone();
        for c in conns {
            c.shutdown();
        }
        // Sockets still in the PROXY header read or the TLS handshake have no connection object yet (their destroy hook logs
        // `proxy header rejected` / `tls handshake failed` with `socket_closed`, as Node does); the rest are already destroyed.
        let raws: Vec<_> = self.inner.raw_sockets.borrow().values().cloned().collect();
        for destroy in raws {
            destroy();
        }
        loop {
            if self.inner.raw_sockets.borrow().is_empty() {
                break;
            }
            self.inner.raw_changed.notified().await;
        }
    }
}
