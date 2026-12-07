//! R1.10: every config key that sets a timer duration in ms accepts at most 2147483647 (a larger value fails the
//! config check, at start and on reload, instead of becoming a 1 ms timer). The reload (SIGHUP) validates through the
//! same `load_config` / `parse_config` (`src/reload/mod.rs`).

use neolab_media_engine::config::parse_config;
use serde_json::Value;

const MAX: u64 = 2147483647;

fn with(section: &str, key: &str, v: u64) -> Result<(), String> {
    let text = std::fs::read_to_string("config.example.json").unwrap();
    let mut raw: Value = serde_json::from_str(&text).unwrap();
    raw[section][key] = Value::from(v);
    parse_config(&raw).map(|_| ()).map_err(|e| e.to_string())
}

/// (section, key, upper bound, text of the range in the message)
const KEYS: &[(&str, &str, u64, &str)] = &[
    ("rtmp", "idleTimeoutMs", MAX, "1..2147483647"),
    ("rtmp", "startupTimeoutMs", MAX, "1..2147483647"),
    ("rtmp", "noMediaTimeoutMs", MAX, "1..2147483647"),
    ("hook", "timeoutMs", MAX, "1..2147483647"),
    ("hls", "holdTimeoutMs", MAX, "1..2147483647"),
    ("hls", "retentionMs", MAX, "1..2147483647"),
    // seconds: the default hold timeout is 3 * sec * 1000 ms (a timer)
    ("hls", "maxSegmentDurationSec", 715827, "1..715827"),
];

#[test]
fn timer_keys_accept_the_bound_and_reject_one_more() {
    for &(sec, key, max, range) in KEYS {
        assert_eq!(with(sec, key, max), Ok(()), "{sec}.{key} at {max}");
        assert_eq!(
            with(sec, key, max + 1),
            Err(format!(
                "invalid config:\n  - {sec}.{key}: must be an integer {range}"
            )),
            "{sec}.{key} at {}",
            max + 1
        );
        assert_eq!(
            with(sec, key, 0),
            Err(format!(
                "invalid config:\n  - {sec}.{key}: must be an integer {range}"
            )),
            "{sec}.{key} at 0"
        );
    }
}

#[test]
fn the_default_hold_timeout_fits_a_timer_at_the_largest_max_segment_duration() {
    const { assert!(3 * 715827 * 1000 <= MAX) };
    const { assert!(3 * 715828 * 1000 > MAX) };
}
