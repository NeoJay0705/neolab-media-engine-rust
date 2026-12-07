//! Engine task spawning with fail-fast panics (reliability requirement R1.3, design D3).
//!
//! Tokio catches a panic inside a spawned task and silently drops the task. For the `evloop` driver this would reset the
//! scheduler (every pending timer lost) while the process keeps running. Every engine task therefore starts through
//! [`spawn`]: the future is polled inside `catch_unwind`; a panic goes to the uncaught handler (`engine::run` installs one
//! that logs and exits with code 1). Without a handler (library use, tests) the panic is re-raised unchanged.
//!
//! `catch_unwind` sites that turn an error into a connection close are untouched: they catch before the panic reaches
//! the task. `tokio::task::spawn_local` must not be used elsewhere in `src/` (`tests/task_spawn_scan.rs`).

use std::any::Any;
use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;

use tokio::task::JoinHandle;

type Handler = Rc<dyn Fn(&str)>;

thread_local! {
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
}

/// Installs the handler called with the message of a panic that escapes a task (this thread only: the engine has one
/// thread). It normally does not return (`log::exit(1)`). Replaces a previous handler.
pub fn set_uncaught_handler(h: impl Fn(&str) + 'static) {
    HANDLER.with(|c| *c.borrow_mut() = Some(Rc::new(h)));
}

/// Removes the handler (tests): panics are re-raised again.
pub fn clear_uncaught_handler() {
    HANDLER.with(|c| *c.borrow_mut() = None);
}

/// Message of a panic payload: `String` or `&str`, else `"unknown panic"`.
pub fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else {
        "unknown panic".to_owned()
    }
}

/// `tokio::task::spawn_local` with the uncaught-panic guard. Needs a `LocalSet`, like `spawn_local`.
///
/// After a panic that was passed to the handler (which returned) the task never completes: its future is kept, not
/// dropped, because its state is not trusted and its destructors could reset shared state (for example the `evloop`
/// `DriverGuard`).
pub fn spawn<F: Future + 'static>(fut: F) -> JoinHandle<F::Output> {
    tokio::task::spawn_local(async move {
        let mut fut = pin!(fut);
        let mut dead = false;
        poll_fn(move |cx| {
            if dead {
                return Poll::Pending;
            }
            match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
                Ok(p) => p,
                Err(payload) => match HANDLER.with(|c| c.borrow().clone()) {
                    Some(h) => {
                        dead = true;
                        h(&panic_message(&*payload));
                        Poll::Pending
                    }
                    None => resume_unwind(payload),
                },
            }
        })
        .await
    })
}
