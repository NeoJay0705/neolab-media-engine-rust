//! R1.4 / R1.5 unit tests of `neolab_media_engine::listen`: the accept-error log rate limiter (injected monotonic clock) and
//! the bind helper (backlog, address fallback, error values).

use std::time::{Duration, Instant};

use neolab_media_engine::listen::{ACCEPT_ERROR_LOG_INTERVAL, AcceptErrorLog, bind_listener};

#[test]
fn accept_error_log_first_logs_then_counts_then_logs_after_5s() {
    assert_eq!(ACCEPT_ERROR_LOG_INTERVAL, Duration::from_secs(5));
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut l = AcceptErrorLog::new();
    // The first error logs, with count 1.
    assert_eq!(l.record(at(0)), Some(1));
    // Errors within 5 s are counted, not logged (the 10 ms back-off gives about one per 10 ms).
    assert_eq!(l.record(at(10)), None);
    assert_eq!(l.record(at(20)), None);
    assert_eq!(l.record(at(4_999)), None);
    // The next log is the first error at or after 5 s; the count covers the errors since the previous line, itself included.
    assert_eq!(l.record(at(5_000)), Some(4));
    // The interval restarts at the logged line.
    assert_eq!(l.record(at(5_010)), None);
    assert_eq!(l.record(at(9_999)), None);
    assert_eq!(l.record(at(10_000)), Some(3));
    // A long quiet period: the next error logs at once with count 1.
    assert_eq!(l.record(at(60_000)), Some(1));
}

#[test]
fn accept_error_log_limiters_are_independent() {
    let t0 = Instant::now();
    let (mut a, mut b) = (AcceptErrorLog::new(), AcceptErrorLog::new());
    assert_eq!(a.record(t0), Some(1));
    assert_eq!(a.record(t0), None);
    assert_eq!(b.record(t0), Some(1));
}

#[tokio::test]
async fn bind_listener_binds_ephemeral_port_and_reports_addr_in_use() {
    let l = bind_listener("127.0.0.1", 0).await.unwrap();
    let port = l.local_addr().unwrap().port();
    assert_ne!(port, 0);
    let e = bind_listener("127.0.0.1", port).await.unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EADDRINUSE));
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
    // `localhost` may resolve to ::1 and 127.0.0.1: the first address that binds wins.
    let l2 = bind_listener("localhost", 0).await.unwrap();
    assert!(l2.local_addr().unwrap().port() != 0);
}

#[tokio::test]
async fn bind_listener_lookup_failure_has_no_os_error() {
    let e = bind_listener("host name with spaces.invalid", 80)
        .await
        .unwrap_err();
    assert_eq!(e.raw_os_error(), None);
}
