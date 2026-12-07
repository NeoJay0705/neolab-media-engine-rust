//! Shared listener plumbing (reliability fixes R1.4, R1.5; design D4, D5). No Node source file.
//!
//! - [`bind_listener`]: `TcpListener::bind` with a listen backlog of 1024 (mio and std use 128). The kernel lowers the
//!   backlog to `net.core.somaxconn` when that is smaller.
//! - [`AcceptErrorLog`]: at most one "accept failed" log line per listener per [`ACCEPT_ERROR_LOG_INTERVAL`], so an `EMFILE`
//!   storm (one error per 10 ms back-off) cannot flood the log.

use std::io;
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpSocket, lookup_host};

/// Listen backlog of every TCP listener.
pub const LISTEN_BACKLOG: u32 = 1024;

/// Minimum time between two accept-error log lines of one listener.
pub const ACCEPT_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Like `TcpListener::bind((host, port))` (every resolved address in order, the first that works wins, otherwise the last
/// error; a failing lookup gives its own error), but with `listen(1024)`. `SO_REUSEADDR` is set as in tokio's bind.
pub async fn bind_listener(host: &str, port: u16) -> io::Result<TcpListener> {
    let mut last_err = None;
    for addr in lookup_host((host, port)).await? {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        };
        let bound = socket.and_then(|s| {
            s.set_reuseaddr(true)?;
            s.bind(addr)?;
            s.listen(LISTEN_BACKLOG)
        });
        match bound {
            Ok(l) => return Ok(l),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "could not resolve to any address",
        )
    }))
}

/// Rate limiter of the accept-error log line of one listener. The clock is injected: callers pass a monotonic `now`.
#[derive(Debug, Default)]
pub struct AcceptErrorLog {
    last_logged: Option<Instant>,
    count: u64,
}

impl AcceptErrorLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one accept error at `now`. Returns `Some(count)` when the line is to be logged now: `count` is the number of
    /// errors since the previous logged line, including this one. Returns `None` while the interval since the previous
    /// logged line has not passed (the error is only counted).
    pub fn record(&mut self, now: Instant) -> Option<u64> {
        self.count += 1;
        let due = self
            .last_logged
            .is_none_or(|t| now.saturating_duration_since(t) >= ACCEPT_ERROR_LOG_INTERVAL);
        if !due {
            return None;
        }
        self.last_logged = Some(now);
        Some(std::mem::take(&mut self.count))
    }
}
