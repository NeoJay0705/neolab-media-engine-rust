//! R1.3 (design D3): a panic that escapes an engine task reaches the uncaught handler (in the binary: log line, stderr
//! line, exit code 1); without a handler the panic is re-raised as before. The process-level exit is covered here at the
//! unit level (the handler records instead of exiting): the binary has no way to trigger a panic on demand.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use neolab_media_engine::evloop::{queue_microtask, set_immediate, set_timeout};
use neolab_media_engine::task;
use tokio::task::LocalSet;
use tokio::time::sleep;

fn recorder() -> Rc<RefCell<Vec<String>>> {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let s = Rc::clone(&seen);
    task::set_uncaught_handler(move |m| s.borrow_mut().push(m.to_owned()));
    seen
}

#[tokio::test(start_paused = true)]
async fn panicking_task_calls_handler_with_message() {
    LocalSet::new()
        .run_until(async {
            let seen = recorder();
            // String payload (`panic!` with format args) and &str payload.
            task::spawn(async {
                sleep(Duration::from_millis(1)).await;
                panic!("boom {}", 1);
            });
            task::spawn(async { std::panic::panic_any("static boom") });
            task::spawn(async { std::panic::panic_any(42_u32) });
            sleep(Duration::from_millis(10)).await;
            let mut got = seen.borrow().clone();
            got.sort();
            assert_eq!(got, ["boom 1", "static boom", "unknown panic"]);
            task::clear_uncaught_handler();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn non_panicking_task_returns_output_and_handler_not_called() {
    LocalSet::new()
        .run_until(async {
            let seen = recorder();
            let h = task::spawn(async {
                sleep(Duration::from_millis(1)).await;
                7
            });
            assert_eq!(h.await.unwrap(), 7);
            assert!(seen.borrow().is_empty());
            task::clear_uncaught_handler();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn panic_in_evloop_callbacks_reaches_handler() {
    LocalSet::new()
        .run_until(async {
            let seen = recorder();
            set_timeout(5.0, || panic!("timer boom"));
            sleep(Duration::from_millis(20)).await;
            assert_eq!(*seen.borrow(), ["timer boom"]);
            task::clear_uncaught_handler();
        })
        .await;
    // The immediate and microtask paths run on the same driver task; each on a fresh driver.
    for kind in ["immediate", "microtask"] {
        LocalSet::new()
            .run_until(async move {
                let seen = recorder();
                match kind {
                    "immediate" => set_immediate(|| panic!("immediate boom")),
                    _ => queue_microtask(|| panic!("microtask boom")),
                }
                sleep(Duration::from_millis(20)).await;
                assert_eq!(*seen.borrow(), [format!("{kind} boom")]);
                task::clear_uncaught_handler();
            })
            .await;
    }
}

#[tokio::test(start_paused = true)]
async fn without_handler_the_panic_is_reraised_to_the_join_handle() {
    LocalSet::new()
        .run_until(async {
            task::clear_uncaught_handler();
            let err = task::spawn(async { panic!("plain boom") })
                .await
                .unwrap_err();
            assert!(err.is_panic());
            let payload = err.into_panic();
            assert_eq!(payload.downcast_ref::<&str>(), Some(&"plain boom"));
            // A `resume_unwind` payload (js_throw) keeps its type too.
            let err =
                task::spawn(async { std::panic::resume_unwind(Box::new("thrown".to_string())) })
                    .await
                    .unwrap_err();
            assert_eq!(
                err.into_panic()
                    .downcast_ref::<String>()
                    .map(String::as_str),
                Some("thrown")
            );
        })
        .await;
}
