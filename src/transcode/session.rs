//! Port of `node:src/transcode/session.ts`: one FFmpeg process (P9 design D15, D16): Matroska on stdin, one FLV per output on fds
//! 3.... The session reads every output continuously, detects the failures of D16 and reports exactly one of `done` / `failed`.
//!
//! M3 addendum (rules that shape this file):
//! - PD2 stdio: stdin, stderr and every output are `socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC)`, stdout is `/dev/null`.
//!   The child ends stay blocking, only the parent ends are non-blocking. Before the spawn every child end is moved to an FD at or
//!   above 3 + N (`F_DUPFD_CLOEXEC`); `pre_exec` only `dup2`s them to 0, 2, 3...(2 + N) (async-signal-safe calls), so no target
//!   can overwrite a source and `dup2` clears `CLOEXEC` on the target. The parent closes its copies of the child ends right
//!   after the spawn ([`spawn_child`]).
//! - PD3 lifetime: everything runs on the engine thread; each stdio data / end / error and the exit are top-level callbacks
//!   (`evloop::run_callback`). `onClose` ([`Inner::on_close`], Node `close`) runs once, after the exit status is known **and**
//!   stderr and every output are closed (end or error) **and** stdin is closed (Node destroys stdin at the exit). Stdin is a
//!   user-space write queue with a byte count and a synchronous first write attempt ([`StdinPipe`], the `Writable` + libuv
//!   rules), so `written - writableLength` means what it means in Node. The child is reaped by a task that owns it until
//!   `wait` returns, also after `close()` / `fail()`; a signal is sent only while it is not reaped (the flag is set in the
//!   same poll as the reap, on the one engine thread). A dead session releases its parent ends as soon as the child is reaped;
//!   its timers are cleared when it dies (the `SIGKILL` timer when the process is closed).
//! - PD4 timers: engine timers ([`crate::evloop`]) in Node's order: the check interval, the `endGraceMs` timer, the kill timer
//!   (SIGTERM, then SIGKILL after `killGraceMs`) and the 1 s `stdin_error` timer.
//! - PD5 texts: `spawn_error` detail `spawn <path> <CODE>`, `exit` details with Node signal names, as `session.ts:330-351`.
//!
//! Ownership (design P1): Node's object with callbacks is an `Rc<Inner>` whose callbacks (timers, socket listeners, reader
//! handlers) hold `Weak` references; the session keeps itself alive (`keepalive`) until its `close` event, as Node's active
//! handles do. `SessionHandlers` is a trait with `&self` methods (the implementor keeps its state in `Cell` / `RefCell`).
//! Node throws in the constructor / in `writeVideo`; those are `Err` results here.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};
use std::rc::{Rc, Weak};

use bytes::{Buf, Bytes};
use serde_json::json;
use tokio::io::Interest;
use tokio::net::UnixStream;
use tokio::sync::Notify;

use super::flvreader::{
    FlvFormatError, FlvReader, FlvReaderHandlers, FlvReaderKind, OutputAudioFrame, OutputVideoFrame,
};
use super::mkv::{MkvError, MkvTrack, MkvWriter};
use crate::evloop::{self, TimerId};
use crate::jsfmt::number_to_string;
use crate::log::{Logger, MonoClock, mono_clock};
use crate::media::aac::AacConfig;
use crate::media::avc::VideoConfig;
use crate::media::fmp4::VIDEO_TIMESCALE;
use crate::netsock::{Socket, SocketListener};
use crate::nodeerr;

/// `SessionFailureKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFailureKind {
    /// The process could not be started.
    SpawnError,
    /// The process exited (or was killed) without the session ending it, or exited non-zero / left an output unfinished after it.
    Exit,
    /// An output is not a readable FLV.
    FlvParse,
    /// More than `maxInputBufferMs` of media sit unwritten in the stdin pipe (FFmpeg does not keep up or is blocked).
    InputBacklog,
    /// No frame on one output for `stallTimeoutMs` while the input is fed.
    Stall,
    /// stdin broke and the process did not exit.
    StdinError,
    /// An output pipe failed.
    OutputError,
}

impl SessionFailureKind {
    /// The Node string of the kind (`spawn_error`, `exit`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            SessionFailureKind::SpawnError => "spawn_error",
            SessionFailureKind::Exit => "exit",
            SessionFailureKind::FlvParse => "flv_parse",
            SessionFailureKind::InputBacklog => "input_backlog",
            SessionFailureKind::Stall => "stall",
            SessionFailureKind::StdinError => "stdin_error",
            SessionFailureKind::OutputError => "output_error",
        }
    }
}

/// `SessionFailure`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFailure {
    pub kind: SessionFailureKind,
    pub detail: String,
    /// Index of the output involved (stall, parse error), when known.
    pub output: Option<usize>,
}

/// `SessionOutputSpec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionOutputSpec {
    pub kind: FlvReaderKind,
    /// The child's fd: `FIRST_OUTPUT_FD + index`.
    pub fd: u32,
}

/// `SessionHandlers`. Exactly one of `failed` / `done`, once; nothing after it.
pub trait SessionHandlers {
    /// The video configuration of output `i`.
    fn config(&self, i: usize, config: &VideoConfig);
    fn video(&self, i: usize, frame: OutputVideoFrame);
    /// T8b: the AAC output (optional in Node).
    fn audio_config(&self, _i: usize, _config: &AacConfig) {}
    fn audio(&self, _i: usize, _frame: OutputAudioFrame) {}
    /// Output `i` reached end of file.
    fn eof(&self, i: usize);
    /// The session failed (the process is killed).
    fn failed(&self, failure: SessionFailure, stderr_tail: Vec<String>);
    /// After `end()`: the process exited with status 0 and every output ended.
    fn done(&self);
}

/// `SessionOptions`.
pub struct SessionOptions {
    pub ffmpeg_path: String,
    pub args: Vec<String>,
    pub tracks: Vec<MkvTrack>,
    /// The video track number of `tracks` (none: an audio-only session).
    pub video_track: Option<u32>,
    /// The audio track number of `tracks` (transcoded audio, D18).
    pub audio_track: Option<u32>,
    /// Session base: the first key frame's PTS, 90 kHz ticks.
    pub base_ticks: f64,
    pub outputs: Vec<SessionOutputSpec>,
    pub max_input_buffer_ms: u64,
    pub stall_timeout_ms: u64,
    pub logger: Logger,
    /// After `end()` the process gets this long to exit before SIGTERM... (default 5000).
    pub end_grace_ms: Option<u64>,
    /// SIGTERM to SIGKILL (default 2000, D16).
    pub kill_grace_ms: Option<u64>,
    /// The child's whole environment (`None`: the engine's own).
    pub env: Option<Vec<(String, String)>>,
    /// Monotonic milliseconds for the write marks and the stall check (R1.7); default: [`mono_clock`]. Differences only.
    pub mono: Option<MonoClock>,
}

const STDERR_TAIL: usize = 20;
const FIRST_FD: u32 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Running,
    Ending,
    Dead,
}

/// `Math.round`: ties toward +infinity (Rust's `round` rounds ties away from zero, which differs for -0.5).
fn js_round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// `Math.max(0, x)` (a NaN stays NaN).
fn js_max0(x: f64) -> f64 {
    if x.is_nan() || x >= 0.0 { x } else { 0.0 }
}

/// The block timestamp as the writer wants it: an integer (`Number.isInteger`); the other values are `mkv: bad timestamp <n>`.
fn block_pts(x: f64) -> Result<i64, MkvError> {
    if x.is_finite() {
        Ok(x as i64)
    } else {
        Err(MkvError(format!(
            "mkv: bad timestamp {}",
            number_to_string(x)
        )))
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// PD2: spawning

struct Spawned {
    child: tokio::process::Child,
    stdin: UnixStream,
    stderr: UnixStream,
    outputs: Vec<UnixStream>,
}

fn last_os_error() -> io::Error {
    io::Error::last_os_error()
}

/// `fcntl(F_DUPFD_CLOEXEC, min)`; the original descriptor is closed.
fn move_above(fd: OwnedFd, min: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: plain fcntl on a descriptor we own; the result is a new descriptor we own.
    let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min) };
    if n < 0 {
        return Err(last_os_error());
    }
    // SAFETY: `n` is a fresh descriptor returned by fcntl.
    Ok(unsafe { OwnedFd::from_raw_fd(n) })
}

/// R1.8, for a `pre_exec` closure: `prctl(PR_SET_PDEATHSIG, SIGKILL)` so the child dies with its parent, and an error (the spawn
/// fails) when the parent is already gone (`getppid` differs from `parent_pid`, read before the fork): the signal is only
/// sent for a parent that dies after the `prctl`. Only async-signal-safe calls.
pub(crate) fn die_with_parent(parent_pid: libc::pid_t) -> io::Result<()> {
    // SAFETY: plain prctl / getppid calls without pointers.
    unsafe {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        if libc::getppid() != parent_pid {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
    }
    Ok(())
}

/// Starts `path args...` with the PD2 stdio: fd 0 stdin socket, fd 1 `/dev/null`, fd 2 stderr socket, fds 3.. the output sockets.
/// The parent ends are non-blocking, the child ends blocking; the parent's copies of the child ends are closed when this returns.
fn spawn_child(
    path: &str,
    args: &[String],
    env: Option<&[(String, String)]>,
    n_outputs: usize,
) -> io::Result<Spawned> {
    // `UnixStream::pair` is `socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC)`; the two ends are separate open file
    // descriptions, so `O_NONBLOCK` on the parent end does not touch the child end.
    let mut parents: Vec<StdUnixStream> = Vec::new();
    let mut moved: Vec<OwnedFd> = Vec::new();
    for _ in 0..(n_outputs + 2) {
        let (parent, child_end) = StdUnixStream::pair()?;
        parent.set_nonblocking(true)?;
        parents.push(parent);
        moved.push(move_above(
            OwnedFd::from(child_end),
            (FIRST_FD as usize + n_outputs) as RawFd,
        )?);
    }
    // targets: stdin -> 0, stderr -> 2, output i -> 3 + i (all below the sources, which are >= 3 + N)
    let mut mapping: Vec<(RawFd, RawFd)> = Vec::with_capacity(moved.len());
    for (k, fd) in moved.iter().enumerate() {
        let target = match k {
            0 => 0,
            1 => 2,
            _ => (FIRST_FD as usize + k - 2) as RawFd,
        };
        mapping.push((fd.as_raw_fd(), target));
    }
    let mut cmd = tokio::process::Command::new(path);
    cmd.args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(env) = env {
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }
    }
    // R1.8: the child dies with the engine; the parent's pid is read before the fork (see `die_with_parent`).
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: the closure runs between fork and exec and only calls `prctl`, `getppid` and `dup2` (async-signal-safe) on a
    // captured slice; the error is an OS error code (no allocation).
    unsafe {
        cmd.pre_exec(move || {
            die_with_parent(parent_pid)?;
            for &(src, dst) in &mapping {
                if libc::dup2(src, dst) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let spawned = cmd.spawn();
    drop(cmd);
    drop(moved); // the parent's copies of the child ends, also when the spawn failed
    let child = spawned?;
    let mut streams = parents.into_iter();
    let mut next = || UnixStream::from_std(streams.next().expect("one end per pipe"));
    let stdin = next()?;
    let stderr = next()?;
    let mut outputs = Vec::with_capacity(n_outputs);
    for _ in 0..n_outputs {
        outputs.push(next()?);
    }
    Ok(Spawned {
        child,
        stdin,
        stderr,
        outputs,
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// stdin: a write-only `net.Socket` of the child

struct Batch {
    chunks: VecDeque<Bytes>,
    total: usize,
}

enum Flush {
    Done,
    Blocked,
    Failed,
}

/// `child.stdin` of Node: a `Writable` over a libuv stream. `writableLength` counts the bytes of the chunks not yet written
/// completely: `Writable` hands the first chunk to libuv at once (`uv_write` tries to write it synchronously; the length drops
/// when it all went out) and, while a write is pending, buffers the next chunks and hands them over together (`_writev`) when
/// the pending one completed; the length of a batch drops when the whole batch is written. The stream is write-only: Node
/// creates the stdin socket with `readable: false`, so the child's exit is not noticed until a write fails (`EPIPE`).
struct StdinPipe {
    stream: RefCell<Option<Rc<UnixStream>>>,
    length: Cell<usize>,
    inflight: RefCell<Option<Batch>>,
    buffered: RefCell<VecDeque<Bytes>>,
    ended: Cell<bool>,
    destroyed: Cell<bool>,
    wake: Notify,
    /// The `'error'` event (delivered after the current callback, as `nextTick` / libuv's pending phase).
    on_error: Rc<dyn Fn()>,
}

impl StdinPipe {
    fn new(stream: UnixStream, on_error: Rc<dyn Fn()>) -> Rc<StdinPipe> {
        let p = Rc::new(StdinPipe {
            stream: RefCell::new(Some(Rc::new(stream))),
            length: Cell::new(0),
            inflight: RefCell::new(None),
            buffered: RefCell::new(VecDeque::new()),
            ended: Cell::new(false),
            destroyed: Cell::new(false),
            wake: Notify::new(),
            on_error,
        });
        crate::task::spawn(Rc::clone(&p).pump());
        p
    }

    /// `stdin.writableLength`.
    fn writable_length(&self) -> usize {
        self.length.get()
    }

    /// `stdin.write(data)`; a write to an ended or destroyed stream is dropped (Node reports it without an `'error'` event
    /// for a destroyed stream; the session never writes after `end()`).
    fn write(&self, data: Bytes) {
        if self.destroyed.get() || self.ended.get() {
            return;
        }
        self.length.set(self.length.get() + data.len());
        if self.inflight.borrow().is_some() {
            self.buffered.borrow_mut().push_back(data);
            return;
        }
        self.submit(Batch {
            total: data.len(),
            chunks: VecDeque::from([data]),
        });
    }

    /// `uv_write`: tries to write the batch at once; what does not go out stays pending.
    fn submit(&self, mut batch: Batch) {
        let Some(stream) = self.stream.borrow().clone() else {
            return;
        };
        match Self::try_flush(&stream, &mut batch) {
            Flush::Done => {
                self.length
                    .set(self.length.get().saturating_sub(batch.total));
                self.wake.notify_one(); // an `end()` may be waiting for the queue
            }
            Flush::Blocked => {
                *self.inflight.borrow_mut() = Some(batch);
                self.wake.notify_one();
            }
            Flush::Failed => {
                self.length
                    .set(self.length.get().saturating_sub(batch.total));
                self.fail();
            }
        }
    }

    fn try_flush(stream: &UnixStream, batch: &mut Batch) -> Flush {
        let fd = stream.as_raw_fd();
        while let Some(front) = batch.chunks.front_mut() {
            if front.is_empty() {
                batch.chunks.pop_front();
                continue;
            }
            let r = stream.try_io(Interest::WRITABLE, || {
                // MSG_NOSIGNAL: a write to a closed peer is `EPIPE`, never SIGPIPE.
                // SAFETY: the pointer and length describe the live chunk.
                let n = unsafe {
                    libc::send(fd, front.as_ptr().cast(), front.len(), libc::MSG_NOSIGNAL)
                };
                if n < 0 {
                    Err(last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match r {
                Ok(n) => {
                    front.advance(n);
                    if front.is_empty() {
                        batch.chunks.pop_front();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Flush::Blocked,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Flush::Failed,
            }
        }
        Flush::Done
    }

    /// A write failed: the stream is destroyed with an error (`'error'` follows, then `'close'`).
    fn fail(&self) {
        self.destroy();
        let cb = Rc::clone(&self.on_error);
        evloop::set_immediate(move || cb());
    }

    /// The pending write may continue: completes it, then hands over what was buffered meanwhile.
    fn on_writable(&self) {
        let Some(stream) = self.stream.borrow().clone() else {
            return;
        };
        let Some(mut batch) = self.inflight.borrow_mut().take() else {
            return;
        };
        loop {
            match Self::try_flush(&stream, &mut batch) {
                Flush::Done => {
                    self.length
                        .set(self.length.get().saturating_sub(batch.total));
                    let chunks: VecDeque<Bytes> = self.buffered.borrow_mut().drain(..).collect();
                    if chunks.is_empty() {
                        self.wake.notify_one();
                        return;
                    }
                    batch = Batch {
                        total: chunks.iter().map(Bytes::len).sum(),
                        chunks,
                    };
                }
                Flush::Blocked => {
                    *self.inflight.borrow_mut() = Some(batch);
                    return;
                }
                Flush::Failed => {
                    self.length
                        .set(self.length.get().saturating_sub(batch.total));
                    self.fail();
                    return;
                }
            }
        }
    }

    /// `stdin.end()`: the queued bytes are written, then the stream is shut down and closed.
    fn end(&self) {
        if self.ended.replace(true) || self.destroyed.get() {
            return;
        }
        self.wake.notify_one();
    }

    /// `stdin.destroy()`: closes the parent end at once; queued bytes are dropped.
    fn destroy(&self) {
        if self.destroyed.replace(true) {
            return;
        }
        let stream = self.stream.borrow_mut().take();
        self.inflight.borrow_mut().take();
        self.buffered.borrow_mut().clear();
        self.length.set(0);
        self.wake.notify_one(); // the pump task ends and drops its stream reference
        drop(stream);
    }

    async fn pump(self: Rc<Self>) {
        loop {
            if self.destroyed.get() {
                return;
            }
            let pending = self.inflight.borrow().is_some();
            if pending {
                let Some(stream) = self.stream.borrow().clone() else {
                    return;
                };
                tokio::select! {
                    r = stream.writable() => {
                        // an error of the readiness itself is reported by the next write attempt
                        let _ = r;
                        evloop::run_callback(|| self.on_writable());
                    }
                    () = self.wake.notified() => {}
                }
            } else if self.ended.get() && self.buffered.borrow().is_empty() {
                // libuv `uv_shutdown` after the queue is empty, then the socket closes (autoDestroy)
                if let Some(stream) = self.stream.borrow().clone() {
                    // SAFETY: shutdown(2) on a descriptor that is open (we hold the stream).
                    unsafe { libc::shutdown(stream.as_raw_fd(), libc::SHUT_WR) };
                }
                evloop::run_callback(|| self.destroy());
                return;
            } else {
                self.wake.notified().await;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// the session

/// The `close` event data: `(code, signal)`.
type ExitInfo = (Option<i32>, Option<&'static str>);

struct Inner {
    o: Opts,
    h: Rc<dyn SessionHandlers>,
    state: Cell<State>,
    pid: Cell<Option<u32>>,
    mkv: RefCell<MkvWriter>,
    mono: MonoClock,
    readers: Vec<RefCell<FlvReader>>,
    ended: Vec<Cell<bool>>,
    last_frame_at: Vec<Cell<i64>>,
    stderr_lines: RefCell<VecDeque<String>>,
    /// `stderrRest` as UTF-16 units (JS `length` / `slice` semantics).
    stderr_rest: RefCell<Vec<u16>>,
    timers: RefCell<Vec<TimerId>>,
    check_timer: Cell<Option<TimerId>>,
    stdin_broken: Cell<bool>,
    /// The child's `close` event happened.
    closed: Cell<bool>,
    kill_timer: Cell<Option<TimerId>>,
    // input accounting
    written: Cell<u64>,
    marks: RefCell<Vec<(u64, i64)>>,
    mark_head: Cell<usize>,
    last_pts_ms: Cell<i64>,
    first_write_at: Cell<Option<i64>>,
    last_write_at: Cell<i64>,
    resume_at: Cell<i64>,
    base_ms: f64,
    // process and pipes
    stdin: RefCell<Option<Rc<StdinPipe>>>,
    sockets: RefCell<Vec<Rc<Socket>>>,
    /// The child was reaped (its exit status is known): no signal is sent any more.
    reaped: Cell<bool>,
    exit: Cell<Option<ExitInfo>>,
    closes_got: Cell<usize>,
    closes_needed: usize,
    close_fired: Cell<bool>,
    /// The session's own reference while its process or pipes are alive (Node: active handles).
    keepalive: RefCell<Option<Rc<Inner>>>,
}

/// The options the session keeps (`SessionOptions` without what the constructor consumed).
struct Opts {
    ffmpeg_path: String,
    video_track: Option<u32>,
    audio_track: Option<u32>,
    base_ticks: f64,
    outputs: Vec<SessionOutputSpec>,
    max_input_buffer_ms: u64,
    stall_timeout_ms: u64,
    logger: Logger,
    end_grace_ms: Option<u64>,
    kill_grace_ms: Option<u64>,
}

/// One FFmpeg process; cloning shares it.
#[derive(Clone)]
pub struct FfmpegSession(Rc<Inner>);

impl FfmpegSession {
    /// `new FfmpegSession(options, handlers)`. `Err` where the Node constructor throws (bad outputs, bad tracks, a spawn error
    /// other than `EACCES`, `EAGAIN`, `EMFILE`, `ENFILE`, `ENOENT`, which Node reports as a `spawn_error` failure instead).
    /// Must be called on the engine thread inside a `LocalSet`.
    pub fn new(o: SessionOptions, h: Rc<dyn SessionHandlers>) -> Result<FfmpegSession, String> {
        for (i, s) in o.outputs.iter().enumerate() {
            if s.fd != FIRST_FD + i as u32 {
                return Err("session outputs must be on fds 3, 4, ... in order".into());
            }
        }
        let mkv = MkvWriter::new(o.tracks).map_err(|e| e.0)?;
        let mono = o.mono.unwrap_or_else(mono_clock);
        let n = o.outputs.len();
        let base_ms = o.base_ticks / (f64::from(VIDEO_TIMESCALE) / 1000.0);
        let opts = Opts {
            ffmpeg_path: o.ffmpeg_path.clone(),
            video_track: o.video_track,
            audio_track: o.audio_track,
            base_ticks: o.base_ticks,
            outputs: o.outputs.clone(),
            max_input_buffer_ms: o.max_input_buffer_ms,
            stall_timeout_ms: o.stall_timeout_ms,
            logger: o.logger,
            end_grace_ms: o.end_grace_ms,
            kill_grace_ms: o.kill_grace_ms,
        };
        let inner = Rc::new_cyclic(|w: &Weak<Inner>| {
            let readers = opts
                .outputs
                .iter()
                .enumerate()
                .map(|(i, spec)| RefCell::new(new_reader(w, i, spec, base_ms)))
                .collect();
            Inner {
                o: opts,
                h,
                state: Cell::new(State::Running),
                pid: Cell::new(None),
                mkv: RefCell::new(mkv),
                mono,
                readers,
                ended: (0..n).map(|_| Cell::new(false)).collect(),
                last_frame_at: (0..n).map(|_| Cell::new(0)).collect(),
                stderr_lines: RefCell::new(VecDeque::new()),
                stderr_rest: RefCell::new(Vec::new()),
                timers: RefCell::new(Vec::new()),
                check_timer: Cell::new(None),
                stdin_broken: Cell::new(false),
                closed: Cell::new(false),
                kill_timer: Cell::new(None),
                written: Cell::new(0),
                marks: RefCell::new(Vec::new()),
                mark_head: Cell::new(0),
                last_pts_ms: Cell::new(0),
                first_write_at: Cell::new(None),
                last_write_at: Cell::new(0),
                resume_at: Cell::new(0),
                base_ms,
                stdin: RefCell::new(None),
                sockets: RefCell::new(Vec::new()),
                reaped: Cell::new(false),
                exit: Cell::new(None),
                closes_got: Cell::new(0),
                closes_needed: n + 1,
                close_fired: Cell::new(false),
                keepalive: RefCell::new(None),
            }
        });
        inner.spawn(&o.args, o.env.as_deref())?;
        let stall = inner.o.stall_timeout_ms;
        let interval = (stall / 4).clamp(50, 500);
        let w = Rc::downgrade(&inner);
        inner
            .check_timer
            .set(Some(evloop::set_interval(interval as f64, move || {
                if let Some(s) = w.upgrade() {
                    s.check();
                }
            })));
        let header = inner.mkv.borrow().header();
        inner.raw_write(header);
        Ok(FfmpegSession(inner))
    }

    pub fn pid(&self) -> Option<u32> {
        self.0.pid.get()
    }

    /// The last 20 stderr lines (for the failure log).
    pub fn stderr_tail(&self) -> Vec<String> {
        self.0.stderr_tail()
    }

    /// Writes one source video frame (decode order). Dropped when the session is not running. `Err` where Node's
    /// `mkv.block` throws (a timestamp that is not an integer).
    pub fn write_video(&self, f: OutputVideoFrame) -> Result<(), MkvError> {
        let s = &self.0;
        if s.state.get() != State::Running {
            return Ok(());
        }
        let Some(track) = s.o.video_track else {
            return Ok(());
        };
        let pts = js_max0(js_round(
            (f.dts + f.cts - s.o.base_ticks) / (f64::from(VIDEO_TIMESCALE) / 1000.0),
        ));
        let t = (s.mono)();
        s.mark_input(t);
        let block =
            s.mkv
                .borrow_mut()
                .block(track, block_pts(pts)?, f.keyframe, &f.data, f.keyframe)?;
        let pts_ms = pts as i64;
        s.raw_write(block);
        s.last_pts_ms.set(s.last_pts_ms.get().max(pts_ms));
        s.marks.borrow_mut().push((s.written.get(), pts_ms));
        s.check_backlog();
        Ok(())
    }

    /// One source audio frame, `pts_ms` in the same timeline as the video (session base not yet removed). A frame before the
    /// base is dropped. The backlog is accounted like the video's (an audio-only session has nothing else).
    pub fn write_audio(&self, f: OutputAudioFrame) -> Result<(), MkvError> {
        let s = &self.0;
        if s.state.get() != State::Running {
            return Ok(());
        }
        let Some(track) = s.o.audio_track else {
            return Ok(());
        };
        let pts = js_round(f.pts_ms - s.base_ms);
        if pts < 0.0 {
            return Ok(());
        }
        s.mark_input((s.mono)());
        let block = s
            .mkv
            .borrow_mut()
            .block(track, block_pts(pts)?, true, &f.data, false)?;
        let pts_ms = pts as i64;
        s.raw_write(block);
        s.last_pts_ms.set(s.last_pts_ms.get().max(pts_ms));
        s.marks.borrow_mut().push((s.written.get(), pts_ms));
        s.check_backlog();
        Ok(())
    }

    /// The input range is over: closes stdin; the outputs run to end of file and the process exits (then `done`).
    pub fn end(&self) {
        let s = &self.0;
        if s.state.get() != State::Running {
            return;
        }
        s.state.set(State::Ending);
        s.end_stdin();
        s.after(s.o.end_grace_ms.unwrap_or(5000), |s| {
            s.fail(SessionFailure {
                kind: SessionFailureKind::Exit,
                detail: "the process did not exit after the end of the input".into(),
                output: None,
            });
        });
    }

    /// The connection closed: no more callbacks. stdin end, then SIGTERM, then SIGKILL after 2 s.
    pub fn close(&self) {
        let s = &self.0;
        if s.state.get() == State::Dead {
            return;
        }
        s.state.set(State::Dead);
        s.stop_timers();
        s.end_stdin();
        s.terminate();
        s.release();
    }
}

/// `attachOutput`'s `FlvReader`: the handlers call the session's handlers with the output index.
fn new_reader(w: &Weak<Inner>, i: usize, spec: &SessionOutputSpec, base_ms: f64) -> FlvReader {
    let touch = |w: Weak<Inner>| {
        move || {
            if let Some(s) = w.upgrade() {
                s.last_frame_at[i].set((s.mono)());
            }
        }
    };
    let (wc, wv, wa, wx) = (w.clone(), w.clone(), w.clone(), w.clone());
    let (tv, ta) = (touch(w.clone()), touch(w.clone()));
    FlvReader::new(
        spec.kind,
        base_ms,
        FlvReaderHandlers {
            config: Some(Box::new(move |c: &VideoConfig| {
                if let Some(s) = wc.upgrade() {
                    s.h.config(i, c);
                }
            })),
            video: Some(Box::new(move |f: OutputVideoFrame| {
                tv();
                if let Some(s) = wv.upgrade() {
                    s.h.video(i, f);
                }
            })),
            audio_config: Some(Box::new(move |c: &AacConfig| {
                if let Some(s) = wa.upgrade() {
                    s.h.audio_config(i, c);
                }
            })),
            audio: Some(Box::new(move |f: OutputAudioFrame| {
                ta();
                if let Some(s) = wx.upgrade() {
                    s.h.audio(i, f);
                }
            })),
        },
    )
}

/// An output pipe (`attachOutput`'s stream events).
struct OutputListener {
    s: Weak<Inner>,
    i: usize,
}

impl SocketListener for OutputListener {
    fn data(&self, chunk: Bytes) {
        if let Some(s) = self.s.upgrade() {
            s.on_output_data(self.i, chunk);
        }
    }

    fn end(&self) {
        if let Some(s) = self.s.upgrade() {
            s.ended[self.i].set(true);
            if s.state.get() != State::Dead {
                s.h.eof(self.i);
            }
        }
    }

    fn error(&self, code: Option<String>) {
        if let Some(s) = self.s.upgrade() {
            let message = format!("read {}", code.as_deref().unwrap_or("UNKNOWN"));
            s.fail(SessionFailure {
                kind: SessionFailureKind::OutputError,
                detail: format!("output {}: {message}", self.i),
                output: Some(self.i),
            });
        }
    }

    fn close(&self) {
        if let Some(s) = self.s.upgrade() {
            s.stream_closed();
        }
    }
}

/// The stderr pipe: `stderr.on("data", ...)`. (Node has no `error` listener there; an error only ends the stream.)
struct StderrListener {
    s: Weak<Inner>,
}

impl SocketListener for StderrListener {
    fn data(&self, chunk: Bytes) {
        if let Some(s) = self.s.upgrade() {
            s.on_stderr(&chunk);
        }
    }

    fn end(&self) {}

    fn error(&self, _code: Option<String>) {}

    fn close(&self) {
        if let Some(s) = self.s.upgrade() {
            s.stream_closed();
        }
    }
}

impl Inner {
    /// The spawn and the attachment of the pipes (the constructor, up to Node's `attachOutput` loop).
    fn spawn(
        self: &Rc<Self>,
        args: &[String],
        env: Option<&[(String, String)]>,
    ) -> Result<(), String> {
        let path = self.o.ffmpeg_path.clone();
        let spawned = if path.contains('\0') || args.iter().any(|a| a.contains('\0')) {
            Err(io::Error::from(io::ErrorKind::InvalidInput))
        } else {
            spawn_child(&path, args, env, self.o.outputs.len())
        };
        let sp = match spawned {
            Ok(sp) => sp,
            Err(e) => {
                let code = nodeerr::io_error_code(&e);
                return match code.as_deref() {
                    // Node: "run-time errors emit an error, not throw": `error` event (nextTick) -> `spawn_error`
                    Some(c @ ("EACCES" | "EAGAIN" | "EMFILE" | "ENFILE" | "ENOENT")) => {
                        let detail = format!("spawn {path} {c}");
                        *self.keepalive.borrow_mut() = Some(Rc::clone(self));
                        evloop::queue_microtask({
                            let me = Rc::clone(self);
                            move || {
                                me.fail(SessionFailure {
                                    kind: SessionFailureKind::SpawnError,
                                    detail,
                                    output: None,
                                });
                                *me.keepalive.borrow_mut() = None;
                            }
                        });
                        Ok(())
                    }
                    Some(c) => Err(format!("spawn {c}")),
                    None => Err(e.to_string()),
                };
            }
        };
        let Spawned {
            child,
            stdin,
            stderr,
            outputs,
        } = sp;
        self.pid.set(child.id());
        *self.keepalive.borrow_mut() = Some(Rc::clone(self));
        let w = Rc::downgrade(self);
        let on_error: Rc<dyn Fn()> = Rc::new({
            let w = w.clone();
            move || {
                if let Some(s) = w.upgrade() {
                    s.on_stdin_error();
                }
            }
        });
        *self.stdin.borrow_mut() = Some(StdinPipe::new(stdin, on_error));
        let stderr_socket = Socket::new(Box::new(stderr));
        stderr_socket.listen(Rc::new(StderrListener { s: w.clone() }));
        let mut sockets = vec![stderr_socket];
        for (i, out) in outputs.into_iter().enumerate() {
            let sock = Socket::new(Box::new(out));
            sock.listen(Rc::new(OutputListener { s: w.clone(), i }));
            sockets.push(sock);
        }
        *self.sockets.borrow_mut() = sockets;
        // The task owns the child until `wait` returned (it is reaped also after `close()` / `fail()`).
        let me = Rc::clone(self);
        crate::task::spawn(async move {
            let mut child = child;
            let status = child.wait().await;
            evloop::run_callback(|| me.on_exit(status));
        });
        Ok(())
    }

    fn is_dead(&self) -> bool {
        self.state.get() == State::Dead
    }

    /// Sends `sig` while the child is not reaped (`ChildProcess.kill`: nothing after the exit).
    fn kill(&self, sig: i32) {
        if self.reaped.get() {
            return;
        }
        if let Some(pid) = self.pid.get() {
            // SAFETY: the pid is of our own child that is not reaped yet, so it cannot belong to another process.
            unsafe { libc::kill(pid as i32, sig) };
        }
    }

    fn raw_write(&self, b: Vec<u8>) {
        if self.stdin_broken.get() {
            return;
        }
        self.written.set(self.written.get() + b.len() as u64);
        if let Some(p) = self.stdin.borrow().as_ref() {
            p.write(Bytes::from(b));
        }
    }

    fn end_stdin(&self) {
        if let Some(p) = self.stdin.borrow().as_ref() {
            p.end();
        }
    }

    /// SIGTERM now, SIGKILL after the grace period unless the process is gone. Nothing without a child (a deferred
    /// `spawn_error`: no `close` event would ever clear the timer) or after it was reaped.
    fn terminate(self: &Rc<Self>) {
        if self.closed.get() || self.pid.get().is_none() || self.reaped.get() {
            return;
        }
        self.kill(libc::SIGTERM);
        let w = Rc::downgrade(self);
        self.kill_timer.set(Some(evloop::set_timeout_oneshot(
            self.o.kill_grace_ms.unwrap_or(2000) as f64,
            move || {
                if let Some(s) = w.upgrade() {
                    s.kill_timer.set(None);
                    if !s.closed.get() {
                        s.kill(libc::SIGKILL);
                    }
                }
            },
        )));
    }

    fn after(self: &Rc<Self>, ms: u64, f: impl FnOnce(&Rc<Inner>) + 'static) {
        let w = Rc::downgrade(self);
        let slot: Rc<Cell<Option<TimerId>>> = Rc::new(Cell::new(None));
        let in_cb = Rc::clone(&slot);
        let id = evloop::set_timeout_oneshot(ms as f64, move || {
            let Some(me) = w.upgrade() else {
                return;
            };
            if let Some(id) = in_cb.get() {
                me.timers.borrow_mut().retain(|t| *t != id);
            }
            f(&me);
        });
        slot.set(Some(id));
        self.timers.borrow_mut().push(id);
    }

    fn stop_timers(&self) {
        if let Some(t) = self.check_timer.take() {
            evloop::clear_timeout(t);
        }
        let all: Vec<TimerId> = self.timers.borrow_mut().drain(..).collect();
        for t in all {
            evloop::clear_timeout(t);
        }
    }

    /// A dead session whose child is reaped has no use for its pipes: they are closed now (Node would wait for their end).
    fn release(&self) {
        if !(self.is_dead() && self.reaped.get()) {
            return;
        }
        let socks: Vec<Rc<Socket>> = self.sockets.borrow().clone();
        for s in socks {
            s.destroy();
        }
    }

    fn mark_input(&self, t: i64) {
        // After an idle input (a publisher pause) the outputs may be quiet for a while: the stall clock restarts.
        match self.first_write_at.get() {
            None => {
                self.first_write_at.set(Some(t));
                self.resume_at.set(t);
            }
            Some(_) if t - self.last_write_at.get() > 1000 => self.resume_at.set(t),
            Some(_) => {}
        }
        self.last_write_at.set(t);
    }

    /// Media (ms of source PTS) written but not yet taken by the pipe's reader.
    fn backlog_ms(&self) -> i64 {
        let length = self
            .stdin
            .borrow()
            .as_ref()
            .map_or(0, |p| p.writable_length()) as u64;
        let drained = self.written.get().saturating_sub(length);
        let mut marks = self.marks.borrow_mut();
        let mut head = self.mark_head.get();
        while head < marks.len() && marks[head].0 <= drained {
            head += 1;
        }
        if head > 1024 {
            marks.drain(..head);
            head = 0;
        }
        self.mark_head.set(head);
        match marks.get(head) {
            None => 0,
            Some(first) => self.last_pts_ms.get() - first.1,
        }
    }

    fn check_backlog(self: &Rc<Self>) {
        if self.is_dead() {
            return;
        }
        let ms = self.backlog_ms();
        if i128::from(ms) > i128::from(self.o.max_input_buffer_ms) {
            self.fail(SessionFailure {
                kind: SessionFailureKind::InputBacklog,
                detail: format!(
                    "{ms} ms of media are waiting to be written to FFmpeg (limit {})",
                    self.o.max_input_buffer_ms
                ),
                output: None,
            });
        }
    }

    /// Periodic: backlog while no writes arrive, and the per-output stall (D16).
    fn check(self: &Rc<Self>) {
        if self.state.get() != State::Running {
            return;
        }
        self.check_backlog();
        if self.state.get() != State::Running || self.first_write_at.get().is_none() {
            return;
        }
        let t = (self.mono)();
        let stall = i128::from(self.o.stall_timeout_ms);
        if i128::from(t - self.last_write_at.get()) > stall {
            return; // the input is not being fed
        }
        for i in 0..self.last_frame_at.len() {
            let reference = self.last_frame_at[i].get().max(self.resume_at.get());
            if i128::from(t - reference) > stall {
                self.fail(SessionFailure {
                    kind: SessionFailureKind::Stall,
                    detail: format!(
                        "no frame on output {i} (fd {}) for {} ms while the input is fed",
                        self.o.outputs[i].fd,
                        t - reference
                    ),
                    output: Some(i),
                });
                return;
            }
        }
    }

    fn on_output_data(self: &Rc<Self>, i: usize, d: Bytes) {
        if self.is_dead() {
            return;
        }
        let r = self.readers[i].borrow_mut().push(d);
        if let Err(e) = r {
            if self.is_dead() {
                return; // a handler that failed the session
            }
            let FlvFormatError { message } = e;
            self.fail(SessionFailure {
                kind: SessionFailureKind::FlvParse,
                detail: message,
                output: Some(i),
            });
        }
    }

    fn on_stdin_error(self: &Rc<Self>) {
        if self.stdin_broken.replace(true) {
            return;
        }
        // The usual cause is the process having exited: its `close` event carries the real reason. Otherwise fail soon.
        if !self.is_dead() {
            self.after(1000, |s| {
                s.fail(SessionFailure {
                    kind: SessionFailureKind::StdinError,
                    detail: "writing to FFmpeg's stdin failed".into(),
                    output: None,
                });
            });
        }
    }

    fn on_stderr(&self, d: &[u8]) {
        let text: Vec<u16> = String::from_utf8_lossy(d).encode_utf16().collect();
        let mut rest = self.stderr_rest.borrow_mut();
        rest.extend(text);
        // `split(/\r?\n/)`: every part but the last ends at a newline (and drops one `\r` before it)
        let units = std::mem::take(&mut *rest);
        let mut parts: Vec<Vec<u16>> = units.split(|u| *u == 0x0a).map(<[u16]>::to_vec).collect();
        let last = parts.pop().unwrap_or_default();
        for mut line in parts {
            if line.last() == Some(&0x0d) {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            let line = String::from_utf16_lossy(&line);
            {
                let mut lines = self.stderr_lines.borrow_mut();
                lines.push_back(line.clone());
                if lines.len() > STDERR_TAIL {
                    lines.pop_front();
                }
            }
            let pid = self.pid.get();
            match pid {
                Some(pid) => self
                    .o
                    .logger
                    .debug("ffmpeg", &[("pid", json!(pid)), ("line", json!(line))]),
                None => self.o.logger.debug("ffmpeg", &[("line", json!(line))]),
            }
        }
        *rest = last;
        if rest.len() > 4096 {
            let cut = rest.len() - 4096;
            rest.drain(..cut);
        }
    }

    fn stderr_tail(&self) -> Vec<String> {
        let lines = self.stderr_lines.borrow();
        let rest = self.stderr_rest.borrow();
        let mut all: Vec<String> = lines.iter().cloned().collect();
        if !rest.is_empty() {
            all.push(String::from_utf16_lossy(&rest));
            let extra = all.len().saturating_sub(STDERR_TAIL);
            all.drain(..extra);
        }
        all
    }

    /// The child was reaped (Node `exit`): stdin is destroyed, the exit counts toward `close`.
    fn on_exit(self: &Rc<Self>, status: io::Result<ExitStatus>) {
        self.reaped.set(true);
        if let Some(t) = self.stdin.borrow_mut().take() {
            t.destroy();
        }
        // libuv: `exit_status` 0 and the signal for a signalled child; a signal Node cannot name leaves the code 0
        let info: ExitInfo = match status {
            Ok(s) => match s.code() {
                Some(c) => (Some(c), None),
                None => {
                    let name = nodeerr::signal_name(s.signal().unwrap_or(0));
                    if name.is_empty() {
                        (Some(0), None)
                    } else {
                        (None, Some(name))
                    }
                }
            },
            Err(_) => (None, None), // "signal ?"
        };
        self.exit.set(Some(info));
        self.release();
        self.maybe_close();
    }

    /// A stderr / output pipe is closed (Node `close` of the stream).
    fn stream_closed(self: &Rc<Self>) {
        self.closes_got.set(self.closes_got.get() + 1);
        self.maybe_close();
    }

    /// Node `close` of the child: the exit status is known and every stdio stream is closed (stdin was destroyed at the exit).
    fn maybe_close(self: &Rc<Self>) {
        let Some((code, signal)) = self.exit.get() else {
            return;
        };
        if self.closes_got.get() < self.closes_needed || self.close_fired.replace(true) {
            return;
        }
        self.on_close(code, signal);
    }

    fn on_close(self: &Rc<Self>, code: Option<i32>, signal: Option<&'static str>) {
        self.closed.set(true);
        if let Some(t) = self.kill_timer.take() {
            evloop::clear_timeout(t);
        }
        // the process, its pipes and its timers are done: release the self reference after the handlers ran
        let keep = self.keepalive.borrow_mut().take();
        self.sockets.borrow_mut().clear();
        self.close_inner(code, signal);
        drop(keep);
    }

    fn close_inner(self: &Rc<Self>, code: Option<i32>, signal: Option<&'static str>) {
        if self.is_dead() {
            return;
        }
        let ending = self.state.get() == State::Ending;
        let all_ended = self.ended.iter().all(Cell::get);
        let all_read = self
            .readers
            .iter()
            .all(|r| r.try_borrow().is_ok_and(|r| r.pending() == 0));
        if ending && code == Some(0) && all_ended && all_read {
            self.state.set(State::Dead);
            self.stop_timers();
            self.h.done();
            return;
        }
        let how = match code {
            Some(c) => format!("exit status {c}"),
            None => format!("signal {}", signal.unwrap_or("?")),
        };
        let unfinished = if ending && code == Some(0) {
            " (an output was cut off)"
        } else {
            ""
        };
        // The text is Node's (`session.ts:342`): there is no space after "ended with".
        self.fail(SessionFailure {
            kind: SessionFailureKind::Exit,
            detail: format!(
                "FFmpeg {}{how}{unfinished}",
                if ending {
                    "ended with"
                } else {
                    "exited unexpectedly: "
                }
            ),
            output: None,
        });
    }

    fn fail(self: &Rc<Self>, f: SessionFailure) {
        if self.is_dead() {
            return;
        }
        self.state.set(State::Dead);
        self.stop_timers();
        self.end_stdin();
        if !self.closed.get() {
            self.kill(libc::SIGKILL);
        }
        let tail = self.stderr_tail();
        self.h.failed(f, tail);
        self.release();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // a session dropped before it was closed leaves no timer behind
        if let Some(t) = self.check_timer.take() {
            evloop::clear_timeout(t);
        }
        if let Some(t) = self.kill_timer.take() {
            evloop::clear_timeout(t);
        }
        for t in self.timers.get_mut().drain(..) {
            evloop::clear_timeout(t);
        }
    }
}
