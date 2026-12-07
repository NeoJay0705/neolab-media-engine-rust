//! R1.1 through the binary: stdout is a pipe that nobody reads (size 4096). The engine keeps answering HTTP while the pipe is
//! full, the lines queued meanwhile come out in order once the reader resumes, and a shutdown with a stalled reader still
//! exits (after at most the 1000 ms flush wait of `log::exit`).
//!
//! Not covered here: the drop path (queue of 8 MiB full). In a debug build the engine takes about 3 ms per logged connection
//! (about 170 bytes), so more than 50 000 connections would be needed; `tests/log_queue.rs` covers the drops and the warning
//! with a small capacity, and this test checks that `engine_log_lines_dropped_total` is exported with value 0.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_neolab-media-engine");

/// The read end of the engine's stdout pipe.
struct Pipe {
    fd: OwnedFd,
    buf: Vec<u8>,
}

impl Pipe {
    /// Pipe with a 4096-byte buffer; returns the reader and the write end for the child.
    fn new() -> (Pipe, OwnedFd) {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let size = unsafe { libc::fcntl(w.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        assert_eq!(size, 4096, "F_SETPIPE_SZ");
        (
            Pipe {
                fd: r,
                buf: Vec::new(),
            },
            w,
        )
    }

    /// Bytes waiting in the pipe.
    fn queued(&self) -> usize {
        let mut n: libc::c_int = 0;
        assert_eq!(
            unsafe { libc::ioctl(self.fd.as_raw_fd(), libc::FIONREAD, &mut n) },
            0
        );
        n as usize
    }

    /// Reads once (waiting up to `ms`); `false` at end of file or timeout.
    fn read_some(&mut self, ms: i32) -> bool {
        let mut p = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut p, 1, ms) } <= 0 {
            return false;
        }
        let mut chunk = [0u8; 65536];
        let n = unsafe { libc::read(self.fd.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            return false;
        }
        self.buf.extend_from_slice(&chunk[..n as usize]);
        true
    }

    /// Complete lines read so far, as JSON.
    fn lines(&self) -> Vec<Value> {
        let text = String::from_utf8_lossy(&self.buf);
        let complete = text.rfind('\n').map_or(0, |i| i + 1);
        text[..complete]
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect()
    }

    fn find(&self, msg: &str) -> Option<Value> {
        self.lines().into_iter().find(|l| l["msg"] == msg)
    }

    fn read_until_msg(&mut self, msg: &str, secs: u64) -> Value {
        let t = Instant::now();
        loop {
            if let Some(l) = self.find(msg) {
                return l;
            }
            assert!(
                t.elapsed() < Duration::from_secs(secs),
                "no `{msg}` line in {} bytes",
                self.buf.len()
            );
            self.read_some(100);
        }
    }
}

fn http_get(addr: SocketAddr, path: &str, timeout: Duration) -> std::io::Result<String> {
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
    )?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    Ok(out)
}

fn dropped_metric(metrics: SocketAddr) -> f64 {
    let body = http_get(metrics, "/metrics", Duration::from_secs(5)).unwrap();
    assert!(
        body.contains(
            "# HELP engine_log_lines_dropped_total Log lines dropped because stdout was not accepting output\n"
        ),
        "{body}"
    );
    assert!(body.contains("# TYPE engine_log_lines_dropped_total counter\n"));
    body.lines()
        .find_map(|l| l.strip_prefix("engine_log_lines_dropped_total "))
        .expect("sample")
        .parse()
        .unwrap()
}

fn port_of(line: &Value) -> u16 {
    line["port"].as_u64().unwrap() as u16
}

struct Kill(std::process::Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Engine {
    child: Kill,
    pipe: Pipe,
    control: SocketAddr,
    metrics: SocketAddr,
    rtmp: SocketAddr,
}

/// Starts the engine at debug level with a stdout pipe of 4096 bytes; the startup lines are read, then nobody reads.
fn start(name: &str) -> Engine {
    let mut c: Value =
        serde_json::from_str(&std::fs::read_to_string("config.example.json").unwrap()).unwrap();
    c["rtmp"] = json!({ "host": "127.0.0.1", "port": 0, "maxConnections": 100000 });
    c["http"]["host"] = json!("127.0.0.1");
    c["http"]["port"] = json!(0);
    c["http"]["shieldSecret"] = json!("shield-secret");
    c["control"]["host"] = json!("127.0.0.1");
    c["control"]["port"] = json!(0);
    c["metrics"] = json!({ "enabled": true, "host": "127.0.0.1", "port": 0 });
    c["log"] = json!({ "level": "debug" });
    c["shutdown"]["flushTimeoutMs"] = json!(100);
    let cfg = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("log-stall-{}-{name}.json", std::process::id()));
    std::fs::write(&cfg, serde_json::to_string(&c).unwrap()).unwrap();

    let (mut pipe, write_end) = Pipe::new();
    let child = {
        let mut cmd = Command::new(BIN);
        cmd.arg("--config")
            .arg(&cfg)
            .stdin(Stdio::null())
            .stdout(Stdio::from(write_end))
            .stderr(Stdio::piped());
        cmd.spawn().unwrap()
    };
    let child = Kill(child);
    let control = pipe.read_until_msg("control listening", 20);
    let metrics = pipe.read_until_msg("metrics listening", 20);
    let rtmp = pipe.read_until_msg("rtmp listening", 20);
    let _ = std::fs::remove_file(&cfg);
    let addr = |l: &Value| -> SocketAddr { ([127, 0, 0, 1], port_of(l)).into() };
    Engine {
        child,
        control: addr(&control),
        metrics: addr(&metrics),
        rtmp: addr(&rtmp),
        pipe,
    }
}

/// Every connection that closes before its handshake logs one debug line at the engine.
fn connect_and_close(rtmp: SocketAddr, n: usize) {
    for _ in 0..n {
        drop(TcpStream::connect(rtmp).unwrap());
    }
}

fn wait_pipe_full(e: &Engine) {
    let t = Instant::now();
    while e.pipe.queued() < 3500 {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "pipe holds {} bytes",
            e.pipe.queued()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn stalled_stdout_does_not_stop_the_engine_and_lines_follow_in_order_when_the_reader_resumes() {
    let mut e = start("resume");
    assert_eq!(dropped_metric(e.metrics), 0.0, "0 at start");

    // From here nobody reads. A blocking write on the engine thread would stop it after the pipe's 4096 bytes.
    connect_and_close(e.rtmp, 1500);
    wait_pipe_full(&e);
    connect_and_close(e.rtmp, 1500);
    for _ in 0..3 {
        let t = Instant::now();
        let r = http_get(e.control, "/health/live", Duration::from_secs(2)).unwrap();
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }
    assert_eq!(dropped_metric(e.metrics), 0.0, "the queue is far from full");

    // The reader resumes: everything arrives, in order, nothing dropped.
    while e.pipe.read_some(500) {}
    let lines = e.pipe.lines();
    assert_eq!(lines[0]["msg"], "engine starting");
    let closed = lines
        .iter()
        .filter(|l| l["msg"] == "connection closed")
        .count();
    assert_eq!(closed, 3000, "one line per connection");
    assert!(lines.iter().all(|l| l["msg"] != "log lines dropped"));
    let ts: Vec<&str> = lines.iter().map(|l| l["ts"].as_str().unwrap()).collect();
    assert!(ts.windows(2).all(|w| w[0] <= w[1]), "FIFO order");

    // Still running: answers HTTP and stops cleanly on SIGTERM, with its last lines on stdout.
    let r = http_get(e.control, "/health/live", Duration::from_secs(2)).unwrap();
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    unsafe { libc::kill(e.child.0.id() as i32, libc::SIGTERM) };
    assert_eq!(e.child.0.wait().unwrap().code(), Some(0));
    while e.pipe.read_some(200) {}
    assert!(
        e.pipe.find("engine stopping").is_some(),
        "lines written before the exit are present"
    );
}

/// SIGTERM while the pipe is full and unread: the exit is delayed by the flush wait (1000 ms) at most, not blocked.
#[test]
fn shutdown_with_a_stalled_reader_still_exits() {
    let e = start("exit");
    connect_and_close(e.rtmp, 1500);
    wait_pipe_full(&e);
    let mut e = e;
    let t = Instant::now();
    unsafe { libc::kill(e.child.0.id() as i32, libc::SIGTERM) };
    let status = e.child.0.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(900),
        "the flush wait applies: {took:?}"
    );
    assert!(took < Duration::from_secs(4), "{took:?}");
}
