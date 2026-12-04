//! Rust-only (RO): the M1 start rejections of design §1 N6, and `config.example.json` through the start path.
//! The Node engine has no counterpart: its `loadConfig` accepts these values.

use neolab_media_engine::config::{
    ConfigError, check_supported, load_config, load_config_for_start, parse_config,
};
use serde_json::{Value, json};

fn example() -> Value {
    serde_json::from_str(&std::fs::read_to_string("config.example.json").unwrap()).unwrap()
}

/// The example with `section.key` replaced by `value` (the section is created when absent).
fn with(section: &str, key: &str, value: Value) -> Value {
    let mut v = example();
    let o = v.as_object_mut().unwrap();
    let entry = o.entry(section.to_string()).or_insert_with(|| json!({}));
    entry
        .as_object_mut()
        .unwrap()
        .insert(key.to_string(), value);
    v
}

fn start_error(config: &Value) -> ConfigError {
    let parsed = parse_config(config).expect("the full schema accepts the value");
    check_supported(&parsed).unwrap_err()
}

struct TmpFile(std::path::PathBuf);
impl TmpFile {
    fn new(name: &str, config: &Value) -> TmpFile {
        let p = std::env::temp_dir().join(format!("m1rej-{}-{name}.json", std::process::id()));
        std::fs::write(&p, serde_json::to_string(config).unwrap()).unwrap();
        TmpFile(p)
    }
    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}
impl Drop for TmpFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn config_example_json_loads_without_problems() {
    let c = load_config_for_start("config.example.json").unwrap();
    assert_eq!(c.node_id, "node-1");
    assert_eq!(load_config("config.example.json").unwrap(), c);
}

#[test]
fn rtmp_proxy_protocol_is_rejected() {
    let cfg = with("rtmp", "proxyProtocol", json!(true));
    let f = TmpFile::new("rtmp-proxy", &cfg);
    let e = load_config_for_start(f.path()).unwrap_err();
    assert_eq!(
        e.problems,
        ["rtmp.proxyProtocol: not supported by this build yet (M2)"]
    );
    assert_eq!(
        e.to_string(),
        "invalid config:\n  - rtmp.proxyProtocol: not supported by this build yet (M2)"
    );
    assert!(
        load_config(f.path()).is_ok(),
        "the full schema still accepts it"
    );
}

#[test]
fn rtmps_proxy_protocol_is_rejected() {
    let mut cfg = example();
    cfg["rtmps"] = json!({ "certPath": "/c.pem", "keyPath": "/k.pem", "proxyProtocol": true });
    let f = TmpFile::new("rtmps-proxy", &cfg);
    let e = load_config_for_start(f.path()).unwrap_err();
    assert_eq!(
        e.problems,
        ["rtmps.proxyProtocol: not supported by this build yet (M2)"]
    );
    assert_eq!(
        e.to_string(),
        "invalid config:\n  - rtmps.proxyProtocol: not supported by this build yet (M2)"
    );
}

#[test]
fn rtmps_without_proxy_protocol_is_accepted() {
    let mut cfg = example();
    cfg["rtmps"] = json!({ "certPath": "/c.pem", "keyPath": "/k.pem" });
    let f = TmpFile::new("rtmps-plain", &cfg);
    assert!(load_config_for_start(f.path()).is_ok());
}

#[test]
fn transcode_encoder_other_than_none_is_rejected() {
    for encoder in ["cpu", "gpu"] {
        let cfg = with("transcode", "encoder", json!(encoder));
        let f = TmpFile::new(&format!("encoder-{encoder}"), &cfg);
        let e = load_config_for_start(f.path()).unwrap_err();
        assert_eq!(
            e.problems,
            ["transcode.encoder: only \"none\" is supported by this build yet (M3)"],
            "{encoder}"
        );
        assert_eq!(
            e.to_string(),
            "invalid config:\n  - transcode.encoder: only \"none\" is supported by this build yet (M3)"
        );
    }
    let cfg = with("transcode", "encoder", json!("none"));
    let f = TmpFile::new("encoder-none", &cfg);
    assert!(load_config_for_start(f.path()).is_ok());
}

#[test]
fn recording_storage_present_is_rejected() {
    for storage in [
        json!({ "type": "dir", "path": "/tmp/x" }),
        json!({ "type": "s3", "endpoint": "https://s3.example.com", "region": "r", "bucket": "b", "accessKeyId": "k", "secretAccessKey": "s" }),
    ] {
        let cfg = with("recording", "storage", storage);
        let f = TmpFile::new("storage", &cfg);
        let e = load_config_for_start(f.path()).unwrap_err();
        assert_eq!(
            e.problems,
            ["recording.storage: not supported by this build yet (M4)"]
        );
        assert_eq!(
            e.to_string(),
            "invalid config:\n  - recording.storage: not supported by this build yet (M4)"
        );
    }
}

#[test]
fn rejections_apply_after_a_successful_parse_and_do_not_hide_parse_problems() {
    // A config with a parse problem reports only the parse problems, even when it also enables a rejected feature.
    let mut cfg = with("rtmp", "proxyProtocol", json!(true));
    cfg["rtmp"]["port"] = json!(70000);
    let f = TmpFile::new("parse-first", &cfg);
    let e = load_config_for_start(f.path()).unwrap_err();
    assert_eq!(e.problems, ["rtmp.port: must be an integer 0..65535"]);
}

#[test]
fn several_rejections_are_reported_together_in_a_fixed_order() {
    let mut cfg = with("rtmp", "proxyProtocol", json!(true));
    cfg["transcode"]["encoder"] = json!("cpu");
    cfg["rtmps"] = json!({ "certPath": "/c", "keyPath": "/k", "proxyProtocol": true });
    cfg["recording"]["storage"] = json!({ "type": "dir", "path": "/x" });
    let f = TmpFile::new("all", &cfg);
    let e = load_config_for_start(f.path()).unwrap_err();
    assert_eq!(
        e.problems,
        [
            "rtmp.proxyProtocol: not supported by this build yet (M2)",
            "rtmps.proxyProtocol: not supported by this build yet (M2)",
            "transcode.encoder: only \"none\" is supported by this build yet (M3)",
            "recording.storage: not supported by this build yet (M4)",
        ]
    );
    assert_eq!(start_error(&cfg).problems.len(), 4);
}
