//! R1.9 (design D9): the shutdown watchdog.
//! - unit: the callback runs after the budget, never before; a cancelled watchdog never runs it;
//! - the engine's default action (error line + exit code 1) in a child process (this test binary, re-run);
//! - the binary: a normal SIGTERM exits 0 without the `shutdown deadline exceeded` line.
//!
//! A real hanging await in the binary could not be provoked: the HTTP, control, metrics and RTMP closes end connections on
//! their own grace (1 s) and every response write observes the kill signal, the events/metadata/recorder flushes have their
//! own timeouts. So the expiry through the binary is covered by the re-run test below, not by a stalled peer.

use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use neolab_media_engine::watchdog::{start_engine_shutdown_watchdog, start_shutdown_watchdog};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_neolab-media-engine");

#[test]
fn the_callback_runs_after_the_budget_and_not_before() {
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    let _h = start_shutdown_watchdog(Duration::from_millis(300), move || {
        tx.send(start.elapsed()).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "ran before the budget"
    );
    let at = rx.recv_timeout(Duration::from_secs(5)).expect("never ran");
    assert!(at >= Duration::from_millis(300), "{at:?}");
    assert!(at < Duration::from_millis(1500), "{at:?}");
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "ran twice"
    );
}

#[test]
fn a_cancelled_watchdog_never_calls_the_callback() {
    let (tx, rx) = mpsc::channel();
    let h = start_shutdown_watchdog(Duration::from_millis(200), move || {
        let _ = tx.send(());
    });
    std::thread::sleep(Duration::from_millis(50));
    h.cancel();
    // The thread ends and drops the sender without sending.
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(800)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn a_dropped_handle_does_not_cancel() {
    let (tx, rx) = mpsc::channel();
    drop(start_shutdown_watchdog(
        Duration::from_millis(100),
        move || {
            tx.send(()).unwrap();
        },
    ));
    rx.recv_timeout(Duration::from_secs(5)).expect("never ran");
}

/// Child side of `the_engine_action_logs_and_exits_1`: only runs when the variable is set.
#[test]
fn child_engine_action() {
    if std::env::var("WATCHDOG_CHILD").is_err() {
        return;
    }
    let _h = start_engine_shutdown_watchdog(Duration::from_millis(300));
    std::thread::sleep(Duration::from_secs(30));
    std::process::exit(7); // not reached: the watchdog exits with 1
}

#[test]
fn the_engine_action_logs_and_exits_1() {
    let start = Instant::now();
    let o = Command::new(std::env::current_exe().unwrap())
        .args(["child_engine_action", "--exact", "--nocapture"])
        .env("WATCHDOG_CHILD", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(start.elapsed() < Duration::from_secs(10));
    let line = String::from_utf8_lossy(&o.stdout)
        .lines()
        .find(|l| l.contains("shutdown deadline exceeded"))
        .expect("no deadline line")
        .to_string();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["level"], "error");
    assert_eq!(v["budgetMs"], 300);
    assert!(line.starts_with(r#"{"ts":""#), "{line}");
}

#[test]
fn a_normal_sigterm_exits_0_without_the_deadline_line() {
    use std::io::{BufRead, BufReader};
    let mut c: Value =
        serde_json::from_str(&std::fs::read_to_string("config.example.json").unwrap()).unwrap();
    for k in ["rtmp", "http", "control"] {
        c[k]["host"] = json!("127.0.0.1");
        c[k]["port"] = json!(0);
    }
    c["http"]["shieldSecret"] = json!("shield-secret");
    c["metrics"] = json!({ "enabled": true, "host": "127.0.0.1", "port": 0 });
    c["shutdown"]["flushTimeoutMs"] = json!(500); // the unreachable events endpoint then costs 0.5 s, not 5 s
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("shutdown-watchdog-{}.json", std::process::id()));
    std::fs::write(&path, serde_json::to_string(&c).unwrap()).unwrap();
    let mut child = Command::new(BIN)
        .arg("--config")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        assert_ne!(out.read_line(&mut line).unwrap(), 0, "exited early");
        if line.contains("rtmp listening") {
            break;
        }
    }
    // The signal handlers are installed right after the last `listening` line; a SIGTERM before that kills the process.
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut out, &mut rest).unwrap();
    let status = child.wait().unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(status.code(), Some(0), "{rest}");
    assert!(rest.contains("engine stopping"), "{rest}");
    assert!(!rest.contains("shutdown deadline exceeded"), "{rest}");
}
