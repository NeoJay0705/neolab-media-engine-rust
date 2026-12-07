//! Shutdown watchdog (requirement R1.9, design D9): a thread that ends the process when the shutdown takes longer than its
//! budget, e.g. because a peer stopped reading and a close await never finishes. It holds no engine state.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::log::{self, LogLevel};

/// Cancels a running watchdog. Dropping the handle does not cancel it (a normal `log::exit` ends the process anyway).
pub struct WatchdogHandle {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl WatchdogHandle {
    /// The watchdog thread ends without calling its action. No effect after it expired.
    pub fn cancel(&self) {
        *self.state.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.state.1.notify_all();
    }
}

/// Starts the thread `shutdown-watchdog`: after `budget` it runs `on_expire` once, unless cancelled before.
pub fn start_shutdown_watchdog(
    budget: Duration,
    on_expire: impl FnOnce() + Send + 'static,
) -> WatchdogHandle {
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let s = Arc::clone(&state);
    let spawned = std::thread::Builder::new()
        .name("shutdown-watchdog".to_string())
        .spawn(move || {
            let deadline = Instant::now() + budget;
            let mut cancelled = s.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *cancelled {
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                cancelled =
                    s.1.wait_timeout(cancelled, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
            }
            drop(cancelled);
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
