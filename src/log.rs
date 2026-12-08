//! Port of `node:src/log/index.ts`: JSON-lines logger.
//!
//! One line per call: `{"ts":…,"level":…,"msg":…,<base fields>,<call-site fields>}` followed by `\n`.
//! `ts`, `level` and `msg` keep their first positions and always win over fields of the same name (the
//! `Object.assign` rule of the Node code). Secret fields are dropped at any depth. Numbers use the JS form.
//! The engine is single-threaded (design N1), so the sink and the clock are `Rc` closures.
//!
//! The default sink never blocks the engine thread (requirement R1.1, design D1): it pushes each line into a bounded
//! process-wide queue ([`LogQueue`], 8 MiB of line bytes) that one writer thread drains to fd 1 in FIFO order. A line that
//! does not fit is dropped and counted; once the queue is empty again the writer emits one `log lines dropped` warning.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// Capacity of the process-wide log queue: line bytes waiting for the writer thread.
pub const LOG_QUEUE_CAPACITY: usize = 8 * 1024 * 1024;

/// Pause of the writer thread when fd 1 reports `WouldBlock` (a non-blocking pipe that is full).
const WOULD_BLOCK_PAUSE: Duration = Duration::from_millis(2);

/// How long [`exit`] waits for the queue.
const EXIT_FLUSH: Duration = Duration::from_millis(1000);

/// `min_level` value while the level is unknown: the drop warning is emitted.
const LEVEL_UNKNOWN: u8 = u8::MAX;

#[derive(Default)]
struct QueueState {
    lines: VecDeque<String>,
    /// Bytes of `lines`.
    bytes: usize,
    /// The writer holds a line (or the drop warning) that is not completely written yet.
    in_flight: bool,
    /// Lines dropped since the last drop warning was taken by the writer.
    unreported: u64,
    closed: bool,
}

struct QueueShared {
    capacity: usize,
    state: Mutex<QueueState>,
    /// Signalled to the writer: a line was pushed or the queue closed.
    work: Condvar,
    /// Signalled to [`LogQueue::flush`] callers: the writer finished a line.
    idle: Condvar,
    dropped_total: AtomicU64,
    /// `LogLevel` as `u8`, or [`LEVEL_UNKNOWN`].
    min_level: AtomicU8,
}

fn lock(m: &Mutex<QueueState>) -> MutexGuard<'_, QueueState> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bounded FIFO of log lines served by one writer thread (started by [`LogQueue::with_writer`]).
/// Dropping the queue stops the thread after it has written what is queued.
pub struct LogQueue {
    shared: Arc<QueueShared>,
}

impl LogQueue {
    /// Queue of `capacity` line bytes whose writer thread writes to `writer`; `now` gives the drop warning's `ts`
    /// (milliseconds since the epoch). A `WouldBlock` error of `writer` is retried after a short pause, other errors
    /// end the line (it is lost, as a failed stdout write always was).
    pub fn with_writer(
        capacity: usize,
        writer: impl Write + Send + 'static,
        now: impl Fn() -> i64 + Send + 'static,
    ) -> LogQueue {
        let shared = Arc::new(QueueShared {
            capacity,
            state: Mutex::new(QueueState::default()),
            work: Condvar::new(),
            idle: Condvar::new(),
            dropped_total: AtomicU64::new(0),
            min_level: AtomicU8::new(LEVEL_UNKNOWN),
        });
        let s = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("log-writer".to_string())
            .spawn(move || writer_loop(&s, writer, &now));
        // Without a thread nothing is ever written: lines fill the queue and are then dropped and counted.
        drop(spawned);
        LogQueue { shared }
    }

    /// Queues `line` (with its newline) or, when it does not fit, drops and counts it. Never waits for the writer.
    pub fn push(&self, line: &str) {
        let sh = &*self.shared;
        let mut st = lock(&sh.state);
        if st.bytes + line.len() > sh.capacity {
            st.unreported += 1;
            sh.dropped_total.fetch_add(1, Ordering::Relaxed);
        } else {
            st.bytes += line.len();
            st.lines.push_back(line.to_string());
        }
        drop(st);
        sh.work.notify_one();
    }

    /// Waits until the queue and the line in progress are written (and a pending drop warning is out), at most `timeout`.
    /// `true`: everything is written.
    pub fn flush(&self, timeout: Duration) -> bool {
        let sh = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut st = lock(&sh.state);
        loop {
            if st.lines.is_empty() && !st.in_flight && st.unreported == 0 {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = sh
                .idle
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Lines dropped since the start.
    pub fn dropped_total(&self) -> u64 {
        self.shared.dropped_total.load(Ordering::Relaxed)
    }

    /// The configured minimum level: the drop warning is written only when it allows `warn`.
    pub fn set_min_level(&self, level: LogLevel) {
        self.shared.min_level.store(level as u8, Ordering::Relaxed);
    }
}

impl Drop for LogQueue {
    fn drop(&mut self) {
        lock(&self.shared.state).closed = true;
        self.shared.work.notify_all();
    }
}

fn writer_loop(sh: &QueueShared, mut w: impl Write, now: &dyn Fn() -> i64) {
    loop {
        let line = {
            let mut st = lock(&sh.state);
            loop {
                if let Some(l) = st.lines.pop_front() {
                    st.bytes -= l.len();
                    st.in_flight = true;
                    break l;
                }
                if st.unreported > 0 {
                    let count = std::mem::take(&mut st.unreported);
                    let min = sh.min_level.load(Ordering::Relaxed);
                    if min == LEVEL_UNKNOWN || min <= LogLevel::Warn as u8 {
                        st.in_flight = true;
                        break format!(
                            "{{\"ts\":\"{}\",\"level\":\"warn\",\"msg\":\"log lines dropped\",\"count\":{count}}}\n",
                            iso_string(now())
                        );
                    }
                    sh.idle.notify_all();
                    continue;
                }
                if st.closed {
                    return;
                }
                st = sh.work.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        write_line(&mut w, line.as_bytes());
        lock(&sh.state).in_flight = false;
        sh.idle.notify_all();
    }
}

fn write_line(w: &mut impl Write, mut buf: &[u8]) {
    while !buf.is_empty() {
        match w.write(buf) {
            Ok(0) => return,
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(WOULD_BLOCK_PAUSE);
            }
            Err(_) => return,
        }
    }
    let _ = w.flush();
}

/// Unbuffered fd 1 (`std::io::stdout` would add a line buffer and a lock that other users of it could hold).
struct RawStdout;

impl Write for RawStdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: `buf` is a valid readable slice for `buf.len()` bytes.
        let n = unsafe { libc::write(1, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

static STDOUT_QUEUE: OnceLock<LogQueue> = OnceLock::new();

/// The process-wide queue to fd 1; its writer thread starts on first use.
fn stdout_queue() -> &'static LogQueue {
    STDOUT_QUEUE.get_or_init(|| LogQueue::with_writer(LOG_QUEUE_CAPACITY, RawStdout, now_ms))
}

/// Lines the stdout queue dropped since the start (`engine_log_lines_dropped_total`); 0 before the first line.
pub fn dropped_total() -> u64 {
    STDOUT_QUEUE.get().map_or(0, LogQueue::dropped_total)
}

/// Waits until every queued stdout line is written, at most `timeout`; `false` on timeout.
pub fn flush(timeout: Duration) -> bool {
    STDOUT_QUEUE.get().is_none_or(|q| q.flush(timeout))
}

/// `std::process::exit` after the queued log lines were written (waiting at most 1000 ms for a stalled reader).
pub fn exit(code: i32) -> ! {
    flush(EXIT_FLUSH);
    std::process::exit(code)
}

/// Queues the line for the writer thread; never blocks. A write error is ignored.
pub fn stdout_sink() -> LogSink {
    Rc::new(|line: &str| stdout_queue().push(line))
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

pub fn system_clock() -> Clock {
    Rc::new(now_ms)
}

/// Monotonic milliseconds (see [`mono_clock`]); injectable so tests can drive it independently of the wall clock.
pub type MonoClock = Rc<dyn Fn() -> i64>;

/// Milliseconds elapsed since the creation of this clock instance, measured with `tokio::time::Instant` (monotonic; follows
/// paused tokio time in tests). The origin is per instance (no process-wide state), so several runtimes in one process
/// do not influence each other; values of different instances must therefore never be compared. The value has no meaning
/// as a date: use it ONLY for differences (durations, timeouts, retry limits, back-off, grace periods). Wall-clock
/// timestamps (`ts`, `PROGRAM-DATE-TIME`, index times, SigV4) stay on [`system_clock`].
pub fn mono_clock() -> MonoClock {
    let origin = tokio::time::Instant::now();
    Rc::new(move || {
        tokio::time::Instant::now()
            .saturating_duration_since(origin)
            .as_millis() as i64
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

/// One complete line (with its newline): the shared formatting of [`Logger::log`] and [`log_from_any_thread`].
/// `ts`, `level` and `msg` first and last-writer-wins over `base` and `fields`; secrets dropped; JS number form.
fn format_line<'a>(
    now_ms: i64,
    level: LogLevel,
    msg: &str,
    base: &[(String, Value)],
    fields: impl Iterator<Item = (&'a str, &'a Value)>,
) -> String {
    let reserved = [
        ("ts", Value::String(iso_string(now_ms))),
        ("level", Value::String(level.as_str().to_string())),
        ("msg", Value::String(msg.to_string())),
    ];
    let mut record: Map<String, Value> = Map::new();
    for (k, v) in &reserved {
        record.insert((*k).to_string(), v.clone());
    }
    for (k, v) in base {
        record.insert(k.clone(), v.clone());
    }
    for (k, v) in fields {
        record.insert(k.to_string(), v.clone());
    }
    for (k, v) in reserved {
        record.insert(k.to_string(), v);
    }
    let mut line = json_stringify(&Value::Object(record), &redacted);
    line.push('\n');
    line
}

/// Logs one line of a logger without base fields from any thread (the engine `Logger` is `Rc`). The line has the text
/// `Logger::log` gives and goes to the process-wide stdout queue; lines below the configured minimum level are dropped.
pub fn log_from_any_thread(level: LogLevel, msg: &str, fields: Vec<(String, Value)>) {
    log_to_queue(stdout_queue(), now_ms(), level, msg, fields);
}

/// [`log_from_any_thread`] for a given queue and time (`now_ms`: milliseconds since the epoch). The queue's minimum level
/// applies; unknown means every level.
pub fn log_to_queue(
    queue: &LogQueue,
    now_ms: i64,
    level: LogLevel,
    msg: &str,
    fields: Vec<(String, Value)>,
) {
    let min = queue.shared.min_level.load(Ordering::Relaxed);
    if min != LEVEL_UNKNOWN && (level as u8) < min {
        return;
    }
    let line = format_line(
        now_ms,
        level,
        msg,
        &[],
        fields.iter().map(|(k, v)| (k.as_str(), v)),
    );
    queue.push(&line);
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
    let level = level.unwrap_or(LogLevel::Debug);
    let sink = sink.unwrap_or_else(|| {
        stdout_queue().set_min_level(level);
        stdout_sink()
    });
    Logger::make(sink, now.unwrap_or_else(system_clock), level, Vec::new())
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
        let line = format_line(
            (inner.now)(),
            level,
            msg,
            &inner.base,
            fields.iter().map(|(k, v)| (*k, v)),
        );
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
