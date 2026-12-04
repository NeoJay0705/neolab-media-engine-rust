//! Translation of `test/log.test.ts` of the Node engine (RT): same cases, same inputs, same expected values.

use std::cell::RefCell;
use std::rc::Rc;

use neolab_media_engine::log::{Clock, LogLevel, LogSink, Logger, create_logger};
use serde_json::{Value, json};

type Lines = Rc<RefCell<Vec<String>>>;

fn new_lines() -> Lines {
    Rc::new(RefCell::new(Vec::new()))
}

fn sink(lines: &Lines) -> LogSink {
    let lines = lines.clone();
    Rc::new(move |l: &str| lines.borrow_mut().push(l.to_string()))
}

/// `() => new Date("2026-01-02T03:04:05.000Z")`
fn fixed_clock() -> Clock {
    Rc::new(|| 1_767_323_045_000)
}

fn parse(line: &str) -> Value {
    serde_json::from_str(line).unwrap()
}

const LEVELS: [LogLevel; 4] = [
    LogLevel::Debug,
    LogLevel::Info,
    LogLevel::Warn,
    LogLevel::Error,
];

/// `for (const l of levels) log[l]("m")`
fn emit(log: &Logger) {
    log.debug("m", &[]);
    log.info("m", &[]);
    log.warn("m", &[]);
    log.error("m", &[]);
}

fn seen(lines: &Lines) -> Vec<String> {
    lines
        .borrow()
        .iter()
        .map(|l| parse(l)["level"].as_str().unwrap().to_string())
        .collect()
}

/// Node `test/log.test.ts:5`: "writes one JSON object per line to the injected sink"
#[test]
fn writes_one_json_object_per_line_to_the_injected_sink() {
    let lines = new_lines();
    let log = create_logger(Some(sink(&lines)), Some(fixed_clock()), None);
    log.info("hello", &[("a", json!(1)), ("msg", json!("overridden"))]);
    let l = lines.borrow();
    assert_eq!(l.len(), 1);
    assert!(l[0].ends_with('\n'));
    assert_eq!(
        parse(&l[0]),
        json!({ "ts": "2026-01-02T03:04:05.000Z", "level": "info", "msg": "hello", "a": 1 })
    );
}

/// Node `test/log.test.ts:14`: "never writes secret fields"
#[test]
fn never_writes_secret_fields() {
    let lines = new_lines();
    let log = create_logger(Some(sink(&lines)), None, None);
    log.info(
        "publish",
        &[
            ("streamKey", json!("k1")),
            ("hook", json!({ "secret": "s1", "hookSecret": "s2" })),
            ("connectionId", json!("c")),
        ],
    );
    let l = lines.borrow();
    // expect(lines[0]).not.toMatch(/k1|s1|s2/)
    assert!(!["k1", "s1", "s2"].iter().any(|s| l[0].contains(s)));
    assert_eq!(parse(&l[0])["connectionId"], json!("c"));
}

/// Node `test/log.test.ts:28`: "drops lines below the configured level"
#[test]
fn drops_lines_below_the_configured_level() {
    let lines = new_lines();
    emit(&create_logger(
        Some(sink(&lines)),
        None,
        Some(LogLevel::Warn),
    ));
    assert_eq!(seen(&lines), ["warn", "error"]);
    let l2 = new_lines();
    let log = create_logger(Some(sink(&l2)), None, Some(LogLevel::Info));
    log.log(LogLevel::Debug, "x", &[]);
    log.log(LogLevel::Info, "y", &[]);
    assert_eq!(seen(&l2), ["info"]);
    let l3 = new_lines();
    emit(&create_logger(Some(sink(&l3)), None, Some(LogLevel::Error)));
    assert_eq!(seen(&l3), ["error"]);
}

/// Node `test/log.test.ts:42`: "keeps every level by default"
#[test]
fn keeps_every_level_by_default() {
    let lines = new_lines();
    emit(&create_logger(Some(sink(&lines)), None, None));
    assert_eq!(seen(&lines), LEVELS.map(LogLevel::as_str));
}

/// Node `test/log.test.ts:48`: "child() adds fields; call-site fields override; reserved fields still win; redaction applies"
#[test]
fn child_adds_fields_call_site_fields_override_reserved_fields_still_win_redaction_applies() {
    let lines = new_lines();
    let log = create_logger(Some(sink(&lines)), Some(fixed_clock()), None);
    let child = log.child(&[
        ("connectionId", json!("c1")),
        ("streamId", json!("s1")),
        ("secret", json!("zz")),
    ]);
    child.info(
        "hi",
        &[
            ("streamId", json!("s2")),
            ("extra", json!(1)),
            ("level", json!("x")),
        ],
    );
    let o = parse(&lines.borrow()[0]);
    assert_eq!(
        o,
        json!({ "ts": "2026-01-02T03:04:05.000Z", "level": "info", "msg": "hi", "connectionId": "c1", "streamId": "s2", "extra": 1 })
    );
    assert!(!lines.borrow()[0].contains("zz"));
    child.child(&[("a", json!(1))]).warn("n", &[]);
    let o1 = parse(&lines.borrow()[1]);
    // toMatchObject({ connectionId: "c1", streamId: "s1", a: 1 })
    assert_eq!(
        (&o1["connectionId"], &o1["streamId"], &o1["a"]),
        (&json!("c1"), &json!("s1"), &json!(1))
    );
    log.info("plain", &[]);
    // not.toHaveProperty("connectionId")
    assert!(parse(&lines.borrow()[2]).get("connectionId").is_none());
}

/// Node `test/log.test.ts:62`: "child() inherits the level filter"
#[test]
fn child_inherits_the_level_filter() {
    let lines = new_lines();
    emit(&create_logger(Some(sink(&lines)), None, Some(LogLevel::Warn)).child(&[("k", json!(1))]));
    assert_eq!(seen(&lines), ["warn", "error"]);
}
