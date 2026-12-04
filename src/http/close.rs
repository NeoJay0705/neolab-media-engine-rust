//! Port of `node:src/http/close.ts`.

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use crate::evloop;

/// Fixed grace before remaining HTTP connections are destroyed at shutdown (design §6.2 step 4).
pub const HTTP_CLOSE_GRACE_MS: u64 = 1000;

/// The part of a Node `http.Server` that `closeHttpServer` uses.
pub trait HttpCloseTarget {
    /// `server.listening`.
    fn listening(&self) -> bool;
    fn close_idle_connections(&self);
    fn close_all_connections(&self);
    /// `server.close(cb)`: stops accepting now; the future resolves when the listener and every connection are closed.
    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + '_>>;
}

/// Stops accepting, closes idle connections (also those that become idle while closing), and destroys everything that
/// is still open after the grace (`on_grace` runs then, for sockets the server does not track, e.g. a TLS handshake in
/// progress). Resolves when the server is closed. `grace_ms` `None` = `HTTP_CLOSE_GRACE_MS`.
pub async fn close_http_server(
    server: Rc<dyn HttpCloseTarget>,
    grace_ms: Option<u64>,
    on_grace: Option<Rc<dyn Fn()>>,
) {
    if !server.listening() {
        return;
    }
    let grace_ms = grace_ms.unwrap_or(HTTP_CLOSE_GRACE_MS);
    let live = Rc::new(Cell::new(true));
    let poll = {
        let (s, live) = (Rc::clone(&server), Rc::clone(&live));
        evloop::set_interval(50.0, move || {
            if live.get() {
                s.close_idle_connections();
            }
        })
    };
    let grace = {
        let (s, live) = (Rc::clone(&server), Rc::clone(&live));
        evloop::set_timeout_oneshot(grace_ms as f64, move || {
            if !live.get() {
                return;
            }
            s.close_all_connections();
            if let Some(f) = &on_grace {
                f();
            }
        })
    };
    let closing = server.close();
    server.close_idle_connections();
    closing.await;
    live.set(false);
    evloop::clear_timeout(poll);
    evloop::clear_timeout(grace);
}
