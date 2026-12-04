//! One `node` subprocess that runs the Node engine's built modules (`$NODE_ENGINE_DIR/dist`) on JSON input, for the Rust-only
//! tests that compare Rust results with Node's (same pattern as `tests/tls.rs`).

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;

/// `$NODE_ENGINE_DIR`, default: the Node repository next to this one.
pub fn node_dir() -> String {
    std::env::var("NODE_ENGINE_DIR").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../neolab-media-engine").to_string()
    })
}

/// Runs `script` (an ES module body; `process.argv[1]` is the Node engine directory, `input` is the parsed JSON read from
/// stdin as the global `input`) and returns the JSON it writes to stdout.
pub fn run_node(script: &str, input: &Value) -> Value {
    let prelude = "let __s = ''; for await (const c of process.stdin) __s += c; const input = JSON.parse(__s); const dir = process.argv[1];\n";
    let mut child = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            &format!("{prelude}{script}"),
            &node_dir(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("node");
    let mut stdin = child.stdin.take().unwrap();
    let text = serde_json::to_string(input).unwrap();
    let writer = std::thread::spawn(move || {
        stdin.write_all(text.as_bytes()).unwrap();
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(
        out.status.success(),
        "node: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
