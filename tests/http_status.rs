//! RO (R-05): `h1::status_text` is Node's `http.STATUS_CODES[code] || "unknown"` for every code, compared with the
//! `node` running here and with the committed vector (`tests/vectors/status_codes.json`, `tools/vectors/gen.mjs`).

mod helpers;

use helpers::node::run_node;
use neolab_media_engine::http::h1::status_text;
use serde_json::{Value, json};

/// The reason phrase of `res.writeHead(code)` for every code in 0..=999, as Node answers it.
const NODE_BODY: &str = r#"
const { STATUS_CODES } = await import("node:http");
const out = [];
for (let code = 0; code < 1000; code++) out.push(STATUS_CODES[code] || "unknown");
process.stdout.write(JSON.stringify(out));
"#;

#[test]
fn every_status_code_has_the_reason_phrase_of_node() {
    let node = run_node(NODE_BODY, &json!({}));
    let node = node.as_array().unwrap();
    assert_eq!(node.len(), 1000);
    let mut diffs = Vec::new();
    for (code, reason) in node.iter().enumerate() {
        let rust = status_text(code as u16);
        if reason != rust {
            diffs.push(format!("{code}: node {reason}, rust {rust:?}"));
        }
    }
    assert!(
        diffs.is_empty(),
        "{} differences:\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

#[test]
fn the_engines_own_codes_and_the_ones_that_were_missing_are_named() {
    for (code, reason) in [
        (200, "OK"),
        (204, "No Content"),
        (400, "Bad Request"),
        (409, "Conflict"),
        (413, "Payload Too Large"),
        (431, "Request Header Fields Too Large"),
        (503, "Service Unavailable"),
        (299, "unknown"),
    ] {
        assert_eq!(status_text(code), reason, "{code}");
    }
}

#[test]
fn the_committed_vector_is_node_s_table() {
    let v: Value =
        serde_json::from_str(include_str!("vectors/status_codes.json")).expect("vector JSON");
    let codes = v["codes"].as_array().unwrap();
    assert!(codes.len() >= 60, "{} entries", codes.len());
    for e in codes {
        let code = e["code"].as_u64().unwrap() as u16;
        assert_eq!(status_text(code), e["reason"].as_str().unwrap(), "{code}");
    }
}
