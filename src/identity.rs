//! Port of `node:src/identity/index.ts`.
//! nodeId is not generated here: it comes from the config (`Config::node_id`).

use uuid::Uuid;

/// `crypto.randomUUID()`: a random (version 4) UUID, lowercase with hyphens.
fn random_uuid() -> String {
    Uuid::new_v4().hyphenated().to_string()
}

pub fn new_boot_id() -> String {
    random_uuid()
}

pub fn new_connection_id() -> String {
    random_uuid()
}
