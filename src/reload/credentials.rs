//! Port of `node:src/reload/credentials.ts`.

use std::cell::RefCell;
use std::rc::Rc;

use crate::config::Config;

/// The shared secrets in use (P7 design D4). Secrets only: TLS material is replaced on the servers (D8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialSnapshot {
    /// Outbound: admission hook calls and event deliveries.
    pub hook_secret: String,
    pub control_secrets: Vec<String>,
    /// `None`: the Shield credential check is off.
    pub shield_secrets: Option<Vec<String>>,
    pub metadata_secrets: Vec<String>,
}

pub fn snapshot_of(config: &Config) -> CredentialSnapshot {
    CredentialSnapshot {
        hook_secret: config.hook.secret.clone(),
        control_secrets: config.control.secret.clone(),
        shield_secrets: config.http.shield_secret.clone(),
        metadata_secrets: config.metadata.secret.clone(),
    }
}

/// Owns the current snapshot. Users read `current()` at use time; a reload replaces it in one assignment.
pub struct Credentials {
    snap: RefCell<Rc<CredentialSnapshot>>,
}

impl Credentials {
    pub fn new(initial: CredentialSnapshot) -> Credentials {
        Credentials {
            snap: RefCell::new(Rc::new(initial)),
        }
    }

    pub fn current(&self) -> Rc<CredentialSnapshot> {
        Rc::clone(&self.snap.borrow())
    }

    pub fn replace(&self, next: CredentialSnapshot) {
        *self.snap.borrow_mut() = Rc::new(next);
    }

    pub fn from_config(config: &Config) -> Credentials {
        Credentials::new(snapshot_of(config))
    }
}
