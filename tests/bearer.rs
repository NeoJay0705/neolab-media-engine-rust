//! Translation of `test/bearer.test.ts` (Node engine v0.1.0): `bearerCheck` (P7 V2). 2 `it` cases, 2 Rust tests.

use neolab_media_engine::http::bearer::bearer_check;

/// `V2: two values: either is accepted; anything else and a missing header are rejected` (bearer.test.ts:5)
#[test]
fn v2_two_values_either_is_accepted_anything_else_and_a_missing_header_are_rejected() {
    let ok = bearer_check(&["OLD".into(), "NEW".into()]);
    assert!(ok(Some("Bearer OLD")));
    assert!(ok(Some("Bearer NEW")));
    assert!(!ok(Some("Bearer OTHER")));
    assert!(!ok(Some("Bearer OLDNEW")));
    assert!(!ok(Some("OLD")));
    assert!(!ok(Some("bearer OLD")));
    assert!(!ok(Some("")));
    assert!(!ok(None));
}

/// `V2: one value behaves as before` (bearer.test.ts:17)
#[test]
fn v2_one_value_behaves_as_before() {
    let ok = bearer_check(&["S".into()]);
    assert!(ok(Some("Bearer S")));
    assert!(!ok(Some("Bearer S ")));
    assert!(!ok(Some("Bearer SS")));
    assert!(!ok(None));
}
