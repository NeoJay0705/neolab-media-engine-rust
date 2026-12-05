//! Shared test helpers (one module tree). Port of the Node helpers the tests need: `test/helpers/harness.ts`
//! (`startStubHook` here, the rest in `harness`), `test/helpers/rtmp-client.ts` (`rtmp_client`), and the Node example hook
//! server run as a subprocess (`hook_server`). T5a adds `media` (`test/helpers/media.ts`: `readFlv`, `ffmpegFlv`) and `node` (one
//! `node` subprocess that runs the Node engine's built modules for the Rust-only comparison tests). T5b adds the pipeline
//! recorder / `digest` / `feed` / ffprobe helpers to `media`, `moof` (`test/helpers/moof.ts`) and `codec_vectors` (`fixture`).
//! M3-T2 adds `e2e` (`startFull`), `multitrack`, `audio_source` and `fake_transcoder`; M3-T4a adds `transcode_media`
//! (`test/helpers/transcode-media.ts`); M3-T4c adds `transcoder_rig` and `transcoded_audio_rig` (`test/helpers/transcoder-rig.ts`, `test/helpers/transcoded-audio-rig.ts`).
#![allow(dead_code)]

pub mod audio_source;
pub mod codec_vectors;
pub mod e2e;
pub mod fake_transcoder;
pub mod harness;
pub mod hls;
pub mod hlsops;
pub mod hook_server;
pub mod media;
pub mod metadata;
pub mod moof;
pub mod multitrack;
pub mod node;
pub mod nodehttp;
pub mod prom;
pub mod proxy;
pub mod renditions;
pub mod rtmp_client;
pub mod s3_server;
pub mod transcode_media;
pub mod transcoded_audio_rig;
pub mod transcoder_rig;

use std::cell::RefCell;
use std::convert::Infallible;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::{AbortHandle, LocalSet};

/// Runs `f` on a `LocalSet` (the engine runs on one thread with a `LocalSet`).
pub async fn in_local<F: Future>(f: F) -> F::Output {
    LocalSet::new().run_until(f).await
}

/// One request the stub received (`Stub.requests` of the Node helper: headers and body).
#[derive(Clone, Debug)]
pub struct StubRequest {
    pub method: String,
    pub path: String,
    /// Header names lower-case, in the order received.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl StubRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// What the stub handler does with a request (the Node handler writes to `res`).
pub enum StubReply {
    Respond {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Never answers (the connection stays open).
    Hang,
    /// Answers with the reply that is sent through the channel (Node: the handler keeps `res` and ends it later); never
    /// answers when the sender is dropped. `on_abort` runs when the client closes the connection before the answer.
    Later {
        rx: tokio::sync::oneshot::Receiver<StubReply>,
        on_abort: Option<Box<dyn FnOnce()>>,
    },
}

/// Runs the closure when dropped (the service future is dropped when the client closes the connection).
struct OnDrop(Option<Box<dyn FnOnce()>>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

type StubResponse = Result<hyper::Response<Full<Bytes>>, Infallible>;

fn answer(reply: StubReply) -> std::pin::Pin<Box<dyn Future<Output = StubResponse>>> {
    Box::pin(async move {
        match reply {
            StubReply::Hang => std::future::pending::<StubResponse>().await,
            StubReply::Respond {
                status,
                headers,
                body,
            } => {
                let mut b = hyper::Response::builder().status(status);
                for (k, v) in headers {
                    b = b.header(k, v);
                }
                Ok(b.body(Full::new(Bytes::from(body))).unwrap())
            }
            StubReply::Later { rx, on_abort } => {
                let mut guard = OnDrop(on_abort);
                match rx.await {
                    Ok(r) => {
                        guard.0 = None;
                        answer(r).await
                    }
                    Err(_) => std::future::pending::<StubResponse>().await,
                }
            }
        }
    })
}

impl StubReply {
    /// `res.writeHead(200, {"Content-Type":"application/json"}); res.end(JSON.stringify(body))`
    pub fn json(body: &serde_json::Value) -> StubReply {
        StubReply::Respond {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(body).unwrap(),
        }
    }

    pub fn status(status: u16, headers: &[(&str, &str)], body: &str) -> StubReply {
        StubReply::Respond {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }
}

pub struct Stub {
    pub url: String,
    pub port: u16,
    pub requests: Rc<RefCell<Vec<StubRequest>>>,
    tasks: Rc<RefCell<Vec<AbortHandle>>>,
}

impl Drop for Stub {
    /// A stub that is dropped is closed (the Node tests register `stub.close()` as a cleanup).
    fn drop(&mut self) {
        for t in self.tasks.borrow_mut().drain(..) {
            t.abort();
        }
    }
}

impl Stub {
    /// `Stub.close()`: stops listening and drops every connection.
    pub fn close(self) {
        drop(self);
    }
}

/// `startStubHook(handler)`: an HTTP/1.1 server on 127.0.0.1 and an ephemeral port, URL `http://127.0.0.1:<port>/hook`.
/// Must be called on a `LocalSet`.
pub async fn start_stub_hook(handler: impl Fn(&StubRequest) -> StubReply + 'static) -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests: Rc<RefCell<Vec<StubRequest>>> = Rc::new(RefCell::new(Vec::new()));
    let tasks: Rc<RefCell<Vec<AbortHandle>>> = Rc::new(RefCell::new(Vec::new()));
    let handler = Rc::new(handler);
    let (reqs, task_list) = (Rc::clone(&requests), Rc::clone(&tasks));
    let accept = tokio::task::spawn_local(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (reqs, handler) = (Rc::clone(&reqs), Rc::clone(&handler));
            let conn = tokio::task::spawn_local(async move {
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let (reqs, handler) = (Rc::clone(&reqs), Rc::clone(&handler));
                    async move {
                        let (parts, body) = req.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        let r = StubRequest {
                            method: parts.method.to_string(),
                            path: parts.uri.to_string(),
                            headers: parts
                                .headers
                                .iter()
                                .map(|(k, v)| {
                                    (
                                        k.as_str().to_string(),
                                        String::from_utf8_lossy(v.as_bytes()).into_owned(),
                                    )
                                })
                                .collect(),
                            body: String::from_utf8_lossy(&body).into_owned(),
                        };
                        reqs.borrow_mut().push(r.clone());
                        answer(handler(&r)).await
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
            task_list.borrow_mut().push(conn.abort_handle());
        }
    });
    tasks.borrow_mut().push(accept.abort_handle());
    Stub {
        url: format!("http://127.0.0.1:{port}/hook"),
        port,
        requests,
        tasks,
    }
}

/// A URL on a port where nothing listens (port 1 is privileged and never listened on here).
pub fn closed_port_url() -> String {
    "http://127.0.0.1:1/hook".to_string()
}

pub const SHORT: Duration = Duration::from_millis(50);
