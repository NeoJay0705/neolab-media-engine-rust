//! Port of `node:src/transcode/probe.ts`: the encoder probe (P9 design D21) and the start check (P11 D13).
//!
//! - [`default_probe_runner`] runs `ffmpegPath args...` and reports success (exit status 0 within the timeout). It spawns with
//!   `tokio::process` (M3 addendum M3-D1), PD2: stdin and stdout are `/dev/null`, stderr is the child end of a
//!   `socketpair(AF_UNIX, SOCK_STREAM)` (blocking; only the parent end is non-blocking) and the parent closes its copy of the
//!   child end right after the spawn.
//! - PD3: the child is driven on the engine thread. The result is decided when the exit status is known **and** stderr
//!   reached EOF (Node `close`), except for the timeout, which decides at once. The child is always reaped (the task that owns
//!   it ends only after `wait` returned) and never signalled after the reap: the SIGKILL of the timeout goes through
//!   `Child::start_kill`, which is a no-op once the status is known, and is not sent at all when it is already known.
//! - PD5: the detail texts are Node's: `cannot run <path>: <CODE>`, `exit <code>` / `exit signal <NAME>`, the last 3 stderr
//!   lines joined by ` | ` from a 2000-character tail, `timed out after <ms> ms`.
//! - [`check_encoder_at_start`] and [`EncoderProbe`] are the Node functions. A Node promise is a `Future` (a runner returns
//!   `Err` where the Node runner throws or rejects); `requestProbe` runs the runner synchronously, so the process is spawned
//!   before it returns, and concurrent requests share one run (each gets the result through a one-shot channel).
//!
//! Single engine thread: state is in `Cell`s and `RefCell`s and shared through `Rc`; the timers are engine timers
//! ([`crate::evloop`]), the child events are top-level callbacks ([`evloop::run_callback`]).

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::os::unix::process::ExitStatusExt;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;

use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::sync::{Notify, oneshot};

use super::capacity::TranscodeCapacity;
use crate::config::{TranscodeConfig, TranscodeEncoder, is_js_whitespace};
use crate::evloop::{self, TimerId};
use crate::log::Logger;
use crate::nodeerr;

/// D21 runtime probe timeout: a hung GPU is still detected quickly (with the CUDA cache written at start the probe takes about 1 s).
pub const PROBE_TIMEOUT_MS: u64 = 10_000;

/// P11 D13 start check timeout. The first GPU probe on a machine without a CUDA compute cache JIT-compiles `scale_cuda` (about
/// 7 s); the start check is the one place where waiting is harmless, and 60 s leaves margin for slower CPUs.
pub const START_PROBE_TIMEOUT_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub ok: bool,
    /// Why it failed (exit status, spawn error, timeout, last stderr lines).
    pub detail: Option<String>,
}

impl ProbeOutcome {
    pub fn ok() -> ProbeOutcome {
        ProbeOutcome {
            ok: true,
            detail: None,
        }
    }

    pub fn failed(detail: impl Into<String>) -> ProbeOutcome {
        ProbeOutcome {
            ok: false,
            detail: Some(detail.into()),
        }
    }
}

/// What a runner returns: the outcome, or `Err(message)` where the Node runner throws (a rejected promise).
pub type ProbeFuture = Pin<Box<dyn Future<Output = Result<ProbeOutcome, String>>>>;

/// Runs `ffmpegPath args...` and reports success (exit status 0 within `timeoutMs`). Injectable for tests.
pub type ProbeRunner = Rc<dyn Fn(&str, &[&str], u64) -> ProbeFuture>;

/// D21 / P11 D13: the NVENC check and the CPU check. The GPU probe exercises the CUDA filter the sessions use (a real downscale
/// 512x288 -> 256x144 through `hwupload_cuda,scale_cuda`; NVENC rejects 128x72), so the start check compiles `scale_cuda` once and
/// writes it to the CUDA compute cache; later sessions load it from there instead of compiling within their input backlog limit.
pub const GPU_PROBE_ARGS: &[&str] = &[
    "-hide_banner",
    "-init_hw_device",
    "cuda=cu",
    "-filter_hw_device",
    "cu",
    "-f",
    "lavfi",
    "-i",
    "testsrc=size=512x288:rate=30",
    "-frames:v",
    "1",
    "-vf",
    "format=nv12,hwupload_cuda,scale_cuda=256:144:format=nv12",
    "-c:v",
    "h264_nvenc",
    "-f",
    "null",
    "-",
];
pub const CPU_PROBE_ARGS: &[&str] = &["-version"];

/// `util.inspect(s)` of a string (single quotes unless the string holds one; `\xNN` escapes), for the one error text of
/// Node's `spawn` that quotes the file name.
fn inspect_string(s: &str) -> String {
    let quote = if !s.contains('\'') {
        '\''
    } else if !s.contains('"') {
        '"'
    } else if !s.contains('`') && !s.contains("${") {
        '`'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            '\'' if quote == '\'' => out.push_str("\\'"),
            c if c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c) => {
                out.push_str(&format!("\\x{:02X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `child_process.spawn(file)` refuses a file name with a NUL byte before it spawns (the throw inside the promise executor
/// rejects the promise): `ERR_INVALID_ARG_VALUE` with the inspected value cut to 128 UTF-16 units.
fn null_byte_error(path: &str) -> String {
    let mut inspected: Vec<u16> = inspect_string(path).encode_utf16().collect();
    let cut = inspected.len() > 128;
    inspected.truncate(128);
    let mut text = String::from_utf16_lossy(&inspected);
    if cut {
        text.push_str("...");
    }
    format!("The argument 'file' must be a string without null bytes. Received {text}")
}

/// `e.code ?? e.message` of a spawn error.
fn error_code_or_message(e: &std::io::Error) -> String {
    nodeerr::io_error_code(e).unwrap_or_else(|| e.to_string())
}

/// The state shared by the runner's task and its timeout timer: the result slot (Node's `done` flag and `resolve`), the
/// timer and the kill request.
struct Run {
    slot: RefCell<Option<oneshot::Sender<ProbeOutcome>>>,
    timer: Cell<Option<TimerId>>,
    kill: Notify,
}

impl Run {
    /// `finish` of Node: the first call decides, it clears the timer and resolves.
    fn finish(&self, o: ProbeOutcome) {
        let Some(tx) = self.slot.borrow_mut().take() else {
            return;
        };
        if let Some(t) = self.timer.take() {
            evloop::clear_timeout(t);
        }
        let _ = tx.send(o);
    }

    fn decided(&self) -> bool {
        self.slot.borrow().is_none()
    }
}

/// Starts `path args...` with PD2 stdio. The parent's copy of the child end is closed when this returns.
fn spawn_probe(path: &str, args: &[&str]) -> std::io::Result<(tokio::process::Child, UnixStream)> {
    // `UnixStream::pair` is `socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC)`: neither end leaks into other children; the
    // child end is `dup2`ed onto fd 2 by the spawn, which clears the flag there. Both ends are blocking until changed.
    let (parent, child_end) = StdUnixStream::pair()?;
    parent.set_nonblocking(true)?;
    let mut cmd = tokio::process::Command::new(path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(OwnedFd::from(child_end)));
    // R1.8: the probe child dies with the engine (the parent's pid is read before the fork).
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: the closure only calls async-signal-safe functions (`prctl`, `getppid`) and builds an OS error code.
    unsafe {
        cmd.pre_exec(move || super::session::die_with_parent(parent_pid));
    }
    let spawned = cmd.spawn();
    drop(cmd); // closes the parent's copy of the child end, also when the spawn failed
    let child = spawned?;
    Ok((child, UnixStream::from_std(parent)?))
}

/// The `detail` of a failed exit: `exit <code>` or `exit signal <NAME>`, then `: ` and the last 3 lines of the stderr tail.
fn exit_detail(status: ExitStatus, tail: &[u16]) -> String {
    let text = String::from_utf16_lossy(tail);
    let trimmed = text.trim_matches(is_js_whitespace);
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let last = lines[lines.len().saturating_sub(3)..].join(" | ");
    let what = match status.code() {
        Some(c) => c.to_string(),
        None => format!(
            "signal {}",
            nodeerr::signal_name(status.signal().unwrap_or(0))
        ),
    };
    if last.is_empty() {
        format!("exit {what}")
    } else {
        format!("exit {what}: {last}")
    }
}

/// `defaultProbeRunner`: the spawn happens when this is called (Node runs the promise executor synchronously); the returned
/// future waits for the result.
pub fn default_probe_runner(ffmpeg_path: &str, args: &[&str], timeout_ms: u64) -> ProbeFuture {
    if ffmpeg_path.contains('\0') {
        let message = null_byte_error(ffmpeg_path);
        return Box::pin(async move { Err(message) });
    }
    let (child, mut stderr) = match spawn_probe(ffmpeg_path, args) {
        Ok(v) => v,
        Err(e) => {
            let o = ProbeOutcome::failed(format!(
                "cannot run {ffmpeg_path}: {}",
                error_code_or_message(&e)
            ));
            return Box::pin(async move { Ok(o) });
        }
    };
    let (tx, rx) = oneshot::channel();
    let run = Rc::new(Run {
        slot: RefCell::new(Some(tx)),
        timer: Cell::new(None),
        kill: Notify::new(),
    });
    let on_timeout = Rc::clone(&run);
    run.timer.set(Some(evloop::set_timeout_oneshot(
        timeout_ms as f64,
        move || {
            // The kill goes through the task that owns the child: `start_kill` does nothing once the child is reaped.
            on_timeout.kill.notify_one();
            on_timeout.finish(ProbeOutcome::failed(format!(
                "timed out after {timeout_ms} ms"
            )));
        },
    )));
    let path = ffmpeg_path.to_string();
    crate::task::spawn(async move {
        let mut child = child;
        let mut tail: Vec<u16> = Vec::new();
        let mut status: Option<ExitStatus> = None;
        let mut wait_error: Option<std::io::Error> = None;
        let mut eof = false;
        let mut buf = vec![0u8; 64 * 1024];
        // Ends when the child is reaped and stderr is at its end. After the timeout decided, stderr is not waited for any more
        // (a grandchild that keeps it open must not keep this task and the socket alive).
        while !((status.is_some() || wait_error.is_some()) && (eof || run.decided())) {
            tokio::select! {
                r = stderr.read(&mut buf), if !eof => {
                    evloop::run_callback(|| match r {
                        Ok(n) if n > 0 => {
                            // `stderr = (stderr + d.toString()).slice(-2000)`: each chunk decoded on its own, 2000 UTF-16 units kept.
                            tail.extend(String::from_utf8_lossy(&buf[..n]).encode_utf16());
                            if tail.len() > 2000 {
                                tail.drain(..tail.len() - 2000);
                            }
                        }
                        _ => eof = true, // end (an error ends the stream as well)
                    });
                }
                r = child.wait(), if status.is_none() && wait_error.is_none() => {
                    match r {
                        Ok(s) => status = Some(s),
                        Err(e) => wait_error = Some(e),
                    }
                }
                () = run.kill.notified() => {
                    // The timeout fired: SIGKILL while the child is alive (`start_kill` is a no-op after the reap; once the
                    // status is known nothing is sent at all). Waking here also re-evaluates the loop condition.
                    if status.is_none() && wait_error.is_none() {
                        let _ = child.start_kill();
                    }
                }
            }
        }
        evloop::run_callback(|| match (status, wait_error) {
            (Some(s), _) if s.success() => run.finish(ProbeOutcome::ok()),
            (Some(s), _) => run.finish(ProbeOutcome::failed(exit_detail(s, &tail))),
            (None, Some(e)) => run.finish(ProbeOutcome::failed(format!(
                "cannot run {path}: {}",
                error_code_or_message(&e)
            ))),
            (None, None) => {}
        });
    });
    Box::pin(async move {
        // A dropped sender (the runtime went away) is a failed probe.
        Ok(rx
            .await
            .unwrap_or_else(|_| ProbeOutcome::failed("probe ended without a result")))
    })
}

/// `defaultProbeRunner` as an injectable value.
pub fn default_runner() -> ProbeRunner {
    Rc::new(default_probe_runner)
}

/// `Pick<TranscodeConfig, "encoder" | "ffmpegPath" | "gpuProbeIntervalMs">`.
#[derive(Clone, Debug)]
pub struct ProbeConfig {
    pub encoder: TranscodeEncoder,
    pub ffmpeg_path: String,
    pub gpu_probe_interval_ms: u64,
}

impl From<&TranscodeConfig> for ProbeConfig {
    fn from(c: &TranscodeConfig) -> ProbeConfig {
        ProbeConfig {
            encoder: c.encoder,
            ffmpeg_path: c.ffmpeg_path.clone(),
            gpu_probe_interval_ms: c.gpu_probe_interval_ms,
        }
    }
}

/// `probeArgs`: for `cpu` and `gpu` (`none` never probes).
fn probe_args(encoder: TranscodeEncoder) -> &'static [&'static str] {
    if encoder == TranscodeEncoder::Gpu {
        GPU_PROBE_ARGS
    } else {
        CPU_PROBE_ARGS
    }
}

/// D21 start check. `none`: nothing. `cpu`: `ffmpeg -version`. `gpu`: the NVENC probe (with `START_PROBE_TIMEOUT_MS`, since a
/// cold CUDA cache makes the first run compile). Returns `Err` with a clear message when the encoder is unusable (the caller
/// exits with code 1); a runner that fails with `Err` passes its message on, as a rejected promise does.
pub async fn check_encoder_at_start(
    cfg: &ProbeConfig,
    runner: Option<&ProbeRunner>,
) -> Result<(), String> {
    if cfg.encoder == TranscodeEncoder::None {
        return Ok(());
    }
    let default;
    let runner = match runner {
        Some(r) => r,
        None => {
            default = default_runner();
            &default
        }
    };
    let o = runner(
        &cfg.ffmpeg_path,
        probe_args(cfg.encoder),
        START_PROBE_TIMEOUT_MS,
    )
    .await?;
    if o.ok {
        return Ok(());
    }
    let what = if cfg.encoder == TranscodeEncoder::Gpu {
        "transcode.encoder is \"gpu\" but the NVENC probe failed (is the NVIDIA driver and an FFmpeg with h264_nvenc available?)"
    } else {
        "transcode.encoder is \"cpu\" but FFmpeg cannot run"
    };
    Err(format!(
        "{what}; transcode.ffmpegPath={}: {}",
        cfg.ffmpeg_path,
        o.detail.as_deref().unwrap_or("unknown error")
    ))
}

struct ProbeInner {
    cfg: ProbeConfig,
    capacity: Rc<TranscodeCapacity>,
    logger: Logger,
    runner: ProbeRunner,
    /// `Some` while a run is in flight: the requests waiting for its result.
    inflight: RefCell<Option<Vec<oneshot::Sender<bool>>>>,
    timer: Cell<Option<TimerId>>,
    stopped: Cell<bool>,
}

/// The runtime probe (D21): after a session failure T8 calls `requestProbe()`. Concurrent requests share one run. A failed
/// probe sets the effective capacity limit to 0 (`TranscodeCapacity::set_usable(false)`) and retries every
/// `gpuProbeIntervalMs` until one succeeds. `encoder: none` never probes. Cloning shares the probe.
#[derive(Clone)]
pub struct EncoderProbe {
    inner: Rc<ProbeInner>,
}

impl EncoderProbe {
    /// `runner`: `None` is `defaultProbeRunner`.
    pub fn new(
        cfg: ProbeConfig,
        capacity: Rc<TranscodeCapacity>,
        logger: Logger,
        runner: Option<ProbeRunner>,
    ) -> EncoderProbe {
        EncoderProbe {
            inner: Rc::new(ProbeInner {
                cfg,
                capacity,
                logger,
                runner: runner.unwrap_or_else(default_runner),
                inflight: RefCell::new(None),
                timer: Cell::new(None),
                stopped: Cell::new(false),
            }),
        }
    }

    /// Resolves with the probe result (true when the encoder is usable). The run starts before this returns.
    pub fn request_probe(&self) -> Pin<Box<dyn Future<Output = bool>>> {
        let i = &self.inner;
        if i.cfg.encoder == TranscodeEncoder::None {
            return Box::pin(std::future::ready(true));
        }
        if i.stopped.get() {
            // shutdown: no new process; the last known state
            return Box::pin(std::future::ready(i.capacity.is_usable()));
        }
        let (tx, rx) = oneshot::channel();
        let start = {
            let mut inflight = i.inflight.borrow_mut();
            match inflight.as_mut() {
                Some(waiters) => {
                    waiters.push(tx);
                    false
                }
                None => {
                    *inflight = Some(vec![tx]);
                    true
                }
            }
        };
        if start {
            ProbeInner::run(&self.inner);
        }
        Box::pin(async move { rx.await.unwrap_or(false) })
    }

    /// Stops the periodic probe (shutdown).
    pub fn stop(&self) {
        self.inner.stopped.set(true);
        if let Some(t) = self.inner.timer.take() {
            evloop::clear_timeout(t);
        }
    }
}

impl ProbeInner {
    /// The synchronous part of Node's `run()` (clear the timer, call the runner); the rest follows when the runner is done.
    fn run(me: &Rc<ProbeInner>) {
        if let Some(t) = me.timer.take() {
            evloop::clear_timeout(t);
        }
        let fut = (me.runner)(
            &me.cfg.ffmpeg_path,
            probe_args(me.cfg.encoder),
            PROBE_TIMEOUT_MS,
        );
        let me = Rc::clone(me);
        crate::task::spawn(async move {
            let o = match fut.await {
                Ok(o) => o,
                Err(message) => ProbeOutcome::failed(message), // a runner that throws counts as a failed probe
            };
            evloop::run_callback(|| ProbeInner::finish(&me, o));
        });
    }

    fn finish(me: &Rc<ProbeInner>, o: ProbeOutcome) {
        let encoder = me.cfg.encoder.as_str();
        let was = me.capacity.is_usable();
        me.capacity.set_usable(o.ok);
        if o.ok {
            if !was {
                me.logger.info(
                    "transcode encoder usable again",
                    &[("encoder", json!(encoder))],
                );
            }
        } else {
            me.logger.warn(
                "transcode encoder probe failed: capacity is 0",
                &[
                    ("encoder", json!(encoder)),
                    ("detail", json!(o.detail.as_deref().unwrap_or("unknown"))),
                    ("retryMs", json!(me.cfg.gpu_probe_interval_ms)),
                ],
            );
            if !me.stopped.get() {
                let again = EncoderProbe {
                    inner: Rc::clone(me),
                };
                me.timer.set(Some(evloop::set_timeout_oneshot(
                    me.cfg.gpu_probe_interval_ms as f64,
                    move || drop(again.request_probe()),
                )));
            }
        }
        // `.finally(() => inflight = undefined)`, then the requests resume.
        let waiters = me.inflight.borrow_mut().take().unwrap_or_default();
        for w in waiters {
            let _ = w.send(o.ok);
        }
    }
}
