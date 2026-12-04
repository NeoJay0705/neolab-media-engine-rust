//! Port of `node:src/http/bearer.ts`.

use sha2::{Digest, Sha256};

fn sha256(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

/// `timingSafeEqual` of two equal-length digests: no early exit.
fn timing_safe_equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Constant-time check of `Authorization: Bearer <secret>` against a list of accepted secrets (P7 design D3, R9.7).
/// The SHA-256 of the header is compared with the SHA-256 of every accepted value without an early exit; hashing
/// equalizes the compared lengths.
pub fn bearer_check(secrets: &[String]) -> impl Fn(Option<&str>) -> bool + use<> {
    let expected: Vec<[u8; 32]> = secrets
        .iter()
        .map(|s| sha256(&format!("Bearer {s}")))
        .collect();
    move |header| {
        let got = sha256(header.unwrap_or(""));
        let mut ok = false;
        for e in &expected {
            if timing_safe_equal(&got, e) {
                ok = true;
            }
        }
        ok
    }
}
