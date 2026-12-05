//! Engine event-loop layer (design P3). No Node source file: this module reproduces the ordering rules of Node's
//! timers, microtasks and `setImmediate` on the single engine thread (tokio `current_thread` + `LocalSet`).
//!
//! Rules reproduced:
//! - Timers are kept in a min-heap keyed by (deadline in whole ms, creation sequence); one tokio sleep drives it.
//!   Timers with the same deadline fire in creation order. Each fired timer runs as a top-level callback, so its
//!   microtasks run before the next timer.
//! - A delay that is not in `1..=2147483647` (NaN, 0, negative, too large) becomes 1 ms; a fractional delay is
//!   truncated (`lib/internal/timers.js`: `after *= 1; if (!(after >= 1 && after <= TIMEOUT_MAX)) after = 1`, lists are
//!   keyed by `Math.trunc(msecs)`).
//! - Like libuv, the loop time is cached: every timer created while a callback runs starts from the same loop time (taken
//!   when the top-level callback started); outside any callback the current time is used. A timer created in a callback
//!   never fires in the same timers pass (its delay is at least 1 ms).
//! - An interval is re-armed after its callback, from the loop time of the pass (`start = getLibuvNow()` before the
//!   callback), unless the callback cleared it or refreshed it.
//! - `refresh_timeout` is `Timeout.refresh()`: it restarts the delay from now, also for a timer that already fired
//!   (it fires again) — the RTMP stall timer relies on this; after `clear_timeout` it does nothing.
//! - Microtasks (`queue_microtask`) are drained after every top-level callback ([`run_callback`], a timer, an immediate),
//!   FIFO, including those queued while draining. Queued outside a callback they run on the next turn of the executor.
//! - `set_immediate` callbacks run after the due timers of the current pass (Node: check phase after the timers phase),
//!   each followed by a microtask drain; one queued by an immediate runs in the next pass.
//!
//! The scheduler is thread-local state plus one driver task (`spawn_local`), started by the first call. All functions must
//! be called on the engine thread inside a tokio runtime with a `LocalSet`. When the `LocalSet` is dropped the driver is
//! dropped and the scheduler state (pending timers, microtasks, immediates) is discarded, so a new runtime on the same
//! thread starts clean. Time comes from `tokio::time`, so tests can use `start_paused`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

/// Node's `TIMEOUT_MAX`.
const TIMEOUT_MAX: f64 = 2_147_483_647.0;

/// Handle of a timer (`Timeout` object). Valid for `clear_timeout` and `refresh_timeout`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerId(u64);

type TimerCb = Rc<RefCell<Box<dyn FnMut()>>>;

struct TimerRec {
    delay_ms: u64,
    repeat: bool,
    /// Removed from the table when it has fired (cannot be refreshed afterwards).
    oneshot: bool,
    cb: TimerCb,
    /// Key in the queue while pending.
    key: Option<(u64, u64)>,
}

struct State {
    origin: Instant,
    /// Loop time (ms since `origin`) cached while a top-level callback runs.
    loop_now: u64,
    depth: usize,
    seq: u64,
    next_id: u64,
    queue: BTreeMap<(u64, u64), TimerId>,
    timers: HashMap<TimerId, TimerRec>,
    microtasks: VecDeque<Box<dyn FnOnce()>>,
    immediates: VecDeque<Box<dyn FnOnce()>>,
    driver_alive: bool,
}

impl State {
    fn new() -> State {
        State {
            origin: Instant::now(),
            loop_now: 0,
            depth: 0,
            seq: 0,
            next_id: 0,
            queue: BTreeMap::new(),
            timers: HashMap::new(),
            microtasks: VecDeque::new(),
            immediates: VecDeque::new(),
            driver_alive: false,
        }
    }

    fn now_ms(&self) -> u64 {
        Instant::now()
            .saturating_duration_since(self.origin)
            .as_millis() as u64
    }

    /// The time a timer created now starts from.
    fn start_ms(&self) -> u64 {
        if self.depth > 0 {
            self.loop_now
        } else {
            self.now_ms()
        }
    }

    fn arm(&mut self, id: TimerId, start: u64) {
        let seq = self.seq;
        self.seq += 1;
        let rec = self.timers.get_mut(&id).expect("armed timer exists");
        let key = (start + rec.delay_ms, seq);
        rec.key = Some(key);
        self.queue.insert(key, id);
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::new());
    static WAKE: Rc<Notify> = Rc::new(Notify::new());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

fn wake() {
    WAKE.with(|n| n.notify_one());
}

/// Resets the scheduler when the driver task goes away (LocalSet dropped).
struct DriverGuard;

impl Drop for DriverGuard {
    fn drop(&mut self) {
        let old = STATE.with(|s| std::mem::replace(&mut *s.borrow_mut(), State::new()));
        drop(old);
    }
}

fn ensure_driver() {
    if with(|s| s.driver_alive) {
        return;
    }
    // No driver means no pending timers (a dead driver reset the state): only the clock origin is renewed, because a new
    // runtime has its own clock. A callback may be running (depth > 0): its loop time restarts at the new origin.
    with(|s| {
        s.origin = Instant::now();
        s.loop_now = 0;
    });
    let notify = WAKE.with(Rc::clone);
    // The guard travels inside the future, so it is dropped even when the future is never polled.
    tokio::task::spawn_local(driver(notify, DriverGuard));
    with(|s| s.driver_alive = true);
}

/// `TIMEOUT_MAX` clamp of Node, then truncation to whole ms.
fn clamp_delay(ms: f64) -> u64 {
    let after = if (1.0..=TIMEOUT_MAX).contains(&ms) {
        ms
    } else {
        1.0
    };
    after.trunc() as u64
}

fn add_timer(ms: f64, repeat: bool, oneshot: bool, cb: Box<dyn FnMut()>) -> TimerId {
    ensure_driver();
    let id = with(|s| {
        let id = TimerId(s.next_id);
        s.next_id += 1;
        s.timers.insert(
            id,
            TimerRec {
                delay_ms: clamp_delay(ms),
                repeat,
                oneshot,
                cb: Rc::new(RefCell::new(cb)),
                key: None,
            },
        );
        let start = s.start_ms();
        s.arm(id, start);
        id
    });
    wake();
    id
}

/// `setTimeout(cb, ms)`. The handle stays valid after the timer fired (it can be refreshed) until `clear_timeout`.
pub fn set_timeout(ms: f64, cb: impl FnMut() + 'static) -> TimerId {
    add_timer(ms, false, false, Box::new(cb))
}

/// `setTimeout` for a callback that runs once and is never refreshed: the timer is forgotten after it fired.
pub fn set_timeout_oneshot(ms: f64, cb: impl FnOnce() + 'static) -> TimerId {
    let mut cb = Some(cb);
    add_timer(
        ms,
        false,
        true,
        Box::new(move || {
            if let Some(f) = cb.take() {
                f();
            }
        }),
    )
}

/// `setInterval(cb, ms)`.
pub fn set_interval(ms: f64, cb: impl FnMut() + 'static) -> TimerId {
    add_timer(ms, true, false, Box::new(cb))
}

/// `clearTimeout` / `clearInterval`. Idempotent; also valid for a timer that already fired.
pub fn clear_timeout(id: TimerId) {
    // The record (and its callback) is dropped outside the state borrow: a drop may call back into this module.
    let removed = with(|s| {
        let rec = s.timers.remove(&id)?;
        if let Some(key) = rec.key {
            s.queue.remove(&key);
        }
        Some(rec)
    });
    drop(removed);
}

/// `Timeout.refresh()`: restarts the delay from now. A timer that fired is armed again; a cleared timer is left alone.
/// Returns whether the timer exists.
pub fn refresh_timeout(id: TimerId) -> bool {
    let found = with(|s| {
        let Some(rec) = s.timers.get_mut(&id) else {
            return false;
        };
        if let Some(key) = rec.key.take() {
            s.queue.remove(&key);
        }
        let start = s.start_ms();
        s.arm(id, start);
        true
    });
    if found {
        wake();
    }
    found
}

/// Number of pending timers (armed, not cleared, not fired): `vi.getTimerCount()` of the Node tests.
pub fn active_timer_count() -> usize {
    with(|s| s.queue.len())
}

/// Number of timer records kept: the pending ones and the fired ones that were not forgotten (`set_timeout` keeps its record
/// until `clear_timeout`, so that it can be refreshed). A leak check for code that forgets to clear a timer.
pub fn timer_table_len() -> usize {
    with(|s| s.timers.len())
}

/// `queueMicrotask(cb)`.
pub fn queue_microtask(cb: impl FnOnce() + 'static) {
    ensure_driver();
    let outside = with(|s| {
        s.microtasks.push_back(Box::new(cb));
        s.depth == 0
    });
    if outside {
        wake();
    }
}

/// `setImmediate(cb)`.
pub fn set_immediate(cb: impl FnOnce() + 'static) {
    ensure_driver();
    with(|s| s.immediates.push_back(Box::new(cb)));
    wake();
}

struct DepthGuard;

impl Drop for DepthGuard {
    fn drop(&mut self) {
        with(|s| s.depth -= 1);
    }
}

/// Enters a callback; the outermost one fixes the cached loop time (`now`, or the current time).
fn enter(now: Option<u64>) -> DepthGuard {
    with(|s| {
        if s.depth == 0 {
            s.loop_now = now.unwrap_or_else(|| s.now_ms());
        }
        s.depth += 1;
    });
    DepthGuard
}

/// Runs `f` as a top-level callback, then drains the microtasks (FIFO, including those queued while draining) while still
/// inside the callback. A nested call only runs `f`.
fn run_top<R>(now: Option<u64>, f: impl FnOnce() -> R) -> R {
    let outermost = with(|s| s.depth == 0);
    let _g = enter(now);
    let r = f();
    if outermost {
        while let Some(m) = with(|s| s.microtasks.pop_front()) {
            m();
        }
    }
    r
}

/// Runs a top-level callback (socket read, HTTP request, timer, ...) and then drains the microtasks, before anything
/// else runs. A nested call only runs `f`; the outermost call drains.
pub fn run_callback<R>(f: impl FnOnce() -> R) -> R {
    run_top(None, f)
}

/// One timers pass: every timer due at the loop time of the pass, in (deadline, creation) order.
fn run_due_timers() {
    let pass_now = with(|s| s.now_ms());
    loop {
        let next = with(|s| {
            let (&key, &id) = s.queue.iter().next()?;
            if key.0 > pass_now {
                return None;
            }
            s.queue.remove(&key);
            let rec = s.timers.get_mut(&id).expect("queued timer exists");
            rec.key = None;
            Some((id, rec.cb.clone(), rec.repeat, rec.oneshot))
        });
        let Some((id, cb, repeat, oneshot)) = next else {
            break;
        };
        // The callback runs as a top-level callback with the loop time of this pass; its microtasks follow at once.
        run_top(Some(pass_now), || (cb.borrow_mut())());
        let forgotten = with(|s| {
            let rec = s.timers.get(&id)?; // None: cleared by its own callback
            if repeat && rec.key.is_none() {
                s.arm(id, pass_now);
                None
            } else if oneshot {
                s.timers.remove(&id)
            } else {
                None
            }
        });
        drop(forgotten);
    }
}

/// The immediates queued when the pass starts (one queued by an immediate runs in the next pass).
fn run_immediates() {
    let n = with(|s| s.immediates.len());
    for _ in 0..n {
        let Some(cb) = with(|s| s.immediates.pop_front()) else {
            break;
        };
        run_top(None, cb);
    }
}

async fn driver(notify: Rc<Notify>, guard: DriverGuard) {
    let _guard = guard;
    loop {
        run_top(None, || {});
        run_due_timers();
        run_immediates();
        let (busy, next) = with(|s| {
            (
                !s.microtasks.is_empty() || !s.immediates.is_empty(),
                s.queue.keys().next().map(|k| k.0),
            )
        });
        if busy {
            tokio::task::yield_now().await;
            continue;
        }
        match next {
            Some(deadline_ms) => {
                let at = with(|s| s.origin + Duration::from_millis(deadline_ms));
                let _ = tokio::time::timeout_at(at, notify.notified()).await;
            }
            None => notify.notified().await,
        }
    }
}

/// Why a signal was aborted: the `name` and `message` of `signal.reason` (a `DOMException` or an `Error`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbortReason {
    pub name: String,
    pub message: String,
}

struct SignalInner {
    tx: tokio::sync::watch::Sender<bool>,
    reason: RefCell<Option<AbortReason>>,
    /// The task of `AbortSignal::timeout`; stopped when the signal is aborted or dropped.
    timer: RefCell<Option<tokio::task::AbortHandle>>,
}

impl Drop for SignalInner {
    fn drop(&mut self) {
        if let Some(t) = self.timer.get_mut().take() {
            t.abort();
        }
    }
}

/// `AbortSignal` (the part the engine uses): can be aborted once, wakes everything waiting on it. The first abort fixes
/// the reason (`signal.reason`); later aborts change nothing.
#[derive(Clone)]
pub struct AbortSignal {
    inner: Rc<SignalInner>,
}

impl Default for AbortSignal {
    fn default() -> Self {
        AbortSignal::new()
    }
}

impl AbortSignal {
    pub fn new() -> AbortSignal {
        AbortSignal {
            inner: Rc::new(SignalInner {
                tx: tokio::sync::watch::channel(false).0,
                reason: RefCell::new(None),
                timer: RefCell::new(None),
            }),
        }
    }

    fn abort_reason(&self, name: &str, message: &str) {
        if self.is_aborted() {
            return;
        }
        *self.inner.reason.borrow_mut() = Some(AbortReason {
            name: name.to_string(),
            message: message.to_string(),
        });
        if let Some(t) = self.inner.timer.borrow_mut().take() {
            t.abort();
        }
        self.inner.tx.send_replace(true);
    }

    /// `AbortController.abort()` without a reason: the reason is the `AbortError` `DOMException`. Idempotent.
    pub fn abort(&self) {
        self.abort_reason("AbortError", "This operation was aborted");
    }

    /// `AbortController.abort(new Error(reason))`: the reason is an `Error` with this message. Idempotent.
    pub fn abort_with(&self, reason: &str) {
        self.abort_reason("Error", reason);
    }

    /// `AbortSignal.timeout(ms)`: aborts after `ms` with the `TimeoutError` `DOMException`. Needs a `LocalSet`. The timer
    /// is not an `evloop` timer (Node's is not visible to the program either) and ends with the last clone of the signal.
    pub fn timeout(ms: u64) -> AbortSignal {
        let s = AbortSignal::new();
        let weak = Rc::downgrade(&s.inner);
        let task = tokio::task::spawn_local(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let Some(inner) = weak.upgrade() {
                let s = AbortSignal { inner };
                s.abort_reason("TimeoutError", "The operation was aborted due to timeout");
            }
        });
        *s.inner.timer.borrow_mut() = Some(task.abort_handle());
        s
    }

    pub fn is_aborted(&self) -> bool {
        *self.inner.tx.borrow()
    }

    /// `signal.reason`: `None` while not aborted.
    pub fn reason(&self) -> Option<AbortReason> {
        self.inner.reason.borrow().clone()
    }

    /// `signal.throwIfAborted()`: the reason as the error once aborted.
    pub fn throw_if_aborted(&self) -> Result<(), AbortReason> {
        match self.reason() {
            Some(r) => Err(r),
            None => Ok(()),
        }
    }

    /// Completes once the signal is aborted (at once when it already is).
    pub async fn aborted(&self) {
        let mut rx = self.inner.tx.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
}
