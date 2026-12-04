//! Port of `node:src/reload/index.ts`: configuration reload (P7 design D5–D10). Order: D7 validate everything (nothing is
//! applied on any error) → D6 compare the non-reloadable keys → D8 apply in one synchronous step → D9 log → D10 count.
//!
//! `reload` runs synchronously on the engine thread with std file I/O, so two reloads never overlap (D1). It uses
//! `config::load_config` (the full schema, without the M1 start rejections: a `transcode.encoder` change is accepted and
//! listed as ignored, `node:test/reload.test.ts:511-517`). The `load` injection of the Node `createReloader` is not ported
//! (no Node test uses it). Known difference (M2 design M2-N1): a key that OpenSSL accepts and ring cannot use (RSA below
//! 2048 bits, EC P-521) makes the reload fail with `<name>: keyPath <p> is not a valid private key`, as at start.
//! `credentials` (M1) holds the shared secrets that the servers read at use time.

pub mod credentials;

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use serde_json::{Value, json};

use crate::config::{Config, load_config};
use crate::http::server::{HttpServer, http_secure_context};
use crate::log::{LogLevel, Logger};
use crate::rtmp::server::{RtmpServer, create_secure_context};
use crate::tls::{TlsMaterial, TlsPaths, load_tls_material};
use credentials::{CredentialSnapshot, Credentials, snapshot_of};

pub struct ReloadDeps {
    /// The configuration the engine was started with.
    pub config: Rc<Config>,
    pub credentials: Rc<Credentials>,
    pub http: HttpServer,
    pub rtmp: RtmpServer,
    pub logger: Logger,
    /// Called once per reload with its result (the D10 metric: `true` = success); absent when metrics are disabled.
    pub on_result: Option<Box<dyn Fn(bool)>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReloadResult {
    Ok { ignored: Vec<String> },
    Failed { error: String },
}

pub struct Reloader {
    deps: ReloadDeps,
    running: std::cell::RefCell<Rc<Config>>,
}

/// Leaf paths of a parsed config (as JSON text); arrays are leaves.
fn flatten(v: &Value, prefix: &str, out: &mut BTreeMap<String, String>) {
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
            out.insert(prefix.to_string(), v.to_string());
        }
    }
}

/// D5 keys, compared by neither D6 nor listed. Presence changes of the three optional blocks are handled apart.
const RELOADABLE: [&str; 8] = [
    "hook.secret",
    "control.secret",
    "metadata.secret",
    "http.shieldSecret",
    "http.tls.certPath",
    "http.tls.keyPath",
    "rtmps.certPath",
    "rtmps.keyPath",
];

/// D6: key paths (names only) of the non-reloadable differences between the running and the new config, sorted.
pub fn ignored_keys(running: &Config, next: &Config) -> Vec<String> {
    let (mut a, mut b) = (BTreeMap::new(), BTreeMap::new());
    flatten(&running.to_node_json(), "", &mut a);
    flatten(&next.to_node_json(), "", &mut b);
    let mut presence: Vec<&str> = Vec::new();
    let mut skip_prefix: Vec<&str> = Vec::new();
    let mut check = |name: &'static str, prefix: &'static str, was: bool, now: bool| {
        if was != now {
            presence.push(name);
            skip_prefix.push(prefix);
        }
    };
    check(
        "rtmps",
        "rtmps.",
        running.rtmps.is_some(),
        next.rtmps.is_some(),
    );
    check(
        "http.tls",
        "http.tls.",
        running.http.tls.is_some(),
        next.http.tls.is_some(),
    );
    if running.http.shield_secret.is_some() != next.http.shield_secret.is_some() {
        presence.push("http.shieldSecret");
    }
    let mut out: BTreeSet<String> = presence.iter().map(|s| s.to_string()).collect();
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for k in keys {
        if RELOADABLE.contains(&k.as_str())
            || skip_prefix.iter().any(|p| k.starts_with(p))
            || a.get(k) == b.get(k)
        {
            continue;
        }
        out.insert(k.clone());
    }
    out.into_iter().collect()
}

/// What a reload prepared in D7 for one TLS listener.
struct Prepared<C> {
    material: TlsMaterial,
    context: C,
}

fn prepare_tls<C>(
    name: &str,
    paths: &TlsPaths,
    build: impl Fn(&TlsMaterial) -> Result<C, String>,
) -> Result<Prepared<C>, String> {
    let material = load_tls_material(name, paths).map_err(|e| e.message)?;
    match build(&material) {
        Ok(context) => Ok(Prepared { material, context }),
        Err(_) => Err(format!(
            "{name}: certificate and key could not be loaded into a TLS context"
        )),
    }
}

pub fn create_reloader(deps: ReloadDeps) -> Reloader {
    let running = std::cell::RefCell::new(Rc::clone(&deps.config));
    Reloader { deps, running }
}

impl Reloader {
    /// What is actually running: the start config with the reloadable keys of every successful reload applied.
    pub fn running(&self) -> Rc<Config> {
        Rc::clone(&self.running.borrow())
    }

    fn fail(&self, error: String) -> ReloadResult {
        self.deps
            .logger
            .warn("config reload failed", &[("error", json!(error))]);
        if let Some(f) = &self.deps.on_result {
            f(false);
        }
        ReloadResult::Failed { error }
    }

    /// Never panics on input. Runs synchronously (file reads included), so two reloads never overlap (D1).
    pub fn reload(&self, path: &str) -> ReloadResult {
        let running = self.running();
        // D7: full validation as at start (without the M1 start rejections), then the TLS material of the listeners
        // whose block is in both configs.
        let next = match load_config(path) {
            Ok(c) => c,
            Err(e) => return self.fail(e.message().to_string()),
        };
        let mut http_tls = None;
        let mut rtmps_tls = None;
        if let (Some(_), Some(t)) = (&running.http.tls, &next.http.tls) {
            let paths = TlsPaths {
                cert_path: &t.cert_path,
                key_path: &t.key_path,
            };
            match prepare_tls("http.tls", &paths, http_secure_context) {
                Ok(p) => http_tls = Some(p),
                Err(e) => return self.fail(e),
            }
        }
        if let (Some(_), Some(t)) = (&running.rtmps, &next.rtmps) {
            let paths = TlsPaths {
                cert_path: &t.cert_path,
                key_path: &t.key_path,
            };
            match prepare_tls("rtmps", &paths, create_secure_context) {
                Ok(p) => rtmps_tls = Some(p),
                Err(e) => return self.fail(e),
            }
        }

        // D6
        let ignored = ignored_keys(&running, &next);

        // D8: nothing below can fail on input (contexts exist); the TLS swaps come first so that a failure leaves the
        // credentials unchanged.
        let shield_both = running.http.shield_secret.is_some() && next.http.shield_secret.is_some();
        if let Some(p) = &http_tls {
            if self.deps.http.set_tls(&p.material).is_err() {
                return self.fail("TLS replacement failed: Error".to_string());
            }
        }
        let rtmps_swapped = rtmps_tls.is_some();
        if let Some(p) = rtmps_tls {
            self.deps.rtmp.set_secure_context(p.context);
        }
        let snap = snapshot_of(&next);
        // the check's state never changes (D5)
        let shield_secrets = if shield_both {
            snap.shield_secrets
        } else {
            self.deps.credentials.current().shield_secrets.clone()
        };
        self.deps.credentials.replace(CredentialSnapshot {
            hook_secret: snap.hook_secret,
            control_secrets: snap.control_secrets,
            metadata_secrets: snap.metadata_secrets,
            shield_secrets,
        });

        // The running config: the reloadable keys of the new config, every other key (and every presence) as running.
        let mut r = (*running).clone();
        r.hook.secret = next.hook.secret.clone();
        r.control.secret = next.control.secret.clone();
        r.metadata.secret = next.metadata.secret.clone();
        if shield_both {
            r.http.shield_secret = next.http.shield_secret.clone();
        }
        if http_tls.is_some() && next.http.tls.is_some() {
            r.http.tls = next.http.tls.clone();
        }
        if let (true, Some(rs), Some(ns)) = (rtmps_swapped, r.rtmps.as_mut(), &next.rtmps) {
            rs.cert_path = ns.cert_path.clone();
            rs.key_path = ns.key_path.clone();
        }
        *self.running.borrow_mut() = Rc::new(r);

        // D9, D10
        let level = if ignored.is_empty() {
            LogLevel::Info
        } else {
            LogLevel::Warn
        };
        self.deps.logger.log(
            level,
            "config reloaded",
            &[("result", json!("success")), ("ignored", json!(ignored))],
        );
        if let Some(f) = &self.deps.on_result {
            f(true);
        }
        ReloadResult::Ok { ignored }
    }
}
