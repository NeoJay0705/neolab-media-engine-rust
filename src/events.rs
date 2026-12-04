//! Port of `node:src/events/index.ts`: lifecycle events to the backend (design §4). Sequencer + bounded buffer +
//! single-flight sender (design §4.2). Emit methods never fail. Nothing is sent before `start()`; after `flush()`
//! resolves nothing is sent at all.
//!
//! The request is what Node's `fetch` sends (see `admission::hook`): `POST`, `Content-Type: application/json`,
//! `Authorization: Bearer <secret>`, undici's fixed headers; `redirect: "manual"` (a 3xx answer is a failure `status_3xx`,
//! never followed); the whole attempt up to the response head is limited by `events.timeoutMs`. The response body is not
//! read (Node cancels it).
//!
//! Deviation: Node's `events_sender_crashed` (an exception escaping `run()`) has no counterpart: nothing in the Rust loop
//! can throw. A panic of a metric callback is caught and logged as `events_callback_failed` (Node: a thrown error).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http_body_util::Full;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};

use crate::admission::hook::{authorization_value, client};
use crate::config::EventsConfig;
use crate::evloop::{self, AbortSignal, TimerId};
use crate::jsfmt::json_stringify;
use crate::log::Logger;
use crate::rtmp::lifecycle::{LifecycleObserver, Snapshot};
use crate::rtmp::sink::CloseReason;

const BATCH_MAX: usize = 100;

pub struct EventSenderOptions {
    pub node_id: String,
    pub boot_id: String,
    /// hook.secret (design D3), read on every delivery attempt (P7 design D4). Sent only as the bearer credential; never logged.
    pub secret: Box<dyn Fn() -> String>,
    pub logger: Logger,
    /// First retry delay. Default 500.
    pub initial_backoff_ms: Option<u64>,
    /// Backoff ceiling. Default 10000.
    pub max_backoff_ms: Option<u64>,
    /// Cap on the retry delay while flushing. Default 500.
    pub flush_backoff_ms: Option<u64>,
    /// Called from emit() with the number of events dropped by a buffer overflow.
    pub on_dropped: Option<Box<dyn Fn(usize)>>,
    /// Called once per failed delivery attempt.
    pub on_delivery_failed: Option<Box<dyn Fn()>>,
}

impl EventSenderOptions {
    pub fn new(
        node_id: &str,
        boot_id: &str,
        secret: impl Fn() -> String + 'static,
        logger: Logger,
    ) -> EventSenderOptions {
        EventSenderOptions {
            node_id: node_id.to_string(),
            boot_id: boot_id.to_string(),
            secret: Box::new(secret),
            logger,
            initial_backoff_ms: None,
            max_backoff_ms: None,
            flush_backoff_ms: None,
            on_dropped: None,
            on_delivery_failed: None,
        }
    }
}

/// The `endpoints` of `node_up`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub media: String,
    pub control: String,
    pub metadata: String,
}

/// A queued event: the `seq` and the JSON object (`nodeId`, `bootId`, `seq`, `ts`, then the body fields).
#[derive(Clone)]
struct Event {
    seq: u64,
    json: Value,
}

enum Step {
    FinishFlush,
    Sleep,
    Attempt(Vec<Event>),
}

struct FlushState {
    done: Cell<bool>,
    notify: Notify,
}

struct St {
    seq: u64,
    /// Events waiting behind the in-flight batch (oldest first).
    buffer: VecDeque<Event>,
    /// The batch being delivered; kept unchanged across retries.
    inflight: Option<Vec<Event>>,
    dropped: usize,
    started: bool,
    stopped: bool,
    flushing: bool,
    flush: Option<Rc<FlushState>>,
    flush_timer: Option<TimerId>,
    abort: Option<AbortSignal>,
    wake: Option<oneshot::Sender<()>>,
    /// True while the loop waits for work (as opposed to sleeping a backoff).
    idle: bool,
}

struct Inner {
    cfg: EventsConfig,
    o: EventSenderOptions,
    initial_backoff_ms: u64,
    max_backoff_ms: u64,
    flush_backoff_ms: u64,
    st: RefCell<St>,
}

#[derive(Clone)]
pub struct EventSender {
    inner: Rc<Inner>,
}

fn date_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl EventSender {
    pub fn new(cfg: EventsConfig, opts: EventSenderOptions) -> EventSender {
        EventSender {
            inner: Rc::new(Inner {
                initial_backoff_ms: opts.initial_backoff_ms.unwrap_or(500),
                max_backoff_ms: opts.max_backoff_ms.unwrap_or(10_000),
                flush_backoff_ms: opts.flush_backoff_ms.unwrap_or(500),
                cfg,
                o: opts,
                st: RefCell::new(St {
                    seq: 0,
                    buffer: VecDeque::new(),
                    inflight: None,
                    dropped: 0,
                    started: false,
                    stopped: false,
                    flushing: false,
                    flush: None,
                    flush_timer: None,
                    abort: None,
                    wake: None,
                    idle: false,
                }),
            }),
        }
    }

    pub fn node_up(&self, endpoints: &Endpoints) {
        self.inner.emit(vec![
            ("type", json!("node_up")),
            (
                "endpoints",
                json!({"media": endpoints.media, "control": endpoints.control, "metadata": endpoints.metadata}),
            ),
        ]);
    }

    pub fn ready(&self, s: &Snapshot) {
        self.inner.stream("ready", s);
    }

    pub fn stalled(&self, s: &Snapshot) {
        self.inner.stream("stalled", s);
    }

    pub fn recovered(&self, s: &Snapshot) {
        self.inner.stream("recovered", s);
    }

    pub fn closed(&self, s: &Snapshot, reason: CloseReason) {
        self.inner.emit(vec![
            ("type", json!("closed")),
            ("connectionId", json!(s.connection_id)),
            ("streamId", json!(s.stream_id)),
            ("reason", json!(reason.as_str())),
        ]);
    }

    /// Starts delivery of everything queued so far and of later events. Idempotent. Call inside a `LocalSet`.
    pub fn start(&self) {
        {
            let mut st = self.inner.st.borrow_mut();
            if st.started || st.stopped {
                return;
            }
            st.started = true;
        }
        let inner = Rc::clone(&self.inner);
        tokio::task::spawn_local(async move { inner.run().await });
    }

    /// Best-effort delivery of what is queued, bounded by `timeout_ms`; then the sender stops for good.
    /// Never fails. If the sender was never started nothing is sent and it resolves at once.
    pub async fn flush(&self, timeout_ms: u64) {
        let (state, first) = {
            let mut st = self.inner.st.borrow_mut();
            match &st.flush {
                Some(f) => (Rc::clone(f), false),
                None => {
                    let f = Rc::new(FlushState {
                        done: Cell::new(false),
                        notify: Notify::new(),
                    });
                    st.flush = Some(Rc::clone(&f));
                    (f, true)
                }
            }
        };
        if first {
            let now = {
                let st = self.inner.st.borrow();
                !st.started || (st.buffer.is_empty() && st.inflight.is_none())
            };
            if now {
                self.inner.finish_flush();
            } else {
                let inner = Rc::clone(&self.inner);
                let timer =
                    evloop::set_timeout_oneshot(timeout_ms as f64, move || inner.finish_flush());
                {
                    let mut st = self.inner.st.borrow_mut();
                    st.flushing = true;
                    st.flush_timer = Some(timer);
                }
                self.inner.wake(); // cut a sleeping backoff short
            }
        }
        loop {
            let n = state.notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if state.done.get() {
                return;
            }
            n.await;
        }
    }
}

impl LifecycleObserver for EventSender {
    fn ready(&self, s: &Snapshot) {
        EventSender::ready(self, s);
    }
    fn stalled(&self, s: &Snapshot) {
        EventSender::stalled(self, s);
    }
    fn recovered(&self, s: &Snapshot) {
        EventSender::recovered(self, s);
    }
    fn closed(&self, s: &Snapshot, reason: CloseReason) {
        EventSender::closed(self, s, reason);
    }
}

impl Inner {
    fn stream(&self, ty: &str, s: &Snapshot) {
        let Some(stream_id) = &s.stream_id else {
            self.o.logger.error(
                "events_invalid_snapshot",
                &[
                    ("type", json!(ty)),
                    ("connectionId", json!(s.connection_id)),
                ],
            );
            return;
        };
        self.emit(vec![
            ("type", json!(ty)),
            ("connectionId", json!(s.connection_id)),
            ("streamId", json!(stream_id)),
        ]);
    }

    fn emit(&self, body: Vec<(&str, Value)>) {
        let (dropped, idle) = {
            let mut st = self.st.borrow_mut();
            if st.stopped {
                return;
            }
            st.seq += 1;
            let mut m = Map::new();
            m.insert("nodeId".into(), json!(self.o.node_id));
            m.insert("bootId".into(), json!(self.o.boot_id));
            m.insert("seq".into(), json!(st.seq));
            m.insert("ts".into(), json!(date_now()));
            for (k, v) in body {
                m.insert(k.to_string(), v);
            }
            let seq = st.seq;
            st.buffer.push_back(Event {
                seq,
                json: Value::Object(m),
            });
            let mut dropped = 0usize;
            while st.buffer.len() as u64 > self.cfg.buffer_size {
                st.buffer.pop_front();
                st.dropped += 1;
                dropped += 1;
            }
            (dropped, st.idle)
        };
        if dropped > 0 {
            self.callback(|| {
                if let Some(f) = &self.o.on_dropped {
                    f(dropped);
                }
            });
        }
        if idle {
            self.wake(); // a backoff sleep is not cut short by new events
        }
    }

    /// `this.wake?.()`.
    fn wake(&self) {
        let tx = {
            let mut st = self.st.borrow_mut();
            st.idle = false;
            st.wake.take()
        };
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }

    fn finish_flush(&self) {
        let (flush, abort) = {
            let mut st = self.st.borrow_mut();
            if let Some(t) = st.flush_timer.take() {
                evloop::clear_timeout(t);
            }
            st.stopped = true;
            (st.flush.clone(), st.abort.clone())
        };
        if let Some(a) = abort {
            a.abort();
        }
        self.wake();
        if let Some(f) = flush {
            f.done.set(true);
            f.notify.notify_waiters();
        }
    }

    /// Metric callbacks must never break the sender.
    fn callback(&self, f: impl FnOnce()) {
        if catch_unwind(AssertUnwindSafe(f)).is_err() {
            self.o
                .logger
                .error("events_callback_failed", &[("error", json!("Error"))]);
        }
    }

    /// The top of the loop of `run()` up to the delivery attempt.
    fn next_step(&self) -> Step {
        let mut st = self.st.borrow_mut();
        if st.inflight.is_none() {
            if st.buffer.is_empty() {
                return if st.flushing {
                    Step::FinishFlush
                } else {
                    Step::Sleep
                };
            }
            let n = st.buffer.len().min(BATCH_MAX);
            st.inflight = Some(st.buffer.drain(..n).collect());
        }
        let dropped = std::mem::take(&mut st.dropped);
        let batch = st.inflight.clone().expect("set above");
        drop(st);
        if dropped > 0 {
            self.o.logger.warn(
                "events_dropped",
                &[
                    ("dropped", json!(dropped)),
                    ("bufferSize", json!(self.cfg.buffer_size)),
                ],
            );
        }
        Step::Attempt(batch)
    }

    async fn run(self: Rc<Self>) {
        let mut backoff = self.initial_backoff_ms;
        loop {
            if self.st.borrow().stopped {
                return;
            }
            let batch = match self.next_step() {
                Step::FinishFlush => {
                    self.finish_flush();
                    continue;
                }
                Step::Sleep => {
                    self.sleep(None).await;
                    continue;
                }
                Step::Attempt(b) => b,
            };
            let failure = self.attempt(&batch).await;
            if self.st.borrow().stopped {
                return;
            }
            let Some(failure) = failure else {
                self.st.borrow_mut().inflight = None;
                backoff = self.initial_backoff_ms;
                continue;
            };
            self.callback(|| {
                if let Some(f) = &self.o.on_delivery_failed {
                    f();
                }
            });
            let flushing = self.st.borrow().flushing;
            let delay = if flushing {
                backoff.min(self.flush_backoff_ms)
            } else {
                backoff
            };
            self.o.logger.warn(
                "events_delivery_failed",
                &[
                    ("reason", json!(failure)),
                    ("events", json!(batch.len())),
                    ("firstSeq", json!(batch.first().map(|e| e.seq))),
                    ("retryInMs", json!(delay)),
                ],
            );
            backoff = (backoff * 2).min(self.max_backoff_ms);
            self.sleep(Some(delay)).await;
            // flush() cut the sleep short: retry at once (a flush-time retry never waits longer than flushBackoffMs anyway)
        }
    }

    /// Returns `None` on a 2xx acknowledgement, otherwise a short failure reason.
    async fn attempt(&self, batch: &[Event]) -> Option<String> {
        let ctl = AbortSignal::new();
        self.st.borrow_mut().abort = Some(ctl.clone());
        let r = tokio::select! {
            biased;
            () = ctl.aborted() => Err("unreachable"),
            r = tokio::time::timeout(Duration::from_millis(self.cfg.timeout_ms), self.post(batch)) => match r {
                Ok(Ok(status)) => Ok(status),
                Ok(Err(())) => Err("unreachable"),
                Err(_) => Err("timeout"),
            },
        };
        self.st.borrow_mut().abort = None;
        match r {
            Ok(status) if (200..300).contains(&status) => None,
            Ok(status) => Some(format!("status_{status}")),
            Err(reason) => Some(reason.to_string()),
        }
    }

    /// The status of the response head; `Err` where `fetch` throws or the connection fails.
    async fn post(&self, batch: &[Event]) -> Result<u16, ()> {
        let mut url = url::Url::parse(&self.cfg.url).map_err(|_| ())?;
        if !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.scheme(), "http" | "https")
        {
            return Err(());
        }
        url.set_fragment(None);
        let auth = authorization_value(&(self.o.secret)()).ok_or(())?;
        let body = json_stringify(
            &json!({"events": batch.iter().map(|e| e.json.clone()).collect::<Vec<_>>()}),
            &|_| false,
        );
        let mut builder = http::Request::builder().method("POST").uri(url.as_str());
        {
            let h = builder.headers_mut().ok_or(())?;
            let mut put =
                |name: &'static str, v: HeaderValue| h.append(HeaderName::from_static(name), v);
            put("content-type", HeaderValue::from_static("application/json"));
            put("authorization", auth);
            put("accept", HeaderValue::from_static("*/*"));
            put("accept-language", HeaderValue::from_static("*"));
            put("sec-fetch-mode", HeaderValue::from_static("cors"));
            put("user-agent", HeaderValue::from_static("node"));
        }
        let request = builder.body(Full::new(Bytes::from(body))).map_err(|_| ())?;
        let res = client().request(request).await.map_err(|_| ())?;
        Ok(res.status().as_u16()) // the body is dropped (cancelled), not read
    }

    /// Sleeps for `ms` (`None`: until woken). Woken early by `emit()` (while idle) or `flush()`.
    async fn sleep(&self, ms: Option<u64>) {
        let (tx, rx) = oneshot::channel::<()>();
        {
            let mut st = self.st.borrow_mut();
            st.idle = ms.is_none();
            st.wake = Some(tx);
        }
        match ms {
            None => {
                let _ = rx.await;
            }
            Some(ms) => {
                let (done_tx, done_rx) = oneshot::channel::<()>();
                let id = evloop::set_timeout_oneshot(ms as f64, move || {
                    let _ = done_tx.send(());
                });
                tokio::select! {
                    _ = rx => evloop::clear_timeout(id),
                    _ = done_rx => {}
                }
            }
        }
        let mut st = self.st.borrow_mut();
        st.wake = None;
        st.idle = false;
    }
}
