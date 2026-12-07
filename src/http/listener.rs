//! A cleartext HTTP listener over `h1::H1Server` (Node: `http.createServer(handler)`, `server.listen`,
//! `closeHttpServer`), for the metrics and control servers. No Node source file corresponds to it.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;

use super::close::{HttpCloseTarget, close_http_server};
use super::h1::{H1Options, H1Server, Handler};
use crate::evloop;
use crate::log::Logger;

struct ListenerHandle {
    stop: oneshot::Sender<()>,
    stopped: oneshot::Receiver<()>,
}

struct Inner {
    h1: Rc<H1Server>,
    logger: Logger,
    /// The message of the `error` event after listening (`"<name> server error"`).
    error_message: &'static str,
    listener: RefCell<Option<ListenerHandle>>,
    listening: Cell<bool>,
}

/// An `http.Server` listening on one address.
#[derive(Clone)]
pub struct PlainHttpServer {
    inner: Rc<Inner>,
}

/// `new URL(req.url, "http://engine.invalid").pathname`; `None` when the URL does not parse.
pub fn pathname_of(url: &str) -> Option<String> {
    let base = url::Url::parse("http://engine.invalid").expect("static url");
    url::Url::options()
        .base_url(Some(&base))
        .parse(url)
        .ok()
        .map(|u| u.path().to_string())
}

impl PlainHttpServer {
    pub fn new(
        handler: Handler,
        h1: Option<H1Options>,
        logger: Logger,
        error_message: &'static str,
    ) -> PlainHttpServer {
        PlainHttpServer {
            inner: Rc::new(Inner {
                h1: H1Server::new(handler, h1.unwrap_or_default()),
                logger,
                error_message,
                listener: RefCell::new(None),
                listening: Cell::new(false),
            }),
        }
    }

    /// Binds `host:port`; resolves with the bound port (error: the bind error, e.g. EADDRINUSE).
    pub async fn listen(&self, host: &str, port: u16) -> io::Result<u16> {
        let l = crate::listen::bind_listener(host, port).await?;
        let bound = l.local_addr()?.port();
        self.inner.listening.set(true);
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (stopped_tx, stopped_rx) = oneshot::channel::<()>();
        let me = Rc::clone(&self.inner);
        crate::task::spawn(async move {
            let mut error_log = crate::listen::AcceptErrorLog::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    r = l.accept() => match r {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            let me = Rc::clone(&me);
                            evloop::run_callback(move || me.h1.serve_from(stream, crate::nodenet::peer_address(&peer)));
                        }
                        Err(e) => {
                            if let Some(count) = error_log.record(std::time::Instant::now()) {
                                let code = crate::netsock::io_error_code(&e).unwrap_or_else(|| e.to_string());
                                me.logger.error(me.error_message, &[("error", json!(format!("accept {code}"))), ("count", json!(count))]);
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    },
                }
            }
            drop(l);
            let _ = stopped_tx.send(());
        });
        *self.inner.listener.borrow_mut() = Some(ListenerHandle {
            stop: stop_tx,
            stopped: stopped_rx,
        });
        Ok(bound)
    }

    /// `closeHttpServer(server)`.
    pub async fn close(&self) {
        let target: Rc<dyn HttpCloseTarget> = self.inner.clone();
        close_http_server(target, None, None).await;
    }

    pub fn connection_count(&self) -> usize {
        self.inner.h1.connection_count()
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
            self.h1.wait_no_connections().await;
        })
    }
}
