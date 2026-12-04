//! RO: M1-only behavior of `main` that no Node test covers: SIGHUP is logged at `info` and ignored (the reload is M2);
//! SIGTERM still drains and exits 0 afterwards. The binary runs with ports 0.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Engine {
    child: Child,
    lines: Receiver<Value>,
    seen: Vec<Value>,
    config_path: std::path::PathBuf,
}

impl Engine {
    fn start(config: &Value) -> Engine {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
        let path = dir.join(format!("main-sighup-{}.json", std::process::id()));
        std::fs::write(&path, serde_json::to_string(config).unwrap()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_neolab-media-engine"))
            .args(["--config", path.to_str().unwrap()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn the engine");
        let out = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines() {
                let Ok(l) = l else { break };
                if tx
                    .send(serde_json::from_str(&l).expect("a JSON log line"))
                    .is_err()
                {
                    break;
                }
            }
        });
        Engine {
            child,
            lines,
            seen: Vec::new(),
            config_path: path,
        }
    }

    /// Waits for a line with this `msg` (lines already seen count); panics after 10 s.
    fn wait_msg(&mut self, msg: &str) -> Value {
        let start = Instant::now();
        let mut from = 0;
        loop {
            if let Some(l) = self.seen[from..].iter().find(|l| l["msg"] == msg) {
                return l.clone();
            }
            from = self.seen.len();
            let left = Duration::from_secs(10).saturating_sub(start.elapsed());
            match self.lines.recv_timeout(left) {
                Ok(l) => self.seen.push(l),
                Err(RecvTimeoutError::Timeout) => panic!("no `{msg}` line; saw {:?}", self.seen),
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("stdout closed before `{msg}`; saw {:?}", self.seen)
                }
            }
        }
    }

    fn signal(&self, name: &str) {
        let st = Command::new("kill")
            .args([&format!("-{name}"), &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(st.success());
    }

    /// Reads the remaining stdout lines until the process closes it.
    fn drain_lines(&mut self) {
        while let Ok(l) = self.lines.recv_timeout(Duration::from_secs(10)) {
            self.seen.push(l);
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.config_path);
    }
}

fn config() -> Value {
    json!({
        "nodeId": "node-sighup",
        "rtmp": { "host": "127.0.0.1", "port": 0 },
        "hook": { "url": "http://127.0.0.1:1/hook", "secret": "hook-secret" },
        "http": { "host": "127.0.0.1", "port": 0 },
        "control": { "host": "127.0.0.1", "port": 0, "secret": "control-secret" },
        "metadata": { "secret": "metadata-secret" },
        "events": { "url": "http://127.0.0.1:1/events" },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
        "shutdown": { "flushTimeoutMs": 300 },
    })
}

fn get(port: u64, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut text = String::new();
    s.read_to_string(&mut text).unwrap();
    let status = text.split(' ').nth(1).unwrap().parse().unwrap();
    let body = text
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_string();
    (status, body)
}

#[test]
fn sighup_is_logged_at_info_and_ignored_then_sigterm_exits_0() {
    let mut e = Engine::start(&config());
    let control = e.wait_msg("control listening")["port"].as_u64().unwrap();
    e.wait_msg("rtmp listening");
    assert_eq!(get(control, "/health/live").0, 200);

    e.signal("HUP");
    let line = e.wait_msg("config reload not supported by this build yet (M2)");
    assert_eq!(line["level"], "info");
    assert_eq!(line["signal"], "SIGHUP");
    let keys: Vec<&str> = line
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["ts", "level", "msg", "signal"]);
    assert!(line["ts"].as_str().is_some_and(|t| t.ends_with('Z')));

    // Still serving, still the same process, and a second SIGHUP is logged too.
    let (status, body) = get(control, "/health/live");
    assert_eq!((status, body.as_str()), (200, "{\"status\":\"live\"}"));
    assert!(e.child.try_wait().unwrap().is_none());
    e.signal("HUP");
    let n_before = e
        .seen
        .iter()
        .filter(|l| {
            l["msg"]
                .as_str()
                .is_some_and(|m| m.starts_with("config reload"))
        })
        .count();
    let start = Instant::now();
    loop {
        e.drain_one();
        let n = e
            .seen
            .iter()
            .filter(|l| {
                l["msg"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("config reload"))
            })
            .count();
        if n > n_before {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "second SIGHUP not logged"
        );
    }
    assert_eq!(get(control, "/health/live").0, 200);

    e.signal("TERM");
    let status = e.child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    e.drain_lines();
    let msgs: Vec<&str> = e.seen.iter().filter_map(|l| l["msg"].as_str()).collect();
    assert!(msgs.contains(&"engine draining"), "{msgs:?}");
    assert!(msgs.contains(&"engine stopping"), "{msgs:?}");
    let d = msgs.iter().position(|m| *m == "engine draining").unwrap();
    let s = msgs.iter().position(|m| *m == "engine stopping").unwrap();
    assert!(d < s);
}

impl Engine {
    fn drain_one(&mut self) {
        if let Ok(l) = self.lines.recv_timeout(Duration::from_millis(50)) {
            self.seen.push(l);
        }
    }
}
