//! Port of `node:src/metadata/hub.ts`. Metadata hub (design P3 §4, §5, §6.2 step 4a): one long-lived NDJSON response per
//! subscription. The caller (the control listener) has already checked the credential, the method and the Content-Length.
//!
//! Design P3: the "end of the current store operation" is a microtask (`evloop::queue_microtask`, node:hub.ts:258-266).
//! Design P7: the response of a subscription has a write queue with a byte count, the high-water rule, a need-drain flag
//! and a drain notification (`ResponseHandle::{write, writable_length, writable_need_drain, on_drain}`;
//! node:hub.ts:144,186-187,222,334,352-357).
//! `MetadataHub::recording` is where the recorder (producer of `RecordingMessage`) notifies (M4-T3 wires it in `engine`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::Instant;

use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::filter::{SubscribeFilter, matches_filter, parse_subscribe_body};
use super::messages::{
    Message, RecordingMessage, change_message, closed_message, hello_message, snapshot_end_message,
    stream_message,
};
use crate::config::MetadataConfig;
use crate::control::server::SubscribeHandler;
use crate::evloop::{self, TimerId};
use crate::hls::store::{HlsStore, StoreChange, StoreObserver, StoreSnapshot};
use crate::http::h1::{BodyError, Request, ResponseHandle};
use crate::jsfmt::json_stringify;
use crate::log::{Logger, MonoClock, mono_clock};
use crate::metrics::engine::SubscriptionMetrics;

/// Request body limit of the subscribe route (design §4.1).
pub const MAX_SUBSCRIBE_BODY_BYTES: usize = 64 * 1024;
/// Backlog threshold of coalescing (design §5.2).
pub const DEFAULT_BACKLOG_THRESHOLD_BYTES: u64 = 1_048_576;
const MIN_BACKLOG_THRESHOLD_BYTES: u64 = 65536;
const WATCHDOG_INTERVAL_MS: f64 = 1000.0;

/// `Pick<HlsStore, "snapshot" | "visibleConnectionIds">`.
pub trait MetadataStore {
    fn snapshot(&self, connection_id: &str) -> Option<StoreSnapshot>;
    fn visible_connection_ids(&self) -> Vec<String>;
}

impl MetadataStore for HlsStore {
    fn snapshot(&self, connection_id: &str) -> Option<StoreSnapshot> {
        HlsStore::snapshot(self, connection_id)
    }
    fn visible_connection_ids(&self) -> Vec<String> {
        HlsStore::visible_connection_ids(self)
    }
}

pub struct MetadataHubOptions {
    pub node_id: String,
    pub boot_id: String,
    /// Only `batch_max_messages`, `batch_max_wait_ms`, `no_progress_timeout_ms` and `heartbeat_interval_ms` are used.
    pub metadata: MetadataConfig,
    pub store: Rc<dyn MetadataStore>,
    pub logger: Logger,
    /// Override of the backlog threshold, for tests (>= 65536).
    pub backlog_threshold_bytes: Option<u64>,
    /// Monotonic milliseconds for the no-progress watchdog and `durationMs` (R1.7); default: [`mono_clock`]. Differences only.
    pub mono: Option<MonoClock>,
}

/// Read-only view of one subscription's internal state (tests, diagnostics).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionStats {
    /// `"streamIds"` or `"shard"`.
    pub filter: &'static str,
    pub queued: usize,
    pub known: usize,
    pub dirty: usize,
    pub pending_closed: usize,
    pub coalescing: bool,
    pub writable_length: usize,
    pub writable_need_drain: bool,
}

fn heartbeat() -> Message {
    json!({"type": "heartbeat"})
}

/// `performance.now()`: milliseconds since the first call of the process.
fn perf_now() -> f64 {
    thread_local! {
        static START: Instant = Instant::now();
    }
    START.with(|s| s.elapsed().as_secs_f64() * 1000.0)
}

fn send_error(res: &ResponseHandle, status: u16, code: &str, extra: &[(&str, &str)]) {
    let buf = Bytes::from(json_stringify(&json!({ "error": code }), &|_| false));
    let mut h = vec![("Cache-Control".to_string(), "no-store".to_string())];
    h.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
    );
    h.push(("Content-Type".into(), "application/json".into()));
    h.push(("Content-Length".into(), buf.len().to_string()));
    res.send(status, h, vec![buf]);
}

struct Known {
    closed_sent: bool,
    /// `removed` arrived before the closed message was sent.
    removed: bool,
    /// The `ver` of the last `stream` message sent: changes up to it are contained in it and are not sent again.
    sent_ver: u64,
}

struct HubCtx {
    node_id: String,
    boot_id: String,
    n: usize,
    t: f64,
    no_progress_ms: i64,
    heartbeat_ms: f64,
    threshold: usize,
    store: Rc<dyn MetadataStore>,
    logger: Logger,
    /// Monotonic clock (R1.7): the watchdog and `durationMs` are differences of it.
    mono: MonoClock,
}

/// Insertion-ordered map with `Map.set` semantics (an existing key keeps its position).
#[derive(Default)]
struct OrderedMap<V> {
    items: Vec<(String, V)>,
}

impl<V> OrderedMap<V> {
    fn set(&mut self, k: &str, v: V) {
        match self.items.iter_mut().find(|(n, _)| n == k) {
            Some(e) => e.1 = v,
            None => self.items.push((k.to_string(), v)),
        }
    }
    fn delete(&mut self, k: &str) -> bool {
        match self.items.iter().position(|(n, _)| n == k) {
            Some(i) => {
                self.items.remove(i);
                true
            }
            None => false,
        }
    }
}

struct State {
    known: HashMap<String, Known>,
    queue: Vec<Message>,
    batch_timer: Option<TimerId>,
    microtask_pending: bool,
    coalescing: bool,
    ending: bool,
    dead: bool,
    /// Insertion-ordered set of connection ids.
    dirty: Vec<String>,
    dirty_set: HashSet<String>,
    pending_closed: OrderedMap<u64>,
    /// `performance.now()` when the queue went from empty to non-empty (metrics).
    queue_head_at: f64,
    /// `performance.now()` of the first dirty/pendingClosed insertion while coalescing; cleared when coalescing ends.
    dirty_since: Option<f64>,
    watchdog: Option<TimerId>,
    /// Design P5 D7: one idle timer per subscription; refreshed by every line written.
    heartbeat_timer: Option<TimerId>,
    last_length: usize,
    last_progress_at: i64,
    drained: bool,
    reason: String,
}

struct Subscription {
    ctx: Rc<HubCtx>,
    res: ResponseHandle,
    id: String,
    remote: String,
    filter: SubscribeFilter,
    hub: Weak<HubInner>,
    /// `ctx.mono` at creation (monotonic; only for `durationMs`).
    started_at: i64,
    /// Set when the response emitted `finish` or `close` (or was destroyed).
    done: Cell<bool>,
    st: RefCell<State>,
}

impl Subscription {
    fn new(
        ctx: Rc<HubCtx>,
        res: ResponseHandle,
        id: String,
        remote: String,
        filter: SubscribeFilter,
        hub: Weak<HubInner>,
    ) -> Rc<Subscription> {
        let started_at = (ctx.mono)();
        let sub = Rc::new(Subscription {
            ctx,
            res,
            id,
            remote,
            filter,
            hub,
            started_at,
            done: Cell::new(false),
            st: RefCell::new(State {
                known: HashMap::new(),
                queue: Vec::new(),
                batch_timer: None,
                microtask_pending: false,
                coalescing: false,
                ending: false,
                dead: false,
                dirty: Vec::new(),
                dirty_set: HashSet::new(),
                pending_closed: OrderedMap::default(),
                queue_head_at: 0.0,
                dirty_since: None,
                watchdog: None,
                heartbeat_timer: None,
                last_length: 0,
                last_progress_at: 0,
                drained: false,
                reason: "client".to_string(),
            }),
        });
        let (s1, s2) = (Rc::clone(&sub), Rc::clone(&sub));
        sub.res.on_close(move || s1.cleanup());
        sub.res.on_finish(move || s2.cleanup());
        // `res.on("error", () => undefined)`: the close event follows.
        // Weak: the callback sits in the response's drain list and the subscription owns the response.
        let s3 = Rc::downgrade(&sub);
        sub.res.on_drain(move || {
            let Some(s3) = s3.upgrade() else {
                return;
            };
            let coalescing = {
                let mut st = s3.st.borrow_mut();
                st.drained = true;
                st.coalescing && !st.dead
            };
            if coalescing {
                s3.resume();
            }
        });
        sub
    }

    /// Sends the snapshot; called by the hub after the subscription was registered, so a synchronous close cannot leak it.
    fn start(self: &Rc<Self>) {
        self.send_snapshot();
        if self.st.borrow().dead {
            return;
        }
        let known = self.st.borrow().known.len();
        let mut f: Vec<(&str, Value)> = vec![("subscription", json!(self.id))];
        f.extend(self.filter_fields());
        f.push(("remoteAddress", json!(self.remote)));
        f.push(("known", json!(known)));
        self.ctx.logger.info("metadata subscription opened", &f);
    }

    /// Live state for the metrics scrape (P4 design §3).
    fn metrics(&self, now: f64) -> SubscriptionMetrics {
        let st = self.st.borrow();
        let mut age = 0.0;
        if st.coalescing {
            if let Some(since) = st.dirty_since {
                if st.dirty.len() + st.pending_closed.items.len() > 0 {
                    age = now - since;
                }
            }
        } else if !st.queue.is_empty() {
            age = now - st.queue_head_at;
        }
        SubscriptionMetrics {
            id: self.id.clone(),
            backlog_bytes: self.res.writable_length() as f64,
            queued_messages: (st.queue.len() + st.dirty.len() + st.pending_closed.items.len())
                as f64,
            coalescing: st.coalescing,
            pending_age_seconds: age.max(0.0) / 1000.0,
        }
    }

    fn filter_fields(&self) -> Vec<(&'static str, Value)> {
        match &self.filter {
            SubscribeFilter::StreamIds(ids) => {
                vec![
                    ("filter", json!("streamIds")),
                    ("streamIds", json!(ids.len())),
                ]
            }
            SubscribeFilter::Shard { k, n } => {
                vec![("filter", json!("shard")), ("k", json!(k)), ("n", json!(n))]
            }
        }
    }

    fn stats(&self) -> SubscriptionStats {
        let st = self.st.borrow();
        SubscriptionStats {
            filter: self.filter.kind(),
            queued: st.queue.len(),
            known: st.known.len(),
            dirty: st.dirty.len(),
            pending_closed: st.pending_closed.items.len(),
            coalescing: st.coalescing,
            writable_length: self.res.writable_length(),
            writable_need_drain: self.res.writable_need_drain(),
        }
    }

    // ------------------------------------------------------------ writing

    fn writable(&self) -> bool {
        !self.st.borrow().dead && !self.res.destroyed() && !self.res.writable_ended()
    }

    fn write_line(self: &Rc<Self>, msgs: Vec<Message>) {
        if msgs.is_empty() || !self.writable() {
            return;
        }
        let line = json_stringify(&Value::Array(msgs), &|_| false) + "\n";
        self.res.write(Bytes::from(line));
        self.arm_heartbeat();
    }

    /// (Re)starts the heartbeat timer: the gap between two lines is at most the interval (design P5 D7).
    fn arm_heartbeat(self: &Rc<Self>) {
        {
            let mut st = self.st.borrow_mut();
            if let Some(t) = st.heartbeat_timer.take() {
                evloop::clear_timeout(t);
            }
            if st.dead || st.ending || st.coalescing {
                return;
            }
        }
        let me = Rc::clone(self);
        let t = evloop::set_timeout_oneshot(self.ctx.heartbeat_ms, move || {
            {
                let mut st = me.st.borrow_mut();
                st.heartbeat_timer = None;
                if st.dead || st.ending || st.coalescing {
                    return;
                }
            }
            me.write_line(vec![heartbeat()]); // arms the next one
            me.check_backlog();
        });
        self.st.borrow_mut().heartbeat_timer = Some(t);
    }

    fn clear_heartbeat(&self) {
        if let Some(t) = self.st.borrow_mut().heartbeat_timer.take() {
            evloop::clear_timeout(t);
        }
    }

    fn backlog(&self) -> bool {
        self.res.writable_need_drain() && self.res.writable_length() > self.ctx.threshold
    }

    /// Writes messages in lines of at most N.
    fn write_chunked(self: &Rc<Self>, msgs: Vec<Message>) {
        for chunk in msgs.chunks(self.ctx.n.max(1)) {
            self.write_line(chunk.to_vec());
        }
    }

    /// §4.2: hello, matching streams (+ closed), snapshot_end, written at once.
    fn send_snapshot(self: &Rc<Self>) {
        let mut msgs = vec![hello_message(
            &self.ctx.node_id,
            &self.ctx.boot_id,
            self.ctx.heartbeat_ms as u64,
        )];
        for id in self.ctx.store.visible_connection_ids() {
            let Some(snap) = self.ctx.store.snapshot(&id) else {
                continue;
            };
            if !matches_filter(&self.filter, &snap.stream_id) {
                continue;
            }
            msgs.push(stream_message(&id, &snap));
            let mut k = Known {
                closed_sent: false,
                removed: false,
                sent_ver: snap.ver,
            };
            if snap.ended {
                msgs.push(closed_message(&id, snap.ver));
                k.closed_sent = true;
            }
            self.st.borrow_mut().known.insert(id, k);
        }
        msgs.push(snapshot_end_message());
        self.write_chunked(msgs);
        self.check_backlog();
    }

    // ------------------------------------------------------------ incrementals (§5.1)

    fn push(self: &Rc<Self>, msg: Message) {
        let mut st = self.st.borrow_mut();
        st.queue.push(msg);
        if st.queue.len() == 1 {
            st.queue_head_at = perf_now();
            let me = Rc::clone(self);
            st.batch_timer = Some(evloop::set_timeout_oneshot(self.ctx.t, move || {
                me.st.borrow_mut().batch_timer = None;
                me.flush();
            }));
        }
        if !st.microtask_pending {
            st.microtask_pending = true;
            // End of the current store operation: a part and the hint after it are queued by then.
            let me = Rc::clone(self);
            evloop::queue_microtask(move || {
                let full = {
                    let mut st = me.st.borrow_mut();
                    st.microtask_pending = false;
                    st.queue.len() >= me.ctx.n
                };
                if full {
                    me.flush();
                }
            });
        }
    }

    fn flush(self: &Rc<Self>) {
        let (msgs, ending) = {
            let mut st = self.st.borrow_mut();
            if let Some(t) = st.batch_timer.take() {
                evloop::clear_timeout(t);
            }
            if st.queue.is_empty() {
                return;
            }
            (std::mem::take(&mut st.queue), st.ending)
        };
        self.write_line(msgs);
        if !ending {
            self.check_backlog();
        }
    }

    fn change(
        self: &Rc<Self>,
        connection_id: &str,
        stream_id: &str,
        ver: u64,
        change: &StoreChange,
        msg: &dyn Fn() -> Message,
    ) {
        {
            let st = self.st.borrow();
            if st.dead || st.ending || !matches_filter(&self.filter, stream_id) {
                return;
            }
        }
        let is_ended = matches!(change, StoreChange::Ended);
        {
            let mut st = self.st.borrow_mut();
            if st.coalescing {
                st.dirty_since.get_or_insert_with(perf_now);
                if st.dirty_set.insert(connection_id.to_string()) {
                    st.dirty.push(connection_id.to_string());
                }
                if is_ended {
                    st.pending_closed.set(connection_id, ver);
                }
                return;
            }
        }
        let known = self
            .st
            .borrow()
            .known
            .get(connection_id)
            .map(|k| k.sent_ver);
        let Some(sent_ver) = known else {
            // P9 D14, every change type: an unknown connection gets its `stream` first, which already contains the change.
            // Not visible yet (changes before the primary's first segment): nothing to send, `stream` follows later.
            let Some(snap) = self.ctx.store.snapshot(connection_id) else {
                return;
            };
            self.push(stream_message(connection_id, &snap));
            self.st.borrow_mut().known.insert(
                connection_id.to_string(),
                Known {
                    closed_sent: false,
                    removed: false,
                    sent_ver: snap.ver,
                },
            );
            if is_ended {
                self.push(closed_message(connection_id, ver));
                if let Some(k) = self.st.borrow_mut().known.get_mut(connection_id) {
                    k.closed_sent = true;
                }
            }
            return;
        };
        // One store operation reports several changes after applying all of them (`rendition_added`, `init`,
        // `segment_start`): when the `stream` message above was taken in the middle, the rest is already contained in it.
        // `closed` is always sent.
        if !is_ended && ver <= sent_ver {
            return;
        }
        self.push(msg());
        if is_ended {
            if let Some(k) = self.st.borrow_mut().known.get_mut(connection_id) {
                k.closed_sent = true;
            }
        }
    }

    /// P10 D10: a recording message is timely only: queued as is, dropped while coalescing, never part of a snapshot.
    fn recording(self: &Rc<Self>, stream_id: &str, msg: &Message) {
        {
            let st = self.st.borrow();
            if st.dead || st.ending || st.coalescing || !matches_filter(&self.filter, stream_id) {
                return;
            }
        }
        self.push(msg.clone());
    }

    fn removed(&self, connection_id: &str) {
        let mut st = self.st.borrow_mut();
        if st.dead || st.ending {
            return;
        }
        if st.dirty_set.remove(connection_id) {
            st.dirty.retain(|d| d != connection_id); // the state is gone
        }
        match st.known.get(connection_id).map(|k| k.closed_sent) {
            None => {
                st.pending_closed.delete(connection_id); // never known: nothing to close
            }
            Some(true) => {
                st.known.remove(connection_id);
            }
            Some(false) => {
                if let Some(k) = st.known.get_mut(connection_id) {
                    k.removed = true;
                }
            }
        }
    }

    // ------------------------------------------------------------ coalescing (§5.2, §5.3)

    fn check_backlog(self: &Rc<Self>) {
        if self.st.borrow().coalescing || !self.writable() || !self.backlog() {
            return;
        }
        self.clear_heartbeat();
        let len = self.res.writable_length();
        let me = Rc::clone(self);
        let wd = evloop::set_interval(WATCHDOG_INTERVAL_MS, move || me.watch());
        let mut st = self.st.borrow_mut();
        st.coalescing = true;
        st.last_length = len;
        st.last_progress_at = (self.ctx.mono)();
        st.drained = false;
        st.watchdog = Some(wd);
    }

    fn leave_coalescing(self: &Rc<Self>) {
        {
            let mut st = self.st.borrow_mut();
            st.coalescing = false;
            st.dirty_since = None;
            if let Some(w) = st.watchdog.take() {
                evloop::clear_timeout(w);
            }
        }
        self.arm_heartbeat();
    }

    /// §5.3: a decrease of writableLength (or a drain event) is progress.
    fn watch(self: &Rc<Self>) {
        let stalled = {
            let mut st = self.st.borrow_mut();
            if st.dead {
                return;
            }
            let now = (self.ctx.mono)();
            let len = self.res.writable_length();
            if len < st.last_length || st.drained {
                st.last_progress_at = now;
            }
            st.last_length = len;
            st.drained = false;
            (now - st.last_progress_at >= self.ctx.no_progress_ms)
                .then_some((now - st.last_progress_at, len))
        };
        if let Some((no_progress, len)) = stalled {
            let mut f: Vec<(&str, Value)> = vec![("subscription", json!(self.id))];
            f.extend(self.filter_fields());
            f.push(("noProgressMs", json!(no_progress)));
            f.push(("writableLength", json!(len)));
            self.ctx.logger.warn("metadata subscription stalled", &f);
            self.destroy("stalled");
        }
    }

    fn resume(self: &Rc<Self>) {
        if !self.writable() {
            return;
        }
        loop {
            let mut msgs: Vec<Message> = Vec::new();
            {
                let mut st = self.st.borrow_mut();
                if st.dirty.is_empty() {
                    break;
                }
                // `for (const id of this.dirty) { this.dirty.delete(id); ... if (msgs.length >= n) break; }`
                let ids: Vec<String> = st.dirty.clone();
                for id in ids {
                    st.dirty.retain(|d| *d != id);
                    st.dirty_set.remove(&id);
                    let Some(snap) = self.ctx.store.snapshot(&id) else {
                        continue;
                    };
                    msgs.push(stream_message(&id, &snap));
                    match st.known.get_mut(&id) {
                        Some(k) => k.sent_ver = snap.ver,
                        None => {
                            st.known.insert(
                                id,
                                Known {
                                    closed_sent: false,
                                    removed: false,
                                    sent_ver: snap.ver,
                                },
                            );
                        }
                    }
                    if msgs.len() >= self.ctx.n {
                        break;
                    }
                }
            }
            self.write_line(msgs);
            if self.backlog() {
                return; // wait for the next drain
            }
        }
        let mut closed: Vec<Message> = Vec::new();
        {
            let mut st = self.st.borrow_mut();
            let pending = std::mem::take(&mut st.pending_closed.items);
            for (id, ver) in pending {
                let mut delete = false;
                if let Some(k) = st.known.get_mut(&id) {
                    if !k.closed_sent {
                        closed.push(closed_message(&id, ver));
                        k.closed_sent = true;
                    }
                    delete = k.removed;
                }
                if delete {
                    st.known.remove(&id);
                }
            }
        }
        // Known connections that were removed after their closed message was sent are already deleted by removed().
        self.leave_coalescing();
        self.write_chunked(closed);
        if self.st.borrow().ending {
            self.end_response();
        } else {
            self.check_backlog();
        }
    }

    // ------------------------------------------------------------ end

    /// Hub close (§6.2 4a): send what is pending, then end the response.
    fn finish(self: &Rc<Self>) {
        let coalescing = {
            let mut st = self.st.borrow_mut();
            if st.dead || st.ending {
                return;
            }
            st.ending = true;
            st.reason = "shutdown".to_string();
            st.coalescing
        };
        self.clear_heartbeat();
        if coalescing {
            if self.writable() && !self.backlog() {
                self.resume();
            }
            return; // otherwise resume() runs on drain and ends the response
        }
        self.flush();
        self.end_response();
    }

    fn end_response(&self) {
        if self.writable() {
            self.res.end();
        }
    }

    fn destroy(self: &Rc<Self>, reason: &str) {
        {
            let mut st = self.st.borrow_mut();
            if st.dead {
                return;
            }
            st.reason = reason.to_string();
        }
        self.res.destroy();
        self.cleanup();
    }

    fn cleanup(self: &Rc<Self>) {
        let reason = {
            let mut st = self.st.borrow_mut();
            if st.dead {
                return;
            }
            st.dead = true;
            for t in [
                st.batch_timer.take(),
                st.watchdog.take(),
                st.heartbeat_timer.take(),
            ]
            .into_iter()
            .flatten()
            {
                evloop::clear_timeout(t);
            }
            st.queue.clear();
            st.dirty.clear();
            st.dirty_set.clear();
            st.pending_closed.items.clear();
            st.reason.clone()
        };
        if let Some(h) = self.hub.upgrade() {
            h.subs.borrow_mut().retain(|s| !Rc::ptr_eq(s, self));
        }
        let known = self.st.borrow().known.len();
        let mut f: Vec<(&str, Value)> = vec![("subscription", json!(self.id))];
        f.extend(self.filter_fields());
        f.push(("reason", json!(reason)));
        f.push(("known", json!(known)));
        f.push(("durationMs", json!((self.ctx.mono)() - self.started_at)));
        self.ctx.logger.info("metadata subscription closed", &f);
        self.st.borrow_mut().known.clear();
        self.done.set(true);
        if let Some(h) = self.hub.upgrade() {
            h.done_notify.notify_waiters();
        }
    }
}

struct HubInner {
    subs: RefCell<Vec<Rc<Subscription>>>,
    closing: Cell<bool>,
    next_id: Cell<u64>,
    ctx: Rc<HubCtx>,
    done_notify: Notify,
}

#[derive(Clone)]
pub struct MetadataHub {
    inner: Rc<HubInner>,
}

impl MetadataHub {
    /// Error (Node: `RangeError`): `backlog_threshold_bytes` below 65536.
    pub fn new(opts: MetadataHubOptions) -> Result<MetadataHub, String> {
        let threshold = opts
            .backlog_threshold_bytes
            .unwrap_or(DEFAULT_BACKLOG_THRESHOLD_BYTES);
        if threshold < MIN_BACKLOG_THRESHOLD_BYTES {
            return Err(format!(
                "backlogThresholdBytes must be >= {MIN_BACKLOG_THRESHOLD_BYTES}"
            ));
        }
        let m = &opts.metadata;
        Ok(MetadataHub {
            inner: Rc::new(HubInner {
                subs: RefCell::new(Vec::new()),
                closing: Cell::new(false),
                next_id: Cell::new(0),
                done_notify: Notify::new(),
                ctx: Rc::new(HubCtx {
                    node_id: opts.node_id,
                    boot_id: opts.boot_id,
                    n: m.batch_max_messages as usize,
                    t: m.batch_max_wait_ms as f64,
                    no_progress_ms: m.no_progress_timeout_ms as i64,
                    heartbeat_ms: m.heartbeat_interval_ms as f64,
                    threshold: threshold as usize,
                    store: opts.store,
                    logger: opts.logger,
                    mono: opts.mono.unwrap_or_else(mono_clock),
                }),
            }),
        })
    }

    pub fn subscription_count(&self) -> usize {
        self.inner.subs.borrow().len()
    }

    /// Read-only internal state of every subscription.
    pub fn stats(&self) -> Vec<SubscriptionStats> {
        self.subs().iter().map(|s| s.stats()).collect()
    }

    /// Live state of every subscription, for the metrics scrape (series disappear with the subscription).
    pub fn subscription_metrics(&self) -> Vec<SubscriptionMetrics> {
        let now = perf_now();
        self.subs().iter().map(|s| s.metrics(now)).collect()
    }

    fn subs(&self) -> Vec<Rc<Subscription>> {
        self.inner.subs.borrow().clone()
    }

    /// P10 D10: forwards a recorder notification; no `ver`, works for connections the subscriptions do not know.
    /// The recorder calls this (main.ts: `notify`).
    pub fn recording(&self, _connection_id: &str, stream_id: &str, message: &RecordingMessage) {
        if self.inner.closing.get() || self.inner.subs.borrow().is_empty() {
            return;
        }
        let msg = message.to_message();
        for s in self.subs() {
            s.recording(stream_id, &msg);
        }
    }

    fn change_inner(&self, connection_id: &str, stream_id: &str, ver: u64, change: &StoreChange) {
        if self.inner.closing.get() || self.inner.subs.borrow().is_empty() {
            return;
        }
        let built: RefCell<Option<Message>> = RefCell::new(None);
        let msg = || {
            built
                .borrow_mut()
                .get_or_insert_with(|| change_message(connection_id, ver, change))
                .clone()
        };
        for s in self.subs() {
            s.change(connection_id, stream_id, ver, change, &msg);
        }
    }

    // ------------------------------------------------------------ requests

    /// `handleSubscribe`: reads the body, answers errors, or starts the subscription.
    pub fn handle_subscribe(&self, req: Request, res: ResponseHandle) {
        if self.inner.closing.get() {
            return send_error(&res, 503, "shutting_down", &[]);
        }
        let remote = req.remote_address.clone();
        let me = self.clone();
        req.body.read_all(MAX_SUBSCRIBE_BODY_BYTES, move |r| {
            me.subscribe_body(res, remote, r)
        });
    }

    fn subscribe_body(&self, res: ResponseHandle, remote: String, r: Result<Vec<u8>, BodyError>) {
        let text = match r {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(BodyError::TooLarge) => {
                return send_error(&res, 413, "payload_too_large", &[("Connection", "close")]);
            }
            Err(BodyError::Aborted) => return, // the client went away
        };
        let Some(filter) = parse_subscribe_body(&text) else {
            return send_error(&res, 400, "invalid_body", &[]);
        };
        if self.inner.closing.get() {
            return send_error(&res, 503, "shutting_down", &[]);
        }
        if res.destroyed() {
            return;
        }
        res.write_head(
            200,
            vec![
                ("Content-Type".into(), "application/x-ndjson".into()),
                ("Cache-Control".into(), "no-store".into()),
            ],
        );
        let id = self.inner.next_id.get() + 1;
        self.inner.next_id.set(id);
        let sub = Subscription::new(
            Rc::clone(&self.inner.ctx),
            res,
            format!("s{id}"),
            remote,
            filter,
            Rc::downgrade(&self.inner),
        );
        self.inner.subs.borrow_mut().push(Rc::clone(&sub));
        sub.start();
    }

    /// Design §6.2 4a: enters closing at once, lets every subscription send what is pending and end, and resolves when
    /// every response finished or closed; at the deadline the remaining responses are destroyed.
    pub async fn close(&self, timeout_ms: u64) {
        self.inner.closing.set(true);
        let subs = self.subs();
        for s in &subs {
            s.finish();
        }
        if subs.is_empty() {
            return;
        }
        let deadline = Rc::new(Cell::new(false));
        let timer = {
            let (d, inner) = (Rc::clone(&deadline), Rc::clone(&self.inner));
            evloop::set_timeout_oneshot(timeout_ms as f64, move || {
                d.set(true);
                inner.done_notify.notify_waiters();
            })
        };
        loop {
            let n = self.inner.done_notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if subs.iter().all(|s| s.done.get()) || deadline.get() {
                break;
            }
            n.await;
        }
        let all_done = subs.iter().all(|s| s.done.get());
        evloop::clear_timeout(timer);
        if !all_done {
            let remaining: Vec<Rc<Subscription>> = subs
                .iter()
                .filter(|s| self.inner.subs.borrow().iter().any(|x| Rc::ptr_eq(x, s)))
                .cloned()
                .collect();
            self.inner.ctx.logger.warn(
                "metadata flush deadline reached",
                &[("subscriptions", json!(remaining.len()))],
            );
            for s in remaining {
                s.destroy("deadline");
            }
        }
    }
}

impl StoreObserver for MetadataHub {
    fn change(
        &self,
        connection_id: &str,
        stream_id: &str,
        ver: u64,
        change: &StoreChange,
    ) -> Result<(), String> {
        self.change_inner(connection_id, stream_id, ver, change);
        Ok(())
    }

    fn removed(&self, connection_id: &str, _stream_id: &str) -> Result<(), String> {
        if self.inner.closing.get() {
            return Ok(());
        }
        for s in self.subs() {
            s.removed(connection_id);
        }
        Ok(())
    }
}

impl SubscribeHandler for MetadataHub {
    fn handle_subscribe(&self, req: Request, res: ResponseHandle) {
        MetadataHub::handle_subscribe(self, req, res);
    }
}
