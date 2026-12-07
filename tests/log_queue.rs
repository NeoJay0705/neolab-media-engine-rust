//! R1.1 (design D1): the log queue never blocks the pusher, drops what does not fit (counted), keeps the order, and emits one
//! `log lines dropped` warning once the queue is empty again. A writer that blocks until released stands for a stalled stdout.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use neolab_media_engine::log::{LogLevel, LogQueue};
use serde_json::Value;

/// 2026-01-02T03:04:05.000Z
const NOW: i64 = 1_767_323_045_000;

/// A writer that blocks in `write` until `release` is called; everything written is kept.
#[derive(Clone)]
struct Gated {
    open: Arc<(Mutex<bool>, Condvar)>,
    out: Arc<Mutex<Vec<u8>>>,
    entered: Arc<AtomicBool>,
}

impl Gated {
    fn new(open: bool) -> Gated {
        Gated {
            open: Arc::new((Mutex::new(open), Condvar::new())),
            out: Arc::default(),
            entered: Arc::default(),
        }
    }
    /// Closes the gate again; the next `write` blocks.
    fn block(&self) {
        *self.open.0.lock().unwrap() = false;
        self.entered.store(false, Ordering::SeqCst);
    }
    fn release(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }
    /// Waits until the writer thread is inside `write` (blocked, with its line taken from the queue).
    fn wait_entered(&self) {
        let t = Instant::now();
        while !self.entered.load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(5), "writer never started");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn text(&self) -> String {
        String::from_utf8(self.out.lock().unwrap().clone()).unwrap()
    }
    fn lines(&self) -> Vec<String> {
        self.text().lines().map(str::to_string).collect()
    }
}

impl Write for Gated {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.entered.store(true, Ordering::SeqCst);
        let mut open = self.open.0.lock().unwrap();
        while !*open {
            open = self.open.1.wait(open).unwrap();
        }
        drop(open);
        self.out.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn queue(capacity: usize, w: &Gated) -> LogQueue {
    LogQueue::with_writer(capacity, w.clone(), || NOW)
}

/// Blocked writer, capacity 9 bytes: the line in the writer's hands does not count, three 3-byte lines fit, the others are
/// dropped and counted; pushes never wait. After the release: order kept, then exactly one warning with the right count.
#[test]
fn overflow_is_dropped_counted_and_reported_once_in_order() {
    let w = Gated::new(false);
    let q = queue(9, &w);
    let started = Instant::now();
    q.push("l0\n");
    w.wait_entered();
    for i in 1..=6 {
        q.push(&format!("l{i}\n"));
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "push must not wait for the writer"
    );
    assert_eq!(q.dropped_total(), 3, "l4, l5, l6 do not fit");
    assert!(w.text().is_empty());
    w.release();
    assert!(q.flush(Duration::from_secs(5)));
    let lines = w.lines();
    assert_eq!(&lines[..4], ["l0", "l1", "l2", "l3"]);
    assert_eq!(lines.len(), 5, "one warning only: {lines:?}");
    let warn: Value = serde_json::from_str(&lines[4]).unwrap();
    assert_eq!(
        lines[4],
        r#"{"ts":"2026-01-02T03:04:05.000Z","level":"warn","msg":"log lines dropped","count":3}"#
    );
    assert_eq!(warn["count"], 3);
    assert_eq!(q.dropped_total(), 3);
}

/// The count of a warning covers the drops since the previous warning; the total keeps growing.
#[test]
fn each_warning_counts_since_the_previous_one() {
    let w = Gated::new(true);
    let q = queue(3, &w);
    // A line longer than the capacity can never be queued.
    q.push("too long for the queue\n");
    assert!(q.flush(Duration::from_secs(5)));
    assert_eq!(q.dropped_total(), 1);
    assert_eq!(w.lines().len(), 1);
    assert!(w.lines()[0].ends_with(r#""msg":"log lines dropped","count":1}"#));
    // Two more drops while the writer is blocked: one warning for both.
    w.block();
    q.push("a\n");
    w.wait_entered();
    q.push("too long again\n");
    q.push("and again 1234\n");
    w.release();
    assert!(q.flush(Duration::from_secs(5)));
    assert_eq!(q.dropped_total(), 3);
    let lines = w.lines();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[1], "a");
    assert!(lines[2].ends_with(r#""msg":"log lines dropped","count":2}"#));
}

/// The warning is written only when the configured level allows `warn`; the counter still counts.
#[test]
fn no_warning_when_the_level_is_error() {
    let w = Gated::new(false);
    let q = queue(3, &w);
    q.set_min_level(LogLevel::Error);
    q.push("l0\n");
    w.wait_entered();
    q.push("l1\n");
    q.push("l2\n"); // dropped
    w.release();
    assert!(q.flush(Duration::from_secs(5)));
    assert_eq!(w.lines(), ["l0", "l1"]);
    assert_eq!(q.dropped_total(), 1);
}

/// `flush` returns false at the timeout while the writer is blocked, and true once it is released.
#[test]
fn flush_times_out_while_blocked_and_succeeds_after_release() {
    let w = Gated::new(false);
    let q = queue(100, &w);
    assert!(
        q.flush(Duration::from_millis(10)),
        "an empty queue is flushed"
    );
    q.push("a\n");
    q.push("b\n");
    let t = Instant::now();
    assert!(!q.flush(Duration::from_millis(150)));
    let waited = t.elapsed();
    assert!(
        waited >= Duration::from_millis(140) && waited < Duration::from_secs(2),
        "{waited:?}"
    );
    w.release();
    assert!(q.flush(Duration::from_secs(5)));
    assert_eq!(w.lines(), ["a", "b"]);
}

/// A writer that reports `WouldBlock` a few times: the rest of the line is retried, the lines stay whole and in order.
#[test]
fn would_block_is_retried_with_the_rest_of_the_line() {
    struct Flaky {
        out: Arc<Mutex<Vec<u8>>>,
        calls: usize,
    }
    impl Write for Flaky {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            match self.calls % 3 {
                1 => Err(io::ErrorKind::WouldBlock.into()),
                _ => {
                    // Short write: two bytes at most.
                    let n = buf.len().min(2);
                    self.out.lock().unwrap().extend_from_slice(&buf[..n]);
                    Ok(n)
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let out = Arc::new(Mutex::new(Vec::new()));
    let q = LogQueue::with_writer(
        1000,
        Flaky {
            out: Arc::clone(&out),
            calls: 0,
        },
        || NOW,
    );
    q.push("hello world\n");
    q.push("second line\n");
    assert!(q.flush(Duration::from_secs(5)));
    assert_eq!(
        String::from_utf8(out.lock().unwrap().clone()).unwrap(),
        "hello world\nsecond line\n"
    );
    assert_eq!(q.dropped_total(), 0);
}
