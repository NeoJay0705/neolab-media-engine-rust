//! Port of `node:src/rtmp/server.ts`: the RTMP and RTMPS listeners, the connection registry and the limits.
//!
//! Not in M1 (M2): the PROXY protocol (`proxy.ts`, `readProxyHeader`, `wrapRaw`); `rtmp.proxyProtocol` / `rtmps.proxyProtocol`
//! true is rejected at start by `config::load_config_for_start`. The place where Node reads the header is marked `// M2:`.
//!
//! Ownership: the server state is `Rc<Inner>`; everything that outlives a call (connection dependencies, accept tasks,
//! timers) holds a `Weak` or a clone, and the cycles through the connection set end when the connections close.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio_rustls::TlsAcceptor;

pub use super::connection::AdmissionResult;
use super::connection::{AdmissionCallback, ConnectionDeps, RtmpConnection};
use super::lifecycle::NoopObserver;
pub use super::lifecycle::{LifecycleObserver, Snapshot};
pub use super::sink::{CloseReason, IngestInfo, MediaSink, SinkControl, SinkFactory};
use crate::config::Config;
use crate::evloop::{self, TimerId};
use crate::log::Logger;
use crate::netsock::{self, Socket};
use crate::reload::credentials::Credentials;
use crate::tls::TlsMaterial;
use crate::transcode::capacity::TranscodeCapacity;

/// `tls.SecureContext`: what every later RTMPS handshake uses.
pub type SecureContext = Arc<rustls::ServerConfig>;

/// `tls.createSecureContext({ cert, key })` for validated material (`tls::load_tls_material`).
#[allow(deprecated)] // the ring provider has no post-quantum groups; TLS 1.2/1.3 with classical groups is what Node serves here
pub fn create_secure_context(material: &TlsMaterial) -> Result<SecureContext, String> {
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
    netsock::io_error_code(e).unwrap_or_else(|| e.to_string())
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

    fn start_connection(self: &Rc<Self>, socket: Rc<Socket>, remote_address: &str) {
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
        self.connections.borrow_mut().push(conn);
        // After a PROXY header the raw socket was paused; a no-op for a socket that is already flowing.
        socket.resume();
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

    /// Both listeners: the TCP limit, accounting, (M2: the PROXY header,) and for RTMPS the TLS handshake (design §3.1).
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
        // M2: with `proxyProtocol` the PROXY header is read here (`readProxyHeader`) and `rest` / the source address of
        // the header replace `remote`; until then the option is rejected at start.
        if !secure {
            let id = self.add_raw(Rc::new(|| {}));
            let sock = Socket::new(Box::new(raw));
            let s = Rc::clone(&sock);
            self.set_raw_destroy(id, Rc::new(move || s.destroy()));
            let w = Rc::downgrade(self);
            sock.once_close(move || {
                if let Some(i) = w.upgrade() {
                    i.free_raw(id);
                }
            });
            self.start_connection(sock, &remote);
            return;
        }
        let ctx = self.secure_context.borrow().clone();
        match ctx {
            // Node: `raw.destroy()` (no slot was taken yet in the model: the socket is dropped)
            None => drop(raw),
            Some(ctx) => self.start_tls(raw, remote, ctx),
        }
    }

    /// RTMPS (design D6): server-side TLS over the raw socket, then the connection takes over.
    fn start_tls(self: &Rc<Self>, raw: TcpStream, remote: String, ctx: SecureContext) {
        let id = self.add_raw(Rc::new(|| {}));
        let acceptor = TlsAcceptor::from(ctx);
        let timer: Rc<Cell<Option<TimerId>>> = Rc::new(Cell::new(None));
        let me = Rc::clone(self);
        let (timer_task, remote_task) = (Rc::clone(&timer), remote.clone());
        let task = tokio::task::spawn_local(async move {
            let res = acceptor.accept(raw).await;
            evloop::run_callback(|| {
                if let Some(t) = timer_task.take() {
                    evloop::clear_timeout(t);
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
                        me.start_connection(sock, &remote_task);
                    }
                    Err(e) => {
                        me.logger.debug(
                            "tls handshake failed",
                            &[
                                ("remoteAddress", json!(remote_task)),
                                ("detail", json!(tls_error_code(&e))),
                            ],
                        );
                        let w = Rc::downgrade(&me);
                        evloop::set_immediate(move || {
                            if let Some(i) = w.upgrade() {
                                i.free_raw(id);
                            }
                        });
                    }
                }
            });
        });
        let abort = task.abort_handle();
        // Destroys the handshake and its raw socket; the slot is freed in the next immediate phase (Node: raw `close`).
        let destroy_handshake: Rc<dyn Fn()> = {
            let w = Rc::downgrade(self);
            let timer = Rc::clone(&timer);
            Rc::new(move || {
                // The handshake timeout goes with the handshake (it is empty already when the timer fired itself).
                if let Some(t) = timer.take() {
                    evloop::clear_timeout(t);
                }
                abort.abort();
                let w = w.clone();
                evloop::set_immediate(move || {
                    if let Some(i) = w.upgrade() {
                        i.free_raw(id);
                    }
                });
            })
        };
        self.set_raw_destroy(id, Rc::clone(&destroy_handshake));
        // setTimeout(() => fail("handshake_timeout"), rtmp.idleTimeoutMs)
        let (w, remote_timer) = (Rc::downgrade(self), remote);
        let timer_cb = Rc::clone(&timer);
        timer.set(Some(evloop::set_timeout_oneshot(
            self.config.rtmp.idle_timeout_ms as f64,
            move || {
                timer_cb.set(None);
                if let Some(i) = w.upgrade() {
                    i.logger.debug(
                        "tls handshake failed",
                        &[
                            ("remoteAddress", json!(remote_timer)),
                            ("detail", json!("handshake_timeout")),
                        ],
                    );
                }
                destroy_handshake();
            },
        )));
    }

    fn spawn_listener(self: &Rc<Self>, listener: TcpListener, secure: bool) {
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (stopped_tx, stopped_rx) = oneshot::channel::<()>();
        let me = Rc::clone(self);
        let label = if secure { "rtmps" } else { "rtmp" };
        tokio::task::spawn_local(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    r = listener.accept() => match r {
                        Ok((stream, addr)) => evloop::run_callback(|| me.accept(stream, addr, secure)),
                        Err(e) => {
                            // Post-listen errors are logged instead of crashing the process.
                            let code = netsock::io_error_code(&e).unwrap_or_else(|| e.to_string());
                            me.logger.error(&format!("{label} server error"), &[("error", json!(format!("accept {code}")))]);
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
        let l = TcpListener::bind((cfg.rtmp.host.as_str(), cfg.rtmp.port))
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
        let l = TcpListener::bind((rtmps.host.as_str(), rtmps.port))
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
        // Sockets still in the TLS handshake have no connection object yet; the rest are already destroyed.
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
