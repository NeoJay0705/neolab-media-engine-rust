//! Port of `node:src/recording/recorder.ts`: records the HLS output of the connections that asked for it to object storage
//! (P10 D3–D11). One per node; it observes the `HlsStore`.
//!
//! Rust shape (M4 addendum M4-D3 – M4-D6):
//!  - `Rc<Recorder>` with `RefCell` state. Items, connections and init records sit in maps keyed by an id that grows with
//!    creation; every iteration is in creation order (Node `Set` / `Map` insertion order). A `RefCell` borrow is never held
//!    across a callback (`notify`, `onDropped`, `onUploadFailure`, the logger, the object store, the store).
//!  - Each upload attempt calls `ObjectStore::put` synchronously (as Node does) and awaits the future in a `task::spawn`
//!    task; the result is handled inside `evloop::run_callback` (a promise continuation, design P3). Releasing an item only
//!    aborts its `AbortSignal`; it does not cancel the task.
//!  - The index tick, the request timeout, the back-off and the close deadline are `evloop` timers. One injectable monotonic
//!    clock (`mono`, R1.7) serves both reads of the retry limit (first attempt and check); it is never a wall-clock value.
//!  - Timer and attempt callbacks hold a `Weak<Recorder>` and ids, never an `Rc` of an item or a connection.
//!  - The index body is the `JSON.stringify` of the Node object (key order as Node, numbers through `jsfmt`).
//!  - `ObjectStore::put` cannot throw synchronously (it returns a future), so the Node `catch (e) { finish(e, true) }` around
//!    the call has no counterpart.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use serde_json::{Map, Value, json};

use crate::config::RecordingConfig;
use crate::evloop::{self, AbortSignal, TimerId};
use crate::hls::store::{HlsStore, RenditionState, StoreChange, StoreObserver};
use crate::jsfmt::json_stringify;
use crate::log::{Logger, MonoClock, mono_clock};
use crate::metadata::messages::{RecordingMessage, base_of, rendition_base_of};

use super::storage::{ObjectStore, PutOptions};

/// What the recorder needs of the store (`Pick<HlsStore, "getRendition">`).
pub trait RecorderStore {
    fn get_rendition(&self, connection_id: &str, rendition: &str) -> Option<Rc<RenditionState>>;
}

impl RecorderStore for HlsStore {
    fn get_rendition(&self, connection_id: &str, rendition: &str) -> Option<Rc<RenditionState>> {
        HlsStore::get_rendition(self, connection_id, rendition)
    }
}

/// `notify`: `(connectionId, streamId, message)`.
pub type Notify = Rc<dyn Fn(&str, &str, RecordingMessage)>;

/// `RecorderOptions`. `recording.storage` is not used by the recorder (Node: `Pick<RecordingConfig, ...>`).
pub struct RecorderOptions {
    pub store: Rc<dyn RecorderStore>,
    pub object_store: Rc<dyn ObjectStore>,
    /// Normalized storage prefix: "" or ending in "/".
    pub prefix: String,
    pub recording: RecordingConfig,
    pub node_id: String,
    pub boot_id: String,
    pub notify: Notify,
    /// Each dropped segment (not a gap).
    pub on_dropped: Option<Rc<dyn Fn()>>,
    /// Each failed upload attempt (media and index).
    pub on_upload_failure: Option<Rc<dyn Fn()>>,
    pub logger: Option<Logger>,
    /// Monotonic milliseconds for the retry limit (R1.7); default: [`mono_clock`]. Differences only.
    pub mono: Option<MonoClock>,
}

/// P10 D4.
const CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
/// P10 D6.
const BACKOFF_FIRST_MS: f64 = 1000.0;
const BACKOFF_MAX_MS: f64 = 10000.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum InitState {
    Pending,
    Uploaded,
    Dropped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemState {
    Waiting,
    Queued,
    Inflight,
    Backoff,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Init,
    Segment,
    Index,
}

#[derive(Clone)]
struct InitEntry {
    rendition: String,
    version: u32,
    key: String,
}

#[derive(Clone)]
struct SegEntry {
    rendition: String,
    msn: u64,
    /// `uploaded`, `dropped` or `gap`.
    status: &'static str,
    key: Option<String>,
    init_version: u32,
    discontinuity: bool,
    program_date_time: i64,
    duration_sec: f64,
}

struct InitRec {
    state: InitState,
    /// Segment items waiting for this init (outside the FIFO), by item id.
    waiters: Vec<u64>,
    entry: InitEntry,
}

struct SegStart {
    init_version: u32,
    discontinuity: bool,
    program_date_time: i64,
}

/// What an index carries, restored when a periodic one is dropped.
struct Take {
    inits: Vec<InitEntry>,
    segs: Vec<SegEntry>,
    final_: bool,
}

struct Item {
    kind: Kind,
    /// Connection id (map key of `State::conns`).
    conn: u64,
    key: String,
    /// The parts of the body (a segment is its list of part `Bytes`, design §4).
    body: Vec<Bytes>,
    len: u64,
    content_type: &'static str,
    state: ItemState,
    /// Time of the first attempt (D6).
    first_at: Option<i64>,
    failures: u32,
    /// Identifies the current attempt; a stale attempt result is ignored.
    token: u64,
    backoff_timer: Option<TimerId>,
    request_timer: Option<TimerId>,
    abort: Option<AbortSignal>,
    /// init: its own record; segment: the record of the init it needs (absent: unknown, no dependency).
    init_rec: Option<u64>,
    /// segment: the entry to report.
    seg: Option<SegEntry>,
    /// index: what it carries.
    take: Option<Take>,
}

struct Conn {
    id: String,
    stream_id: String,
    /// At least one store change was seen.
    visible: bool,
    /// The store reported `ended` (or close() treats it so).
    ended: bool,
    final_started: bool,
    rseq: u64,
    next_seq: u64,
    /// Items (inits and segments) not settled.
    unsettled: u64,
    /// Segment entries of the connection, settled so far (the final index's `total`).
    total: u64,
    starts: HashMap<String, SegStart>,
    /// `"<rendition>:<version>"` -> init record id (a later init with the same key replaces the entry, as Node's `Map.set`).
    inits: HashMap<String, u64>,
    /// Every init record created for this connection (freed with it).
    init_ids: Vec<u64>,
    /// Entries settled since the last written index (the only per-entry state kept).
    pending_inits: Vec<InitEntry>,
    pending_segs: Vec<SegEntry>,
    /// The index write in flight (queued, in flight or backing off): item id.
    index: Option<u64>,
}

/// The promise `close()` returns: resolved by `finishClose`.
struct CloseShared {
    done: Cell<bool>,
    wakers: RefCell<Vec<Waker>>,
}

/// The future of `close()`; every call returns one that resolves with the same event.
#[derive(Clone)]
pub struct CloseWait(Rc<CloseShared>);

impl Future for CloseWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0.done.get() {
            Poll::Ready(())
        } else {
            let mut wakers = self.0.wakers.borrow_mut();
            if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
                wakers.push(cx.waker().clone());
            }
            drop(wakers);
            Poll::Pending
        }
    }
}

struct State {
    /// Creation order (Node `Map` insertion order).
    conns: BTreeMap<u64, Conn>,
    conn_by_id: HashMap<String, u64>,
    next_conn: u64,
    /// Every item not done, in creation order (Node `Set`).
    items: BTreeMap<u64, Item>,
    next_item: u64,
    inits: BTreeMap<u64, InitRec>,
    next_init: u64,
    /// D5: ready items, FIFO.
    ready: VecDeque<u64>,
    inflight: u64,
    bytes: u64,
    tick_timer: Option<TimerId>,
    closing: bool,
    /// The close deadline passed: nothing is written any more.
    aborted: bool,
    close_promise: Option<Rc<CloseShared>>,
    close_deadline: Option<TimerId>,
}

/// Test-only view of what the recorder still holds (RO checks, M4 addendum §3).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldCounts {
    pub conns: usize,
    pub items: usize,
    pub inits: usize,
    pub ready: usize,
    pub bytes: u64,
    pub tick_timer: bool,
    pub close_deadline: bool,
}

pub struct Recorder {
    o: RecorderOptions,
    mono: MonoClock,
    me: Weak<Recorder>,
    st: RefCell<State>,
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

impl StoreObserver for Recorder {
    fn change(
        &self,
        connection_id: &str,
        stream_id: &str,
        ver: u64,
        change: &StoreChange,
    ) -> Result<(), String> {
        Recorder::change(self, connection_id, stream_id, ver, change);
        Ok(())
    }

    fn removed(&self, connection_id: &str, stream_id: &str) -> Result<(), String> {
        Recorder::removed(self, connection_id, stream_id);
        Ok(())
    }
}

impl Recorder {
    pub fn new(mut o: RecorderOptions) -> Rc<Recorder> {
        let mono = o.mono.take().unwrap_or_else(mono_clock);
        Rc::new_cyclic(|me| Recorder {
            o,
            mono,
            me: me.clone(),
            st: RefCell::new(State {
                conns: BTreeMap::new(),
                conn_by_id: HashMap::new(),
                next_conn: 0,
                items: BTreeMap::new(),
                next_item: 0,
                inits: BTreeMap::new(),
                next_init: 0,
                ready: VecDeque::new(),
                inflight: 0,
                bytes: 0,
                tick_timer: None,
                closing: false,
                aborted: false,
                close_promise: None,
                close_deadline: None,
            }),
        })
    }

    // ------------------------------------------------------------ public

    /// Called before any store change of a recorded connection.
    pub fn track(&self, connection_id: &str, stream_id: &str) {
        let arm = {
            let mut st = self.st.borrow_mut();
            if st.closing || st.conn_by_id.contains_key(connection_id) {
                return;
            }
            let key = st.next_conn;
            st.next_conn += 1;
            st.conn_by_id.insert(connection_id.to_string(), key);
            st.conns.insert(
                key,
                Conn {
                    id: connection_id.to_string(),
                    stream_id: stream_id.to_string(),
                    visible: false,
                    ended: false,
                    final_started: false,
                    rseq: 0,
                    next_seq: 0,
                    unsettled: 0,
                    total: 0,
                    starts: HashMap::new(),
                    inits: HashMap::new(),
                    init_ids: Vec::new(),
                    pending_inits: Vec::new(),
                    pending_segs: Vec::new(),
                    index: None,
                },
            );
            st.tick_timer.is_none()
        };
        if arm {
            let w = self.me.clone();
            let t = evloop::set_interval(self.o.recording.index_interval_ms as f64, move || {
                if let Some(r) = w.upgrade() {
                    r.tick();
                }
            });
            self.st.borrow_mut().tick_timer = Some(t);
        }
    }

    /// RTMP lifecycle close (D9): a connection that never had a store change is forgotten.
    pub fn closed(&self, connection_id: &str) {
        let key = {
            let st = self.st.borrow();
            let Some(&key) = st.conn_by_id.get(connection_id) else {
                return;
            };
            if st.conns[&key].visible {
                return;
            }
            key
        };
        self.forget(key);
    }

    pub fn change(&self, connection_id: &str, stream_id: &str, _ver: u64, change: &StoreChange) {
        let ckey = {
            let mut st = self.st.borrow_mut();
            if st.closing {
                return;
            }
            let Some(&ckey) = st.conn_by_id.get(connection_id) else {
                return;
            };
            let c = st.conns.get_mut(&ckey).expect("conn of conn_by_id");
            c.visible = true;
            c.stream_id = stream_id.to_string();
            ckey
        };
        match change {
            StoreChange::Init {
                rendition, version, ..
            } => self.on_init(ckey, rendition, *version),
            StoreChange::SegmentStart {
                rendition,
                msn,
                init_version,
                discontinuity,
                program_date_time,
            } => {
                let mut st = self.st.borrow_mut();
                if let Some(c) = st.conns.get_mut(&ckey) {
                    c.starts.insert(
                        format!("{rendition}:{msn}"),
                        SegStart {
                            init_version: *init_version,
                            discontinuity: *discontinuity,
                            program_date_time: *program_date_time,
                        },
                    );
                }
            }
            StoreChange::SegmentEnd {
                rendition,
                msn,
                duration_sec,
                gap,
                ..
            } => self.on_segment_end(ckey, rendition, *msn, *duration_sec, *gap),
            StoreChange::Ended => {
                if let Some(c) = self.st.borrow_mut().conns.get_mut(&ckey) {
                    c.ended = true;
                }
                self.maybe_finalize(ckey);
            }
            _ => {}
        }
    }

    pub fn removed(&self, _connection_id: &str, _stream_id: &str) {}

    /// D5: bytes of every held item.
    pub fn buffer_bytes(&self) -> u64 {
        self.st.borrow().bytes
    }

    /// D11. Calling it again returns the same result.
    pub fn close(&self, timeout_ms: u64) -> CloseWait {
        let tick;
        let shared = {
            let mut st = self.st.borrow_mut();
            if let Some(p) = &st.close_promise {
                return CloseWait(Rc::clone(p));
            }
            st.closing = true;
            tick = st.tick_timer.take();
            let shared = Rc::new(CloseShared {
                done: Cell::new(false),
                wakers: RefCell::new(Vec::new()),
            });
            st.close_promise = Some(Rc::clone(&shared));
            shared
        };
        if let Some(t) = tick {
            evloop::clear_timeout(t);
        }
        let keys: Vec<u64> = self.st.borrow().conns.keys().copied().collect();
        for ckey in keys {
            let visible = match self.st.borrow().conns.get(&ckey) {
                Some(c) => c.visible,
                None => continue,
            };
            if !visible {
                self.forget(ckey);
            } else {
                if let Some(c) = self.st.borrow_mut().conns.get_mut(&ckey) {
                    c.ended = true;
                }
                self.maybe_finalize(ckey);
            }
        }
        if self.st.borrow().conns.is_empty() {
            self.finish_close();
            return CloseWait(shared);
        }
        let w = self.me.clone();
        let t = evloop::set_timeout_oneshot(timeout_ms as f64, move || {
            if let Some(r) = w.upgrade() {
                r.abort_all();
            }
        });
        self.st.borrow_mut().close_deadline = Some(t);
        CloseWait(shared)
    }

    /// Test-only (RO checks): what the recorder still holds.
    #[doc(hidden)]
    pub fn held_counts(&self) -> HeldCounts {
        let st = self.st.borrow();
        HeldCounts {
            conns: st.conns.len().max(st.conn_by_id.len()),
            items: st.items.len(),
            inits: st.inits.len(),
            ready: st.ready.len(),
            bytes: st.bytes,
            tick_timer: st.tick_timer.is_some(),
            close_deadline: st.close_deadline.is_some(),
        }
    }

    // ------------------------------------------------------------ helpers

    fn warn(&self, msg: &str, fields: &[(&str, Value)]) {
        if let Some(l) = &self.o.logger {
            l.warn(msg, fields);
        }
    }

    /// `notify` inside the try/catch of `send`.
    fn send(&self, connection_id: &str, stream_id: &str, m: RecordingMessage) {
        let r = catch_unwind(AssertUnwindSafe(|| {
            (self.o.notify)(connection_id, stream_id, m)
        }));
        if let Err(p) = r
            && let Some(l) = &self.o.logger
        {
            l.error(
                "recording notify failed",
                &[("error", json!(panic_message(&*p)))],
            );
        }
    }

    // ------------------------------------------------------------ changes

    fn on_init(&self, ckey: u64, rendition: &str, version: u32) {
        let (cid, key, rec_id) = {
            let mut st = self.st.borrow_mut();
            let Some(c) = st.conns.get(&ckey) else {
                return;
            };
            let cid = c.id.clone();
            let key = format!(
                "{}{}init-{version}.mp4",
                self.o.prefix,
                rendition_base_of(&cid, rendition)
            );
            let rec_id = st.next_init;
            st.next_init += 1;
            st.inits.insert(
                rec_id,
                InitRec {
                    state: InitState::Pending,
                    waiters: Vec::new(),
                    entry: InitEntry {
                        rendition: rendition.to_string(),
                        version,
                        key: key.clone(),
                    },
                },
            );
            let c = st.conns.get_mut(&ckey).expect("conn");
            c.inits.insert(format!("{rendition}:{version}"), rec_id);
            c.init_ids.push(rec_id);
            (cid, key, rec_id)
        };
        let src = self
            .o
            .store
            .get_rendition(&cid, rendition)
            .and_then(|r| r.get_init(version));
        let Some(src) = src else {
            self.warn(
                "recording: init bytes missing",
                &[
                    ("connectionId", json!(cid)),
                    ("rendition", json!(rendition)),
                    ("version", json!(version)),
                ],
            );
            if let Some(r) = self.st.borrow_mut().inits.get_mut(&rec_id) {
                r.state = InitState::Dropped;
            }
            return;
        };
        // Always admitted (D5). Store inits are never mutated: no copy.
        let item = self.new_item(Kind::Init, ckey, key, vec![src], "video/mp4");
        {
            let mut st = self.st.borrow_mut();
            st.items.get_mut(&item).expect("item").init_rec = Some(rec_id);
            st.conns.get_mut(&ckey).expect("conn").unsettled += 1;
        }
        self.enqueue(item);
        self.pump();
    }

    fn on_segment_end(&self, ckey: u64, rendition: &str, msn: u64, duration_sec: f64, gap: bool) {
        let sk = format!("{rendition}:{msn}");
        let (cid, start) = {
            let mut st = self.st.borrow_mut();
            let Some(c) = st.conns.get_mut(&ckey) else {
                return;
            };
            let start = c.starts.remove(&sk).unwrap_or(SegStart {
                init_version: 0,
                discontinuity: false,
                program_date_time: 0,
            });
            (c.id.clone(), start)
        };
        let entry = SegEntry {
            rendition: rendition.to_string(),
            msn,
            status: "dropped",
            key: None,
            init_version: start.init_version,
            discontinuity: start.discontinuity,
            program_date_time: start.program_date_time,
            duration_sec,
        };
        if gap {
            self.emit_segment(
                ckey,
                SegEntry {
                    status: "gap",
                    ..entry
                },
            );
            self.maybe_finalize(ckey);
            return;
        }
        let (rec_id, rec_state) = {
            let st = self.st.borrow();
            let rec_id = st
                .conns
                .get(&ckey)
                .and_then(|c| c.inits.get(&format!("{rendition}:{}", start.init_version)))
                .copied();
            (
                rec_id,
                rec_id.and_then(|r| st.inits.get(&r)).map(|r| r.state),
            )
        };
        if rec_state == Some(InitState::Dropped) {
            self.drop_now(ckey, entry);
            return;
        }
        let src = self
            .o
            .store
            .get_rendition(&cid, rendition)
            .and_then(|r| r.get_segment(msn));
        let Some(src) = src else {
            self.warn(
                "recording: segment bytes missing",
                &[
                    ("connectionId", json!(cid)),
                    ("rendition", json!(rendition)),
                    ("msn", json!(msn)),
                ],
            );
            self.drop_now(ckey, entry);
            return;
        };
        let len: u64 = src.iter().map(|b| b.len() as u64).sum();
        if self.st.borrow().bytes + len > self.o.recording.max_buffer_bytes {
            self.warn(
                "recording: buffer full, segment dropped",
                &[
                    ("connectionId", json!(cid)),
                    ("rendition", json!(rendition)),
                    ("msn", json!(msn)),
                    ("bytes", json!(len)),
                ],
            );
            self.drop_now(ckey, entry);
            return;
        }
        let key = format!(
            "{}{}seg-{msn}.m4s",
            self.o.prefix,
            rendition_base_of(&cid, rendition)
        );
        // getSegment returns the part list, independent of later eviction (D3): no copy.
        let item = self.new_item(Kind::Segment, ckey, key, src, "video/iso.segment");
        let wait = {
            let mut st = self.st.borrow_mut();
            let it = st.items.get_mut(&item).expect("item");
            it.seg = Some(entry);
            it.init_rec = rec_id;
            st.conns.get_mut(&ckey).expect("conn").unsettled += 1;
            if rec_state == Some(InitState::Pending) {
                let it = st.items.get_mut(&item).expect("item");
                it.state = ItemState::Waiting;
                let r = rec_id.expect("pending init has a record");
                st.inits.get_mut(&r).expect("init").waiters.push(item);
                true
            } else {
                false
            }
        };
        if !wait {
            self.enqueue(item);
            self.pump();
        }
    }

    // ------------------------------------------------------------ items and queue

    fn new_item(
        &self,
        kind: Kind,
        conn: u64,
        key: String,
        body: Vec<Bytes>,
        content_type: &'static str,
    ) -> u64 {
        let len: u64 = body.iter().map(|b| b.len() as u64).sum();
        let mut st = self.st.borrow_mut();
        let id = st.next_item;
        st.next_item += 1;
        st.bytes += len;
        st.items.insert(
            id,
            Item {
                kind,
                conn,
                key,
                body,
                len,
                content_type,
                state: ItemState::Queued,
                first_at: None,
                failures: 0,
                token: 0,
                backoff_timer: None,
                request_timer: None,
                abort: None,
                init_rec: None,
                seg: None,
                take: None,
            },
        );
        id
    }

    fn enqueue(&self, id: u64) {
        let mut st = self.st.borrow_mut();
        if let Some(it) = st.items.get_mut(&id) {
            it.state = ItemState::Queued;
            st.ready.push_back(id);
        }
    }

    fn pump(&self) {
        if self.st.borrow().aborted {
            return;
        }
        loop {
            let next = {
                let mut st = self.st.borrow_mut();
                if st.inflight >= self.o.recording.max_concurrent_uploads {
                    None
                } else {
                    st.ready.pop_front()
                }
            };
            match next {
                Some(id) => self.attempt(id),
                None => break,
            }
        }
    }

    fn attempt(&self, id: u64) {
        let now = (self.mono)();
        let ac = AbortSignal::new();
        let finished = Rc::new(Cell::new(false));
        let (token, key, body, content_type) = {
            let mut st = self.st.borrow_mut();
            st.inflight += 1;
            let Some(it) = st.items.get_mut(&id) else {
                st.inflight -= 1;
                return;
            };
            it.state = ItemState::Inflight;
            it.first_at.get_or_insert(now);
            it.token += 1;
            it.abort = Some(ac.clone());
            (it.token, it.key.clone(), it.body.clone(), it.content_type)
        };
        let timer = {
            let w = self.me.clone();
            let ac = ac.clone();
            let finished = Rc::clone(&finished);
            let ms = self.o.recording.request_timeout_ms;
            evloop::set_timeout_oneshot(ms as f64, move || {
                ac.abort();
                if let Some(r) = w.upgrade() {
                    r.finish(
                        id,
                        token,
                        &finished,
                        Err(format!("request timeout after {ms} ms")),
                    );
                }
            })
        };
        if let Some(it) = self.st.borrow_mut().items.get_mut(&id) {
            it.request_timer = Some(timer);
        }
        let fut = self.o.object_store.put(
            &key,
            body,
            PutOptions {
                content_type: content_type.to_string(),
                cache_control: CACHE_CONTROL.to_string(),
                signal: Some(ac),
            },
        );
        let w = self.me.clone();
        crate::task::spawn(async move {
            let r = fut.await;
            // The settle of the promise is a continuation: a top-level callback with its microtasks (design P3).
            evloop::run_callback(move || {
                if let Some(rec) = w.upgrade() {
                    rec.finish(id, token, &finished, r.map_err(|e| e.message));
                }
            });
        });
    }

    /// The `finish` closure of `attempt`.
    fn finish(&self, id: u64, token: u64, finished: &Cell<bool>, result: Result<(), String>) {
        if finished.replace(true) {
            return;
        }
        let timer = {
            let mut st = self.st.borrow_mut();
            match st.items.get_mut(&id) {
                Some(it) if it.token == token && it.state == ItemState::Inflight => {
                    it.abort = None;
                    it.request_timer.take()
                }
                _ => return,
            }
        };
        if let Some(t) = timer {
            evloop::clear_timeout(t);
        }
        match result {
            Err(e) => self.failed(id, &e),
            Ok(()) => self.settle(id, "uploaded"),
        }
        self.pump();
    }

    /// D6.
    fn failed(&self, id: u64, err: &str) {
        // The attempt is over: free its slot now (`release` frees the slot of an in-flight item only).
        let (key, failures, first_at) = {
            let mut st = self.st.borrow_mut();
            let Some(it) = st.items.get_mut(&id) else {
                return;
            };
            it.state = ItemState::Backoff;
            it.failures += 1;
            let info = (
                it.key.clone(),
                it.failures,
                it.first_at.expect("first attempt"),
            );
            st.inflight -= 1;
            info
        };
        if let Some(f) = &self.o.on_upload_failure {
            // a metric callback must not break the queue
            let _ = catch_unwind(AssertUnwindSafe(|| f()));
        }
        let now = (self.mono)();
        let limit = first_at + self.o.recording.retry_timeout_ms as i64;
        self.warn(
            "recording: upload failed",
            &[
                ("key", json!(key)),
                ("attempt", json!(failures)),
                ("error", json!(err)),
            ],
        );
        if now >= limit {
            self.settle(id, "dropped");
            return;
        }
        let delay = (BACKOFF_FIRST_MS * 2f64.powi(failures as i32 - 1))
            .min(BACKOFF_MAX_MS)
            .min((limit - now) as f64);
        let w = self.me.clone();
        let t = evloop::set_timeout_oneshot(delay, move || {
            if let Some(r) = w.upgrade() {
                r.backoff_fired(id);
            }
        });
        if let Some(it) = self.st.borrow_mut().items.get_mut(&id) {
            it.backoff_timer = Some(t);
        }
    }

    fn backoff_fired(&self, id: u64) {
        {
            let mut st = self.st.borrow_mut();
            match st.items.get_mut(&id) {
                Some(it) if it.state == ItemState::Backoff => it.backoff_timer = None,
                _ => return,
            }
        }
        self.enqueue(id);
        self.pump();
    }

    /// An item reached its final status (it is no longer held).
    fn settle(&self, id: u64, status: &'static str) {
        let Some(item) = self.release(id) else {
            return;
        };
        let ckey = item.conn;
        match item.kind {
            Kind::Init => {
                let rec_id = item.init_rec.expect("init record");
                let (msg, waiters) = {
                    let mut st = self.st.borrow_mut();
                    let rec = st.inits.get_mut(&rec_id).expect("init record");
                    rec.state = if status == "uploaded" {
                        InitState::Uploaded
                    } else {
                        InitState::Dropped
                    };
                    let waiters = std::mem::take(&mut rec.waiters);
                    let entry = rec.entry.clone();
                    let mut msg = None;
                    if let Some(c) = st.conns.get_mut(&ckey) {
                        c.unsettled -= 1;
                        if status == "uploaded" {
                            c.pending_inits.push(entry.clone());
                            c.rseq += 1;
                            msg = Some((
                                c.id.clone(),
                                c.stream_id.clone(),
                                RecordingMessage::Init {
                                    connection_id: c.id.clone(),
                                    stream_id: c.stream_id.clone(),
                                    rseq: c.rseq,
                                    rendition: entry.rendition,
                                    version: entry.version,
                                    key: entry.key,
                                },
                            ));
                        }
                    }
                    (msg, waiters)
                };
                if let Some((cid, sid, m)) = msg {
                    self.send(&cid, &sid, m);
                } else if status != "uploaded" {
                    let cid = self.conn_id(ckey);
                    self.warn(
                        "recording: init dropped",
                        &[("connectionId", json!(cid)), ("key", json!(item.key))],
                    );
                }
                for w in waiters {
                    if status == "uploaded" {
                        self.enqueue(w);
                    } else {
                        self.settle(w, "dropped");
                    }
                }
                self.maybe_finalize(ckey);
            }
            Kind::Segment => {
                if let Some(c) = self.st.borrow_mut().conns.get_mut(&ckey) {
                    c.unsettled -= 1;
                }
                let e = item.seg.expect("segment entry");
                if status == "uploaded" {
                    self.emit_segment(
                        ckey,
                        SegEntry {
                            status: "uploaded",
                            key: Some(item.key),
                            ..e
                        },
                    );
                } else {
                    self.emit_segment(
                        ckey,
                        SegEntry {
                            status: "dropped",
                            ..e
                        },
                    );
                }
                self.maybe_finalize(ckey);
            }
            Kind::Index => self.index_settled(ckey, item, status),
        }
        self.pump();
    }

    fn conn_id(&self, ckey: u64) -> String {
        self.st
            .borrow()
            .conns
            .get(&ckey)
            .map(|c| c.id.clone())
            .unwrap_or_default()
    }

    /// Detaches the item from the queue structures and releases its bytes; it is done (no longer in `items`). `None` when
    /// it was done already.
    fn release(&self, id: u64) -> Option<Item> {
        let mut item = {
            let mut st = self.st.borrow_mut();
            let item = st.items.remove(&id)?;
            match item.state {
                ItemState::Queued => {
                    if let Some(i) = st.ready.iter().position(|x| *x == id) {
                        st.ready.remove(i);
                    }
                }
                ItemState::Waiting => {
                    if let Some(r) = item.init_rec.and_then(|r| st.inits.get_mut(&r))
                        && let Some(i) = r.waiters.iter().position(|x| *x == id)
                    {
                        r.waiters.remove(i);
                    }
                }
                ItemState::Inflight => st.inflight -= 1,
                ItemState::Backoff => {}
            }
            st.bytes -= item.len;
            item
        };
        if item.state == ItemState::Inflight
            && let Some(a) = &item.abort
        {
            a.abort();
        }
        if let Some(t) = item.backoff_timer.take() {
            evloop::clear_timeout(t);
        }
        if let Some(t) = item.request_timer.take() {
            evloop::clear_timeout(t);
        }
        item.abort = None;
        Some(item)
    }

    // ------------------------------------------------------------ segment settlement and notification

    /// A segment dropped without ever being an item (D5: dropped init, memory limit, missing bytes).
    fn drop_now(&self, ckey: u64, entry: SegEntry) {
        self.emit_segment(
            ckey,
            SegEntry {
                status: "dropped",
                ..entry
            },
        );
        self.maybe_finalize(ckey);
    }

    /// Records the settled entry for the index, notifies (D7) and counts a drop.
    fn emit_segment(&self, ckey: u64, e: SegEntry) {
        {
            let mut st = self.st.borrow_mut();
            let Some(c) = st.conns.get_mut(&ckey) else {
                return;
            };
            c.total += 1;
            c.pending_segs.push(e.clone());
        }
        if e.status == "dropped"
            && let Some(f) = &self.o.on_dropped
        {
            // a metric callback must not break the queue
            let _ = catch_unwind(AssertUnwindSafe(|| f()));
        }
        let (cid, sid, rseq) = {
            let mut st = self.st.borrow_mut();
            let Some(c) = st.conns.get_mut(&ckey) else {
                return;
            };
            c.rseq += 1;
            (c.id.clone(), c.stream_id.clone(), c.rseq)
        };
        let m = RecordingMessage::Segment {
            connection_id: cid.clone(),
            stream_id: sid.clone(),
            rseq,
            rendition: e.rendition,
            msn: e.msn,
            status: e.status,
            key: e.key,
            init_version: e.init_version,
            discontinuity: e.discontinuity,
            program_date_time: e.program_date_time,
            duration_sec: e.duration_sec,
        };
        self.send(&cid, &sid, m);
    }

    // ------------------------------------------------------------ index (D8)

    fn tick(&self) {
        if self.st.borrow().closing {
            return;
        }
        let keys: Vec<u64> = self.st.borrow().conns.keys().copied().collect();
        for ckey in keys {
            let due = match self.st.borrow().conns.get(&ckey) {
                Some(c) => {
                    c.index.is_none()
                        && !c.final_started
                        && !(c.pending_inits.is_empty() && c.pending_segs.is_empty())
                }
                None => false,
            };
            if due {
                self.write_index(ckey, false);
            }
        }
    }

    /// The final index once the connection ended, every item settled and no index write is in flight.
    fn maybe_finalize(&self, ckey: u64) {
        {
            let mut st = self.st.borrow_mut();
            if st.aborted {
                return;
            }
            let Some(c) = st.conns.get_mut(&ckey) else {
                return;
            };
            if !c.ended || c.final_started || c.unsettled > 0 || c.index.is_some() {
                return;
            }
            c.final_started = true;
        }
        self.write_index(ckey, true);
    }

    fn write_index(&self, ckey: u64, final_: bool) {
        let (key, body, take) = {
            let mut st = self.st.borrow_mut();
            if st.aborted {
                return;
            }
            let Some(c) = st.conns.get_mut(&ckey) else {
                return;
            };
            let take = Take {
                inits: std::mem::take(&mut c.pending_inits),
                segs: std::mem::take(&mut c.pending_segs),
                final_,
            };
            let seq = c.next_seq;
            c.next_seq += 1;
            let mut doc = Map::new();
            doc.insert("version".into(), json!(1));
            doc.insert("nodeId".into(), json!(self.o.node_id));
            doc.insert("bootId".into(), json!(self.o.boot_id));
            doc.insert("connectionId".into(), json!(c.id));
            doc.insert("streamId".into(), json!(c.stream_id));
            doc.insert("seq".into(), json!(seq));
            doc.insert("complete".into(), json!(final_));
            if final_ {
                doc.insert("total".into(), json!(c.total));
            }
            doc.insert(
                "inits".into(),
                Value::Array(
                    take.inits
                        .iter()
                        .map(|i| json!({"rendition": i.rendition, "version": i.version, "key": i.key}))
                        .collect(),
                ),
            );
            doc.insert(
                "segments".into(),
                Value::Array(
                    take.segs
                        .iter()
                        .map(|s| {
                            let mut m = Map::new();
                            m.insert("rendition".into(), json!(s.rendition));
                            m.insert("msn".into(), json!(s.msn));
                            m.insert("status".into(), json!(s.status));
                            if let Some(k) = &s.key {
                                m.insert("key".into(), json!(k));
                            }
                            m.insert("initVersion".into(), json!(s.init_version));
                            m.insert("discontinuity".into(), json!(s.discontinuity));
                            m.insert("programDateTime".into(), json!(s.program_date_time));
                            m.insert("durationSec".into(), json!(s.duration_sec));
                            Value::Object(m)
                        })
                        .collect(),
                ),
            );
            let key = format!("{}{}index-{seq}.json", self.o.prefix, base_of(&c.id));
            let body = Bytes::from(json_stringify(&Value::Object(doc), &|_| false));
            (key, body, take)
        };
        let item = self.new_item(Kind::Index, ckey, key, vec![body], "application/json");
        {
            let mut st = self.st.borrow_mut();
            st.items.get_mut(&item).expect("item").take = Some(take);
            st.conns.get_mut(&ckey).expect("conn").index = Some(item);
        }
        self.enqueue(item);
        self.pump();
    }

    fn index_settled(&self, ckey: u64, mut item: Item, status: &str) {
        let take = item.take.take().expect("index take");
        let cid = {
            let mut st = self.st.borrow_mut();
            let Some(c) = st.conns.get_mut(&ckey) else {
                return;
            };
            c.index = None;
            if status == "dropped" && !take.final_ {
                // The entries go into the next index (new seq).
                let mut inits = take.inits;
                inits.append(&mut c.pending_inits);
                c.pending_inits = inits;
                let mut segs = take.segs;
                segs.append(&mut c.pending_segs);
                c.pending_segs = segs;
            }
            c.id.clone()
        };
        if status == "dropped" {
            self.warn(
                "recording: index dropped",
                &[
                    ("connectionId", json!(cid)),
                    ("key", json!(item.key)),
                    ("final", json!(take.final_)),
                ],
            );
        }
        if take.final_ {
            self.forget(ckey);
            return;
        }
        self.maybe_finalize(ckey);
    }

    // ------------------------------------------------------------ forgetting, deadline

    fn forget(&self, ckey: u64) {
        let (clear, finish) = {
            let mut st = self.st.borrow_mut();
            if let Some(c) = st.conns.remove(&ckey) {
                st.conn_by_id.remove(&c.id);
                for r in c.init_ids {
                    st.inits.remove(&r);
                }
            }
            let mut clear = None;
            if st.conns.is_empty() {
                clear = st.tick_timer.take();
            }
            (clear, st.closing && st.conns.is_empty())
        };
        if let Some(t) = clear {
            evloop::clear_timeout(t);
        }
        if finish {
            self.finish_close();
        }
    }

    /// `finishClose`: resolves the promise of `close()` (once) and clears its deadline.
    fn finish_close(&self) {
        let (shared, deadline) = {
            let mut st = self.st.borrow_mut();
            let Some(p) = st.close_promise.clone() else {
                return;
            };
            if p.done.get() {
                return;
            }
            (p, st.close_deadline.take())
        };
        if let Some(t) = deadline {
            evloop::clear_timeout(t);
        }
        shared.done.set(true);
        for w in shared.wakers.borrow_mut().drain(..) {
            w.wake();
        }
    }

    /// D11 deadline: abort in-flight requests, report every unsettled segment dropped, abandon unwritten indexes.
    fn abort_all(&self) {
        let ids: Vec<u64> = {
            let mut st = self.st.borrow_mut();
            st.aborted = true;
            st.close_deadline = None; // the timer that is running
            st.items.keys().copied().collect()
        };
        for id in ids {
            let kind = match self.st.borrow().items.get(&id) {
                Some(it) => it.kind,
                None => continue, // done
            };
            if kind == Kind::Index {
                if let Some(item) = self.release(id)
                    && let Some(c) = self.st.borrow_mut().conns.get_mut(&item.conn)
                {
                    c.index = None;
                }
            } else {
                self.settle(id, "dropped");
            }
        }
        {
            let mut st = self.st.borrow_mut();
            st.ready.clear();
            st.conns.clear();
            st.conn_by_id.clear();
            st.inits.clear();
        }
        self.finish_close();
    }
}
