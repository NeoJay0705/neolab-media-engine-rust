//! R1.9 (design D9): `log_to_queue` / `log_from_any_thread` write the same line text as `Logger::log` (fixed clock), apply the
//! queue's minimum level, and can be called from another thread.

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use neolab_media_engine::log::{Clock, LogLevel, LogQueue, LogSink, create_logger, log_to_queue};
use serde_json::{Value, json};

/// 2026-01-02T03:04:05.123Z
const NOW: i64 = 1_767_323_045_123;

#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn queue() -> (LogQueue, Out) {
    let out = Out::default();
    (LogQueue::with_writer(1 << 20, out.clone(), || NOW), out)
}

fn text(q: &LogQueue, out: &Out) -> String {
    assert!(q.flush(Duration::from_secs(5)));
    String::from_utf8(out.0.lock().unwrap().clone()).unwrap()
}

type Case = (LogLevel, &'static str, Vec<(&'static str, Value)>);

fn cases() -> Vec<Case> {
    vec![
        (
            LogLevel::Info,
            "hello \"w\"\n\u{1}é😀\u{2028}",
            vec![
                ("a", json!(1)),
                ("msg", json!("x")),
                ("b", json!(1.5)),
                ("c", json!(1e21)),
                ("d", json!(1e-7)),
                ("e", json!(-0.0)),
                ("f", json!(f64::NAN)),
                ("g", json!([1, 2.5, { "secret": 1, "k": null }])),
                ("streamKey", json!("k")),
                ("ts", json!("no")),
                ("a", json!(2)),
            ],
        ),
        (
            LogLevel::Error,
            "shutdown deadline exceeded",
            vec![("budgetMs", json!(13000)), ("authorization", json!("x"))],
        ),
        (LogLevel::Debug, "d", vec![]),
        (LogLevel::Warn, "w", vec![("level", json!("fake"))]),
    ]
}

#[test]
fn log_from_any_thread_has_the_text_of_logger_log() {
    let lines: Rc<RefCell<Vec<String>>> = Rc::default();
    let l2 = lines.clone();
    let sink: LogSink = Rc::new(move |l: &str| l2.borrow_mut().push(l.to_string()));
    let now: Clock = Rc::new(|| NOW);
    let logger = create_logger(Some(sink), Some(now), Some(LogLevel::Debug));
    let (q, out) = queue();
    for (level, msg, fields) in cases() {
        logger.log(level, msg, &fields);
        let owned = fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        // From another thread: the queue is the only shared state.
        std::thread::scope(|s| {
            s.spawn(|| log_to_queue(&q, NOW, level, msg, owned));
        });
    }
    let want: String = lines.borrow().concat();
    assert_eq!(want.lines().count(), 4);
    assert_eq!(text(&q, &out), want);
}

#[test]
fn log_from_any_thread_respects_the_minimum_level() {
    let (q, out) = queue();
    q.set_min_level(LogLevel::Warn);
    log_to_queue(&q, NOW, LogLevel::Debug, "d", vec![]);
    log_to_queue(&q, NOW, LogLevel::Info, "i", vec![]);
    log_to_queue(&q, NOW, LogLevel::Warn, "w", vec![]);
    log_to_queue(&q, NOW, LogLevel::Error, "e", vec![]);
    let msgs: Vec<String> = text(&q, &out)
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["msg"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(msgs, ["w", "e"]);
}
