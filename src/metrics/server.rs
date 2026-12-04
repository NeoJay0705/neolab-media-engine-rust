//! Port of `node:src/metrics/server.ts`. Metrics listener (P4 design §4): `GET /metrics` only, no authentication.

use std::io;
use std::rc::Rc;

use bytes::Bytes;
use serde_json::json;

use super::registry::Registry;
use crate::config::MetricsConfig;
use crate::http::h1::{H1Options, Handler, Request, ResponseHandle};
use crate::http::listener::{PlainHttpServer, pathname_of};
use crate::log::Logger;

pub struct MetricsServerOptions {
    pub config: MetricsConfig,
    pub logger: Logger,
    pub registry: Rc<Registry>,
    /// Timeouts of the Node `http` server; `None`: Node's defaults (tests shorten them).
    pub h1: Option<H1Options>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listening {
    pub host: String,
    pub port: u16,
}

pub struct MetricsServer {
    server: PlainHttpServer,
    host: String,
    port: u16,
}

const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

fn reply(res: &ResponseHandle, status: u16, body: &str, extra: &[(&str, &str)]) {
    let buf = Bytes::copy_from_slice(body.as_bytes());
    let mut h = vec![
        (
            "Content-Type".to_string(),
            if status == 200 {
                CONTENT_TYPE
            } else {
                "text/plain; charset=utf-8"
            }
            .to_string(),
        ),
        ("Content-Length".to_string(), buf.len().to_string()),
        ("Cache-Control".to_string(), "no-store".to_string()),
    ];
    h.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
    );
    res.send(status, h, vec![buf]);
}

/// `createMetricsServer`.
pub fn create_metrics_server(opts: MetricsServerOptions) -> MetricsServer {
    let (logger, registry) = (opts.logger.clone(), opts.registry);
    let handler: Handler = Rc::new(move |req: Request, res: ResponseHandle| {
        if pathname_of(&req.url).as_deref() != Some("/metrics") {
            return reply(&res, 404, "not found\n", &[]);
        }
        if req.method != "GET" {
            return reply(&res, 405, "method not allowed\n", &[("Allow", "GET")]);
        }
        match registry.render() {
            Ok(text) => reply(&res, 200, &text, &[]),
            Err(e) => {
                logger.error("metrics render failed", &[("error", json!(e))]);
                reply(&res, 500, "internal error\n", &[]);
            }
        }
    });
    MetricsServer {
        server: PlainHttpServer::new(handler, opts.h1, opts.logger, "metrics server error"),
        host: opts.config.host,
        port: opts.config.port,
    }
}

impl MetricsServer {
    /// Binds `config.host:port`; resolves with the bound port (error: the bind error, e.g. EADDRINUSE).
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
