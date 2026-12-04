//! RO: the PROXY protocol path in the engine binary. Node has no counterpart test of `main` with `proxyProtocol`; the in-process
//! cases of `test/rtmp-proxy.test.ts` (`tests/rtmp_proxy.rs`) run the server module, so this is the only check that
//! (1) the N6 start rejection of `rtmp.proxyProtocol` / `rtmps.proxyProtocol` is gone in `main`, (2) a PROXY header reaches the
//! hook as `remoteAddress` through the binary's wiring, on RTMP and (with TLS over the prefixed stream, header and ClientHello
//! in one write) on RTMPS, and (3) `close()` with a socket in the header read and a socket in the TLS handshake does not block
//! the SIGTERM exit (a missed destroy keeps the process alive).
//! Run with `cargo test --release --test main_proxy` (the profile of the binary that is deployed).

mod helpers;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use helpers::harness::{run, sleep, test_tls_files, wait_for, wait_until};
use helpers::proxy::{v1, v2_inet_default};
use helpers::rtmp_client::RawRtmpClient;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_neolab-media-engine");

/// A stub admission hook on a thread: records every request body, always allows with `streamId` `s1`.
struct Hook {
    url: String,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl Hook {
    fn start() -> Hook {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/hook", l.local_addr().unwrap().port());
        let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let b = Arc::clone(&bodies);
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let b = Arc::clone(&b);
                std::thread::spawn(move || serve(s, &b));
            }
        });
        Hook { url, bodies }
    }

    fn remote_addresses(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| {
                serde_json::from_str::<Value>(b).unwrap()["remoteAddress"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }
}

/// One HTTP request (headers, then `Content-Length` bytes), answered with the allow reply and `Connection: close`.
fn serve(mut s: TcpStream, bodies: &Mutex<Vec<String>>) {
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head_len, content_len) = loop {
        let n = match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..p]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap());
            break (p + 4, len);
        }
    };
    while buf.len() < head_len + content_len {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    bodies
        .lock()
        .unwrap()
        .push(String::from_utf8_lossy(&buf[head_len..head_len + content_len]).into_owned());
    let body = r#"{"allow":true,"streamId":"s1"}"#;
    let _ = write!(
        s,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

struct Engine {
    child: Child,
    lines: Receiver<Value>,
    seen: Vec<Value>,
    config_path: std::path::PathBuf,
}

impl Engine {
    fn start(config: &Value) -> Engine {
        let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("main-proxy-{}.json", std::process::id()));
        std::fs::write(&path, serde_json::to_string(config).unwrap()).unwrap();
        let mut child = Command::new(BIN)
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
    async fn wait_msg(&mut self, msg: &str) -> Value {
        let start = Instant::now();
        let mut from = 0;
        loop {
            if let Some(l) = self.seen[from..].iter().find(|l| l["msg"] == msg) {
                return l.clone();
            }
            from = self.seen.len();
            match self.lines.try_recv() {
                Ok(l) => self.seen.push(l),
                Err(TryRecvError::Empty) => {
                    assert!(
                        start.elapsed() < Duration::from_secs(10),
                        "no `{msg}` line; saw {:?}",
                        self.seen
                    );
                    sleep(10).await;
                }
                Err(TryRecvError::Disconnected) => {
                    panic!("stdout closed before `{msg}`; saw {:?}", self.seen)
                }
            }
        }
    }

    fn sigterm(&self) {
        let st = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(st.success());
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.config_path);
    }
}

fn config(hook_url: &str) -> Value {
    let (cert, key) = test_tls_files();
    json!({
        "nodeId": "node-proxy",
        // idleTimeoutMs far above the exit bound: the header / handshake timers must not be what ends the sockets at exit
        "rtmp": { "host": "127.0.0.1", "port": 0, "proxyProtocol": true, "idleTimeoutMs": 120000 },
        "rtmps": { "host": "127.0.0.1", "port": 0, "certPath": cert, "keyPath": key, "proxyProtocol": true },
        "hook": { "url": hook_url, "secret": "hook-secret" },
        "http": { "host": "127.0.0.1", "port": 0 },
        "control": { "host": "127.0.0.1", "port": 0, "secret": "control-secret" },
        "metadata": { "secret": "metadata-secret" },
        "events": { "url": "http://127.0.0.1:1/events" },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
        "shutdown": { "flushTimeoutMs": 300 },
    })
}

fn c0c1() -> Vec<u8> {
    let mut b = vec![3u8];
    b.extend(std::iter::repeat_n(7u8, 1536));
    b
}

async fn publishing(c: &RawRtmpClient) {
    c.start_publish("k1", "live");
    wait_until(
        || c.on_status_code().as_deref() == Some("NetStream.Publish.Start"),
        10000,
        "publish start",
    )
    .await;
}

#[tokio::test]
async fn proxy_header_reaches_the_hook_on_rtmp_and_rtmps_and_sigterm_exits_0_with_sockets_in_header_and_handshake()
 {
    run(60000, async {
        let hook = Hook::start();
        let mut e = Engine::start(&config(&hook.url));
        let rtmp_port = e.wait_msg("rtmp listening").await["port"].as_u64().unwrap() as u16;
        let rtmps_port = e.wait_msg("rtmps listening").await["port"]
            .as_u64()
            .unwrap() as u16;

        // (1) PROXY v1 header + RTMP publish on RTMP (header and C0+C1 in one write)
        let c = RawRtmpClient::connect(rtmp_port).await.unwrap();
        let mut first = v1("PROXY TCP4 203.0.113.7 10.0.0.1 56324 1935");
        first.extend(c0c1());
        c.send_raw(&first);
        c.wait_handshake(10000).await.unwrap();
        publishing(&c).await;
        assert_eq!(hook.remote_addresses(), ["203.0.113.7"]);

        // (2) PROXY v2 header + TLS ClientHello in one write + RTMP publish on RTMPS
        let t = RawRtmpClient::connect_tls_with(
            rtmps_port,
            Some(v2_inet_default("198.51.100.9")),
            false,
        )
        .await
        .unwrap();
        t.send_c0c1(3, None);
        t.wait_handshake(10000).await.unwrap();
        publishing(&t).await;
        wait_for(
            || (hook.remote_addresses().len() == 2).then_some(()),
            10000,
            "second hook request",
        )
        .await;
        assert_eq!(hook.remote_addresses(), ["203.0.113.7", "198.51.100.9"]);
        c.destroy();
        t.destroy();

        // (3) a socket in the header read (RTMP, nothing sent) and a socket in the TLS handshake (RTMPS, complete header, no
        // ClientHello), then SIGTERM: the process must exit 0
        let _idle = TcpStream::connect(("127.0.0.1", rtmp_port)).unwrap();
        let mut in_handshake = TcpStream::connect(("127.0.0.1", rtmps_port)).unwrap();
        in_handshake
            .write_all(&v1("PROXY TCP4 192.0.2.1 10.0.0.1 1 2"))
            .unwrap();
        sleep(300).await; // both sockets are accepted and in their phase
        e.sigterm();
        let start = Instant::now();
        let status = loop {
            if let Some(s) = e.child.try_wait().unwrap() {
                break s;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "the engine did not exit within 10 s of SIGTERM"
            );
            sleep(20).await;
        };
        assert_eq!(status.code(), Some(0));
    })
    .await;
}
