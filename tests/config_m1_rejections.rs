//! Rust-only (RO): `config.example.json` through the start path, and the values that the N6 start rejections used to refuse
//! (`transcode.encoder`, ended with M3-T3; `recording.storage`, ended with M4-T3): `load_config` accepts them, as Node does.

use neolab_media_engine::config::load_config;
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
    let c = load_config("config.example.json").unwrap();
    assert_eq!(c.node_id, "node-1");
    assert_eq!(load_config("config.example.json").unwrap(), c);
}

#[test]
fn rtmps_without_proxy_protocol_is_accepted() {
    let mut cfg = example();
    cfg["rtmps"] = json!({ "certPath": "/c.pem", "keyPath": "/k.pem" });
    let f = TmpFile::new("rtmps-plain", &cfg);
    assert!(load_config(f.path()).is_ok());
}

#[test]
fn transcode_encoder_cpu_and_gpu_are_accepted() {
    // M3-T3: the N6 rejection of `transcode.encoder` other than `none` is gone.
    for encoder in ["none", "cpu", "gpu"] {
        let cfg = with("transcode", "encoder", json!(encoder));
        let f = TmpFile::new(&format!("encoder-{encoder}"), &cfg);
        assert!(load_config(f.path()).is_ok(), "{encoder}");
    }
}

#[test]
fn recording_storage_present_is_accepted() {
    // M4-T3: the N6 rejection of `recording.storage` is gone; the config loads and the storage is kept.
    for storage in [
        json!({ "type": "dir", "path": "/tmp/x" }),
        json!({ "type": "s3", "endpoint": "https://s3.example.com", "region": "r", "bucket": "b", "accessKeyId": "k", "secretAccessKey": "s" }),
    ] {
        let cfg = with("recording", "storage", storage);
        let f = TmpFile::new("storage", &cfg);
        let c = load_config(f.path()).unwrap();
        assert!(c.recording.storage.is_some());
    }
}

#[test]
fn parse_problems_are_still_reported_next_to_a_recording_storage() {
    let mut cfg = with(
        "recording",
        "storage",
        json!({ "type": "dir", "path": "/x" }),
    );
    cfg["rtmp"]["port"] = json!(70000);
    let f = TmpFile::new("parse-first", &cfg);
    let e = load_config(f.path()).unwrap_err();
    assert_eq!(e.problems, ["rtmp.port: must be an integer 0..65535"]);
}
