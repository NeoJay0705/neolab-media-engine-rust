//! RO: `src/reload/mod.rs` `ignored_keys` and `Config::to_node_json` (src/config.rs) against the live Node modules
//! (`$NODE_ENGINE_DIR/dist/config/index.js`, `dist/reload/index.js`). The `ignored` field of the `config reloaded` log line is made
//! of key paths of Node's parsed `Config` object, so the Rust `Config` must flatten to the same leaf paths and values; the 18
//! cases of `test/reload.test.ts` touch about 8 of about 90 key paths, hence this parity check.
//!
//! Key differences (design DD7 (2)): `hls.windowSec` exists only in Rust and `hls.extraWindowSegments` only in Node. The corpus
//! carries both in `hls`; `for_node` / `for_rust` strip the key the other side does not know, and `hls.windowSec` (Rust) and
//! `hls.extraWindowSegments` (Node) are mapped out of the compared leaf maps and `ignored` lists.
//!
//! One `node` subprocess parses every config of the corpus with `parseConfig`, flattens it with the same `flatten` as
//! `src/reload/index.ts` (leaf path → `JSON.stringify` text, arrays are leaves) and runs `ignoredKeys(a, b)` for every pair.
//! Rust does the same with `parse_config`, `to_node_json` and `ignored_keys`. Compared: (1) per config, parse success (and the
//! error text when both reject), then the leaf map (path → JSON value); (2) per pair, the sorted key list.
//!
//! Corpus (seeded; the seed is printed): two full bases (`recording.storage` s3 and dir, every optional key present, secret
//! lists of two values) and a minimal config (defaults everywhere); from each base every leaf changed once and every leaf
//! removed once, the optional blocks removed / added (`rtmps`, `http.tls`, `http.shieldSecret`, `rtmp.maxStreams`,
//! `hls.holdTimeoutMs`, `shutdown.maxDrainWaitMs`, `recording.storage` absent / dir / s3), the secret lists changed (added
//! value, reordered, shortened, bare string); pairs: base against every config and back, minimal against every config, and
//! seeded random pairs (several differences at once).

mod helpers;

use std::collections::{BTreeMap, BTreeSet};

use helpers::node::run_node;
use neolab_media_engine::config::{Config, parse_config};
use neolab_media_engine::reload::ignored_keys;
use serde_json::{Value, json};

const SEED: u64 = 0x4e45_4f4c_5245_4c4f;
const RANDOM_PAIRS: usize = 600;

const NODE_BODY: &str = r#"
const { parseConfig } = await import(dir + "/dist/config/index.js");
const { ignoredKeys } = await import(dir + "/dist/reload/index.js");
const isObj = (v) => typeof v === "object" && v !== null && !Array.isArray(v);
function flatten(v, prefix, out) {
  if (isObj(v)) {
    for (const [k, x] of Object.entries(v)) flatten(x, prefix === "" ? k : `${prefix}.${k}`, out);
  } else out.set(prefix, JSON.stringify(v));
}
const parsed = input.configs.map((raw) => {
  try {
    const c = parseConfig(raw);
    const m = new Map();
    flatten(c, "", m);
    return { ok: true, config: c, leaves: Object.fromEntries(m) };
  } catch (e) {
    return { ok: false, error: e.message };
  }
});
const ignored = input.pairs.map(([i, j]) => (parsed[i].ok && parsed[j].ok ? ignoredKeys(parsed[i].config, parsed[j].config) : null));
process.stdout.write(JSON.stringify({ parsed: parsed.map((p) => (p.ok ? { ok: true, leaves: p.leaves } : p)), ignored }));
"#;

fn base(storage: Value) -> Value {
    json!({
        "nodeId": "node-1",
        "rtmp": {
            "host": "127.0.0.1", "port": 1935, "idleTimeoutMs": 11000, "startupTimeoutMs": 16000,
            "noMediaTimeoutMs": 10000, "stallTimeoutMs": 5000, "maxConnectionDurationMs": 100000,
            "maxMessageBytes": 1000000, "maxConnections": 50, "maxStreams": 7, "maxIngestBitrate": 5000000,
            "ingestBitrateWindowSec": 10, "proxyProtocol": false, "timestampToleranceMs": 100, "timestampJumpMs": 5000,
        },
        "rtmps": { "host": "127.0.0.1", "port": 1936, "certPath": "/c/rtmps.crt", "keyPath": "/c/rtmps.key", "proxyProtocol": false },
        "hook": { "url": "http://127.0.0.1:1/hook", "secret": "hook-secret", "timeoutMs": 3000, "maxConcurrent": 100 },
        "http": {
            "host": "127.0.0.1", "port": 8080, "shieldSecret": ["shield-1", "shield-2"],
            "tls": { "certPath": "/c/http.crt", "keyPath": "/c/http.key" },
        },
        "hls": {
            "partTargetMs": 500, "segmentTargetMs": 2000, "maxSegmentDurationSec": 12, "extraWindowSegments": 2,
            "windowSec": 60, "holdTimeoutMs": 9000, "retentionMs": 60000,
        },
        "control": { "host": "127.0.0.1", "port": 8090, "secret": ["ctl-1", "ctl-2"] },
        "metadata": {
            "secret": ["meta-1", "meta-2"], "batchMaxMessages": 100, "batchMaxWaitMs": 5, "noProgressTimeoutMs": 30000,
            "heartbeatIntervalMs": 5000,
        },
        "events": { "url": "http://127.0.0.1:1/events", "timeoutMs": 3000, "bufferSize": 10000 },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
        "shutdown": { "maxDrainWaitMs": 60000, "flushTimeoutMs": 5000, "recordingFlushTimeoutMs": 10000 },
        "metrics": { "enabled": true, "host": "127.0.0.1", "port": 9464 },
        "log": { "level": "info" },
        "transcode": {
            "encoder": "none", "ffmpegPath": "ffmpeg", "maxEncoders": 0, "compatBitrateKbps": 6000, "audioBitrateKbps": 128,
            "stallTimeoutMs": 3000, "maxInputBufferMs": 2000, "restartMaxDelayMs": 30000, "gpuProbeIntervalMs": 30000,
        },
        "recording": {
            "storage": storage, "maxBufferBytes": 1073741824, "maxConcurrentUploads": 64, "retryTimeoutMs": 60000,
            "requestTimeoutMs": 15000, "indexIntervalMs": 60000,
        },
    })
}

fn s3() -> Value {
    json!({
        "type": "s3", "endpoint": "http://127.0.0.1:9000", "region": "r1", "bucket": "bkt", "accessKeyId": "AKID",
        "secretAccessKey": "SAK", "pathStyle": true, "prefix": "rec/",
    })
}

fn dir_storage() -> Value {
    json!({ "type": "dir", "path": "/var/rec", "prefix": "d/" })
}

fn minimal() -> Value {
    json!({
        "nodeId": "node-min",
        "hook": { "url": "http://127.0.0.1:1/hook", "secret": "hook-secret" },
        "control": { "secret": "ctl" },
        "metadata": { "secret": "meta" },
        "events": { "url": "http://127.0.0.1:1/events" },
        "advertise": { "mediaUrl": "http://127.0.0.1:8080", "controlUrl": "http://127.0.0.1:8090" },
    })
}

const RUST_ONLY: &str = "hls.windowSec";
const NODE_ONLY: &str = "hls.extraWindowSegments";

/// `v` without `hls.<key>`.
fn without_hls_key(v: &Value, key: &str) -> Value {
    let mut x = v.clone();
    if let Some(h) = x.get_mut("hls").and_then(Value::as_object_mut) {
        h.remove(key);
    }
    x
}

/// The config as given to Node's `parseConfig` (no `hls.windowSec`).
fn for_node(v: &Value) -> Value {
    without_hls_key(v, "windowSec")
}

/// The config as given to Rust's `parse_config` (no `hls.extraWindowSegments`).
fn for_rust(v: &Value) -> Value {
    without_hls_key(v, "extraWindowSegments")
}

/// Leaf paths of a raw config (arrays are leaves), in order.
fn leaves(v: &Value, out: &mut Vec<(Vec<String>, Value)>, path: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                path.push(k.clone());
                leaves(x, out, path);
                path.pop();
            }
        }
        _ => out.push((path.clone(), v.clone())),
    }
}

fn get_mut<'a>(v: &'a mut Value, path: &[String]) -> &'a mut Value {
    path.iter().fold(v, |acc, k| &mut acc[k.as_str()])
}

fn set(v: &mut Value, path: &[String], new: Value) {
    *get_mut(v, path) = new;
}

fn remove(v: &mut Value, path: &[String]) {
    let (last, parent) = path.split_last().unwrap();
    get_mut(v, parent).as_object_mut().unwrap().remove(last);
}

/// Changed values of one leaf.
fn changed(path: &str, v: &Value) -> Vec<Value> {
    match v {
        Value::Bool(b) => vec![json!(!b)],
        Value::Number(n) => vec![json!(n.as_u64().unwrap() + 1)],
        Value::String(s) => {
            let new = if path == "log.level" {
                "warn".to_string()
            } else if path == "transcode.encoder" {
                "cpu".to_string()
            } else if path.ends_with("Url") || path.ends_with(".url") || path.ends_with(".endpoint")
            {
                format!("{s}/x")
            } else if path == "recording.storage.prefix" {
                "other/".to_string()
            } else {
                format!("{s}x")
            };
            vec![json!(new)]
        }
        Value::Array(a) => {
            let mut out = Vec::new();
            let mut longer = a.clone();
            longer.push(json!("zz-extra"));
            out.push(Value::Array(longer));
            if a.len() >= 2 {
                out.push(Value::Array(a.iter().rev().cloned().collect()));
                out.push(Value::Array(vec![a[0].clone()]));
            }
            out.push(a[0].clone()); // a bare string (the same list when it has one value)
            out
        }
        _ => vec![],
    }
}

/// splitmix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn strs(path: &[&str]) -> Vec<String> {
    path.iter().map(|s| s.to_string()).collect()
}

struct Corpus {
    configs: Vec<Value>,
    labels: Vec<String>,
}

impl Corpus {
    fn add(&mut self, label: String, c: Value) {
        self.configs.push(c);
        self.labels.push(label);
    }
}

fn build_corpus() -> Corpus {
    let mut c = Corpus {
        configs: vec![],
        labels: vec![],
    };
    let (b_s3, b_dir, min) = (base(s3()), base(dir_storage()), minimal());
    c.add("base-s3".into(), b_s3.clone());
    c.add("base-dir".into(), b_dir.clone());
    c.add("minimal".into(), min.clone());

    for (name, b) in [("s3", &b_s3), ("dir", &b_dir)] {
        let mut ls = Vec::new();
        leaves(b, &mut ls, &mut Vec::new());
        for (path, v) in &ls {
            let dotted = path.join(".");
            if dotted == "recording.storage.type" {
                continue; // the storage kind is changed as a whole below
            }
            for (i, nv) in changed(&dotted, v).into_iter().enumerate() {
                let mut x = b.clone();
                set(&mut x, path, nv);
                c.add(format!("{name}: change {dotted} #{i}"), x);
            }
            let mut x = b.clone();
            remove(&mut x, path);
            c.add(format!("{name}: remove {dotted}"), x);
        }
        // optional blocks and leaves removed as a whole
        for p in [
            strs(&["rtmps"]),
            strs(&["http", "tls"]),
            strs(&["http", "shieldSecret"]),
            strs(&["rtmp", "maxStreams"]),
            strs(&["hls", "holdTimeoutMs"]),
            strs(&["shutdown", "maxDrainWaitMs"]),
            strs(&["recording", "storage"]),
        ] {
            let mut x = b.clone();
            remove(&mut x, &p);
            c.add(format!("{name}: remove block {}", p.join(".")), x);
        }
    }
    // storage kinds
    for (n, st) in [
        ("s3", Some(s3())),
        ("dir", Some(dir_storage())),
        ("absent", None),
    ] {
        let mut x = b_s3.clone();
        match st {
            Some(v) => x["recording"]["storage"] = v,
            None => remove(&mut x, &strs(&["recording", "storage"])),
        }
        c.add(format!("storage {n}"), x);
    }
    // optional blocks added to the minimal config
    for p in [
        strs(&["rtmps"]),
        strs(&["http", "tls"]),
        strs(&["http", "shieldSecret"]),
        strs(&["rtmp", "maxStreams"]),
        strs(&["hls", "holdTimeoutMs"]),
        strs(&["shutdown", "maxDrainWaitMs"]),
        strs(&["recording", "storage"]),
    ] {
        let mut x = min.clone();
        let src = get_mut(&mut b_s3.clone(), &p).clone();
        // the parent objects are created as needed
        if p.len() == 2 && x.get(&p[0]).is_none() {
            x[&p[0]] = json!({});
        }
        set_path(&mut x, &p, src);
        c.add(format!("minimal: add block {}", p.join(".")), x);
    }
    {
        let mut x = min.clone();
        set_path(&mut x, &strs(&["recording", "storage"]), dir_storage());
        c.add("minimal: add storage dir".into(), x);
    }
    // secret lists (every combination of single / list on the three lists of the minimal config)
    let lists = [
        json!("a"),
        json!(["a"]),
        json!(["a", "b"]),
        json!(["b", "a"]),
        json!(["a", "b", "c"]),
    ];
    for (i, l) in lists.iter().enumerate() {
        let mut x = min.clone();
        x["control"]["secret"] = l.clone();
        x["metadata"]["secret"] = lists[(i + 1) % lists.len()].clone();
        set_path(
            &mut x,
            &strs(&["http", "shieldSecret"]),
            lists[(i + 2) % lists.len()].clone(),
        );
        c.add(format!("minimal: secret lists #{i}"), x);
    }
    c
}

fn set_path(v: &mut Value, path: &[String], new: Value) {
    let (last, parent) = path.split_last().unwrap();
    let mut cur = v;
    for k in parent {
        if cur.get(k.as_str()).is_none() {
            cur[k.as_str()] = json!({});
        }
        cur = &mut cur[k.as_str()];
    }
    cur[last.as_str()] = new;
}

fn flatten(v: &Value, prefix: &str, out: &mut BTreeMap<String, Value>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(x, &p, out);
            }
        }
        _ => {
            out.insert(prefix.to_string(), v.clone());
        }
    }
}

/// RO: leaf maps of the parsed config and the `ignored` key lists equal Node's.
#[test]
fn ignored_keys_and_config_shape_match_node() {
    let corpus = build_corpus();
    let n = corpus.configs.len();
    let mut rng = Rng(SEED);
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for i in 0..n {
        pairs.push((0, i));
        pairs.push((i, 0));
        pairs.push((1, i));
        pairs.push((2, i));
        pairs.push((i, 2));
    }
    for _ in 0..RANDOM_PAIRS {
        pairs.push((rng.below(n), rng.below(n)));
    }
    let node_configs: Vec<Value> = corpus.configs.iter().map(for_node).collect();
    let input = json!({ "configs": node_configs, "pairs": pairs });
    let node = run_node(NODE_BODY, &input);
    let parsed = node["parsed"].as_array().unwrap();
    let ignored = node["ignored"].as_array().unwrap();
    assert_eq!(parsed.len(), n);

    let mut mismatches: Vec<String> = Vec::new();
    let mut rust: Vec<Option<Config>> = Vec::new();
    let (mut accepted, mut both_rejected, mut leaf_total) = (0usize, 0usize, 0usize);
    let mut leaf_paths: BTreeSet<String> = BTreeSet::new();
    for (i, raw) in corpus.configs.iter().enumerate() {
        let (node_ok, rust_res) = (
            parsed[i]["ok"].as_bool().unwrap(),
            parse_config(&for_rust(raw)),
        );
        match (node_ok, rust_res) {
            (true, Ok(cfg)) => {
                accepted += 1;
                let mut m = BTreeMap::new();
                flatten(&cfg.to_node_json(), "", &mut m);
                m.remove(RUST_ONLY);
                let mut nm = BTreeMap::new();
                for (k, t) in parsed[i]["leaves"].as_object().unwrap() {
                    if k == NODE_ONLY {
                        continue;
                    }
                    nm.insert(
                        k.clone(),
                        serde_json::from_str::<Value>(t.as_str().unwrap()).unwrap(),
                    );
                }
                leaf_total += nm.len();
                leaf_paths.extend(nm.keys().cloned());
                if m != nm {
                    let keys: BTreeSet<&String> = m.keys().chain(nm.keys()).collect();
                    let d: Vec<String> = keys
                        .into_iter()
                        .filter(|k| m.get(*k) != nm.get(*k))
                        .map(|k| format!("{k}: node {:?} rust {:?}", nm.get(k), m.get(k)))
                        .collect();
                    mismatches.push(format!(
                        "leaves of [{}]: {}",
                        corpus.labels[i],
                        d.join("; ")
                    ));
                }
                rust.push(Some(cfg));
            }
            (false, Err(e)) => {
                both_rejected += 1;
                if parsed[i]["error"].as_str().unwrap() != e.message() {
                    mismatches.push(format!(
                        "error of [{}]: node {:?} rust {:?}",
                        corpus.labels[i],
                        parsed[i]["error"],
                        e.message()
                    ));
                }
                rust.push(None);
            }
            (node_ok, r) => {
                mismatches.push(format!(
                    "parse of [{}]: node ok={node_ok}, rust ok={}",
                    corpus.labels[i],
                    r.is_ok()
                ));
                rust.push(None);
            }
        }
    }

    let (mut compared, mut non_empty, mut window_sec_listed) = (0usize, 0usize, 0usize);
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut presence_seen: BTreeSet<&str> = BTreeSet::new();
    for (k, &(i, j)) in pairs.iter().enumerate() {
        let (Some(a), Some(b)) = (&rust[i], &rust[j]) else {
            assert!(
                ignored[k].is_null(),
                "node ran ignoredKeys on a rejected config"
            );
            continue;
        };
        let want: Vec<String> = ignored[k]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect();
        let got_all = ignored_keys(a, b);
        window_sec_listed += usize::from(got_all.iter().any(|k| k == RUST_ONLY));
        let got: Vec<String> = got_all.into_iter().filter(|k| k != RUST_ONLY).collect();
        let want: Vec<String> = want.into_iter().filter(|k| k != NODE_ONLY).collect();
        compared += 1;
        if !got.is_empty() {
            non_empty += 1;
        }
        for key in &got {
            seen_keys.insert(key.clone());
            for p in ["rtmps", "http.tls", "http.shieldSecret"] {
                if key == p {
                    presence_seen.insert(p);
                }
            }
        }
        if got != want {
            mismatches.push(format!(
                "ignoredKeys([{}], [{}]): node {want:?} rust {got:?}",
                corpus.labels[i], corpus.labels[j]
            ));
        }
    }
    println!(
        "reload_node: seed {SEED:#x}; {n} configs ({accepted} parsed by both, {both_rejected} rejected by both with equal text), \
         {leaf_total} leaf values compared over {} distinct leaf paths; {compared} ignoredKeys pairs compared \
         ({non_empty} non-empty, {} distinct keys listed, presence blocks seen: {presence_seen:?}); {} mismatches",
        leaf_paths.len(),
        seen_keys.len(),
        mismatches.len()
    );
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches
            .iter()
            .take(15)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    // the corpus must exercise what it claims to
    assert_eq!(
        presence_seen.len(),
        3,
        "all three presence blocks are listed somewhere"
    );
    assert!(
        window_sec_listed > 0,
        "a pair differing in hls.windowSec lists it as ignored"
    );
    assert!(
        accepted > 150 && non_empty > 150,
        "corpus too small: {accepted} / {non_empty}"
    );
}
