//! Rust-only (RO): JS semantics of the config file reader (design P2). Expected texts were produced by the Node
//! engine (`loadConfig`) for the same file contents.

use neolab_media_engine::config::{load_config, parse_config};
use serde_json::json;

/// `config.example.json` with the first occurrence of `from` replaced by `to`, loaded from a temp file.
fn load_patched(name: &str, from: &str, to: &str) -> Result<(), String> {
    let text = std::fs::read_to_string("config.example.json").unwrap();
    assert!(text.contains(from), "anchor {from}");
    let p = std::env::temp_dir().join(format!("json-sem-{}-{name}.json", std::process::id()));
    std::fs::write(&p, text.replacen(from, to, 1)).unwrap();
    let r = load_config(p.to_str().unwrap())
        .map(|_| ())
        .map_err(|e| e.to_string().replace(p.to_str().unwrap(), "<path>"));
    std::fs::remove_file(&p).unwrap();
    r
}

#[test]
fn numbers_follow_json_parse_and_number_is_integer() {
    assert_eq!(
        load_patched("a", "\"port\": 1935", "\"port\": 1e999"),
        Err("invalid config:\n  - rtmp.port: must be an integer 0..65535".into())
    );
    assert_eq!(
        load_patched("b", "\"port\": 1935", "\"port\": 1935.0"),
        Ok(())
    );
    assert_eq!(
        load_patched("c", "\"port\": 1935", "\"port\": 19.35E2"),
        Ok(())
    );
    assert_eq!(load_patched("d", "\"port\": 1935", "\"port\": -0"), Ok(()));
    assert_eq!(
        load_patched("e", "\"idleTimeoutMs\": 10000", "\"idleTimeoutMs\": 1e999"),
        Err("invalid config:\n  - rtmp.idleTimeoutMs: must be an integer 1..2147483647".into())
    );
    // Intended difference from Node (requirement R1.10): Node accepts 1e21 (and makes it a 1 ms timer); the Rust port
    // rejects a timer duration above 2147483647.
    assert_eq!(
        load_patched("f", "\"idleTimeoutMs\": 10000", "\"idleTimeoutMs\": 1e21"),
        Err("invalid config:\n  - rtmp.idleTimeoutMs: must be an integer 1..2147483647".into())
    );
    assert_eq!(
        load_patched(
            "g",
            "\"maxSegmentDurationSec\": 12",
            "\"maxSegmentDurationSec\": 1e306"
        ),
        // Intended difference from Node (requirement R1.10): the key is bounded because 3 * sec * 1000 ms is the
        // default hold timeout (a timer).
        Err("invalid config:\n  - hls.maxSegmentDurationSec: must be an integer 1..715827".into())
    );
}

#[test]
fn numbers_in_problem_texts_use_the_js_form() {
    assert_eq!(
        load_patched("h", "\"timestampJumpMs\": 5000", "\"timestampJumpMs\": 1e21"),
        Err("invalid config:\n  - rtmp.timestampJumpMs: must be < hls.maxSegmentDurationSec * 1000 (1e+21 >= 12000)".into())
    );
    assert_eq!(
        load_patched("i", "\"timestampJumpMs\": 5000", "\"timestampJumpMs\": 1.2e4"),
        Err("invalid config:\n  - rtmp.timestampJumpMs: must be < hls.maxSegmentDurationSec * 1000 (12000 >= 12000)".into())
    );
}

#[test]
fn lone_surrogate_escapes_are_accepted_like_json_parse() {
    assert_eq!(
        load_patched("j", "\"nodeId\": \"node-1\"", "\"nodeId\": \"a\\ud800\""),
        Err("invalid config:\n  - nodeId: must match /^[A-Za-z0-9._-]{1,64}$/".into())
    );
    assert_eq!(
        load_patched(
            "k",
            "\"secret\": \"change-me\",\n    \"batch",
            "\"secret\": \"x\\ud800y\",\n    \"batch"
        ),
        Ok(())
    );
    // A valid pair and an escaped backslash before "ud800" are not lone surrogates.
    assert_eq!(
        load_patched(
            "l",
            "\"secret\": \"change-me\",\n    \"batch",
            "\"secret\": \"x\\ud83d\\ude00\\\\ud800\",\n    \"batch"
        ),
        Ok(())
    );
}

#[test]
fn duplicate_keys_last_wins_and_unknown_keys_follow_js_property_order() {
    assert_eq!(
        load_patched(
            "m",
            "\"nodeId\": \"node-1\"",
            "\"nodeId\": \"node-1\", \"nodeId\": \"bad id\""
        ),
        Err("invalid config:\n  - nodeId: must match /^[A-Za-z0-9._-]{1,64}$/".into())
    );
    let r = load_patched(
        "n",
        "\"nodeId\": \"node-1\"",
        "\"nodeId\": \"node-1\", \"b\": 1, \"a\": 2, \"10\": 1, \"9\": 2, \"01\": 3",
    );
    assert_eq!(r, Err("invalid config:\n  - 9: unknown key\n  - 10: unknown key\n  - b: unknown key\n  - a: unknown key\n  - 01: unknown key".into()));
}

#[test]
fn a_byte_order_mark_and_a_trailing_comma_are_invalid_json() {
    assert_eq!(
        load_patched("o", "{\n  \"nodeId\"", "\u{feff}{\n  \"nodeId\""),
        Err("invalid config:\n  - invalid JSON in config file <path>".into())
    );
    assert_eq!(
        load_patched("p", "\"nodeId\": \"node-1\"", "\"nodeId\": \"node-1\","),
        Err("invalid config:\n  - invalid JSON in config file <path>".into())
    );
}

#[test]
fn a_directory_and_a_missing_file_report_the_node_codes() {
    let dir = std::env::temp_dir();
    assert_eq!(
        load_config(dir.to_str().unwrap()).unwrap_err().problems,
        [format!("cannot read config file {}: EISDIR", dir.display())]
    );
    assert_eq!(
        load_config("/nonexistent.json").unwrap_err().problems,
        ["cannot read config file /nonexistent.json: ENOENT"]
    );
    assert_eq!(
        load_config("").unwrap_err().problems,
        ["cannot read config file : ENOENT"]
    );
}

#[test]
fn non_object_roots_are_rejected() {
    for v in [json!([]), json!(null), json!(5), json!("x")] {
        assert_eq!(
            parse_config(&v).unwrap_err().to_string(),
            "invalid config:\n  - config must be a JSON object"
        );
    }
}
