//! RT: translation of `test/metadata-filter.test.ts` of the Node engine (4 `it` cases, no templated loops).

use std::collections::HashSet;

use neolab_media_engine::metadata::{
    SubscribeFilter, fnv1a32, matches_filter, parse_subscribe_body,
};

fn ids(v: &[&str]) -> SubscribeFilter {
    SubscribeFilter::StreamIds(v.iter().map(|s| (*s).to_string()).collect::<HashSet<_>>())
}

/// `V3: FNV-1a filter` / fnv1a32 vectors (test/metadata-filter.test.ts:5)
#[test]
fn fnv1a32_vectors() {
    assert_eq!(fnv1a32(""), 0x811c9dc5);
    assert_eq!(fnv1a32("a"), 0xe40c292c);
    assert_eq!(fnv1a32("foobar"), 0xbf9cf968);
}

/// `V3: FNV-1a filter` / hashes the UTF-8 bytes (test/metadata-filter.test.ts:11)
#[test]
fn hashes_the_utf_8_bytes() {
    // "é" is C3 A9 in UTF-8: h = ((0x811c9dc5 ^ 0xc3) * p) ^ 0xa9) * p
    let mut h: u32 = 0x811c9dc5;
    for b in [0xc3u32, 0xa9] {
        h = (h ^ b).wrapping_mul(16777619);
    }
    assert_eq!(fnv1a32("é"), h);
}

/// `V3: FNV-1a filter` / matches a streamIds set and a shard (test/metadata-filter.test.ts:18)
#[test]
fn matches_a_stream_ids_set_and_a_shard() {
    assert!(matches_filter(&ids(&["a", "b"]), "a"));
    assert!(!matches_filter(&ids(&["a", "b"]), "c"));
    assert!(matches_filter(
        &SubscribeFilter::Shard { k: 0, n: 1 },
        "anything"
    ));
    let n = 7;
    for s in ["a", "foobar", "stream-1", "x"] {
        let k = fnv1a32(s) % n;
        assert!(matches_filter(&SubscribeFilter::Shard { k, n }, s));
        assert!(!matches_filter(
            &SubscribeFilter::Shard { k: (k + 1) % n, n },
            s
        ));
    }
}

/// `V3: FNV-1a filter` / parseSubscribeBody accepts exactly the documented shapes (test/metadata-filter.test.ts:30)
#[test]
fn parse_subscribe_body_accepts_exactly_the_documented_shapes() {
    assert_eq!(
        parse_subscribe_body(r#"{"streamIds":["a","a","b"]}"#),
        Some(ids(&["a", "b"]))
    );
    assert_eq!(
        parse_subscribe_body(r#"{"shard":{"k":0,"n":1}}"#),
        Some(SubscribeFilter::Shard { k: 0, n: 1 })
    );
    assert_eq!(
        parse_subscribe_body(r#"{"shard":{"k":65535,"n":65536}}"#),
        Some(SubscribeFilter::Shard { k: 65535, n: 65536 })
    );
    let list = |n: usize| {
        (0..n)
            .map(|i| format!("\"s{i}\""))
            .collect::<Vec<_>>()
            .join(",")
    };
    let too_many = format!("{{\"streamIds\":[{}]}}", list(1001));
    let bad = [
        "",
        "x",
        "[]",
        "null",
        "{}",
        r#"{"streamIds":[]}"#,
        r#"{"streamIds":[""]}"#,
        r#"{"streamIds":[1]}"#,
        r#"{"streamIds":"a"}"#,
        r#"{"shard":{"k":0}}"#,
        r#"{"shard":{"k":0,"n":0}}"#,
        r#"{"shard":{"k":1,"n":1}}"#,
        r#"{"shard":{"k":-1,"n":2}}"#,
        r#"{"shard":{"k":0.5,"n":2}}"#,
        r#"{"shard":{"k":0,"n":65537}}"#,
        r#"{"shard":{"k":"0","n":2}}"#,
        r#"{"shard":{"k":0,"n":2,"x":1}}"#,
        r#"{"streamIds":["a"],"shard":{"k":0,"n":1}}"#,
        r#"{"streamIds":["a"],"x":1}"#,
        too_many.as_str(),
    ];
    for b in bad {
        assert_eq!(parse_subscribe_body(b), None, "{}", &b[..b.len().min(60)]);
    }
    assert!(parse_subscribe_body(&format!("{{\"streamIds\":[{}]}}", list(1000))).is_some());
}
