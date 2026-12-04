//! `startHookServer` of `examples/hook-server/server.mjs`, run as a Node subprocess from `$NODE_ENGINE_DIR` (default: the
//! Node repository next to this one, as in `tests/tls.rs`). The Rust port has no hook server of its own (design §5: the
//! example is a Node tool); the tests need its answers, not a reimplementation.
#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub fn node_engine_dir() -> String {
    std::env::var("NODE_ENGINE_DIR").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../neolab-media-engine").to_string()
    })
}

const DRIVER: &str = r#"
const dir = process.argv[1];
const cfg = JSON.parse(process.argv[2]);
const { startHookServer } = await import(dir + "/examples/hook-server/server.mjs");
const hook = await startHookServer({
  ...cfg, port: 0, host: "127.0.0.1",
  onRequest: (i) => console.log(JSON.stringify({ type: "request", headers: i.headers, body: i.body })),
});
console.log(JSON.stringify({ type: "listening", port: hook.port }));
process.stdin.resume();
process.stdin.on("end", async () => { await hook.close(); process.exit(0); });
"#;

pub struct HookServer {
    pub port: u16,
    child: Child,
    seen: Arc<Mutex<Vec<Value>>>,
}

/// One request the example server saw: `{ headers, body }` as the `onRequest` callback gets it.
pub type SeenRequest = Value;

impl HookServer {
    /// `startHookServer({ secret, keys, port: 0, host: "127.0.0.1", onRequest })`.
    pub async fn start(secret: &str, keys: Value) -> HookServer {
        let cfg = json!({ "secret": secret, "keys": keys });
        let mut child = Command::new("node")
            .args([
                "--input-type=module",
                "-e",
                DRIVER,
                &node_engine_dir(),
                &cfg.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("node");
        let out = child.stdout.take().unwrap();
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let port: Arc<Mutex<Option<u16>>> = Arc::new(Mutex::new(None));
        let (seen2, port2) = (Arc::clone(&seen), Arc::clone(&port));
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match v["type"].as_str() {
                    Some("listening") => {
                        *port2.lock().unwrap() = v["port"].as_u64().map(|p| p as u16)
                    }
                    Some("request") => seen2.lock().unwrap().push(v),
                    _ => {}
                }
            }
        });
        let start = std::time::Instant::now();
        let port = loop {
            if let Some(p) = *port.lock().unwrap() {
                break p;
            }
            assert!(
                start.elapsed().as_secs() < 20,
                "the Node hook server did not start"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        HookServer { port, child, seen }
    }

    /// Requests seen so far (`seen[]` of the Node test).
    pub fn seen(&self) -> Vec<SeenRequest> {
        self.seen.lock().unwrap().clone()
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }
}

impl Drop for HookServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
