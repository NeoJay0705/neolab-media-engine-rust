//! Shutdown watchdog (requirement R1.9, design D9): a thread that ends the process when the shutdown takes longer than its
//! budget, e.g. because a peer stopped reading and a close await never finishes. It holds no engine state.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::log::{self, LogLevel};

/// Watchdog state. `Expired` is set by the watchdog thread under the lock, before `on_expire` runs, so a `cancel` that
/// comes later can tell that the expiry action is (about to be) running.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Armed,
    Cancelled,
    Expired,
}

/// Cancels a running watchdog. Dropping the handle does not cancel it (a normal `log::exit` ends the process anyway).
pub struct WatchdogHandle {
    state: Arc<(Mutex<State>, Condvar)>,
}

impl WatchdogHandle {
    /// Cancels the watchdog: its thread ends without calling its action. Returns `true` when the watchdog is cancelled
    /// (the transition Armed -> Cancelled; also when it was already cancelled, so the call is idempotent), and `false`
    /// when it already expired: then `on_expire` runs or ran, and the caller must not end the process itself.
    #[must_use = "false means the watchdog expired and its action runs: the caller must not end the process itself"]
    pub fn cancel(&self) -> bool {
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        let cancelled = match *st {
            State::Armed => {
                *st = State::Cancelled;
                true
            }
            State::Cancelled => true,
            State::Expired => false,
        };
        drop(st);
        self.state.1.notify_all();
        cancelled
    }
}

/// Starts the thread `shutdown-watchdog`: after `budget` it runs `on_expire` once, unless cancelled before (see [`WatchdogHandle::cancel`]).
pub fn start_shutdown_watchdog(
    budget: Duration,
    on_expire: impl FnOnce() + Send + 'static,
) -> WatchdogHandle {
    let state = Arc::new((Mutex::new(State::Armed), Condvar::new()));
    let s = Arc::clone(&state);
    let spawned = std::thread::Builder::new()
        .name("shutdown-watchdog".to_string())
        .spawn(move || {
            let deadline = Instant::now() + budget;
            let mut st = s.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *st == State::Cancelled {
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                st =
                    s.1.wait_timeout(st, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
            }
            // Still under the lock: a `cancel` from now on returns false.
            *st = State::Expired;
            drop(st);
            on_expire();
        });
    // Without a thread there is no watchdog; the shutdown then relies on its own timeouts.
    drop(spawned);
    WatchdogHandle { state }
}

/// The engine's watchdog: on expiry an `error` line `shutdown deadline exceeded` and `log::exit(1)`.
pub fn start_engine_shutdown_watchdog(budget: Duration) -> WatchdogHandle {
    start_shutdown_watchdog(budget, move || {
        log::log_from_any_thread(
            LogLevel::Error,
            "shutdown deadline exceeded",
            vec![("budgetMs".to_string(), json!(budget.as_millis() as u64))],
        );
        log::exit(1);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[test]
    fn cancel_before_deadline_returns_true_and_on_expire_never_runs() {
        let ran = Arc::new(AtomicUsize::new(0));
        let r = Arc::clone(&ran);
        let (tx, rx) = mpsc::channel::<()>();
        // A long budget: the cancel below lands first even on a loaded machine.
        let h = start_shutdown_watchdog(Duration::from_secs(30), move || {
            r.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });
        assert!(h.cancel());
        assert!(h.cancel(), "cancel is idempotent");
        // The thread ends and drops `on_expire` (and its sender) without calling it.
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancel_after_expiry_returns_false_and_on_expire_ran_once() {
        let ran = Arc::new(AtomicUsize::new(0));
        let r = Arc::clone(&ran);
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let h = start_shutdown_watchdog(Duration::from_millis(20), move || {
            r.fetch_add(1, Ordering::SeqCst);
            started_tx.send(()).unwrap();
            // Keeps on_expire running (like the exit's log flush) while the cancel below lands.
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!h.cancel(), "cancel after the expiry must report false");
        assert!(!h.cancel());
        release_tx.send(()).unwrap();
        // `on_expire` returned and was dropped with its sender: it ran once and will not run again.
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(10)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }
}
