//! Rust-only (RO): the exact text of log lines. The expected lines were produced by the Node logger
//! (`node:src/log/index.ts`, built `dist/log/index.js`) for the same calls with a fixed clock
//! (`new Date(1767323045123)`), including key order, escaping and number forms.

use std::cell::RefCell;
use std::rc::Rc;

use neolab_media_engine::identity::{new_boot_id, new_connection_id};
use neolab_media_engine::log::{Clock, LogSink, create_logger, iso_string};
use serde_json::json;

const EXPECTED: [&str; 4] = [
    r##"{"1":"one","2":"two","ts":"2026-01-02T03:04:05.123Z","level":"info","msg":"hello \"w\"\n\u0001é😀 ","a":1,"b":1.5,"c":1e+21,"d":1e-7,"e":0,"f":null,"g":[1,2.5,{"k":null}],"h":{"n":{"y":true}},"z":0.30000000000000004}"##,
    r##"{"ts":"2026-01-02T03:04:05.123Z","level":"warn","msg":"w","nodeId":"n","streamId":"s2","bootId":"b","z":1}"##,
    r##"{"ts":"2026-01-02T03:04:05.123Z","level":"error","msg":"e","nodeId":"n","streamId":"s3","extra":2}"##,
    r##"{"ts":"2026-01-02T03:04:05.123Z","level":"debug","msg":"d","big":123456789012345680000,"tiny":5e-324,"neg":-1234.5678,"i":9007199254740992}"##,
];

#[test]
fn log_lines_have_the_same_text_as_the_node_logger() {
    let lines: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let l2 = lines.clone();
    let sink: LogSink = Rc::new(move |l: &str| l2.borrow_mut().push(l.to_string()));
    let now: Clock = Rc::new(|| 1_767_323_045_123);
    let log = create_logger(
        Some(sink),
        Some(now),
        Some(neolab_media_engine::log::LogLevel::Debug),
    );
    log.info(
        "hello \"w\"\n\u{1}é😀\u{2028}",
        &[
            ("a", json!(1)),
            ("msg", json!("x")),
            ("b", json!(1.5)),
            ("c", json!(1e21)),
            ("d", json!(1e-7)),
            ("e", json!(-0.0)),
            ("f", json!(f64::NAN)),
            ("g", json!([1, 2.5, { "secret": 1, "k": null }])),
            (
                "h",
                json!({ "authorization": "z", "n": { "streamKey": 1, "y": true } }),
            ),
            ("2", json!("two")),
            ("1", json!("one")),
            ("z", json!(0.1 + 0.2)),
        ],
    );
    let child = log.child(&[
        ("nodeId", json!("n")),
        ("ts", json!("base-ts")),
        ("streamId", json!("s1")),
        ("secret", json!("q")),
    ]);
    child.warn(
        "w",
        &[
            ("streamId", json!("s2")),
            ("level", json!("x")),
            ("bootId", json!("b")),
            ("z", json!(1)),
        ],
    );
    child
        .child(&[("streamId", json!("s3")), ("extra", json!(2))])
        .error("e", &[]);
    log.debug(
        "d",
        &[
            ("big", json!(123456789012345680000.0)),
            ("tiny", json!(5e-324)),
            ("neg", json!(-1234.5678)),
            ("i", json!(9007199254740993u64)),
        ],
    );
    let got = lines.borrow();
    assert_eq!(got.len(), EXPECTED.len());
    for (g, e) in got.iter().zip(EXPECTED) {
        assert_eq!(g, &format!("{e}\n"));
    }
}

#[test]
fn iso_string_matches_date_to_iso_string() {
    for (ms, want) in [
        (0, "1970-01-01T00:00:00.000Z"),
        (-1, "1969-12-31T23:59:59.999Z"),
        (951782400000, "2000-02-29T00:00:00.000Z"),
        (1000000000000, "2001-09-09T01:46:40.000Z"),
        (253402300799999, "9999-12-31T23:59:59.999Z"),
        (253402300800000, "+010000-01-01T00:00:00.000Z"),
        (-62198755200000, "-000001-01-01T00:00:00.000Z"),
        (-62198755200001, "-000002-12-31T23:59:59.999Z"),
        (-62167219200000, "0000-01-01T00:00:00.000Z"),
        (-62167219200001, "-000001-12-31T23:59:59.999Z"),
        (8640000000000000, "+275760-09-13T00:00:00.000Z"),
        (-8640000000000000, "-271821-04-20T00:00:00.000Z"),
        (1767323045123, "2026-01-02T03:04:05.123Z"),
    ] {
        assert_eq!(iso_string(ms), want, "{ms}");
    }
}

#[test]
fn ids_are_lowercase_uuid_v4_and_unique() {
    let ok = |s: &str| {
        let b = s.as_bytes();
        s.len() == 36
            && [8, 13, 18, 23].iter().all(|i| b[*i] == b'-')
            && b[14] == b'4'
            && matches!(b[19], b'8' | b'9' | b'a' | b'b')
            && s.chars().enumerate().all(|(i, c)| {
                [8, 13, 18, 23].contains(&i) || c.is_ascii_digit() || ('a'..='f').contains(&c)
            })
    };
    let ids: Vec<String> = (0..200)
        .flat_map(|_| [new_boot_id(), new_connection_id()])
        .collect();
    assert!(ids.iter().all(|s| ok(s)), "{ids:?}");
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
}
