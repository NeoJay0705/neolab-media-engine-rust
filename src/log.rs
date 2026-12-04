//! Port of `node:src/log/index.ts`: JSON-lines logger.
//!
//! One line per call: `{"ts":…,"level":…,"msg":…,<base fields>,<call-site fields>}` followed by `\n`.
//! `ts`, `level` and `msg` keep their first positions and always win over fields of the same name (the
//! `Object.assign` rule of the Node code). Secret fields are dropped at any depth. Numbers use the JS form.
//! The engine is single-threaded (design N1), so the sink and the clock are `Rc` closures.

use std::io::Write;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::jsfmt::json_stringify;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }
}

/// Call-site fields, in order: `&[("streamId", json!("s1")), …]`. A repeated name keeps its first position, the last value wins.
pub type LogFields<'a> = &'a [(&'a str, Value)];

/// Receives one complete line, including the trailing newline.
pub type LogSink = Rc<dyn Fn(&str)>;

/// Current time as milliseconds since the Unix epoch (the `Date` the Node code gets from `now()`).
pub type Clock = Rc<dyn Fn() -> i64>;

/// Synchronous write of the line to stdout (one `write` per line, flushed). A write error is ignored.
pub fn stdout_sink() -> LogSink {
    Rc::new(|line: &str| {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    })
}

pub fn system_clock() -> Clock {
    Rc::new(|| match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    })
}

/// Field names that must never reach a log line (secrets).
const REDACTED_KEYS: [&str; 7] = [
    "streamKey",
    "secret",
    "hookSecret",
    "shieldSecret",
    "controlSecret",
    "metadataSecret",
    "authorization",
];

fn redacted(key: &str) -> bool {
    REDACTED_KEYS.contains(&key)
}

struct Inner {
    sink: LogSink,
    now: Clock,
    min: LogLevel,
    base: Vec<(String, Value)>,
}

#[derive(Clone)]
pub struct Logger {
    inner: Rc<Inner>,
}

/// JSON-lines logger. `ts`, `level` and `msg` always win over caller-supplied fields of the same name.
/// Secret fields are dropped at any depth. Lines below `level` are dropped.
/// `None` for `sink`, `now`, `level` means the defaults of the Node code: stdout, the system clock, `debug`.
pub fn create_logger(sink: Option<LogSink>, now: Option<Clock>, level: Option<LogLevel>) -> Logger {
    Logger::make(
        sink.unwrap_or_else(stdout_sink),
        now.unwrap_or_else(system_clock),
        level.unwrap_or(LogLevel::Debug),
        Vec::new(),
    )
}

impl Logger {
    fn make(sink: LogSink, now: Clock, min: LogLevel, base: Vec<(String, Value)>) -> Logger {
        Logger {
            inner: Rc::new(Inner {
                sink,
                now,
                min,
                base,
            }),
        }
    }

    pub fn log(&self, level: LogLevel, msg: &str, fields: LogFields) {
        let inner = &*self.inner;
        if level < inner.min {
            return;
        }
        let ts = Value::String(iso_string((inner.now)()));
        let reserved = [
            ("ts", ts),
            ("level", Value::String(level.as_str().to_string())),
            ("msg", Value::String(msg.to_string())),
        ];
        let mut record: Map<String, Value> = Map::new();
        for (k, v) in &reserved {
            record.insert((*k).to_string(), v.clone());
        }
        for (k, v) in &inner.base {
            record.insert(k.clone(), v.clone());
        }
        for (k, v) in fields {
            record.insert((*k).to_string(), v.clone());
        }
        for (k, v) in reserved {
            record.insert(k.to_string(), v);
        }
        let mut line = json_stringify(&Value::Object(record), &redacted);
        line.push('\n');
        (inner.sink)(&line);
    }

    pub fn debug(&self, msg: &str, fields: LogFields) {
        self.log(LogLevel::Debug, msg, fields);
    }

    pub fn info(&self, msg: &str, fields: LogFields) {
        self.log(LogLevel::Info, msg, fields);
    }

    pub fn warn(&self, msg: &str, fields: LogFields) {
        self.log(LogLevel::Warn, msg, fields);
    }

    pub fn error(&self, msg: &str, fields: LogFields) {
        self.log(LogLevel::Error, msg, fields);
    }

    /// Logger that adds `fields` to every line (call-site fields override them); inherits the level filter.
    pub fn child(&self, fields: LogFields) -> Logger {
        let mut base = self.inner.base.clone();
        for (k, v) in fields {
            match base.iter_mut().find(|(bk, _)| bk == k) {
                Some(slot) => slot.1 = v.clone(),
                None => base.push(((*k).to_string(), v.clone())),
            }
        }
        Logger::make(
            self.inner.sink.clone(),
            self.inner.now.clone(),
            self.inner.min,
            base,
        )
    }
}

/// `new Date(ms).toISOString()`: `YYYY-MM-DDTHH:mm:ss.sssZ`; years outside 0..=9999 as `±YYYYYY`.
pub fn iso_string(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    // Days since 1970-01-01 to a civil date (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let year_text = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    format!(
        "{year_text}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}
